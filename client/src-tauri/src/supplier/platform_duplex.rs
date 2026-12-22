const PLATFORM_DUPLEX_FEATURE: &str = "platform_duplex_v1";
const PLATFORM_DUPLEX_RESUME_FEATURE: &str = "platform_duplex_resume_v1";
const PLATFORM_DUPLEX_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
// Give QUIC the first chance. A silently filtered UDP port must not cost
// the full connect timeout when this endpoint also offers WebSocket.
const PLATFORM_DUPLEX_FALLBACK_DELAY: Duration = Duration::from_millis(500);
// Allow a slow platform link to finish one chunk or answer a written ping.
// Only the receive-side assembler bounds the lifetime of a complete upload.
const PLATFORM_DUPLEX_IO_TIMEOUT: Duration = Duration::from_secs(60);
const PLATFORM_WIRE_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const PLATFORM_DUPLEX_RESUME_WINDOW: Duration = Duration::from_secs(120);
// Physical private-tunnel frames only. Larger logical messages use negotiated
// 64 KiB transport chunks and are checked separately after reassembly.
const PLATFORM_DUPLEX_MAX_MESSAGE_BYTES: usize = SUPPLIER_TRANSPORT_COMPRESSION_MAX_RAW_LEN;
const PLATFORM_DUPLEX_TURN_ID_FIELD: &str = "_const_duplex_turn_id";
const PLATFORM_DUPLEX_TURN_SEQUENCE_FIELD: &str = "_const_duplex_turn_seq";
const PLATFORM_DUPLEX_SEQUENCE_FIELD: &str = "_const_platform_seq";

pub(crate) fn native_realtime_no_replay(message: &SupplierMessage) -> bool {
    message.kind.starts_with("duplex_")
        && message
            .payload
            .get("_const_realtime_no_replay")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

#[derive(Debug)]
pub(crate) struct PlatformDuplexOpenError {
    message: String,
    safe_to_replay: bool,
}

impl std::fmt::Display for PlatformDuplexOpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PlatformDuplexOpenError {}

pub(crate) fn platform_duplex_error_is_safe_to_replay(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<PlatformDuplexOpenError>()
        .is_some_and(|error| error.safe_to_replay)
}

fn safe_platform_duplex_open_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(PlatformDuplexOpenError {
        message: message.into(),
        safe_to_replay: true,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlatformDuplexFrame {
    Text(String),
    Binary(Vec<u8>),
    Close { code: u16, reason: String },
}

struct PlatformDuplexCommand {
    frame: PlatformDuplexFrame,
    // Absent for native/control frames. Empty explicitly clears the handshake cap.
    input_price: Option<String>,
    completed: oneshot::Sender<std::result::Result<(), String>>,
}

pub(crate) struct PlatformDuplexSender {
    outbound: mpsc::Sender<PlatformDuplexCommand>,
}

impl PlatformDuplexSender {
    pub(crate) async fn send(&self, frame: PlatformDuplexFrame) -> Result<()> {
        self.send_frame(frame, None).await
    }

    pub(crate) async fn send_response_create(&self, text: String, limit: Option<f64>) -> Result<()> {
        let price = crate::local_pricing::normalize_max_input_price_usd(limit)?
            .map(|value| value.to_string())
            .unwrap_or_default();
        self.send_frame(PlatformDuplexFrame::Text(text), Some(price)).await
    }

    async fn send_frame(
        &self,
        frame: PlatformDuplexFrame,
        input_price: Option<String>,
    ) -> Result<()> {
        let (completed, result) = oneshot::channel();
        self.outbound
            .send(PlatformDuplexCommand { frame, input_price, completed })
            .await
            .map_err(|_| anyhow!("platform duplex transport is closed"))?;
        result
            .await
            .map_err(|_| anyhow!("platform duplex transport stopped before the frame was written"))?
            .map_err(anyhow::Error::msg)
    }
}

pub(crate) struct PlatformDuplexReceiver {
    search_ticket: Arc<StdMutex<Option<String>>>,
    inbound: mpsc::Receiver<Result<PlatformDuplexFrame, String>>,
}

impl PlatformDuplexReceiver {
    pub(crate) fn take_search_ticket(&self) -> Option<String> {
        self.search_ticket.lock().ok()?.take()
    }

    pub(crate) async fn next(&mut self) -> Option<Result<PlatformDuplexFrame>> {
        self.inbound
            .recv()
            .await
            .map(|frame| frame.map_err(anyhow::Error::msg))
    }
}

pub(crate) struct PlatformDuplexSession {
    sender: PlatformDuplexSender,
    receiver: PlatformDuplexReceiver,
}

impl PlatformDuplexSession {
    pub(crate) fn split(self) -> (PlatformDuplexSender, PlatformDuplexReceiver) {
        (self.sender, self.receiver)
    }
}

#[derive(Clone, Default)]
pub(crate) struct PlatformDuplexPool {
    connections: Arc<tokio::sync::Mutex<HashMap<String, Arc<PlatformPhysicalConnection>>>>,
    connect_locks: Arc<
        tokio::sync::Mutex<
            HashMap<String, Arc<tokio::sync::Mutex<()>>>,
        >,
    >,
}

struct PlatformPhysicalConnection {
    commands: mpsc::Sender<PlatformPhysicalCommand>,
    transport: String,
    closed: Arc<AtomicBool>,
    data_failed: Arc<AtomicBool>,
    authenticated_token: Arc<StdMutex<String>>,
    resume_supported: bool,
    output_budget: crate::output_buffer::OutputBudget,
    network_changes: tokio::sync::watch::Receiver<u64>,
}

enum PlatformPhysicalCommand {
    Open {
        message: SupplierMessage,
        events: crate::output_buffer::OutputSender<std::result::Result<SupplierMessage, String>>,
        completed: oneshot::Sender<std::result::Result<(), String>>,
    },
    Send {
        message: SupplierMessage,
        completed: oneshot::Sender<Result<()>>,
    },
    Close {
        session_id: String,
    },
}

struct PlatformWireCommand {
    message: SupplierMessage,
    completed: oneshot::Sender<Result<()>>,
}

enum PlatformWriteCompletion {
    Open { session_id: String, completed: oneshot::Sender<std::result::Result<(), String>> },
    Send { session_id: String, close: bool, completed: oneshot::Sender<Result<()>> },
    Control,
}

struct PlatformPendingWrite {
    future: std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>,
    completion: PlatformWriteCompletion,
}

enum PlatformWireWriter {
    Websocket(futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, WsMessage>),
    Quic(quinn::SendStream),
}

impl PlatformWireWriter {
    async fn write(&mut self, mut wire: Vec<u8>, binary: bool) -> Result<()> {
        // A write must finish within this budget; it is not a per-byte idle
        // timer. Legacy unsplit frames retain their larger size allowance.
        let timeout = PLATFORM_DUPLEX_IO_TIMEOUT.max(supplier_transport_write_timeout(wire.len()));
        tokio::time::timeout(timeout, async {
            match self {
                Self::Websocket(writer) => {
                    let message = if binary { WsMessage::Binary(wire.into()) }
                        else { WsMessage::Text(String::from_utf8(wire)?.into()) };
                    writer.send(message).await?;
                }
                Self::Quic(writer) => {
                    if !binary { wire.push(b'\n'); }
                    writer.write_all(&wire).await?;
                    writer.flush().await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        }).await.context("platform frame write timed out")?
    }

    async fn heartbeat(&mut self, codec: &SupplierTransportCodec, command: PlatformWireCommand) -> Result<()> {
        let result = async {
            let (wire, binary) = codec.encode(command.message)?;
            self.write(wire, binary).await
        }.await;
        let detail = result.as_ref().err().map(|e| format!("{e:#}"));
        let _ = command.completed.send(result);
        match detail { Some(error) => Err(anyhow!(error)), None => Ok(()) }
    }
}

async fn run_platform_writer(
    mut writer: PlatformWireWriter,
    codec: Arc<SupplierTransportCodec>,
    mut outbound: mpsc::Receiver<PlatformWireCommand>,
    mut heartbeats: mpsc::Receiver<PlatformWireCommand>,
    errors: mpsc::Sender<std::result::Result<SupplierMessage, String>>,
) {
    loop {
        let command = tokio::select! {
            biased;
            Some(command) = heartbeats.recv() => {
                if let Err(error) = writer.heartbeat(&codec, command).await {
                    let _ = errors.send(Err(format!("{error:#}"))).await;
                    break;
                }
                continue;
            }
            command = outbound.recv() => match command { Some(command) => command, None => break },
        };
        let kind = command.message.kind.clone();
        let frame_bytes = command.message.payload.get("data").and_then(serde_json::Value::as_str)
            .map(str::len).unwrap_or_default();
        let started = Instant::now();
        let mut wire_bytes = 0usize;
        let progress_id = (kind == "platform_duplex_client_frame").then(|| command.message.id.clone());
        // Validate the entire envelope before writing anything, preserving the
        // typed pre-send rejection introduced by cf34c16a.
        let result = async {
            let mut parts = codec.prepare_message(command.message)?;
            if let Some(id) = progress_id { parts.progress_id = id; }
            let mut first = true;
            while let Some(raw) = parts.next()? {
                // Never interleave business messages or auth/crypto barriers.
                // Only ping/pong may overtake the remaining chunks.
                if !first {
                    while let Ok(heartbeat) = heartbeats.try_recv() {
                        writer.heartbeat(&codec, heartbeat).await?;
                    }
                }
                first = false;
                let (wire, binary) = codec.encode_raw(raw)?;
                wire_bytes += wire.len();
                writer.write(wire, binary).await?;
                codec.activity.written(&kind);
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        let rejected = result.as_ref().is_err_and(|e| e.is::<SupplierMessageSizeError>());
        // The reader/network branch can finish the connection actor before it
        // polls this completion. Record the original write cause at its owner.
        if let Err(error) = &result {
            if let Some(size) = error.downcast_ref::<SupplierMessageSizeError>() {
                log::warn!("[const-api][platform-duplex] request_rejected_before_send code=payload_too_large message_type={} frame_bytes={} serialized_bytes={} limit_bytes={}",
                    kind, frame_bytes, size.serialized_bytes, size.limit_bytes);
            } else {
                log::warn!("[const-api][platform-duplex] write_failed transport={} message_type={} frame_bytes={} wire_bytes={} elapsed_ms={} timed_out={} diagnostics={}",
                    if matches!(writer, PlatformWireWriter::Quic(_)) { "quic" } else { "websocket" }, kind, frame_bytes,
                    wire_bytes, started.elapsed().as_millis(),
                    error.is::<tokio::time::error::Elapsed>(),
                    serde_json::to_string(&execution_evidence_for_error(error).diagnostics).unwrap_or_default());
            }
        }
        let detail = result.as_ref().err().map(|e| format!("{e:#}"));
        let _ = command.completed.send(result);
        if !rejected && let Some(detail) = detail {
            let _ = errors.send(Err(detail)).await;
            break;
        }
    }
    match writer {
        PlatformWireWriter::Websocket(mut writer) => { let _ = writer.close().await; }
        PlatformWireWriter::Quic(mut writer) => { let _ = writer.finish(); }
    }
}

struct PlatformWireConnection {
    codec: Arc<SupplierTransportCodec>,
    outbound: mpsc::Sender<PlatformWireCommand>,
    heartbeats: mpsc::Sender<PlatformWireCommand>,
    inbound: mpsc::Receiver<std::result::Result<SupplierMessage, String>>,
    writer: tokio::task::JoinHandle<()>,
    reader: tokio::task::JoinHandle<()>,
    _quic_endpoint: Option<quinn::Endpoint>,
    resume_supported: bool,
}

impl PlatformWireConnection {
    // Own the handles so the connection actor can poll reads/network changes
    // while this send is pending; do not borrow its inbound receiver.
    fn send(&self, message: SupplierMessage) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let outbound = self.outbound.clone();
        async move {
            let (completed, completion) = oneshot::channel();
            // The actor keeps only one business send pending. The bounded
            // writer queue closes on failure; it needs no separate queue timer.
            outbound.send(PlatformWireCommand { message, completed }).await
                .map_err(|_| anyhow!("platform long connection is closed"))?;
            // The writer owns per-chunk deadlines; assembly owns total lifetime.
            completion.await.map_err(|_| anyhow!("platform long-connection writer stopped"))?
        }
    }

    fn heartbeat(&self, message: SupplierMessage) -> Result<oneshot::Receiver<Result<()>>> {
        let (completed, completion) = oneshot::channel();
        self.heartbeats.try_send(PlatformWireCommand {
            message, completed,
        }).map_err(|_| anyhow!("platform heartbeat queue is unavailable"))?;
        Ok(completion)
    }

    async fn stop(self) {
        let PlatformWireConnection {
            codec: _,
            outbound,
            heartbeats,
            inbound,
            mut writer,
            mut reader,
            _quic_endpoint,
            resume_supported: _,
        } = self;
        drop(inbound);
        drop(outbound);
        drop(heartbeats);

        // Give WebSocket a chance to flush its close frame and QUIC a chance to
        // finish its send stream. A broken peer must not keep the shared
        // physical-connection task alive forever, so both halves remain bounded.
        if tokio::time::timeout(PLATFORM_WIRE_CLOSE_TIMEOUT, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
            let _ = writer.await;
        }
        if tokio::time::timeout(PLATFORM_WIRE_CLOSE_TIMEOUT, &mut reader)
            .await
            .is_err()
        {
            reader.abort();
            let _ = reader.await;
        }
    }
}

fn platform_auth_message(token: &str, kind: &str) -> SupplierMessage {
    SupplierMessage {
        output_credit: None,
        id: format!("platform-auth-{:032x}", rand::random::<u128>()),
        kind: kind.to_string(),
        payload: serde_json::json!({
            "access_token": token,
            "device_id": machine_client_id(),
            "client_id": machine_client_id(),
            "transport_features": [
                SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE,
                SUPPLIER_MESSAGE_CHUNKS_FEATURE,
                SUPPLIER_LARGE_MESSAGES_FEATURE,
                PLATFORM_DUPLEX_FEATURE,
                PLATFORM_DUPLEX_RESUME_FEATURE
            ],
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    }
}

fn platform_auth_ack(message: &SupplierMessage) -> Result<bool> {
    if message.kind != "authenticate_ack" {
        return Err(anyhow!("unexpected platform authentication response"));
    }
    if !message
        .payload
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(anyhow!("platform authentication was rejected"));
    }
    if !supplier_transport_string_array(&message.payload, "transport_features")
        .iter()
        .any(|feature| feature == PLATFORM_DUPLEX_FEATURE)
    {
        return Err(safe_platform_duplex_open_error(
            "the selected platform server does not support long-connection duplex sessions",
        ));
    }
    Ok(supplier_transport_string_array(&message.payload, "transport_features")
        .iter()
        .any(|feature| feature == PLATFORM_DUPLEX_RESUME_FEATURE))
}

fn platform_request_header_payload(
    headers: &reqwest::header::HeaderMap,
) -> serde_json::Map<String, serde_json::Value> {
    let mut values = serde_json::Map::new();
    for name in headers.keys() {
        let items = headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| serde_json::Value::String(value.to_string()))
            .collect::<Vec<_>>();
        if !items.is_empty() {
            values.insert(name.as_str().to_string(), serde_json::Value::Array(items));
        }
    }
    values
}

fn platform_duplex_open_message(
    session_id: &str,
    headers: &reqwest::header::HeaderMap,
) -> SupplierMessage {
    SupplierMessage {
        output_credit: None,
        id: session_id.to_string(),
        kind: "platform_duplex_open".to_string(),
        payload: serde_json::json!({
            "session_kind": "openai_responses",
            "request": {
                "method": "GET",
                "path": "/v1/responses",
                "raw_query": "",
                "headers": platform_request_header_payload(headers),
            }
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    }
}

fn platform_duplex_resume_message(
    session_id: &str,
    turn_id: Option<&str>,
    after_turn_sequence: u64,
    after_platform_sequence: u64,
) -> SupplierMessage {
    let mut payload = serde_json::json!({
        "after_turn_sequence": after_turn_sequence,
        "after_platform_sequence": after_platform_sequence,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    if let Some(turn_id) = turn_id.map(str::trim).filter(|value| !value.is_empty()) {
        payload.insert(
            "turn_id".to_string(),
            serde_json::Value::String(turn_id.to_string()),
        );
    }
    SupplierMessage {
        output_credit: None,
        id: session_id.to_string(),
        kind: "platform_duplex_resume".to_string(),
        payload,
    }
}

fn platform_duplex_ack_message(session_id: &str, sequence: u64) -> SupplierMessage {
    SupplierMessage {
        output_credit: None,
        id: session_id.to_string(),
        kind: "platform_duplex_ack".to_string(),
        payload: serde_json::json!({"sequence": sequence})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    }
}

fn platform_duplex_frame_turn_id(frame: &PlatformDuplexFrame) -> Option<String> {
    let PlatformDuplexFrame::Text(text) = frame else {
        return None;
    };
    let value = serde_json::from_str::<serde_json::Value>(text).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("response.create") {
        return None;
    }
    if value.get("generate").and_then(serde_json::Value::as_bool) == Some(false) {
        return None;
    }
    Some(format!("duplex-turn-{:032x}", rand::random::<u128>()))
}

pub(crate) fn platform_frame_payload(
    frame: PlatformDuplexFrame,
) -> serde_json::Map<String, serde_json::Value> {
    match frame {
        PlatformDuplexFrame::Text(data) => serde_json::json!({
            "frame_type": "text",
            "data": data,
        }),
        PlatformDuplexFrame::Binary(data) => serde_json::json!({
            "frame_type": "binary",
            "encoding": "base64",
            "data": BASE64.encode(data),
        }),
        PlatformDuplexFrame::Close { code, reason } => serde_json::json!({
            "frame_type": "close",
            "code": code,
            "reason": reason,
        }),
    }
    .as_object()
    .cloned()
    .unwrap_or_default()
}

pub(crate) fn platform_server_frame(
    payload: &serde_json::Map<String, serde_json::Value>,
) -> Result<PlatformDuplexFrame> {
    let frame_type = payload_string(payload, "frame_type");
    let data = payload_string(payload, "data");
    match frame_type.as_str() {
        "text" => Ok(PlatformDuplexFrame::Text(data)),
        "binary" if payload_string(payload, "encoding") == "base64" => {
            Ok(PlatformDuplexFrame::Binary(BASE64.decode(data)?))
        }
        "close" => Ok(PlatformDuplexFrame::Close {
            code: payload
                .get("code")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1000) as u16,
            reason: payload_string(payload, "reason"),
        }),
        _ => Err(anyhow!("unsupported platform duplex server frame")),
    }
}

fn responses_frame_payload(
    frame: PlatformDuplexFrame,
    input_price: Option<&str>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut payload = platform_frame_payload(frame);
    if let Some(price) = input_price {
        // Older servers ignore unknown fields but reject unknown frame types
        // before dispatch. Never let a capped turn execute there uncapped.
        if !price.is_empty() {
            payload.insert("frame_type".into(), "priced_text".into());
        }
        payload.insert("_const_max_input_price_usd".into(), price.into());
    }
    payload
}

fn platform_error_frame(payload: &serde_json::Map<String, serde_json::Value>) -> PlatformDuplexFrame {
    if payload.get("error_kind").and_then(|v| v.as_str()) == Some("platform_duplex_send_failed")
        && platform_duplex_error_message(payload) == "unsupported platform duplex frame type"
    {
        return PlatformDuplexFrame::Text(serde_json::json!({
            "type": "error", "status": 422,
            "error": {"type": "invalid_request_error", "code": "input_price_limit_unsupported",
                "message": crate::local_pricing::input_price_limit_unsupported_message()}
        }).to_string());
    }
    let mut event = serde_json::Map::new();
    event.insert("type".to_string(), serde_json::Value::String("error".to_string()));
    if let Some(status) = payload.get("status") {
        event.insert("status".to_string(), status.clone());
    }
    if let Some(value) = payload.get("safe_to_retry_http_bridge") {
        event.insert("safe_to_retry_http_bridge".to_string(), value.clone());
    }
    event.insert(
        "error".to_string(),
        payload.get("error").cloned().unwrap_or_else(|| {
            serde_json::json!({
                "type": "const_api_error",
                "code": payload.get("error_code").or_else(|| payload.get("code"))
                    .or_else(|| payload.get("error_kind"))
                    .and_then(serde_json::Value::as_str).unwrap_or("platform_duplex_error"),
                "message": payload_string(payload, "message"),
            })
        }),
    );
    PlatformDuplexFrame::Text(serde_json::Value::Object(event).to_string())
}

fn platform_legacy_turn_error(message: &SupplierMessage) -> bool {
    // Released servers sent admission errors outside the resumable turn. Only
    // accept that specific envelope; ordinary output must retain strict IDs and
    // sequences, including when just one of the metadata fields is missing.
    if message.kind != "platform_duplex_server_frame"
        || message.payload.contains_key(PLATFORM_DUPLEX_TURN_ID_FIELD)
        || message.payload.contains_key(PLATFORM_DUPLEX_TURN_SEQUENCE_FIELD)
        || payload_string(&message.payload, "frame_type") != "text"
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&payload_string(&message.payload, "data"))
        .is_ok_and(|event| event.get("type").and_then(serde_json::Value::as_str) == Some("error")
            && event.get("error").is_some_and(serde_json::Value::is_object))
}

fn platform_first_frame_not_received(message: &SupplierMessage) -> bool {
    // This is the platform's rejection before supplier selection. An upstream
    // timeout, any turn metadata, or a partially tagged legacy error does not
    // prove that execution never started. HTTP continuation is not authorized.
    if !platform_legacy_turn_error(message)
        || message.payload.get("status").and_then(serde_json::Value::as_u64) != Some(408)
        || message.payload.get("turn_terminal").and_then(serde_json::Value::as_bool) != Some(true)
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&payload_string(&message.payload, "data"))
        .is_ok_and(|event| event.get("status").and_then(serde_json::Value::as_u64) == Some(408)
            && event.pointer("/error/type").and_then(serde_json::Value::as_str) == Some("const_api_error")
            && event.pointer("/error/code").and_then(serde_json::Value::as_str) == Some("first_frame_timeout"))
}

async fn platform_ws_send(
    websocket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    codec: &SupplierTransportCodec,
    message: SupplierMessage,
) -> Result<()> {
    let (wire, compressed) = codec.encode(message)?;
    if compressed {
        websocket.send(WsMessage::Binary(wire.into())).await?;
    } else {
        websocket
            .send(WsMessage::Text(String::from_utf8(wire)?.into()))
            .await?;
    }
    Ok(())
}

async fn platform_ws_read(
    websocket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    codec: &SupplierTransportCodec,
) -> Result<SupplierMessage> {
    loop {
        let message = websocket
            .next()
            .await
            .ok_or_else(|| anyhow!("platform WebSocket closed"))??;
        if let WsMessage::Ping(body) = &message {
            websocket.send(WsMessage::Pong(body.clone())).await?;
            continue;
        }
        if message.is_close() {
            return Err(anyhow!("platform WebSocket closed during handshake"));
        }
        let Some(text) = codec.decode_websocket(message)? else {
            continue;
        };
        return Ok(serde_json::from_str(&text)?);
    }
}

type PlatformWebSocket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn dial_platform_websocket(ws_url: &str) -> Result<PlatformWebSocket> {
    let websocket_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(PLATFORM_DUPLEX_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(PLATFORM_DUPLEX_MAX_MESSAGE_BYTES));
    let (websocket, _) = tokio::time::timeout(
        supplier_connect_timeout(),
        tokio_tungstenite::connect_async_tls_with_config(
            ws_url,
            Some(websocket_config),
            false,
            Some(tokio_tungstenite::Connector::Rustls(crate::http_client::websocket_tls_config())),
        ),
    )
    .await
    .map_err(|_| anyhow!("platform WebSocket connect timed out"))??;
    Ok(websocket)
}

async fn authenticate_platform_websocket(
    mut websocket: PlatformWebSocket,
    identity_pin: Option<[u8; 32]>,
    token: &str,
) -> Result<PlatformWireConnection> {
    let codec = Arc::new(SupplierTransportCodec::new(identity_pin));
    platform_ws_send(&mut websocket, &codec, platform_auth_message(token, "authenticate")).await?;
    let auth = tokio::time::timeout(PLATFORM_DUPLEX_OPEN_TIMEOUT, platform_ws_read(&mut websocket, &codec))
        .await
        .map_err(|_| anyhow!("platform WebSocket authentication timed out"))??;
    let resume_supported = platform_auth_ack(&auth)?;
    if let Some(confirmation) = codec.take_payload_encryption_confirmation() {
        platform_ws_send(&mut websocket, &codec, confirmation).await?;
    }

    let (writer, mut reader) = websocket.split();
    let (outbound, outbound_rx) = mpsc::channel::<PlatformWireCommand>(32);
    let (heartbeats, heartbeat_rx) = mpsc::channel(8);
    let (inbound_tx, inbound) = mpsc::channel(32);
    let writer_task = crate::spawn_logged("platform websocket writer", run_platform_writer(
        PlatformWireWriter::Websocket(writer), codec.clone(), outbound_rx, heartbeat_rx, inbound_tx.clone(),
    ));
    let reader_codec = codec.clone();
    let reader_task = crate::spawn_logged("platform websocket reader", async move {
        while let Some(message) = reader.next().await {
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    let _ = inbound_tx.send(Err(format!("{error:#}"))).await;
                    return;
                }
            };
            if message.is_close() {
                let _ = inbound_tx.send(Err("platform WebSocket closed".to_string())).await;
                return;
            }
            let text = match reader_codec.decode_websocket(message) {
                Ok(Some(text)) => text,
                Ok(None) => continue,
                Err(error) => {
                    let _ = inbound_tx.send(Err(format!("{error:#}"))).await;
                    return;
                }
            };
            match serde_json::from_str::<SupplierMessage>(&text) {
                Ok(message) => {
                    if inbound_tx.send(Ok(message)).await.is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = inbound_tx.send(Err(format!("{error:#}"))).await;
                    return;
                }
            }
        }
    });
    Ok(PlatformWireConnection {
        codec,
        outbound,
        heartbeats,
        inbound,
        writer: writer_task,
        reader: reader_task,
        _quic_endpoint: None,
        resume_supported,
    })
}

async fn platform_quic_send(
    send: &mut quinn::SendStream,
    codec: &SupplierTransportCodec,
    message: SupplierMessage,
) -> Result<()> {
    let (mut wire, compressed) = codec.encode(message)?;
    if !compressed {
        wire.push(b'\n');
    }
    send.write_all(&wire).await?;
    send.flush().await?;
    Ok(())
}

async fn platform_quic_read(
    reader: &mut BufReader<quinn::RecvStream>,
    codec: &SupplierTransportCodec,
) -> Result<SupplierMessage> {
    let text = codec
        .read_quic(reader)
        .await?
        .ok_or_else(|| anyhow!("platform QUIC stream closed"))?;
    Ok(serde_json::from_str(&text)?)
}

async fn authenticate_platform_quic(
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    identity_pin: Option<[u8; 32]>,
    token: &str,
) -> Result<PlatformWireConnection> {
    let (mut send, recv) = tokio::time::timeout(supplier_connect_timeout(), connection.open_bi())
        .await
        .map_err(|_| anyhow!("platform QUIC stream open timed out"))??;
    let mut reader = BufReader::new(recv);
    let codec = Arc::new(SupplierTransportCodec::new(identity_pin));
    platform_quic_send(&mut send, &codec, platform_auth_message(token, "authenticate")).await?;
    let auth = tokio::time::timeout(
        PLATFORM_DUPLEX_OPEN_TIMEOUT,
        platform_quic_read(&mut reader, &codec),
    )
    .await
    .map_err(|_| anyhow!("platform QUIC authentication timed out"))??;
    let resume_supported = platform_auth_ack(&auth)?;
    if let Some(confirmation) = codec.take_payload_encryption_confirmation() {
        platform_quic_send(&mut send, &codec, confirmation).await?;
    }

    let (outbound, outbound_rx) = mpsc::channel::<PlatformWireCommand>(32);
    let (heartbeats, heartbeat_rx) = mpsc::channel(8);
    let (inbound_tx, inbound) = mpsc::channel(32);
    let writer_task = crate::spawn_logged("platform quic writer", run_platform_writer(
        PlatformWireWriter::Quic(send), codec.clone(), outbound_rx, heartbeat_rx, inbound_tx.clone(),
    ));
    let reader_codec = codec.clone();
    let reader_task = crate::spawn_logged("platform quic reader", async move {
        loop {
            let result = match reader_codec.read_quic(&mut reader).await {
                Ok(Some(text)) => serde_json::from_str::<SupplierMessage>(&text)
                    .map_err(|error| format!("{error:#}")),
                Ok(None) => Err("platform QUIC stream closed".to_string()),
                Err(error) => Err(format!("{error:#}")),
            };
            let terminal = result.is_err();
            if inbound_tx.send(result).await.is_err() || terminal {
                break;
            }
        }
    });
    Ok(PlatformWireConnection {
        codec,
        outbound,
        heartbeats,
        inbound,
        writer: writer_task,
        reader: reader_task,
        _quic_endpoint: Some(endpoint),
        resume_supported,
    })
}

enum PlatformWireDial {
    Quic(quinn::Endpoint, quinn::Connection),
    Websocket(Box<PlatformWebSocket>),
}

async fn dial_platform_candidate(
    candidate: SupplierTransportCandidate,
) -> (String, Result<PlatformWireDial>) {
    let result = match candidate.transport.as_str() {
        "quic" => match tokio::time::timeout(
            supplier_connect_timeout(),
            connect_supplier_quic_endpoint(&candidate.url),
        ).await {
            Ok(result) => result.map(|(endpoint, connection)| PlatformWireDial::Quic(endpoint, connection)),
            Err(_) => Err(anyhow!("platform QUIC connect timed out")),
        },
        "websocket" => dial_platform_websocket(&candidate.url)
            .await
            .map(|socket| PlatformWireDial::Websocket(Box::new(socket))),
        other => Err(anyhow!("unsupported platform transport: {other}")),
    };
    (candidate.transport, result)
}

async fn open_platform_wire(
    endpoint: &Endpoint,
    token: &str,
    prefer_websocket: bool,
    websocket_only: bool,
) -> Result<(PlatformWireConnection, String)> {
    let mut candidates = supplier_transport_candidates_for_urls(
        &endpoint.supplier_quic_url,
        &endpoint.supplier_ws_url,
    );
    // Both transports use the pin from the normalized QUIC URL, including
    // WebSocket-only recovery when the QUIC candidate is filtered out below.
    let identity_pin = candidates.iter()
        .find(|candidate| candidate.transport == "quic")
        .and_then(|candidate| parse_supplier_quic_url(&candidate.url).ok())
        .and_then(|target| target.cert_sha256);
    if websocket_only {
        candidates.retain(|candidate| candidate.transport == "websocket");
    }
    if prefer_websocket {
        candidates.sort_by_key(|candidate| candidate.transport != "websocket");
    }
    let mut candidates = candidates.into_iter();
    let Some(preferred) = candidates.next() else {
        return Err(safe_platform_duplex_open_error(
            "the selected platform endpoint has no QUIC or WebSocket tunnel",
        ));
    };
    let mut failures = Vec::new();
    // A standby TLS/WS handshake needs to be polled even while we await the
    // selected wire's authentication. Dropping the set cancels unfinished dials.
    let mut dialing = tokio::task::JoinSet::new();
    dialing.spawn(dial_platform_candidate(preferred));
    let mut alternate = candidates.next();
    let delay = tokio::time::sleep(PLATFORM_DUPLEX_FALLBACK_DELAY);
    tokio::pin!(delay);
    while !dialing.is_empty() {
        let (transport, dial) = tokio::select! {
            biased;
            Some(result) = dialing.join_next() => result.map_err(|error| {
                safe_platform_duplex_open_error(format!("platform transport dial stopped: {error}"))
            })?,
            _ = &mut delay, if alternate.is_some() && !prefer_websocket => {
                dialing.spawn(dial_platform_candidate(alternate.take().expect("alternate available")));
                continue;
            }
        };
        // Only connection setup overlaps. Authenticate one transport at a time;
        // a logical session and its first inference frame still come later.
        let result = match dial {
            Ok(PlatformWireDial::Quic(endpoint, connection)) => {
                authenticate_platform_quic(endpoint, connection, identity_pin, token).await
            }
            Ok(PlatformWireDial::Websocket(socket)) => {
                authenticate_platform_websocket(*socket, identity_pin, token).await
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(connection) => return Ok((connection, transport)),
            Err(error) if platform_duplex_error_is_safe_to_replay(&error) => return Err(error),
            Err(error) => failures.push(format!("{transport}: {error:#}")),
        }
        if let Some(next) = alternate.take() {
            dialing.spawn(dial_platform_candidate(next));
        }
    }
    Err(safe_platform_duplex_open_error(format!(
        "platform long connection could not be established: {}",
        failures.join("; ")
    )))
}

fn platform_endpoint_connection_key(endpoint: &Endpoint) -> String {
    format!(
        "{}\u{1f}{}",
        endpoint.supplier_quic_url.trim().trim_end_matches('/'),
        endpoint.supplier_ws_url.trim().trim_end_matches('/')
    )
}

fn platform_duplex_error_message(payload: &serde_json::Map<String, serde_json::Value>) -> String {
    payload
        .get("error")
        .and_then(serde_json::Value::as_object)
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .or_else(|| {
            payload
                .get("error_kind")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
        })
        .unwrap_or("platform duplex session could not be opened")
        .to_string()
}

fn platform_physical_connection(
    wire: PlatformWireConnection,
    transport: String,
    token: String,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    network_changes: tokio::sync::watch::Receiver<u64>,
) -> Arc<PlatformPhysicalConnection> {
    let (commands, command_rx) = mpsc::channel(64);
    let closed = Arc::new(AtomicBool::new(false));
    let data_failed = Arc::new(AtomicBool::new(false));
    let authenticated_token = Arc::new(StdMutex::new(token.clone()));
    let resume_supported = wire.resume_supported;
    let connection = Arc::new(PlatformPhysicalConnection {
        commands,
        transport,
        closed: closed.clone(),
        data_failed: data_failed.clone(),
        authenticated_token: authenticated_token.clone(),
        resume_supported,
        output_budget: Default::default(),
        network_changes: network_changes.clone(),
    });
    crate::spawn_logged(
        "platform duplex physical connection",
        run_platform_physical_connection(
            wire,
            command_rx,
            closed,
            data_failed,
            authenticated_token,
            token,
            access_token,
            account_refresh_notify,
            network_changes,
        ),
    );
    connection
}

// Size retained JSON without reserializing/copying its text or binary payload.
// Include container overhead, including unknown fields from newer servers.
fn platform_output_heap_bytes(message: &SupplierMessage) -> usize {
    fn object_bytes(object: &serde_json::Map<String, serde_json::Value>) -> usize {
        object.iter().fold(0usize, |total, (key, value)| {
            total
                .saturating_add(key.capacity())
                .saturating_add(size_of::<serde_json::Value>() + size_of::<String>() + 64)
                .saturating_add(value_bytes(value))
        })
    }
    fn value_bytes(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::String(text) => text.capacity(),
            serde_json::Value::Array(values) => values.iter().fold(
                values
                    .capacity()
                    .saturating_mul(size_of::<serde_json::Value>()),
                |total, value| total.saturating_add(value_bytes(value)),
            ),
            serde_json::Value::Object(object) => object_bytes(object),
            _ => 0,
        }
    }
    message
        .id
        .capacity()
        .saturating_add(message.kind.capacity())
        .saturating_add(object_bytes(&message.payload))
}

async fn run_platform_physical_connection(
    mut wire: PlatformWireConnection,
    mut commands: mpsc::Receiver<PlatformPhysicalCommand>,
    closed: Arc<AtomicBool>,
    data_failed: Arc<AtomicBool>,
    authenticated_token: Arc<StdMutex<String>>,
    mut last_token: String,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    mut network_changes: tokio::sync::watch::Receiver<u64>,
) {
    let mut sessions = HashMap::<
        String,
        crate::output_buffer::OutputSender<std::result::Result<SupplierMessage, String>>,
    >::new();
    let mut pending_output: Option<(
        crate::output_buffer::OutputSender<std::result::Result<SupplierMessage, String>>,
        SupplierMessage,
        usize,
    )> = None;
    let mut heartbeat_tick = tokio::time::interval(supplier_heartbeat_interval());
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat_tick.tick().await;
    let mut token_tick = tokio::time::interval(Duration::from_secs(5));
    token_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    token_tick.tick().await;
    let pong_timeout = tokio::time::sleep(PLATFORM_DUPLEX_IO_TIMEOUT);
    tokio::pin!(pong_timeout);
    let mut heartbeat = SupplierHeartbeat::default();
    let mut pending_refresh: Option<(String, String)> = None;
    // Exactly one business write is pending. Keep receiving while it uploads,
    // but preserve ordering and the existing bounded command/output queues.
    let mut pending_write: Option<PlatformPendingWrite> = None;
    let mut deferred_close: Option<String> = None;
    let mut pending_ping: Option<(String, oneshot::Receiver<Result<()>>)> = None;
    let mut terminal_error = "platform long connection closed".to_string();

    loop {
        if pending_output.as_ref().is_some_and(|(_, message, _)| !sessions.contains_key(&message.id)) {
            // Explicit local session cancellation, not a slow consumer.
            pending_output = None;
        }
        if pending_write.is_none() && let Some(session_id) = deferred_close.take() {
            pending_write = Some(PlatformPendingWrite {
                future: Box::pin(wire.send(SupplierMessage {
                    output_credit: None, id: session_id, kind: "platform_duplex_close".into(),
                    payload: serde_json::Map::new(),
                })),
                completion: PlatformWriteCompletion::Control,
            });
        }
        tokio::select! {
            _ = network_changes.changed() => {
                terminal_error = "local network configuration changed".to_string();
                break;
            }
            result = async { pending_write.as_mut().unwrap().future.as_mut().await }, if pending_write.is_some() => {
                let pending = pending_write.take().unwrap();
                let rejected = result.as_ref().is_err_and(|e| e.is::<SupplierMessageSizeError>());
                let failed = result.is_err() && !rejected;
                if failed {
                    data_failed.store(true, Ordering::Release);
                    terminal_error = format!("{:#}", result.as_ref().unwrap_err());
                }
                match pending.completion {
                    PlatformWriteCompletion::Open { session_id, completed } => {
                        if result.is_err() { sessions.remove(&session_id); }
                        let _ = completed.send(result.map_err(|e| format!("{e:#}")));
                    }
                    PlatformWriteCompletion::Send { session_id, close, completed } => {
                        if close { sessions.remove(&session_id); }
                        let _ = completed.send(result);
                    }
                    PlatformWriteCompletion::Control => {}
                }
                if failed { break; }
            }
            command = commands.recv(), if pending_write.is_none() => {
                let Some(command) = command else {
                    break;
                };
                match command {
                    PlatformPhysicalCommand::Open { message, events, completed } => {
                        if sessions.contains_key(&message.id) {
                            let _ = completed.send(Err("platform duplex session id is already active".to_string()));
                            continue;
                        }
                        let session_id = message.id.clone();
                        sessions.insert(session_id.clone(), events);
                        pending_write = Some(PlatformPendingWrite {
                            future: Box::pin(wire.send(message)),
                            completion: PlatformWriteCompletion::Open { session_id, completed },
                        });
                    }
                    PlatformPhysicalCommand::Send { message, completed } => {
                        let close = message.kind == "platform_duplex_close";
                        let session_id = message.id.clone();
                        pending_write = Some(PlatformPendingWrite {
                            future: Box::pin(wire.send(message)),
                            completion: PlatformWriteCompletion::Send { session_id, close, completed },
                        });
                    }
                    PlatformPhysicalCommand::Close { session_id } => {
                        sessions.remove(&session_id);
                        deferred_close = Some(session_id);
                    }
                }
            }
            credit = async {
                let Some((events, _, bytes)) = pending_output.as_ref() else {
                    return futures_util::future::pending().await;
                };
                events.reserve(*bytes).await
            }, if pending_output.is_some() && deferred_close.is_none() => {
                if let Some((events, message, _)) = pending_output.take() {
                    let session_id = message.id.clone();
                    let terminal = matches!(message.kind.as_str(), "platform_duplex_error" | "platform_duplex_close");
                    let sent = credit.is_some_and(|credit| events.send_reserved(Ok(message), credit));
                    if terminal || !sent {
                        sessions.remove(&session_id);
                    }
                    if !sent {
                        deferred_close = Some(session_id);
                    }
                    // Local backpressure is not a missed remote heartbeat.
                    if heartbeat.pending() {
                        pong_timeout.as_mut().reset(tokio::time::Instant::now() + PLATFORM_DUPLEX_IO_TIMEOUT);
                    }
                }
            }
            incoming = wire.inbound.recv(), if pending_output.is_none() => {
                let Some(incoming) = incoming else {
                    data_failed.fetch_or(!sessions.is_empty(), Ordering::Release);
                    break;
                };
                let message = match incoming {
                    Ok(message) => message,
                    Err(error) => {
                        data_failed.fetch_or(!sessions.is_empty(), Ordering::Release);
                        terminal_error = error;
                        break;
                    }
                };
                heartbeat.observe(&wire.codec.activity);
                match message.kind.as_str() {
                    "server_restarting" => {
                        terminal_error = "platform server is restarting".to_string();
                        break;
                    }
                    "pong" => {
                        continue;
                    }
                    "ping" => {
                        if let Err(error) = wire.heartbeat(SupplierMessage {
                            output_credit: None,
                            id: message.id,
                            kind: "pong".to_string(),
                            payload: serde_json::Map::new(),
                        }) {
                            data_failed.store(true, Ordering::Release);
                            terminal_error = format!("{error:#}");
                            break;
                        }
                        continue;
                    }
                    "authenticate_ack" => {
                        if pending_refresh.as_ref().is_some_and(|(id, _)| id == &message.id) {
                            if message.payload.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                                if let Some((_, token)) = pending_refresh.take() {
                                    last_token = token.clone();
                                    if let Ok(mut authenticated) = authenticated_token.lock() {
                                        *authenticated = token;
                                    }
                                }
                            } else {
                                account_refresh_notify.notify_one();
                                terminal_error = "platform authentication refresh was rejected".to_string();
                                break;
                            }
                        }
                        continue;
                    }
                    _ => {}
                }

                let session_id = message.id.clone();
                let Some(events) = sessions.get(&session_id).cloned() else {
                    continue;
                };
                let bytes = platform_output_heap_bytes(&message);
                pending_output = Some((events, message, bytes));
            }
            _ = heartbeat_tick.tick(), if !heartbeat.pending() && pending_ping.is_none() && pending_output.is_none() => {
                heartbeat.observe(&wire.codec.activity);
                if !heartbeat.needs_probe(&wire.codec.activity) {
                    continue;
                }
                let message = supplier_heartbeat_message();
                let id = message.id.clone();
                heartbeat.queued(id.clone());
                match wire.heartbeat(message) {
                    Ok(completion) => pending_ping = Some((id, completion)),
                    Err(error) => {
                        data_failed.store(true, Ordering::Release);
                        terminal_error = format!("{error:#}");
                        break;
                    }
                }
            }
            result = async { (&mut pending_ping.as_mut().unwrap().1).await }, if pending_ping.is_some() => {
                let (id, _) = pending_ping.take().unwrap();
                match result {
                    Ok(Ok(())) => {
                        heartbeat.observe(&wire.codec.activity);
                        if heartbeat.written(&id, PLATFORM_DUPLEX_IO_TIMEOUT) {
                            pong_timeout.as_mut().reset(tokio::time::Instant::now() + PLATFORM_DUPLEX_IO_TIMEOUT);
                        }
                    }
                    _ => {
                        data_failed.store(true, Ordering::Release);
                        terminal_error = "platform heartbeat write failed".into();
                        break;
                    }
                }
            }
            _ = token_tick.tick(), if pending_write.is_none() => {
                heartbeat.observe(&wire.codec.activity);
                if pending_refresh.is_some() {
                    continue;
                }
                let token = access_token.lock()
                    .map(|token| token.trim().to_string())
                    .unwrap_or_default();
                if token == last_token {
                    continue;
                }
                if token.is_empty() {
                    terminal_error = "platform account authentication was cleared".to_string();
                    break;
                }
                let message = platform_auth_message(&token, "auth_refresh");
                let id = message.id.clone();
                pending_refresh = Some((id, token));
                pending_write = Some(PlatformPendingWrite {
                    future: Box::pin(wire.send(message)), completion: PlatformWriteCompletion::Control,
                });
            }
            _ = &mut pong_timeout, if heartbeat.pending() && pending_ping.is_none() && pending_output.is_none() => {
                if heartbeat.observe(&wire.codec.activity) {
                    continue;
                }
                terminal_error = format!("platform long-connection heartbeat timed out: {}", heartbeat.timeout_detail());
                data_failed.store(true, Ordering::Release);
                break;
            }
        }
    }

    // Release callers before stopping the socket; a network change must not
    // wait for an in-flight chunk's write deadline.
    drop(pending_write);
    drop(pending_ping);
    closed.store(true, Ordering::Release);
    wire.reader.abort();
    wire.inbound.close();
    // Preserve the already-read frame ahead of the terminal error, even when
    // shutdown interrupts a wait for buffer credits. No new upstream execution.
    if let Some((events, message, _)) = pending_output {
        if sessions.contains_key(&message.id) {
            events.finish(Ok(message));
        }
    }
    // Also keep frames already decoded by the bounded wire reader if a write
    // failure ended the actor first. These were already in client memory.
    while let Ok(incoming) = wire.inbound.try_recv() {
        if let Ok(message) = incoming {
            if let Some(events) = sessions.get(&message.id) {
                events.finish(Ok(message));
            }
        }
    }
    for (_, events) in sessions.drain() {
        events.finish(Err(terminal_error.clone()));
    }
    wire.stop().await;
}

impl PlatformPhysicalConnection {
    fn prefer_websocket_after_failure(&self, token: &str) -> bool {
        self.transport == "quic"
            && self.data_failed.load(Ordering::Acquire)
            && !self.network_changes.has_changed().unwrap_or(true)
            && self.authenticated_token.lock()
                .is_ok_and(|current| current.as_str() == token)
    }

    fn usable_with_token(&self, token: &str) -> bool {
        !self.closed.load(Ordering::Acquire)
            && !self.data_failed.load(Ordering::Acquire)
            && !self.network_changes.has_changed().unwrap_or(true)
            && self
                .authenticated_token
                .lock()
                .map(|current| current.as_str() == token)
                .unwrap_or(false)
    }

    async fn open(
        &self,
        message: SupplierMessage,
    ) -> Result<(
        crate::output_buffer::OutputReceiver<std::result::Result<SupplierMessage, String>>,
        bool,
    )> {
        if self.closed.load(Ordering::Acquire) {
            return Err(safe_platform_duplex_open_error(
                "platform long connection is closed",
            ));
        }
        let (events, mut event_rx) = crate::output_buffer::channel(self.output_budget.clone());
        let (completed, written) = oneshot::channel();
        self.commands
            .send(PlatformPhysicalCommand::Open {
                message,
                events,
                completed,
            })
            .await
            .map_err(|_| safe_platform_duplex_open_error("platform long connection is closed"))?;
        written
            .await
            .map_err(|_| {
                safe_platform_duplex_open_error("platform long-connection writer stopped")
            })?
            .map_err(safe_platform_duplex_open_error)?;

        loop {
            let response = tokio::time::timeout(PLATFORM_DUPLEX_OPEN_TIMEOUT, event_rx.recv())
                .await
                .map_err(|_| safe_platform_duplex_open_error("platform duplex open timed out"))?
                .ok_or_else(|| {
                    safe_platform_duplex_open_error(
                        "platform long connection closed during duplex open",
                    )
                })?
                .map_err(safe_platform_duplex_open_error)?;
            match response.kind.as_str() {
                "platform_duplex_opened" => {
                    let persisted = response
                        .payload
                        .get("persisted")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    return Ok((event_rx, persisted));
                }
                "platform_duplex_error" => {
                    return Err(safe_platform_duplex_open_error(
                        platform_duplex_error_message(&response.payload),
                    ))
                }
                "platform_duplex_close" => {
                    return Err(safe_platform_duplex_open_error(
                        "platform closed the duplex session during open",
                    ))
                }
                _ => continue,
            }
        }
    }

    async fn send(&self, message: SupplierMessage) -> Result<()> {
        let (completed, result) = oneshot::channel();
        self.commands
            .send(PlatformPhysicalCommand::Send { message, completed })
            .await
            .map_err(|_| anyhow!("platform long connection is closed"))?;
        result
            .await
            .map_err(|_| anyhow!("platform long-connection writer stopped"))?
    }

    async fn open_responses_session(
        &self,
        headers: &reqwest::header::HeaderMap,
    ) -> Result<(String, crate::output_buffer::OutputReceiver<std::result::Result<SupplierMessage, String>>)> {
        let session_id = format!("platform-session-{:032x}", rand::random::<u128>());
        match self.open(platform_duplex_open_message(&session_id, headers)).await {
            Ok((events, _)) => Ok((session_id, events)),
            Err(error) => {
                let _ = self.commands.send(PlatformPhysicalCommand::Close { session_id }).await;
                Err(error)
            }
        }
    }
}

impl PlatformDuplexPool {
    async fn connection(
        &self,
        endpoint: &Endpoint,
        access_token: Arc<StdMutex<String>>,
        account_refresh_notify: Arc<Notify>,
    ) -> Result<Arc<PlatformPhysicalConnection>> {
        self.connection_for_transport(endpoint, access_token, account_refresh_notify, false).await
    }

    async fn connection_for_transport(
        &self,
        endpoint: &Endpoint,
        access_token: Arc<StdMutex<String>>,
        account_refresh_notify: Arc<Notify>,
        websocket_only: bool,
    ) -> Result<Arc<PlatformPhysicalConnection>> {
        let token = access_token
            .lock()
            .map(|token| token.trim().to_string())
            .unwrap_or_default();
        if token.is_empty() {
            return Err(safe_platform_duplex_open_error(
                "platform account authentication is unavailable",
            ));
        }
        let mut key = platform_endpoint_connection_key(endpoint);
        if websocket_only {
            // A logical first-frame rejection must not retire a healthy QUIC
            // connection used by other conversations. Retain the original
            // endpoint (including its identity pin) in the separate WS slot.
            if let Some(connection) = self.connections.lock().await.get(&key).cloned()
                && connection.transport == "websocket" && connection.usable_with_token(&token)
            {
                return Ok(connection);
            }
            key.push_str("\u{1f}websocket");
        }
        if let Some(connection) = self.connections.lock().await.get(&key).cloned() {
            if connection.usable_with_token(&token) {
                return Ok(connection);
            }
        }
        let connect_lock = {
            let mut locks = self.connect_locks.lock().await;
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _connect_guard = connect_lock.lock().await;
        let previous = self.connections.lock().await.get(&key).cloned();
        if let Some(connection) = &previous {
            if connection.usable_with_token(&token) {
                return Ok(connection.clone());
            }
        }
        // A successful small QUIC handshake is not proof that it can carry the
        // request. Keep the failure scoped to this endpoint/account/network;
        // a healthy fallback is reused, not interrupted by QUIC probing.
        let prefer_websocket = previous.as_ref()
            .is_some_and(|connection| connection.prefer_websocket_after_failure(&token));
        // Subscribe before connecting, so a proxy/route change during the
        // handshake cannot leave a freshly cached connection on the old route.
        let network_changes = crate::network_recovery::subscribe();
        let (wire, transport) = open_platform_wire(endpoint, &token, prefer_websocket, websocket_only).await?;
        if prefer_websocket && transport == "websocket" {
            log::warn!("[const-api][platform-duplex] transport_failover from=quic to=websocket reason=data_path_failed");
        }
        let connection = platform_physical_connection(
            wire,
            transport,
            token,
            access_token,
            account_refresh_notify,
            network_changes,
        );
        self.connections
            .lock()
            .await
            .insert(key, connection.clone());
        Ok(connection)
    }
}

// The final flag is true only for a fresh session (whose sequence starts at 1).
async fn reconnect_platform_logical_session(
    pool: &PlatformDuplexPool,
    endpoint: &Endpoint,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    headers: &reqwest::header::HeaderMap,
    session_id: &str,
    active_turn_id: Option<&str>,
    after_turn_sequence: u64,
    after_platform_sequence: u64,
    websocket_only: bool,
) -> Result<(
    Arc<PlatformPhysicalConnection>,
    crate::output_buffer::OutputReceiver<std::result::Result<SupplierMessage, String>>,
    bool,
)> {
    let deadline = tokio::time::Instant::now() + PLATFORM_DUPLEX_RESUME_WINDOW;
    let mut retry_delay = Duration::from_millis(250);
    loop {
        let last_error = match pool
            .connection_for_transport(
                endpoint,
                access_token.clone(),
                account_refresh_notify.clone(),
                websocket_only,
            )
            .await
        {
            Ok(physical) => {
                if let Some(turn_id) = active_turn_id {
                    if !physical.resume_supported {
                        return Err(anyhow!(
                            "the platform server cannot resume an in-flight duplex response"
                        ));
                    }
                    let resume = platform_duplex_resume_message(
                        session_id,
                        Some(turn_id),
                        after_turn_sequence,
                        after_platform_sequence,
                    );
                    match physical.open(resume).await {
                        Ok((events, _)) => return Ok((physical, events, false)),
                        Err(error) => format!("{error:#}"),
                    }
                } else {
                    if physical.resume_supported {
                        let resume = platform_duplex_resume_message(
                            session_id,
                            None,
                            0,
                            after_platform_sequence,
                        );
                        if let Ok((events, _)) = physical.open(resume).await {
                            return Ok((physical, events, false));
                        }
                    }
                    match physical
                        .open(platform_duplex_open_message(session_id, headers))
                        .await
                    {
                        // A new logical session starts a new platform sequence,
                        // unlike either in-memory or durable response recovery.
                        Ok((events, _)) => return Ok((physical, events, true)),
                        Err(error) => format!("{error:#}"),
                    }
                }
            }
            Err(error) => format!("{error:#}"),
        };
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(anyhow!(
                "platform duplex response recovery expired: {last_error}"
            ));
        }
        // A fleet of clients reconnecting at a fixed 250 ms cadence can keep a
        // replacement server overloaded. Fast exponential backoff with jitter
        // preserves low single-client recovery latency without synchronizing a
        // reconnect storm.
        let jitter = Duration::from_millis(rand::random::<u64>() % 126);
        tokio::time::sleep(std::cmp::min(retry_delay + jitter, deadline - now)).await;
        retry_delay = std::cmp::min(retry_delay.saturating_mul(2), Duration::from_secs(2));
    }
}

pub(crate) async fn open_platform_responses_duplex(
    pool: &PlatformDuplexPool,
    endpoint: &Endpoint,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    headers: reqwest::header::HeaderMap,
) -> Result<(PlatformDuplexSession, String)> {
    let mut physical = pool
        .connection(
            endpoint,
            access_token.clone(),
            account_refresh_notify.clone(),
        )
        .await?;
    let (mut session_id, mut events) = physical.open_responses_session(&headers).await?;
    let transport = physical.transport.clone();
    let pool = pool.clone();
    let endpoint = endpoint.clone();
    let reconnect_access_token = access_token;
    let reconnect_notify = account_refresh_notify;
    let (commands, mut command_rx) = mpsc::channel::<PlatformDuplexCommand>(16);
    // One frame of slack keeps the ACK close to actual local consumption while
    // still decoupling the tunnel reader from a brief scheduler delay.
    let (frames, frame_rx) = mpsc::channel(1);
    let search_ticket = Arc::new(StdMutex::new(None));
    let turn_ticket = search_ticket.clone();
    crate::spawn_logged("platform duplex logical session", async move {
        let mut active_turn_id: Option<String> = None;
        let mut last_turn_sequence = 0u64;
        let mut last_platform_sequence = 0u64;
        let mut reconnect_before_send = false;
        let mut recovering_closed_turn = false;
        let mut websocket_only = false;
        let mut can_retry_first_frame = physical.transport == "quic"
            && !endpoint.supplier_ws_url.trim().is_empty();
        // Reuse the original frame allocation only until the first response.
        // No history is reconstructed, normalized, or retained across turns.
        let mut first_request = None;
        loop {
            tokio::select! {
                command = command_rx.recv() => {
                    let Some(command) = command else {
                        let _ = physical.commands.send(PlatformPhysicalCommand::Close {
                            session_id: session_id.clone(),
                        }).await;
                        break;
                    };
                    let close = matches!(command.frame, PlatformDuplexFrame::Close { .. });
                    if reconnect_before_send && !close {
                        match reconnect_platform_logical_session(
                            &pool, &endpoint, reconnect_access_token.clone(),
                            reconnect_notify.clone(), &headers, &session_id,
                            None, 0, last_platform_sequence, websocket_only,
                        ).await {
                            Ok((next_physical, next_events, fresh)) => {
                                physical = next_physical;
                                events = next_events;
                                if fresh {
                                    last_platform_sequence = 0;
                                    can_retry_first_frame = false;
                                    first_request = None;
                                }
                                reconnect_before_send = false;
                            }
                            Err(error) => {
                                let detail = format!("{error:#}");
                                let _ = command.completed.send(Err(detail.clone()));
                                let _ = frames.send(Err(detail)).await;
                                break;
                            }
                        }
                    }
                    let mut payload = responses_frame_payload(command.frame.clone(), command.input_price.as_deref());
                    if !close {
                        if let Some(turn_id) = platform_duplex_frame_turn_id(&command.frame) {
                            if active_turn_id.is_some() {
                                let _ = command.completed.send(Err(
                                    "a platform duplex turn is already active".to_string()
                                ));
                                continue;
                            }
                            payload.insert(
                                PLATFORM_DUPLEX_TURN_ID_FIELD.to_string(),
                                serde_json::Value::String(turn_id.clone()),
                            );
                            active_turn_id = Some(turn_id);
                            last_turn_sequence = 0;
                            recovering_closed_turn = false;
                        }
                    }
                    let kind = if close {
                        "platform_duplex_close"
                    } else {
                        "platform_duplex_client_frame"
                    };
                    if can_retry_first_frame && first_request.is_none()
                        && matches!(&command.frame, PlatformDuplexFrame::Text(_))
                    {
                        first_request = Some((command.frame, command.input_price));
                    }
                    let result = physical.send(SupplierMessage {
                        output_credit: None,
                        id: session_id.clone(),
                        kind: kind.to_string(),
                        payload,
                    }).await;
                    if let Err(error) = &result && let Some(size) = error.downcast_ref::<SupplierMessageSizeError>() {
                        // Encoding rejected the complete envelope before any
                        // bytes were written. There is no executed turn to
                        // resume, and the shared transport remains healthy.
                        let event = serde_json::json!({
                            "type": "error", "status": 413,
                            "error": {"type": "invalid_request_error", "code": "payload_too_large",
                                "message": format!("The request is too large for the platform tunnel ({} serialized bytes; limit {}). Reduce the request size before retrying.", size.serialized_bytes, size.limit_bytes)}
                        });
                        let _ = command.completed.send(Ok(()));
                        let _ = frames.send(Ok(PlatformDuplexFrame::Text(event.to_string()))).await;
                        let _ = physical.commands.send(PlatformPhysicalCommand::Close {
                            session_id: session_id.clone(),
                        }).await;
                        break;
                    }
                    if result.is_err() && active_turn_id.is_some() && physical.resume_supported {
                        match reconnect_platform_logical_session(
                            &pool,
                            &endpoint,
                            reconnect_access_token.clone(),
                            reconnect_notify.clone(),
                            &headers,
                            &session_id,
                            active_turn_id.as_deref(),
                            last_turn_sequence,
                            last_platform_sequence,
                            websocket_only,
                        ).await {
                            Ok((next_physical, next_events, _fresh)) => {
                                physical = next_physical;
                                events = next_events;
                                let _ = command.completed.send(Ok(()));
                                continue;
                            }
                            Err(error) => {
                                let detail = format!("{error:#}");
                                let _ = command.completed.send(Err(detail.clone()));
                                let _ = frames.send(Err(detail)).await;
                                break;
                            }
                        }
                    }
                    let failed = result.is_err();
                    let _ = command.completed.send(result.map_err(|error| format!("{error:#}")));
                    if failed || close {
                        break;
                    }
                }
                incoming = events.recv(), if !reconnect_before_send => {
                    let incoming = match incoming {
                        Some(Ok(message)) => Some(message),
                        Some(Err(_)) | None => None,
                    };
                    let Some(message) = incoming else {
                        if active_turn_id.is_none() {
                            // No model output is pending. Keep the local socket
                            // usable, but do not reconnect an idle session forever.
                            reconnect_before_send = true;
                            continue;
                        }
                        match reconnect_platform_logical_session(
                            &pool,
                            &endpoint,
                            reconnect_access_token.clone(),
                            reconnect_notify.clone(),
                            &headers,
                            &session_id,
                            active_turn_id.as_deref(),
                            last_turn_sequence,
                            last_platform_sequence,
                            websocket_only,
                        ).await {
                            Ok((next_physical, next_events, _fresh)) => {
                                physical = next_physical;
                                events = next_events;
                                continue;
                            }
                            Err(error) => {
                                let _ = frames.send(Err(format!("{error:#}"))).await;
                                break;
                            }
                        }
                    };
                    let platform_sequence = message
                        .payload
                        .get(PLATFORM_DUPLEX_SEQUENCE_FIELD)
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_default();
                    // Manager-level failures can precede a replay entry. They
                    // terminate the session, so forward them without resuming.
                    let unsequenced_error = message.kind == "platform_duplex_error"
                        && !message.payload.contains_key(PLATFORM_DUPLEX_SEQUENCE_FIELD);
                    if physical.resume_supported && !unsequenced_error {
                        if platform_sequence == 0 {
                            let _ = frames.send(Err(
                                "platform duplex response is missing its recovery sequence".to_string()
                            )).await;
                            break;
                        }
                        if platform_sequence <= last_platform_sequence {
                            let _ = physical
                                .send(platform_duplex_ack_message(&session_id, platform_sequence))
                                .await;
                            continue;
                        }
                        if platform_sequence != last_platform_sequence.saturating_add(1) {
                            let _ = frames.send(Err(
                                "platform duplex response sequence has a gap".to_string()
                            )).await;
                            break;
                        }
                    }
                    if matches!(message.kind.as_str(), "platform_duplex_server_frame" | "platform_duplex_error") {
                        // Only the first response can authorize this one retry.
                        // Receipt of any normal/terminal event releases the body.
                        let retry = can_retry_first_frame && last_platform_sequence == 0
                            && platform_first_frame_not_received(&message);
                        can_retry_first_frame = false;
                        let original = first_request.take();
                        if retry && let Some(original) = original {
                            let replacement = async {
                                let next = pool.connection_for_transport(
                                    &endpoint, reconnect_access_token.clone(), reconnect_notify.clone(), true,
                                ).await?;
                                let (id, events) = next.open_responses_session(&headers).await?;
                                Ok::<_, anyhow::Error>((next, id, events))
                            }.await;
                            match replacement {
                                Ok((next, next_id, next_events)) => {
                                    // The server has ended the old handler before
                                    // selecting a supplier. Late old input cannot
                                    // execute. Keep WS semantics and all headers;
                                    // this is not the HTTP continuation bridge.
                                    let _ = physical.commands.send(PlatformPhysicalCommand::Close {
                                        session_id: session_id.clone(),
                                    }).await;
                                    physical = next;
                                    session_id = next_id;
                                    events = next_events;
                                    websocket_only = true;
                                    last_platform_sequence = 0;
                                    last_turn_sequence = 0;
                                    recovering_closed_turn = false;
                                    let mut payload = responses_frame_payload(original.0, original.1.as_deref());
                                    if let Some(turn_id) = &active_turn_id {
                                        payload.insert(PLATFORM_DUPLEX_TURN_ID_FIELD.into(), turn_id.clone().into());
                                    }
                                    log::warn!("[const-api][platform-duplex] first_frame_retry transport=websocket reason=platform_confirmed_not_received attempt=1");
                                    let result = physical.send(SupplierMessage {
                                        output_credit: None, id: session_id.clone(),
                                        kind: "platform_duplex_client_frame".into(), payload,
                                    }).await;
                                    if let Err(error) = result {
                                        // The second write can be ambiguous too.
                                        // Recover its return stream, never send
                                        // the request for a third execution.
                                        if active_turn_id.is_some() && physical.resume_supported {
                                            match reconnect_platform_logical_session(
                                                &pool, &endpoint, reconnect_access_token.clone(), reconnect_notify.clone(),
                                                &headers, &session_id, active_turn_id.as_deref(), 0, 0, true,
                                            ).await {
                                                Ok((next, next_events, _)) => {
                                                    physical = next;
                                                    events = next_events;
                                                }
                                                Err(error) => {
                                                    let _ = frames.send(Err(format!("{error:#}"))).await;
                                                    break;
                                                }
                                            }
                                        } else {
                                            let _ = frames.send(Err(format!("{error:#}"))).await;
                                            break;
                                        }
                                    }
                                    continue;
                                }
                                Err(error) => {
                                    // Keep the original terminal response when
                                    // the alternate transport cannot be opened.
                                    let diagnostics = execution_evidence_for_error(&error).diagnostics;
                                    log::warn!("[const-api][platform-duplex] first_frame_retry_unavailable diagnostics={}",
                                        serde_json::to_string(&diagnostics).unwrap_or_default());
                                }
                            }
                        }
                    }
                    if message.kind == "platform_duplex_close" {
                        // Close is a sequenced frame too. Acknowledge it before
                        // any recovery, or the server replays the same close.
                        if platform_sequence > 0 {
                            last_platform_sequence = platform_sequence;
                            let _ = physical.send(platform_duplex_ack_message(
                                &session_id, platform_sequence,
                            )).await;
                        }
                        if active_turn_id.is_none() {
                            reconnect_before_send = true;
                            continue;
                        }
                        if recovering_closed_turn {
                            let _ = frames.send(Err(
                                "platform duplex recovery ended without completing the active turn".to_string()
                            )).await;
                            break;
                        }
                        recovering_closed_turn = true;
                        match reconnect_platform_logical_session(
                            &pool, &endpoint, reconnect_access_token.clone(),
                            reconnect_notify.clone(), &headers, &session_id,
                            active_turn_id.as_deref(), last_turn_sequence, last_platform_sequence, websocket_only,
                        ).await {
                            Ok((next_physical, next_events, _fresh)) => {
                                physical = next_physical;
                                events = next_events;
                                continue;
                            }
                            Err(error) => {
                                let _ = frames.send(Err(format!("{error:#}"))).await;
                                break;
                            }
                        }
                    }
                    let legacy_turn_error = platform_legacy_turn_error(&message);
                    if message.kind == "platform_duplex_server_frame" && !legacy_turn_error {
                        if let Some(turn_id) = active_turn_id.as_deref() {
                            let response_turn_id = payload_string(&message.payload, PLATFORM_DUPLEX_TURN_ID_FIELD);
                            let turn_sequence = message
                                .payload
                                .get(PLATFORM_DUPLEX_TURN_SEQUENCE_FIELD)
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or_default();
                            if response_turn_id != turn_id || turn_sequence == 0 {
                                let _ = frames.send(Err(
                                    "platform duplex response does not match the active turn".to_string()
                                )).await;
                                break;
                            }
                            if turn_sequence <= last_turn_sequence {
                                if platform_sequence > 0 {
                                    last_platform_sequence = platform_sequence;
                                    let _ = physical
                                        .send(platform_duplex_ack_message(&session_id, platform_sequence))
                                        .await;
                                }
                                continue;
                            }
                            if turn_sequence != last_turn_sequence.saturating_add(1) {
                                let _ = frames.send(Err(
                                    "platform duplex turn response sequence has a gap".to_string()
                                )).await;
                                break;
                            }
                            last_turn_sequence = turn_sequence;
                        }
                    }
                    let terminal_turn = legacy_turn_error || (message.kind == "platform_duplex_server_frame"
                        && message
                            .payload
                            .get("turn_terminal")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false));
                    let frame = match message.kind.as_str() {
                        "platform_duplex_server_frame" => platform_server_frame(&message.payload)
                            .map_err(|error| format!("{error:#}")),
                        "platform_duplex_error" => Ok(platform_error_frame(&message.payload)),
                        _ => continue,
                    };
                    // Keep the grant outside the agent-visible WebSocket frame.
                    if terminal_turn && let Ok(mut ticket) = turn_ticket.lock() {
                        *ticket = message.payload.get("search_ticket").and_then(|v| v.as_str())
                            .filter(|s| s.len() == 24).map(str::to_owned);
                    }
                    if frames.send(frame).await.is_err() {
                        break;
                    }
                    // Delivery into the local proxy queue is the recovery
                    // boundary. Update terminal/error state before attempting
                    // the transport ACK so a lost ACK cannot make the client
                    // resume an already completed model turn forever.
                    if terminal_turn {
                        active_turn_id = None;
                    }
                    let terminal_error = message.kind == "platform_duplex_error";
                    if platform_sequence > 0 {
                        last_platform_sequence = platform_sequence;
                        let _ = physical
                            .send(platform_duplex_ack_message(&session_id, platform_sequence))
                            .await;
                    }
                    if terminal_error {
                        break;
                    }
                }
            }
        }
    });
    Ok((
        PlatformDuplexSession {
            sender: PlatformDuplexSender { outbound: commands },
            receiver: PlatformDuplexReceiver { inbound: frame_rx, search_ticket },
        },
        transport,
    ))
}

/// Native media uses the same QUIC-first physical pool, but never resumes or
/// replays frames: stale audio must not be spoken (or billed) a second time.
#[cfg(test)]
pub(crate) async fn open_platform_native_duplex(
    pool: &PlatformDuplexPool,
    endpoint: &Endpoint,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    headers: reqwest::header::HeaderMap,
    path: &str,
    raw_query: &str,
) -> Result<(PlatformDuplexSession, String)> {
    open_platform_native_session(pool, endpoint, access_token, account_refresh_notify, headers, path, raw_query, None).await
}

pub(crate) async fn open_platform_native_session(
    pool: &PlatformDuplexPool,
    endpoint: &Endpoint,
    access_token: Arc<StdMutex<String>>,
    account_refresh_notify: Arc<Notify>,
    headers: reqwest::header::HeaderMap,
    path: &str,
    raw_query: &str,
    call_body: Option<&[u8]>,
) -> Result<(PlatformDuplexSession, String)> {
    let physical = pool
        .connection(endpoint, access_token, account_refresh_notify)
        .await?;
    let session_id = format!("platform-media-{:032x}", rand::random::<u128>());
    let mut open = platform_duplex_open_message(&session_id, &headers);
    open.payload
        .insert("session_kind".into(), if call_body.is_some() { "native_realtime_call" } else { "native_realtime" }.into());
    if let Some(request) = open
        .payload
        .get_mut("request")
        .and_then(serde_json::Value::as_object_mut)
    {
        // Live/Realtime admits one session at open, before any user frames.
        let path = if headers.contains_key(crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER) {
            format!("{}{path}", crate::local_pricing::PRICED_PLATFORM_PREFIX)
        } else {
            path.to_owned()
        };
        request.insert("path".into(), path.into());
        request.insert("raw_query".into(), raw_query.into());
        if let Some(body) = call_body {
            request.insert("method".into(), "POST".into());
            request.insert("body".into(), std::str::from_utf8(body)?.into());
        }
    }
    let (mut events, _) = match physical.open(open).await {
        Ok(events) => events,
        Err(error) => {
            let _ = physical
                .commands
                .send(PlatformPhysicalCommand::Close { session_id })
                .await;
            return Err(error);
        }
    };
    let transport = physical.transport.clone();
    let (commands, mut command_rx) = mpsc::channel::<PlatformDuplexCommand>(16);
    let (frames, frame_rx) = mpsc::channel(1);
    let search_ticket = Default::default();
    crate::spawn_logged("platform native media session", async move {
        // Poll both directions independently. A full downstream queue must not
        // block the acknowledgement that the caller is awaiting for an upload.
        let upload = async {
            while let Some(command) = command_rx.recv().await {
                let close = matches!(command.frame, PlatformDuplexFrame::Close { .. });
                let result = physical
                    .send(SupplierMessage {
                        output_credit: None,
                        id: session_id.clone(),
                        kind: if close {
                            "platform_duplex_close"
                        } else {
                            "platform_duplex_client_frame"
                        }.into(),
                        payload: platform_frame_payload(command.frame),
                    }).await;
                let failed = result.is_err();
                let _ = command.completed.send(result.map_err(|error| format!("{error:#}")));
                if failed || close {
                    break;
                }
            }
        };
        let download = async {
            loop {
                let message = match events.recv().await {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => {
                        let _ = frames.send(Err(error)).await;
                        break;
                    }
                    None => break,
                };
                let frame = match message.kind.as_str() {
                    "platform_duplex_server_frame" => platform_server_frame(&message.payload)
                        .map_err(|error| format!("{error:#}")),
                    "platform_duplex_error" => Ok(platform_error_frame(&message.payload)),
                    "platform_duplex_close" => break,
                    _ => continue,
                };
                if frames.send(frame).await.is_err() || message.kind == "platform_duplex_error" {
                    break;
                }
            }
        };
        tokio::select! {
            _ = upload => {}
            _ = download => {}
            _ = frames.closed() => {}
        }
        let _ = physical
            .commands
            .send(PlatformPhysicalCommand::Close { session_id })
            .await;
    });
    Ok((
        PlatformDuplexSession {
            sender: PlatformDuplexSender { outbound: commands },
            receiver: PlatformDuplexReceiver { inbound: frame_rx, search_ticket },
        },
        transport,
    ))
}

#[cfg(test)]
mod platform_duplex_tests {
    use super::*;

    fn mock_platform_endpoint(quic: Option<SocketAddr>, ws: Option<SocketAddr>) -> Endpoint {
        Endpoint {
            server_id: String::new(), name: "fixture".into(), enabled: true,
            base_url: format!("http://{}", ws.or(quic).unwrap()),
            supplier_ws_url: ws.map(|a| format!("ws://{a}/supplier/ws")).unwrap_or_default(),
            supplier_quic_url: quic.map(|a| format!("quic://{a}/supplier")).unwrap_or_default(),
        }
    }

    fn mock_platform_quic_config() -> quinn::ServerConfig {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = rustls_pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let mut tls = rustls::ServerConfig::builder().with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into()).unwrap();
        tls.alpn_protocols = vec![SUPPLIER_QUIC_ALPN.to_vec()];
        quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap(),
        ))
    }

    fn buffered_mock_physical() -> (
        Arc<PlatformPhysicalConnection>,
        mpsc::Sender<Result<SupplierMessage, String>>,
        mpsc::UnboundedReceiver<SupplierMessage>,
    ) {
        buffered_mock_physical_with_network_changes(crate::network_recovery::subscribe())
    }

    fn buffered_mock_physical_with_network_changes(
        network_changes: tokio::sync::watch::Receiver<u64>,
    ) -> (
        Arc<PlatformPhysicalConnection>,
        mpsc::Sender<Result<SupplierMessage, String>>,
        mpsc::UnboundedReceiver<SupplierMessage>,
    ) {
        let (outbound, mut writes) = mpsc::channel::<PlatformWireCommand>(16);
        let (heartbeats, mut heartbeat_rx) = mpsc::channel::<PlatformWireCommand>(8);
        let (inbound, received) = mpsc::channel(32);
        let (observed, observations) = mpsc::unbounded_channel();
        let replies = inbound.clone();
        let writer = tokio::spawn(async move {
            loop {
                let command = tokio::select! {
                    Some(command) = heartbeat_rx.recv() => command,
                    command = writes.recv() => match command { Some(command) => command, None => break },
                };
                let message = command.message;
                if message.kind == "platform_duplex_open" {
                    replies
                        .send(Ok(SupplierMessage {
                            output_credit: None,
                            id: message.id.clone(),
                            kind: "platform_duplex_opened".into(),
                            payload: serde_json::Map::new(),
                        }))
                        .await
                        .unwrap();
                }
                let _ = observed.send(message);
                let _ = command.completed.send(Ok(()));
            }
        });
        let physical = platform_physical_connection(
            PlatformWireConnection {
                codec: Arc::new(SupplierTransportCodec::new(None)),
                outbound,
                heartbeats,
                inbound: received,
                writer,
                reader: tokio::spawn(async {}),
                _quic_endpoint: None,
                resume_supported: false,
            },
            "mock".into(),
            "access".into(),
            Arc::new(StdMutex::new("access".into())),
            Arc::new(Notify::new()),
            network_changes,
        );
        (physical, inbound, observations)
    }

    fn buffered_mock_frame(id: &str, text: String) -> SupplierMessage {
        SupplierMessage {
            output_credit: None,
            id: id.into(),
            kind: "platform_duplex_server_frame".into(),
            payload: platform_frame_payload(PlatformDuplexFrame::Text(text)),
        }
    }

    #[tokio::test]
    async fn pending_platform_upload_does_not_block_inbound_heartbeats_or_network_change() {
        let (outbound, mut writes) = mpsc::channel::<PlatformWireCommand>(16);
        let (heartbeats, mut heartbeat_writes) = mpsc::channel::<PlatformWireCommand>(8);
        let (incoming, inbound) = mpsc::channel(32);
        let (changes, receiver) = tokio::sync::watch::channel(0);
        let physical = platform_physical_connection(PlatformWireConnection {
            codec: Arc::new(SupplierTransportCodec::new(None)), outbound, heartbeats, inbound,
            writer: tokio::spawn(async {}), reader: tokio::spawn(async {}),
            _quic_endpoint: None, resume_supported: false,
        }, "mock".into(), "access".into(), Arc::new(StdMutex::new("access".into())), Arc::new(Notify::new()), receiver);
        let opener = physical.clone();
        let opened = tokio::spawn(async move { opener.open(platform_duplex_open_message("upload", &Default::default())).await });
        let open = writes.recv().await.unwrap();
        open.completed.send(Ok(())).unwrap();
        incoming.send(Ok(SupplierMessage {
            output_credit: None, id: "upload".into(), kind: "platform_duplex_opened".into(), payload: Default::default(),
        })).await.unwrap();
        let (mut events, _) = opened.await.unwrap().unwrap();
        let uploader = physical.clone();
        let upload = tokio::spawn(async move { uploader.send(SupplierMessage {
            output_credit: None, id: "upload".into(), kind: "platform_duplex_client_frame".into(), payload: Default::default(),
        }).await });
        let held_write = writes.recv().await.unwrap();
        // A server rejection or another response must be dispatched even when
        // the socket writer has not completed the large upload.
        incoming.send(Ok(buffered_mock_frame("upload", "received while writing".into()))).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            .expect("upload blocked inbound dispatch").unwrap().unwrap();
        assert_eq!(payload_string(&event.payload, "data"), "received while writing");
        incoming.send(Ok(SupplierMessage { output_credit: None, id: "probe".into(), kind: "ping".into(), payload: Default::default() })).await.unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(1), heartbeat_writes.recv()).await
            .expect("upload blocked heartbeat").unwrap();
        assert_eq!((pong.message.kind.as_str(), pong.message.id.as_str()), ("pong", "probe"));
        let _ = pong.completed.send(Ok(())); // Pong receipts need no response timer.
        changes.send_modify(|generation| *generation += 1);
        let error = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            .expect("upload blocked network change").unwrap().unwrap_err();
        assert!(error.contains("network configuration changed"));
        assert!(tokio::time::timeout(Duration::from_secs(1), upload).await.unwrap().unwrap().is_err());
        assert!(physical.closed.load(Ordering::Acquire));
        assert!(!physical.data_failed.load(Ordering::Acquire), "network change must not poison transport preference");
        drop(held_write);
    }

    #[tokio::test]
    async fn platform_websocket_negotiates_chunks_and_preserves_large_frame() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let body = serde_json::json!({"type":"response.create", "input": "工具输出 🦀 \"code\"\n".repeat(120_000)}).to_string();
        let expected = <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes());
        let (stop, stopped) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            assert!(supplier_transport_string_array(&auth.payload, "transport_features").iter().any(|f| f == SUPPLIER_MESSAGE_CHUNKS_FEATURE));
            socket.send(WsMessage::Text(serde_json::json!({"id":auth.id,"type":"authenticate_ack","payload":{
                "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,SUPPLIER_MESSAGE_CHUNKS_FEATURE,
                SUPPLIER_LARGE_MESSAGES_FEATURE,SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE]
            }}).to_string().into())).await.unwrap();
            let codec = SupplierTransportCodec::new(None);
            codec.message_chunks_enabled.store(true, Ordering::Relaxed);
            let mut chunks = 0;
            let digest = loop {
                let frame = socket.next().await.unwrap().unwrap();
                let WsMessage::Binary(bytes) = frame else { panic!("expected compressed chunk") };
                let decoded = decode_supplier_transport_frame(&bytes).unwrap();
                assert_eq!(decoded.kind, SUPPLIER_MESSAGE_CHUNK_TYPE);
                assert_eq!(decoded.id, "chunk-session");
                chunks += 1;
                if let Some(normalized) = codec.decode_websocket(WsMessage::Binary(bytes)).unwrap() {
                    let message: SupplierMessage = serde_json::from_str(&normalized).unwrap();
                    break <sha2::Sha256 as sha2::Digest>::digest(payload_string(&message.payload, "data").as_bytes());
                }
            };
            assert!(chunks > 2);
            let _ = stopped.await;
            digest
        });
        let (wire, _) = open_platform_wire(&mock_platform_endpoint(None, Some(address)), "access", false, false).await.unwrap();
        wire.send(SupplierMessage { output_credit: None, id: "chunk-session".into(), kind: "platform_duplex_client_frame".into(),
            payload: platform_frame_payload(PlatformDuplexFrame::Text(body)) }).await.unwrap();
        let _ = stop.send(());
        assert_eq!(peer.await.unwrap(), expected);
        wire.stop().await;
    }

    #[tokio::test]
    async fn network_change_retires_cached_physical_connection_and_wakes_sessions() {
        let (changes, receiver) = tokio::sync::watch::channel(0);
        let (physical, _incoming, _writes) = buffered_mock_physical_with_network_changes(receiver);
        let (mut events, _) = physical.open(platform_duplex_open_message("network", &Default::default())).await.unwrap();
        assert!(physical.usable_with_token("access"));
        changes.send_modify(|generation| *generation += 1);
        assert!(!physical.usable_with_token("access"));
        let error = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap().unwrap_err();
        assert!(error.contains("network configuration changed"));
        assert!(physical.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn slow_usage_client_retains_burst_and_terminal_without_blocking_other_sessions() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (physical, incoming, _writes) = buffered_mock_physical();
            let (mut slow, _) = physical
                .open(platform_duplex_open_message("slow", &Default::default()))
                .await
                .unwrap();
            let (mut fast, _) = physical
                .open(platform_duplex_open_message("fast", &Default::default()))
                .await
                .unwrap();
            for sequence in 0..4096 {
                incoming
                    .send(Ok(buffered_mock_frame("slow", sequence.to_string())))
                    .await
                    .unwrap();
            }
            incoming
                .send(Ok(buffered_mock_frame("fast", "fast response".into())))
                .await
                .unwrap();
            let message = fast.recv().await.unwrap().unwrap();
            assert_eq!(
                platform_server_frame(&message.payload).unwrap(),
                PlatformDuplexFrame::Text("fast response".into())
            );
            assert_eq!(slow.len(), 4096, "retain burst beyond old 256-event cutoff");
            incoming.send(Err("wire interrupted".into())).await.unwrap();
            while !physical.closed.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            for sequence in 0..4096 {
                let message = slow.recv().await.unwrap().unwrap();
                assert_eq!(
                    platform_server_frame(&message.payload).unwrap(),
                    PlatformDuplexFrame::Text(sequence.to_string())
                );
            }
            assert_eq!(slow.recv().await.unwrap().unwrap_err(), "wire interrupted");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn full_usage_buffer_still_services_upload_and_cancellation() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut physical, incoming, mut writes) = buffered_mock_physical();
            Arc::get_mut(&mut physical).unwrap().output_budget =
                crate::output_buffer::OutputBudget::with_limit(256);
            let (mut output, _) = physical
                .open(platform_duplex_open_message("slow", &Default::default()))
                .await
                .unwrap();
            assert_eq!(writes.recv().await.unwrap().kind, "platform_duplex_open");
            // Each message takes the whole budget. Second is already read but
            // waiting for local consumption; no consumer failure or extra dial.
            incoming
                .send(Ok(buffered_mock_frame("slow", "a".repeat(256))))
                .await
                .unwrap();
            incoming
                .send(Ok(buffered_mock_frame("slow", "b".repeat(256))))
                .await
                .unwrap();
            while output.is_empty() || incoming.capacity() < 32 {
                tokio::task::yield_now().await;
            }
            physical
                .send(SupplierMessage {
                    output_credit: None,
                    id: "slow".into(),
                    kind: "platform_duplex_client_frame".into(),
                    payload: Default::default(),
                })
                .await
                .unwrap();
            assert_eq!(
                writes.recv().await.unwrap().kind,
                "platform_duplex_client_frame"
            );
            assert!(!physical.closed.load(Ordering::Acquire));
            assert_eq!(
                platform_server_frame(&output.recv().await.unwrap().unwrap().payload).unwrap(),
                PlatformDuplexFrame::Text("a".repeat(256))
            );
            assert_eq!(
                platform_server_frame(&output.recv().await.unwrap().unwrap().payload).unwrap(),
                PlatformDuplexFrame::Text("b".repeat(256))
            );
            incoming
                .send(Ok(buffered_mock_frame("slow", "c".repeat(256))))
                .await
                .unwrap();
            incoming
                .send(Ok(buffered_mock_frame("slow", "d".repeat(256))))
                .await
                .unwrap();
            physical
                .send(SupplierMessage {
                    output_credit: None,
                    id: "slow".into(),
                    kind: "platform_duplex_close".into(),
                    payload: Default::default(),
                })
                .await
                .unwrap();
            assert_eq!(writes.recv().await.unwrap().kind, "platform_duplex_close");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn usage_shutdown_drains_already_received_output_before_error() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut physical, incoming, _writes) = buffered_mock_physical();
            Arc::get_mut(&mut physical).unwrap().output_budget =
                crate::output_buffer::OutputBudget::with_limit(256);
            let (mut output, _) = physical
                .open(platform_duplex_open_message("slow", &Default::default()))
                .await.unwrap();
            for text in ["a", "b"] {
                incoming.send(Ok(buffered_mock_frame("slow", text.repeat(256))))
                    .await.unwrap();
            }
            while output.is_empty() || incoming.capacity() < 32 {
                tokio::task::yield_now().await;
            }
            drop(physical);
            for text in ["a", "b"] {
                assert_eq!(
                    platform_server_frame(&output.recv().await.unwrap().unwrap().payload).unwrap(),
                    PlatformDuplexFrame::Text(text.repeat(256)),
                );
            }
            assert_eq!(output.recv().await.unwrap().unwrap_err(), "platform long connection closed");
            assert!(output.recv().await.is_none());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn native_media_uses_existing_tunnel_and_preserves_frames_without_replay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            socket.send(WsMessage::Text(serde_json::json!({
                "id":auth.id, "type":"authenticate_ack", "payload":{
                    "ok":true, "transport_features":[PLATFORM_DUPLEX_FEATURE, PLATFORM_DUPLEX_RESUME_FEATURE]
                }
            }).to_string().into())).await.unwrap();
            let open = read_mock_message(&mut socket).await;
            assert_eq!(open.payload["session_kind"], "native_realtime");
            assert_eq!(open.payload["request"]["path"], "/_const/priced/v1/live");
            assert_eq!(open.payload["request"]["headers"]["x-const-api-max-input-price-usd"][0], "1");
            assert_eq!(
                open.payload["request"]["raw_query"],
                "model=gpt-live-1-codex&future=yes"
            );
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id":open.id, "type":"platform_duplex_opened", "payload":{"ok":true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            for _ in 0..2 {
                let frame = read_mock_message(&mut socket).await;
                assert_eq!(frame.kind, "platform_duplex_client_frame");
                assert!(frame.payload.get("turn_id").is_none());
                socket.send(WsMessage::Text(serde_json::json!({
                    "id":frame.id, "type":"platform_duplex_server_frame", "payload":frame.payload
                }).to_string().into())).await.unwrap();
            }
            // A network loss ends media; it must not open another connection to replay.
            let _ = socket.close(None).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
        });
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "mock".into(),
            base_url: format!("http://{address}"),
            supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let (session, transport) = open_platform_native_duplex(
            &PlatformDuplexPool::default(),
            &endpoint,
            Arc::new(StdMutex::new("access".into())),
            Arc::new(Notify::new()),
            reqwest::header::HeaderMap::from_iter([(
                reqwest::header::HeaderName::from_static(crate::local_pricing::MAX_INPUT_PRICE_USD_HEADER),
                reqwest::header::HeaderValue::from_static("1"),
            )]),
            "/v1/live",
            "model=gpt-live-1-codex&future=yes",
        )
        .await
        .unwrap();
        assert_eq!(transport, "websocket");
        let (sender, mut receiver) = session.split();
        for frame in [
            PlatformDuplexFrame::Text(
                r#"{ "type":"input_audio.append","audio":"AA==","future":true }"#.into(),
            ),
            PlatformDuplexFrame::Binary(vec![0, 255, 1, 128]),
        ] {
            sender.send(frame.clone()).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), receiver.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                frame
            );
        }
        let terminal = tokio::time::timeout(Duration::from_secs(5), receiver.next())
            .await
            .unwrap();
        assert!(terminal.is_none() || terminal.is_some_and(|frame| frame.is_err()));
        server.await.unwrap();
    }

    #[test]
    fn native_realtime_frames_bypass_only_their_own_supplier_replay() {
        for kind in [
            "duplex_opened",
            "duplex_server_frame",
            "duplex_error",
            "duplex_close",
        ] {
            let mut message = SupplierMessage {
                output_credit: None,
                id: "voice".into(),
                kind: kind.into(),
                payload: serde_json::Map::new(),
            };
            assert!(!native_realtime_no_replay(&message));
            message
                .payload
                .insert("_const_realtime_no_replay".into(), true.into());
            assert!(native_realtime_no_replay(&message));
            message.kind = "response_chunk".into();
            assert!(!native_realtime_no_replay(&message));
        }
    }

    #[tokio::test]
    async fn native_media_upload_and_close_progress_with_full_download_queue() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (burst_sent, burst_received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            socket.send(WsMessage::Text(serde_json::json!({
                "id":auth.id,"type":"authenticate_ack","payload":{
                    "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE]
                }
            }).to_string().into())).await.unwrap();
            let open = read_mock_message(&mut socket).await;
            socket.send(WsMessage::Text(serde_json::json!({
                "id":open.id,"type":"platform_duplex_opened","payload":{"ok":true}
            }).to_string().into())).await.unwrap();
            for sequence in 0..8 {
                socket.send(WsMessage::Text(serde_json::json!({
                    "id":open.id,"type":"platform_duplex_server_frame",
                    "payload":{"frame_type":"text","data":sequence.to_string()}
                }).to_string().into())).await.unwrap();
            }
            burst_sent.send(()).unwrap();
            let upload = read_mock_message(&mut socket).await;
            assert_eq!(upload.kind, "platform_duplex_client_frame");
            assert_eq!(upload.payload["data"], "upload while download is full");
            assert_eq!(read_mock_message(&mut socket).await.kind, "platform_duplex_close");
        });
        let endpoint = Endpoint {
            server_id: String::new(),
            name: "backpressure".into(), base_url: format!("http://{address}"),
            supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: String::new(), enabled: true,
        };
        let (session, _) = open_platform_native_duplex(
            &PlatformDuplexPool::default(), &endpoint,
            Arc::new(StdMutex::new("access".into())), Arc::new(Notify::new()),
            reqwest::header::HeaderMap::new(), "/v1/live", "model=gpt-live-1-codex",
        ).await.unwrap();
        let (sender, receiver) = session.split();
        burst_received.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while receiver.inbound.is_empty() { tokio::task::yield_now().await; }
        }).await.unwrap();
        // Deliberately never drain the response queue. Writes and cancellation
        // must still finish; a larger buffer only hides this circular wait.
        tokio::time::timeout(Duration::from_secs(2), sender.send(PlatformDuplexFrame::Text(
            "upload while download is full".into(),
        ))).await.expect("upload deadlocked behind download").unwrap();
        tokio::time::timeout(Duration::from_secs(2), sender.send(PlatformDuplexFrame::Close {
            code: 1000, reason: "done".into(),
        })).await.expect("close deadlocked behind download").unwrap();
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
    }

    async fn read_mock_message<S>(
        socket: &mut tokio_tungstenite::WebSocketStream<S>,
    ) -> SupplierMessage
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            let message = socket
                .next()
                .await
                .expect("mock platform message")
                .expect("mock platform frame");
            match message {
                WsMessage::Text(text) => {
                    return serde_json::from_str(&text).expect("mock platform JSON")
                }
                WsMessage::Binary(bytes) => {
                    return decode_supplier_transport_frame(&bytes)
                        .expect("mock compressed platform frame")
                }
                WsMessage::Ping(bytes) => {
                    socket
                        .send(WsMessage::Pong(bytes))
                        .await
                        .expect("mock platform pong");
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn platform_latency_silent_udp_does_not_hold_up_a_working_websocket() {
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut endpoint = mock_platform_endpoint(Some(udp.local_addr().unwrap()), Some(listener.local_addr().unwrap()));
        endpoint.supplier_quic_url.push_str(&format!("?cert_sha256={}/", "11".repeat(32)));
        let peer = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let auth = read_mock_message(&mut ws).await;
            assert_eq!(auth.kind, "authenticate");
            assert!(auth.payload.contains_key(SUPPLIER_PAYLOAD_ENCRYPTION_OBJECT_KEY),
                "fallback must preserve the pinned endpoint's payload encryption offer");
            ws.send(WsMessage::Text(serde_json::json!({
                "id": auth.id, "type": "authenticate_ack",
                "payload": {"ok": true, "transport_features": [PLATFORM_DUPLEX_FEATURE]}
            }).to_string().into())).await.unwrap();
            // Establishing a physical connection must not send a logical model request.
            assert!(ws.next().await.is_none_or(|frame| frame.unwrap().is_close()));
        });
        let start = std::time::Instant::now();
        let (wire, transport) = open_platform_wire(&endpoint, "fixture-access", false, false).await.unwrap();
        let elapsed = start.elapsed();
        let mut packet = [0; 2048];
        assert!(udp.try_recv(&mut packet).unwrap() > 0, "QUIC was attempted first");
        assert_eq!(transport, "websocket");
        wire.stop().await;
        peer.await.unwrap();
        std::eprintln!("silent UDP, authenticated WebSocket ready in {elapsed:?}");
        assert!(elapsed < supplier_connect_timeout() - Duration::from_secs(1), "waited for UDP timeout: {elapsed:?}");
    }

    #[tokio::test]
    async fn platform_latency_failed_websocket_upgrade_keeps_pending_quic_dial() {
        let quic = quinn::Endpoint::server(mock_platform_quic_config(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = mock_platform_endpoint(Some(quic.local_addr().unwrap()), Some(ws.local_addr().unwrap()));
        let (stop, stopped) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let incoming = quic.accept().await.unwrap();
            // Hold the QUIC handshake until the alternate has actually started.
            let (tcp, _) = ws.accept().await.unwrap();
            let mut tcp = BufReader::new(tcp);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(tcp.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(!headers.contains("fixture-access"));
            tcp.get_mut().write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            drop(tcp);
            let connection = incoming.await.unwrap();
            let (mut send, recv) = connection.accept_bi().await.unwrap();
            let codec = SupplierTransportCodec::new(None);
            let auth = platform_quic_read(&mut BufReader::new(recv), &codec).await.unwrap();
            assert_eq!(auth.kind, "authenticate");
            platform_quic_send(&mut send, &codec, SupplierMessage {
                id: auth.id, kind: "authenticate_ack".into(), output_credit: None,
                payload: serde_json::json!({"ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE]}).as_object().unwrap().clone(),
            }).await.unwrap();
            let _ = stopped.await;
        });
        let (wire, transport) = open_platform_wire(&endpoint, "fixture-access", false, false).await.unwrap();
        assert_eq!(transport, "quic");
        let _ = stop.send(());
        wire.stop().await;
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn platform_latency_standby_tls_progresses_during_quic_auth() {
        const ADDRESSES: &str = "CONST_TEST_PLATFORM_STANDBY_ADDRESSES";
        if let Ok(addresses) = std::env::var(ADDRESSES) {
            let (udp, tcp) = addresses.split_once(',').unwrap();
            let udp: SocketAddr = udp.parse().unwrap();
            let tcp: SocketAddr = tcp.parse().unwrap();
            assert!(udp.ip().is_loopback() && tcp.ip().is_loopback());
            let mut endpoint = mock_platform_endpoint(Some(udp), Some(tcp));
            endpoint.supplier_ws_url = format!("wss://{tcp}/supplier/ws");
            let (wire, kind) = open_platform_wire(&endpoint, "fixture-access", false, false).await.unwrap();
            assert_eq!(kind, "websocket");
            wire.stop().await;
            return;
        }

        let quic = quinn::Endpoint::server(mock_platform_quic_config(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = rustls::ServerConfig::builder().with_no_client_auth()
            .with_single_cert(vec![certificate.cert.der().clone()],
                rustls_pki_types::PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der()).into()).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("fixture-ca.pem");
        std::fs::write(&ca, certificate.cert.pem()).unwrap();
        // Only the child trusts the fixture CA. Other tests keep their own TLS roots.
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "supplier::platform_duplex_tests::platform_latency_standby_tls_progresses_during_quic_auth"])
            .env(ADDRESSES, format!("{},{}", quic.local_addr().unwrap(), ws.local_addr().unwrap()))
            .env("SSL_CERT_FILE", ca).env_remove("SSL_CERT_DIR")
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .kill_on_drop(true).spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            let incoming = quic.accept().await.unwrap();
            let (tcp, _) = ws.accept().await.unwrap();
            // Both dials started. QUIC wins, but its authentication is still pending.
            let connection = incoming.await.unwrap();
            let (_send, recv) = connection.accept_bi().await.unwrap();
            let codec = SupplierTransportCodec::new(None);
            let first = platform_quic_read(&mut BufReader::new(recv), &codec).await.unwrap();
            assert_eq!(first.kind, "authenticate");

            let mut backup = tokio::time::timeout(supplier_connect_timeout(), async {
                tokio_tungstenite::accept_async(acceptor.accept(tcp).await.unwrap()).await.unwrap()
            }).await.expect("standby TLS and WebSocket handshakes stalled during QUIC authentication");
            assert!(tokio::time::timeout(Duration::from_millis(50), backup.next()).await.is_err(),
                "the standby must wait for the first authentication to finish");
            connection.close(0u32.into(), b"fixture disconnect before authentication reply");
            let auth = read_mock_message(&mut backup).await;
            assert_eq!(auth.kind, "authenticate");
            backup.send(WsMessage::Text(serde_json::json!({
                "id": auth.id, "type": "authenticate_ack",
                "payload": {"ok":true, "transport_features":[PLATFORM_DUPLEX_FEATURE]}
            }).to_string().into())).await.unwrap();
            assert!(backup.next().await.is_none_or(|frame| frame.unwrap().is_close()));
        }).await.expect("platform fallback fixture timed out");
        let result = child.wait_with_output().await.unwrap();
        assert!(result.status.success(), "fallback client failed: {}", String::from_utf8_lossy(&result.stderr));
    }

    #[tokio::test]
    async fn platform_websocket_multiplexes_logical_sessions_without_supplier_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock platform websocket");
        let address = listener.local_addr().expect("mock platform address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept platform websocket");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("upgrade platform websocket");
            let auth = read_mock_message(&mut socket).await;
            assert_eq!(auth.kind, "authenticate");
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": auth.id,
                        "type": "authenticate_ack",
                        "payload": {
                            "ok": true,
                            "user_id": "user-1",
                            "transport_features": [PLATFORM_DUPLEX_FEATURE, SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE]
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send authentication ack");

            let open = read_mock_message(&mut socket).await;
            assert_eq!(open.kind, "platform_duplex_open");
            assert!(open.payload.get("channels").is_none());
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": open.id,
                        "type": "platform_duplex_opened",
                        "payload": {"ok": true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send platform duplex opened");

            let frame = read_mock_message(&mut socket).await;
            assert_eq!(frame.kind, "platform_duplex_client_frame");
            assert_eq!(payload_string(&frame.payload, "data"), "request");
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": frame.id,
                        "type": "platform_duplex_server_frame",
                        "payload": {"frame_type": "text", "data": "response"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send platform server frame");

            let second_open = read_mock_message(&mut socket).await;
            assert_eq!(second_open.kind, "platform_duplex_open");
            assert_ne!(second_open.id, frame.id);
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": second_open.id,
                        "type": "platform_duplex_opened",
                        "payload": {"ok": true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send second platform duplex opened");
            let second_frame = read_mock_message(&mut socket).await;
            assert_eq!(second_frame.kind, "platform_duplex_client_frame");
            assert_eq!(payload_string(&second_frame.payload, "data"), "second");
            socket
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": second_frame.id,
                        "type": "platform_duplex_server_frame",
                        "payload": {"frame_type": "text", "data": "second-response"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send second platform server frame");
        });

        let endpoint = Endpoint {
            server_id: String::new(),
            name: "mock".to_string(),
            base_url: format!("http://{address}"),
            supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer sk-test"),
        );
        let pool = PlatformDuplexPool::default();
        let access_token = Arc::new(StdMutex::new("access-token".to_string()));
        let refresh_notify = Arc::new(Notify::new());
        let (session, transport) = open_platform_responses_duplex(
            &pool,
            &endpoint,
            access_token.clone(),
            refresh_notify.clone(),
            headers.clone(),
        )
        .await
        .expect("open platform duplex");
        assert_eq!(transport, "websocket");
        let (sender, mut receiver) = session.split();
        sender
            .send(PlatformDuplexFrame::Text("request".to_string()))
            .await
            .expect("send platform logical frame");
        assert_eq!(
            receiver
                .next()
                .await
                .expect("platform response")
                .expect("valid platform response"),
            PlatformDuplexFrame::Text("response".to_string())
        );

        let (second_session, second_transport) = open_platform_responses_duplex(
            &pool,
            &endpoint,
            access_token,
            refresh_notify,
            headers,
        )
        .await
        .expect("open second logical session on the shared physical connection");
        assert_eq!(second_transport, "websocket");
        let (second_sender, mut second_receiver) = second_session.split();
        second_sender
            .send(PlatformDuplexFrame::Text("second".to_string()))
            .await
            .expect("send second logical frame");
        assert_eq!(
            second_receiver
                .next()
                .await
                .expect("second platform response")
                .expect("valid second platform response"),
            PlatformDuplexFrame::Text("second-response".to_string())
        );
        server.await.expect("mock platform task");
    }

    #[tokio::test]
    async fn failed_quic_preference_is_scoped_to_account_and_network() {
        let (changes, receiver) = tokio::sync::watch::channel(0);
        let (mut physical, _incoming, _writes) = buffered_mock_physical_with_network_changes(receiver);
        Arc::get_mut(&mut physical).unwrap().transport = "quic".into();
        assert!(!physical.prefer_websocket_after_failure("access"));
        physical.data_failed.store(true, Ordering::Release);
        assert!(!physical.usable_with_token("access"));
        assert!(physical.prefer_websocket_after_failure("access"));
        assert!(!physical.prefer_websocket_after_failure("different-account"));
        changes.send_modify(|generation| *generation += 1);
        assert!(!physical.prefer_websocket_after_failure("access"));
    }

    #[tokio::test]
    async fn oversized_platform_frame_is_rejected_without_recovery_or_connection_loss() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            socket.send(WsMessage::Text(serde_json::json!({"id":auth.id,"type":"authenticate_ack","payload":{
                "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,PLATFORM_DUPLEX_RESUME_FEATURE]
            }}).to_string().into())).await.unwrap();
            let open = read_mock_message(&mut socket).await;
            assert_eq!(open.kind, "platform_duplex_open");
            socket.send(WsMessage::Text(serde_json::json!({"id":open.id,"type":"platform_duplex_opened",
                "payload":{"ok":true}
            }).to_string().into())).await.unwrap();
            let close = read_mock_message(&mut socket).await;
            assert_eq!(close.kind, "platform_duplex_close", "oversized input must not be written or resumed");
            assert_eq!(close.id, open.id, "only the rejected logical session is closed");
            // A different conversation must work on the same physical socket.
            let next = read_mock_message(&mut socket).await;
            assert_eq!(next.kind, "platform_duplex_open");
            assert_ne!(next.id, open.id);
            socket.send(WsMessage::Text(serde_json::json!({"id":next.id,"type":"platform_duplex_opened",
                "payload":{"ok":true}
            }).to_string().into())).await.unwrap();
            let request = read_mock_message(&mut socket).await;
            assert_eq!(request.kind, "platform_duplex_client_frame");
            assert_eq!(request.id, next.id);
            let body: serde_json::Value = serde_json::from_str(&payload_string(&request.payload, "data")).unwrap();
            assert_eq!(body["input"], "new conversation");
            socket.send(WsMessage::Text(serde_json::json!({"id":next.id,"type":"platform_duplex_server_frame","payload":{
                "frame_type":"text","_const_platform_seq":1,"_const_duplex_turn_seq":1,
                "_const_duplex_turn_id":request.payload[PLATFORM_DUPLEX_TURN_ID_FIELD],
                "turn_terminal":true,"status":200,"data":r#"{"type":"response.completed"}"#
            }}).to_string().into())).await.unwrap();
            let _ = stopped.await;
        });
        let endpoint = Endpoint {
            server_id: String::new(), name: "local-size-rejection".into(), enabled: true,
            base_url: format!("http://{address}"), supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: String::new(),
        };
        let pool = PlatformDuplexPool::default();
        let token = Arc::new(StdMutex::new("test-access".into()));
        let notify = Arc::new(Notify::new());
        let (session, _) = open_platform_responses_duplex(&pool, &endpoint, token.clone(), notify.clone(), Default::default()).await.unwrap();
        let (sender, mut receiver) = session.split();
        // Valid JSON below the local WS limit, but whitespace escaping makes
        // the enclosing tunnel message exceed its own limit before compression.
        let oversized = format!("{}{}", r#"{"type":"response.create","model":"code-test","input":"large request"}"#,
            "\n".repeat(PLATFORM_DUPLEX_MAX_MESSAGE_BYTES / 2));
        assert!(oversized.len() < PLATFORM_DUPLEX_MAX_MESSAGE_BYTES);
        tokio::time::timeout(Duration::from_secs(10), sender.send(PlatformDuplexFrame::Text(oversized))).await.unwrap().unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), receiver.next()).await
            .expect("local size rejection must not wait for first-frame or recovery timeout").unwrap().unwrap();
        let PlatformDuplexFrame::Text(text) = frame else { panic!("missing size error") };
        let error: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(error["status"], 413);
        assert_eq!(error["error"]["code"], "payload_too_large");
        drop(sender);
        drop(receiver);
        let (session, _) = tokio::time::timeout(Duration::from_secs(5),
            open_platform_responses_duplex(&pool, &endpoint, token, notify, Default::default()),
        ).await.expect("encoding rejection must not retire the shared connection").unwrap();
        let (sender, mut receiver) = session.split();
        sender.send(PlatformDuplexFrame::Text(r#"{"type":"response.create","model":"code-test","input":"new conversation"}"#.into())).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), receiver.next()).await.unwrap().unwrap().unwrap(),
            PlatformDuplexFrame::Text(r#"{"type":"response.completed"}"#.into()));
        let _ = stop.send(());
        server.await.unwrap();
    }

    #[test]
    fn capped_market_turn_on_a_legacy_server_reports_unsupported_price_limit() {
        let error = serde_json::json!({
            "error_kind":"platform_duplex_send_failed",
            "error":{"code":"platform_duplex_send_failed","message":"unsupported platform duplex frame type"}
        });
        let PlatformDuplexFrame::Text(text) = platform_error_frame(error.as_object().unwrap()) else {
            panic!("expected price error");
        };
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame["status"], 422);
        assert_eq!(frame["error"]["code"], "input_price_limit_unsupported");
    }

    fn first_frame_rejection(id: &str) -> SupplierMessage {
        SupplierMessage {
            output_credit: None, id: id.into(), kind: "platform_duplex_server_frame".into(),
            payload: serde_json::json!({"frame_type":"text","_const_platform_seq":1,
                "status":408,"turn_terminal":true,
                "data":serde_json::json!({"type":"error","status":408,
                    "error":{"type":"const_api_error","code":"first_frame_timeout"}}).to_string()
            }).as_object().unwrap().clone(),
        }
    }

    #[test]
    fn first_frame_retry_requires_platform_rejection_outside_any_turn() {
        let timeout = first_frame_rejection("first");
        assert!(platform_first_frame_not_received(&timeout));
        for (field, value) in [
            (PLATFORM_DUPLEX_TURN_ID_FIELD, serde_json::json!("executed-turn")),
            (PLATFORM_DUPLEX_TURN_SEQUENCE_FIELD, serde_json::json!(1)),
            (PLATFORM_DUPLEX_TURN_ID_FIELD, serde_json::Value::Null),
            ("turn_terminal", serde_json::json!(false)),
            ("status", serde_json::json!(502)),
            ("frame_type", serde_json::json!("binary")),
        ] {
            let mut ambiguous = timeout.clone();
            ambiguous.payload.insert(field.into(), value);
            assert!(!platform_first_frame_not_received(&ambiguous), "accepted {field}");
        }
        for event in [
            serde_json::json!({"type":"error","status":408,"error":{"code":"first_frame_timeout"}}),
            serde_json::json!({"type":"error","status":408,"error":{"type":"upstream_error","code":"first_frame_timeout"}}),
            serde_json::json!({"type":"error","status":408,"error":{"type":"const_api_error","code":"request_timeout"}}),
            serde_json::json!({"type":"response.created"}),
        ] {
            let mut ambiguous = timeout.clone();
            ambiguous.payload.insert("data".into(), event.to_string().into());
            assert!(!platform_first_frame_not_received(&ambiguous));
        }
    }

    #[tokio::test]
    async fn first_frame_retry_preserves_context_and_keeps_healthy_quic_sessions() {
        check_first_frame_retry(false).await;
    }

    #[tokio::test]
    async fn first_frame_retry_stops_if_websocket_also_times_out() {
        check_first_frame_retry(true).await;
    }

    #[tokio::test]
    async fn first_frame_retry_is_forbidden_after_any_turn_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = Endpoint {
            server_id: String::new(), name: "already-started".into(), enabled: true,
            base_url: format!("http://{address}"), supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: "quic://127.0.0.1:9/supplier".into(),
        };
        let pool = PlatformDuplexPool::default();
        let (mut quic, incoming, mut writes) = buffered_mock_physical();
        Arc::get_mut(&mut quic).unwrap().transport = "quic".into();
        Arc::get_mut(&mut quic).unwrap().resume_supported = true;
        pool.connections.lock().await.insert(platform_endpoint_connection_key(&endpoint), quic);
        let (session, _) = open_platform_responses_duplex(&pool, &endpoint,
            Arc::new(StdMutex::new("access".into())), Arc::new(Notify::new()), Default::default(),
        ).await.unwrap();
        let (sender, mut receiver) = session.split();
        let open = writes.recv().await.unwrap();
        sender.send(PlatformDuplexFrame::Text(r#"{"type":"response.create","model":"code-test","input":"review"}"#.into())).await.unwrap();
        let request = writes.recv().await.unwrap();
        incoming.send(Ok(SupplierMessage {
            output_credit: None, id: open.id.clone(), kind: "platform_duplex_server_frame".into(),
            payload: serde_json::json!({"frame_type":"text","_const_platform_seq":1,
                "_const_duplex_turn_id":request.payload[PLATFORM_DUPLEX_TURN_ID_FIELD],
                "_const_duplex_turn_seq":1,"data":r#"{"type":"response.created"}"#
            }).as_object().unwrap().clone(),
        })).await.unwrap();
        assert!(matches!(receiver.next().await.unwrap().unwrap(), PlatformDuplexFrame::Text(text) if text.contains("response.created")));
        // Even an otherwise valid legacy rejection must be forwarded once the
        // server has already acknowledged an executing turn.
        let mut timeout = first_frame_rejection(&open.id);
        timeout.payload.insert(PLATFORM_DUPLEX_SEQUENCE_FIELD.into(), 2.into());
        incoming.send(Ok(timeout)).await.unwrap();
        let response = tokio::time::timeout(Duration::from_secs(2), receiver.next()).await.unwrap().unwrap().unwrap();
        assert!(matches!(response, PlatformDuplexFrame::Text(text) if text.contains("first_frame_timeout")));
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err(),
            "a response that may have executed was replayed on a new transport");
    }

    async fn check_first_frame_retry(second_timeout: bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = Endpoint {
            server_id: "same-home".into(), name: "first-frame".into(), enabled: true,
            base_url: format!("http://{address}"), supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: "quic://127.0.0.1:9/supplier".into(),
        };
        let pool = PlatformDuplexPool::default();
        let (mut quic, incoming, mut writes) = buffered_mock_physical();
        Arc::get_mut(&mut quic).unwrap().transport = "quic".into();
        Arc::get_mut(&mut quic).unwrap().resume_supported = true;
        pool.connections.lock().await.insert(platform_endpoint_connection_key(&endpoint), quic.clone());
        let original = serde_json::json!({"type":"response.create","model":"code-test",
            "previous_response_id":"resp-parent","instructions":"Review the code",
            "reasoning":{"effort":"high"},"unknown_field":{"retain":true},
            "tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}],
            "input":[{"type":"compaction","encrypted_content":"opaque-context"},
                {"type":"function_call_output","call_id":"call-1","output":"source code\n".repeat(32000)}]
        }).to_string();
        let following = r#"{"type":"response.create","model":"code-test","previous_response_id":"resp-done","input":[{"role":"user","content":"continue"}]}"#.to_string();
        let expected = original.clone();
        let expected_following = following.clone();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            assert_eq!(auth.kind, "authenticate");
            socket.send(WsMessage::Text(serde_json::json!({"id":auth.id,"type":"authenticate_ack","payload":{
                "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,PLATFORM_DUPLEX_RESUME_FEATURE]
            }}).to_string().into())).await.unwrap();
            let open = read_mock_message(&mut socket).await;
            assert_eq!(open.kind, "platform_duplex_open", "retry must open a fresh logical session");
            assert_eq!(open.payload["request"]["headers"]["session_id"][0], "codex-session");
            assert_eq!(open.payload["request"]["headers"]["x-codex-turn-state"][0], "routing-state");
            assert_eq!(open.payload["request"]["headers"]["x-codex-exclude"][0], "tools,usage.attribution");
            assert_eq!(open.payload["request"]["headers"]["x-codex-exclude-stream-fields"][0], "delta.sequence_number");
            socket.send(WsMessage::Text(serde_json::json!({"id":open.id,"type":"platform_duplex_opened","payload":{"ok":true}}).to_string().into())).await.unwrap();
            for (index, expected) in [expected, expected_following].into_iter().enumerate() {
                let request = read_mock_message(&mut socket).await;
                assert_eq!(request.kind, "platform_duplex_client_frame", "do not register a supply channel");
                assert_eq!(request.id, open.id);
                assert!(request.payload["data"] == expected, "request history/opaque fields changed");
                assert_eq!(request.payload["frame_type"], if index == 0 { "priced_text" } else { "text" });
                assert_eq!(request.payload["_const_max_input_price_usd"], if index == 0 { "0" } else { "" });
                let response = if second_timeout {
                    first_frame_rejection(&open.id)
                } else {
                    SupplierMessage {
                        output_credit: None, id: open.id.clone(), kind: "platform_duplex_server_frame".into(),
                        payload: serde_json::json!({"frame_type":"text","_const_platform_seq":index + 1,
                            "_const_duplex_turn_id":request.payload[PLATFORM_DUPLEX_TURN_ID_FIELD],
                            "_const_duplex_turn_seq":1,"turn_terminal":true,"status":200,
                            "data":r#"{"type":"response.completed","response":{"id":"resp-done"}}"#
                        }).as_object().unwrap().clone(),
                    }
                };
                socket.send(WsMessage::Text(serde_json::to_string(&response).unwrap().into())).await.unwrap();
                assert_eq!(read_mock_message(&mut socket).await.kind, "platform_duplex_ack");
                if second_timeout { break; }
            }
            // Any third execution/open on the alternate connection is a bug.
            tokio::select! {
                _ = stopped => {}
                next = socket.next() => panic!("unexpected retry/frame: {}", next.is_some()),
                next = listener.accept() => panic!("unexpected additional connection: {}", next.is_ok()),
            }
        });
        let token = Arc::new(StdMutex::new("access".into()));
        let notify = Arc::new(Notify::new());
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("session_id", "codex-session".parse().unwrap());
        headers.insert("x-codex-turn-state", "routing-state".parse().unwrap());
        headers.insert("x-codex-exclude", "tools,usage.attribution".parse().unwrap());
        headers.insert("x-codex-exclude-stream-fields", "delta.sequence_number".parse().unwrap());
        let (session, _) = open_platform_responses_duplex(&pool, &endpoint, token.clone(), notify.clone(), headers).await.unwrap();
        let (sender, mut receiver) = session.split();
        let old = writes.recv().await.unwrap();
        sender.send_response_create(original, Some(0.0)).await.unwrap();
        let initial = writes.recv().await.unwrap();
        assert_eq!(initial.kind, "platform_duplex_client_frame");
        assert_eq!(initial.payload["frame_type"], "priced_text");
        assert_eq!(initial.payload["_const_max_input_price_usd"], "0");
        incoming.send(Ok(first_frame_rejection(&old.id))).await.unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await.unwrap().unwrap().unwrap();
        let PlatformDuplexFrame::Text(text) = response else { panic!("expected response") };
        if second_timeout {
            assert!(text.contains("first_frame_timeout"), "the final cause must be preserved");
        } else {
            assert!(text.contains("response.completed"), "first frame did not recover");
            sender.send_response_create(following, None).await.unwrap();
            let response = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await.unwrap().unwrap().unwrap();
            assert!(matches!(response, PlatformDuplexFrame::Text(text) if text.contains("response.completed")));
        }
        assert!(!quic.closed.load(Ordering::Acquire));
        assert!(!quic.data_failed.load(Ordering::Acquire));
        assert!(Arc::ptr_eq(&quic, &pool.connection(&endpoint, token, notify).await.unwrap()));
        let _ = stop.send(());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn legacy_platform_quic_upload_preserves_history_after_slow_receiver_resumes() {
        let mut config = mock_platform_quic_config();
        // Prevent QUIC's buffers from accepting the entire upload before the
        // peer reads it. This models a slow receiver, not an inference delay.
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window((32 * 1024u32).into());
        transport.receive_window((32 * 1024u32).into());
        config.transport_config(Arc::new(transport));
        let peer = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = peer.clone();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut writer, reader) = connection.accept_bi().await.unwrap();
            let mut reader = BufReader::new(reader);
            let codec = SupplierTransportCodec::new(None);
            let auth = platform_quic_read(&mut reader, &codec).await.unwrap();
            platform_quic_send(&mut writer, &codec, SupplierMessage {
                output_credit: None, id: auth.id, kind: "authenticate_ack".into(),
                payload: serde_json::json!({"ok":true,"transport_features":[
                    PLATFORM_DUPLEX_FEATURE, PLATFORM_DUPLEX_RESUME_FEATURE,
                    SUPPLIER_TRANSPORT_FRAME_COMPRESSION_FEATURE,
                ]}).as_object().unwrap().clone(),
            }).await.unwrap();
            let open = platform_quic_read(&mut reader, &codec).await.unwrap();
            platform_quic_send(&mut writer, &codec, SupplierMessage {
                output_credit: None, id: open.id, kind: "platform_duplex_opened".into(),
                payload: serde_json::json!({"ok":true}).as_object().unwrap().clone(),
            }).await.unwrap();
            // An older peer has no chunk support. Exercise an upload exceeding
            // the former 10-second whole-frame deadline without losing history.
            tokio::time::sleep(Duration::from_secs(12)).await;
            let request = platform_quic_read(&mut reader, &codec).await.unwrap();
            let digest = <sha2::Sha256 as sha2::Digest>::digest(payload_string(&request.payload, "data").as_bytes());
            let _ = stopped.await;
            digest
        });
        // Incompressible opaque context keeps the encoded frame above QUIC's
        // send buffer. Include tool history and compaction without real data.
        let mut opaque = vec![0u8; 16 * 1024 * 1024];
        rand::RngExt::fill(&mut rand::rng(), opaque.as_mut_slice());
        let body = serde_json::json!({"type":"response.create","model":"code-test",
            "tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}],
            "input":[{"type":"function_call_output","call_id":"call-1","output":"source code"},
                {"type":"compaction","encrypted_content":BASE64.encode(&opaque)}]
        }).to_string();
        let expected = <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes());
        drop(opaque);
        let (mut wire, _) = open_platform_wire(
            &mock_platform_endpoint(Some(peer.local_addr().unwrap()), None), "test-access", false, false,
        ).await.unwrap();
        wire.send(platform_duplex_open_message("slow-upload", &Default::default())).await.unwrap();
        assert_eq!(wire.inbound.recv().await.unwrap().unwrap().kind, "platform_duplex_opened");
        let upload_started = Instant::now();
        let result = wire.send(SupplierMessage {
            output_credit: None, id: "slow-upload".into(), kind: "platform_duplex_client_frame".into(),
            payload: platform_frame_payload(PlatformDuplexFrame::Text(body)),
        }).await;
        assert!(result.is_ok(), "legacy upload was interrupted: {result:?}");
        assert!(upload_started.elapsed() > Duration::from_secs(10),
            "the fixture did not exercise a slow legacy upload");
        let _ = stop.send(());
        assert_eq!(server.await.unwrap(), expected, "tool/compaction history changed in transit");
        wire.stop().await;
        peer.close(0u32.into(), b"test finished");
    }

    #[tokio::test]
    async fn chunked_platform_quic_upload_survives_slow_receiver_with_heartbeats() {
        let mut config = mock_platform_quic_config();
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window((32 * 1024u32).into());
        transport.receive_window((32 * 1024u32).into());
        config.transport_config(Arc::new(transport));
        let peer = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = peer.clone();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut writer, reader) = connection.accept_bi().await.unwrap();
            let mut reader = BufReader::new(reader);
            let codec = SupplierTransportCodec::new(None);
            let auth = platform_quic_read(&mut reader, &codec).await.unwrap();
            // Deliberately omit compression: a small receive window and paced
            // reads must exercise the wire, rather than compress into one packet.
            platform_quic_send(&mut writer, &codec, SupplierMessage {
                output_credit: None, id: auth.id, kind: "authenticate_ack".into(),
                payload: serde_json::json!({"ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,SUPPLIER_MESSAGE_CHUNKS_FEATURE]}).as_object().unwrap().clone(),
            }).await.unwrap();
            let open = platform_quic_read(&mut reader, &codec).await.unwrap();
            platform_quic_send(&mut writer, &codec, SupplierMessage {
                output_credit: None, id: open.id, kind: "platform_duplex_opened".into(), payload: Default::default(),
            }).await.unwrap();
            // Backpressure must survive a temporary pause longer than the old
            // 15-second chunk budget, then sustain a slow, progressing upload.
            tokio::time::sleep(Duration::from_secs(20)).await;
            let mut assembler = SupplierMessageAssembler::default();
            let mut chunks = 0;
            let mut saw_pong = false;
            let request = loop {
                let mut raw = String::new();
                assert!(reader.read_line(&mut raw).await.unwrap() > 0);
                let message: SupplierMessage = serde_json::from_str(&raw).unwrap();
                match message.kind.as_str() {
                    "ping" => {
                        platform_quic_send(&mut writer, &codec, SupplierMessage {
                            output_credit: None, id: message.id, kind: "pong".into(), payload: Default::default(),
                        }).await.unwrap();
                    }
                    "pong" => { saw_pong = true; }
                    SUPPLIER_MESSAGE_CHUNK_TYPE => {
                        assert_eq!(message.id, "paced-upload");
                        chunks += 1;
                        if chunks == 1 {
                            platform_quic_send(&mut writer, &codec, SupplierMessage {
                                output_credit: None, id: "during-upload".into(), kind: "ping".into(), payload: Default::default(),
                            }).await.unwrap();
                        }
                        if let Some(complete) = assembler.accept(message, true).unwrap() { break complete; }
                        tokio::time::sleep(Duration::from_millis(600)).await;
                    }
                    _ => panic!("business messages must not interleave with chunks"),
                }
            };
            assert!(chunks > 50 && saw_pong, "upload did not allow heartbeats between chunks");
            let digest = <sha2::Sha256 as sha2::Digest>::digest(payload_string(&request.payload, "data").as_bytes());
            let _ = stopped.await;
            digest
        });
        let (wire, _) = open_platform_wire(&mock_platform_endpoint(Some(peer.local_addr().unwrap()), None), "access", false, false).await.unwrap();
        let (_network, changes) = tokio::sync::watch::channel(0);
        let physical = platform_physical_connection(wire, "quic".into(), "access".into(),
            Arc::new(StdMutex::new("access".into())), Arc::new(Notify::new()), changes);
        let (_events, _) = physical.open(platform_duplex_open_message("paced-upload", &Default::default())).await.unwrap();
        let body = serde_json::json!({"type":"response.create","input":"history ".repeat(512 * 1024)}).to_string();
        let expected = <sha2::Sha256 as sha2::Digest>::digest(body.as_bytes());
        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(100), physical.send(SupplierMessage {
            output_credit: None, id: "paced-upload".into(), kind: "platform_duplex_client_frame".into(),
            payload: platform_frame_payload(PlatformDuplexFrame::Text(body)),
        })).await.expect("paced upload stalled").expect("continuous upload must not expire as one large frame");
        assert!(started.elapsed() > Duration::from_secs(50));
        let _ = stop.send(());
        assert_eq!(server.await.unwrap(), expected);
        peer.close(0u32.into(), b"test finished");
    }

    #[tokio::test]
    async fn quic_session_timeout_does_not_poison_other_sessions() {
        check_quic_recovery_boundary(true).await;
    }

    #[tokio::test]
    async fn quic_disconnect_resumes_over_websocket_without_replaying_request() {
        check_quic_recovery_boundary(false).await;
    }

    async fn check_quic_recovery_boundary(session_timeout: bool) {
        let config = mock_platform_quic_config();
        let quic = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint {
            server_id: String::new(), name: "data-failure".into(), enabled: true,
            base_url: format!("http://{}", ws.local_addr().unwrap()),
            supplier_ws_url: if session_timeout { String::new() } else { format!("ws://{}/supplier/ws", ws.local_addr().unwrap()) },
            supplier_quic_url: format!("quic://{}/supplier", quic.local_addr().unwrap()),
        };
        let create = serde_json::json!({
            "type":"response.create", "model":"code-test", "previous_response_id":"resp-parent",
            "instructions":"Review the code", "reasoning":{"effort":"high"},
            "tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}],
            "input":[{"type":"compaction","encrypted_content":"opaque-state"},
                {"type":"function_call_output","call_id":"call-1","output":"source code\n".repeat(32000)}]
        }).to_string();
        let expected = create.clone();
        let new_conversation = serde_json::json!({
            "type":"response.create", "model":"code-test", "input":"new conversation"
        }).to_string();
        let expected_new = new_conversation.clone();
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executed = executions.clone();
        let peer = quic.clone();
        let (uploaded, upload_ready) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            let connection = peer.accept().await.unwrap().await.unwrap();
            let (mut writer, reader) = connection.accept_bi().await.unwrap();
            let mut lines = BufReader::new(reader).lines();
            let auth: SupplierMessage = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let ack = serde_json::json!({"id":auth.id,"type":"authenticate_ack","payload":{
                "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,PLATFORM_DUPLEX_RESUME_FEATURE]
            }});
            writer.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
            let open: SupplierMessage = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let ack = serde_json::json!({"id":open.id,"type":"platform_duplex_opened","payload":{"ok":true}});
            writer.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
            // A logical timeout and a physical disconnect have different
            // recovery boundaries even when both follow a successful upload.
            upload_ready.await.unwrap();
            if session_timeout {
                // Simulate a logical first-frame deadline. Late input cannot
                // execute, but a new conversation on the same wire can succeed.
                let error = serde_json::json!({"id":open.id,"type":"platform_duplex_server_frame","payload":{
                    "frame_type":"text","_const_platform_seq":1,"turn_terminal":true,"status":408,
                    "data":r#"{"type":"error","status":408,"error":{"type":"const_api_error","code":"first_frame_timeout"}}"#
                }});
                writer.write_all(format!("{error}\n").as_bytes()).await.unwrap();
                let new_open = loop {
                    let line = tokio::select! {
                        line = lines.next_line() => line.unwrap().unwrap(),
                        _ = ws.accept() => panic!("a logical timeout must not poison the shared QUIC connection"),
                    };
                    let message: SupplierMessage = serde_json::from_str(&line).unwrap();
                    if message.kind == "platform_duplex_open" {
                        assert_ne!(message.id, open.id);
                        break message;
                    }
                    assert_eq!(message.id, open.id, "unexpected session before new open");
                    if message.kind == "platform_duplex_client_frame" {
                        assert!(message.payload["data"] == expected, "late input changed");
                    }
                };
                let ack = serde_json::json!({"id":new_open.id,"type":"platform_duplex_opened","payload":{"ok":true}});
                writer.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
                let request = loop {
                    let message: SupplierMessage = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    if message.id == new_open.id {
                        break message;
                    }
                    assert_eq!(message.id, open.id);
                };
                assert_eq!(request.kind, "platform_duplex_client_frame");
                assert!(request.payload["data"] == expected_new, "new conversation changed");
                executed.fetch_add(1, Ordering::SeqCst);
                let completed = serde_json::json!({"id":new_open.id,"type":"platform_duplex_server_frame","payload":{
                    "frame_type":"text","_const_platform_seq":1,"_const_duplex_turn_seq":1,
                    "_const_duplex_turn_id":request.payload[PLATFORM_DUPLEX_TURN_ID_FIELD],
                    "turn_terminal":true,"status":200,"data":r#"{"type":"response.completed"}"#
                }});
                writer.write_all(format!("{completed}\n").as_bytes()).await.unwrap();
                let _ = stopped.await;
                return;
            }
            let request: SupplierMessage = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request.kind, "platform_duplex_client_frame");
            assert!(request.payload["data"] == expected, "the original context changed");
            executed.fetch_add(1, Ordering::SeqCst);
            let turn_id = request.payload[PLATFORM_DUPLEX_TURN_ID_FIELD].clone();
            let created = serde_json::json!({"id":open.id,"type":"platform_duplex_server_frame","payload":{
                "frame_type":"text","_const_platform_seq":1,"_const_duplex_turn_seq":1,
                "_const_duplex_turn_id":turn_id,"data":r#"{"type":"response.created"}"#
            }});
            writer.write_all(format!("{created}\n").as_bytes()).await.unwrap();
            let ack: SupplierMessage = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(ack.kind, "platform_duplex_ack");
            connection.close(1u32.into(), b"simulated data path failure");
            let (tcp, _) = ws.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let auth = read_mock_message(&mut socket).await;
            socket.send(WsMessage::Text(serde_json::json!({"id":auth.id,"type":"authenticate_ack","payload":{
                "ok":true,"transport_features":[PLATFORM_DUPLEX_FEATURE,PLATFORM_DUPLEX_RESUME_FEATURE]
            }}).to_string().into())).await.unwrap();
            let open = read_mock_message(&mut socket).await;
            assert_eq!(open.kind, "platform_duplex_resume");
            socket.send(WsMessage::Text(serde_json::json!({"id":open.id,"type":"platform_duplex_opened",
                "payload":{"ok":true,"resumed":true}
            }).to_string().into())).await.unwrap();
            assert_eq!(open.payload["turn_id"], turn_id);
            assert_eq!(open.payload["after_turn_sequence"], 1);
            socket.send(WsMessage::Text(serde_json::json!({"id":open.id,"type":"platform_duplex_server_frame","payload":{
                "frame_type":"text","_const_platform_seq":2,"_const_duplex_turn_seq":2,
                "_const_duplex_turn_id":turn_id,"turn_terminal":true,"status":200,
                "data":r#"{"type":"response.completed"}"#
            }}).to_string().into())).await.unwrap();
            let ack = read_mock_message(&mut socket).await;
            assert_eq!(ack.kind, "platform_duplex_ack", "recovery must not resend an executed request");
            let _ = stopped.await;
        });
        let pool = PlatformDuplexPool::default();
        let token = Arc::new(StdMutex::new("test-access".into()));
        let notify = Arc::new(Notify::new());
        let (session, transport) = open_platform_responses_duplex(&pool, &endpoint, token.clone(), notify.clone(), Default::default()).await.unwrap();
        assert_eq!(transport, "quic");
        let (sender, mut receiver) = session.split();
        sender.send(PlatformDuplexFrame::Text(create.clone())).await.unwrap();
        uploaded.send(()).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await.unwrap().unwrap().unwrap();
        if session_timeout {
            assert!(matches!(first, PlatformDuplexFrame::Text(ref text) if text.contains("first_frame_timeout")));
            assert_eq!(executions.load(Ordering::SeqCst), 0);
            drop(sender);
            drop(receiver);
            let (new_session, transport) = tokio::time::timeout(Duration::from_secs(5),
                open_platform_responses_duplex(&pool, &endpoint, token, notify, Default::default()),
            ).await.expect("new conversation must still work on the shared connection").unwrap();
            assert_eq!(transport, "quic");
            let (sender, mut receiver) = new_session.split();
            sender.send(PlatformDuplexFrame::Text(new_conversation)).await.unwrap();
            let completed = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await.unwrap().unwrap().unwrap();
            assert_eq!(completed, PlatformDuplexFrame::Text(r#"{"type":"response.completed"}"#.into()));
        } else {
            assert_eq!(first, PlatformDuplexFrame::Text(r#"{"type":"response.created"}"#.into()));
            let completed = tokio::time::timeout(Duration::from_secs(5), receiver.next()).await
                .expect("response recovery stayed on the failed QUIC path").unwrap().unwrap();
            assert_eq!(completed, PlatformDuplexFrame::Text(r#"{"type":"response.completed"}"#.into()));
        }
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        let _ = stop.send(());
        server.await.unwrap();
        quic.close(0u32.into(), b"test finished");
    }

    #[tokio::test]
    async fn platform_websocket_resumes_response_without_replaying_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind resumable platform websocket");
        let address = listener.local_addr().expect("resumable platform address");
        let server = tokio::spawn(async move {
            let (first_stream, _) = listener.accept().await.expect("accept first connection");
            let mut first = tokio_tungstenite::accept_async(first_stream)
                .await
                .expect("upgrade first connection");
            let auth = read_mock_message(&mut first).await;
            first
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": auth.id,
                        "type": "authenticate_ack",
                        "payload": {
                            "ok": true,
                            "user_id": "user-1",
                            "transport_features": [PLATFORM_DUPLEX_FEATURE, PLATFORM_DUPLEX_RESUME_FEATURE]
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("ack first authentication");
            let open = read_mock_message(&mut first).await;
            first
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": open.id,
                        "type": "platform_duplex_opened",
                        "payload": {"ok": true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("ack logical open");
            let request = read_mock_message(&mut first).await;
            assert_eq!(request.kind, "platform_duplex_client_frame");
            let turn_id = payload_string(&request.payload, PLATFORM_DUPLEX_TURN_ID_FIELD);
            assert!(!turn_id.is_empty());
            first
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": open.id,
                        "type": "platform_duplex_server_frame",
                        "payload": {
                            "frame_type": "text",
                            "data": "{\"type\":\"response.created\"}",
                            "turn_terminal": false,
                            "_const_platform_seq": 1,
                            "_const_duplex_turn_id": turn_id,
                            "_const_duplex_turn_seq": 1
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send first response frame");
            let ack = read_mock_message(&mut first).await;
            assert_eq!(ack.kind, "platform_duplex_ack");
            assert_eq!(ack.payload.get("sequence").and_then(serde_json::Value::as_u64), Some(1));
            first.close(None).await.expect("close first physical connection");

            let (second_stream, _) = listener.accept().await.expect("accept replacement connection");
            let mut second = tokio_tungstenite::accept_async(second_stream)
                .await
                .expect("upgrade replacement connection");
            let second_auth = read_mock_message(&mut second).await;
            second
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": second_auth.id,
                        "type": "authenticate_ack",
                        "payload": {
                            "ok": true,
                            "user_id": "user-1",
                            "transport_features": [PLATFORM_DUPLEX_FEATURE, PLATFORM_DUPLEX_RESUME_FEATURE]
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("ack replacement authentication");
            let resume = read_mock_message(&mut second).await;
            assert_eq!(resume.kind, "platform_duplex_resume");
            assert_eq!(payload_string(&resume.payload, "turn_id"), turn_id);
            assert_eq!(resume.payload.get("after_turn_sequence").and_then(serde_json::Value::as_u64), Some(1));
            assert_eq!(resume.payload.get("after_platform_sequence").and_then(serde_json::Value::as_u64), Some(1));
            second
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": open.id,
                        "type": "platform_duplex_opened",
                        "payload": {"ok": true, "resumed": true, "persisted": true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("ack persisted resume");
            second
                .send(WsMessage::Text(
                    serde_json::json!({
                        "id": open.id,
                        "type": "platform_duplex_server_frame",
                        "payload": {
                            "frame_type": "text",
                            "data": "{\"type\":\"response.completed\"}",
                            "turn_terminal": true,
                            "status": 200,
                            "_const_platform_seq": 2,
                            "_const_duplex_turn_id": turn_id,
                            "_const_duplex_turn_seq": 2
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("send resumed terminal frame");
            let terminal_ack = read_mock_message(&mut second).await;
            assert_eq!(terminal_ack.kind, "platform_duplex_ack");
            assert_eq!(terminal_ack.payload.get("sequence").and_then(serde_json::Value::as_u64), Some(2));
        });

        let endpoint = Endpoint {
            server_id: String::new(),
            name: "mock-resume".to_string(),
            base_url: format!("http://{address}"),
            supplier_ws_url: format!("ws://{address}/supplier/ws"),
            supplier_quic_url: String::new(),
            enabled: true,
        };
        let pool = PlatformDuplexPool::default();
        let (session, _) = open_platform_responses_duplex(
            &pool,
            &endpoint,
            Arc::new(StdMutex::new("access-token".to_string())),
            Arc::new(Notify::new()),
            reqwest::header::HeaderMap::new(),
        )
        .await
        .expect("open resumable platform duplex");
        let (sender, mut receiver) = session.split();
        sender
            .send(PlatformDuplexFrame::Text(
                r#"{"type":"response.create","model":"gpt-test","input":"hello"}"#.to_string(),
            ))
            .await
            .expect("send one model request");
        assert_eq!(
            receiver.next().await.expect("created frame").expect("valid created frame"),
            PlatformDuplexFrame::Text(r#"{"type":"response.created"}"#.to_string())
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), receiver.next())
                .await
                .expect("resumed response timeout")
                .expect("completed frame")
                .expect("valid completed frame"),
            PlatformDuplexFrame::Text(r#"{"type":"response.completed"}"#.to_string())
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("mock resume server timeout")
            .expect("mock resume server task");
    }

    #[test]
    fn legacy_server_without_duplex_feature_is_replay_safe() {
        let message: SupplierMessage = serde_json::from_value(serde_json::json!({
                "id": "auth",
                "type": "authenticate_ack",
                "payload": {"ok": true}
            }))
            .expect("legacy authentication response");
        let error = platform_auth_ack(&message)
            .expect_err("legacy server must not claim platform duplex");
        assert!(platform_duplex_error_is_safe_to_replay(&error));
    }

    #[tokio::test]
    async fn delivered_terminal_error_stays_terminal_when_ack_write_fails() {
        let endpoint = Endpoint {
            server_id: String::new(), name: "failed-ack".into(), enabled: true,
            base_url: "http://127.0.0.1:1".into(), supplier_ws_url: "ws://127.0.0.1:1".into(),
            supplier_quic_url: String::new(),
        };
        let (commands, mut received) = mpsc::channel(4);
        let closed = Arc::new(AtomicBool::new(false));
        let physical = Arc::new(PlatformPhysicalConnection {
            commands, transport: "mock".into(), closed: closed.clone(),
            data_failed: Arc::new(AtomicBool::new(false)),
            authenticated_token: Arc::new(StdMutex::new("access".into())),
            resume_supported: true, output_budget: Default::default(),
            network_changes: crate::network_recovery::subscribe(),
        });
        let pool = PlatformDuplexPool::default();
        pool.connections.lock().await.insert(platform_endpoint_connection_key(&endpoint), physical);
        let server = tokio::spawn(async move {
            let mut output = None;
            while let Some(command) = received.recv().await {
                match command {
                    PlatformPhysicalCommand::Open { message, events, completed } => {
                        events.finish(Ok(SupplierMessage {
                            output_credit: None,
                            id: message.id, kind: "platform_duplex_opened".into(), payload: Default::default(),
                        }));
                        output = Some(events);
                        let _ = completed.send(Ok(()));
                    }
                    PlatformPhysicalCommand::Send { message, completed } => {
                        if message.kind == "platform_duplex_ack" {
                            closed.store(true, Ordering::Release);
                            let _ = completed.send(Err(anyhow!("simulated ACK write failure")));
                            break;
                        }
                        assert_eq!(message.kind, "platform_duplex_client_frame");
                        output.as_ref().unwrap().finish(Ok(SupplierMessage {
                            output_credit: None,
                            id: message.id, kind: "platform_duplex_error".into(),
                            payload: serde_json::json!({"_const_platform_seq": 1, "error_kind": "test_terminal", "message": "completed with an error"}).as_object().unwrap().clone(),
                        }));
                        let _ = completed.send(Ok(()));
                    }
                    PlatformPhysicalCommand::Close { .. } => break,
                }
            }
        });
        let (session, _) = open_platform_responses_duplex(
            &pool, &endpoint, Arc::new(StdMutex::new("access".into())),
            Arc::new(Notify::new()), Default::default(),
        ).await.unwrap();
        let (sender, mut receiver) = session.split();
        sender.send(PlatformDuplexFrame::Text(r#"{"type":"response.create","model":"test","input":"hello"}"#.into())).await.unwrap();
        assert!(matches!(receiver.next().await.unwrap().unwrap(), PlatformDuplexFrame::Text(_)));
        assert!(tokio::time::timeout(Duration::from_secs(1), receiver.next()).await
            .expect("an already delivered error must not enter response recovery").is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn closed_sessions_ack_then_wait_for_new_work_or_bound_active_recovery() {
        for active_close in [false, true] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let (idle_tx, idle_rx) = oneshot::channel();
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let auth = read_mock_message(&mut socket).await;
                    socket.send(WsMessage::Text(serde_json::json!({
                        "id": auth.id, "type": "authenticate_ack", "payload": {
                            "ok": true, "transport_features": [PLATFORM_DUPLEX_FEATURE, PLATFORM_DUPLEX_RESUME_FEATURE]
                        }
                    }).to_string().into())).await.unwrap();
                    let open = read_mock_message(&mut socket).await;
                    socket.send(WsMessage::Text(serde_json::json!({
                        "id": open.id, "type": "platform_duplex_opened", "payload": {"ok": true}
                    }).to_string().into())).await.unwrap();
                    let request = read_mock_message(&mut socket).await;
                    let turn_id = payload_string(&request.payload, PLATFORM_DUPLEX_TURN_ID_FIELD);
                    socket.send(WsMessage::Text(serde_json::json!({
                        "id": open.id, "type": "platform_duplex_server_frame", "payload": {
                            "frame_type": "text", "data": "first", "turn_terminal": !active_close,
                            "_const_platform_seq": 1, "_const_duplex_turn_id": turn_id,
                            "_const_duplex_turn_seq": 1
                        }
                    }).to_string().into())).await.unwrap();
                    assert_eq!(read_mock_message(&mut socket).await.kind, "platform_duplex_ack");
                    socket.send(WsMessage::Text(serde_json::json!({
                        "id": open.id, "type": "platform_duplex_close", "payload": {"_const_platform_seq": 2}
                    }).to_string().into())).await.unwrap();
                    let close_ack = read_mock_message(&mut socket).await;
                    assert_eq!(close_ack.kind, "platform_duplex_ack");
                    assert_eq!(close_ack.payload["sequence"], 2);
                    if !active_close {
                        assert!(tokio::time::timeout(Duration::from_millis(60), read_mock_message(&mut socket)).await.is_err(),
                            "closed idle sessions must not generate recovery traffic");
                    }
                    let _ = idle_tx.send(());
                    let resume = read_mock_message(&mut socket).await;
                    assert_eq!(resume.kind, "platform_duplex_resume");
                    assert_eq!(resume.payload["after_platform_sequence"], 2);
                    if active_close {
                        assert_eq!(resume.payload["turn_id"], turn_id);
                        assert_eq!(resume.payload["after_turn_sequence"], 1);
                        socket.send(WsMessage::Text(serde_json::json!({
                            "id": open.id, "type": "platform_duplex_opened", "payload": {"ok": true, "persisted": true}
                        }).to_string().into())).await.unwrap();
                        socket.send(WsMessage::Text(serde_json::json!({
                            "id": open.id, "type": "platform_duplex_close", "payload": {"_const_platform_seq": 3}
                        }).to_string().into())).await.unwrap();
                        assert_eq!(read_mock_message(&mut socket).await.payload["sequence"], 3);
                        if let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_millis(60), socket.next()).await {
                            assert!(matches!(frame, WsMessage::Close(_)),
                                "an incomplete durable replay must close, never send another resume");
                        }
                    } else {
                        socket.send(WsMessage::Text(serde_json::json!({
                            "id": open.id, "type": "platform_duplex_error", "payload": {"message": "closed"}
                        }).to_string().into())).await.unwrap();
                        assert_eq!(read_mock_message(&mut socket).await.kind, "platform_duplex_open");
                        socket.send(WsMessage::Text(serde_json::json!({
                            "id": open.id, "type": "platform_duplex_opened", "payload": {"ok": true}
                        }).to_string().into())).await.unwrap();
                        let request = read_mock_message(&mut socket).await;
                        assert_eq!(request.kind, "platform_duplex_client_frame");
                        socket.send(WsMessage::Text(serde_json::json!({
                            "id": open.id, "type": "platform_duplex_server_frame", "payload": {
                                "frame_type": "text", "data": "second", "turn_terminal": true,
                                "_const_platform_seq": 1,
                                "_const_duplex_turn_id": payload_string(&request.payload, PLATFORM_DUPLEX_TURN_ID_FIELD),
                                "_const_duplex_turn_seq": 1
                            }
                        }).to_string().into())).await.unwrap();
                        assert_eq!(read_mock_message(&mut socket).await.payload["sequence"], 1);
                    }
                });
                let endpoint = Endpoint {
                    server_id: String::new(), name: "close-test".into(), enabled: true,
                    base_url: format!("http://{address}"), supplier_ws_url: format!("ws://{address}"),
                    supplier_quic_url: String::new(),
                };
                let (session, _) = open_platform_responses_duplex(
                    &PlatformDuplexPool::default(), &endpoint,
                    Arc::new(StdMutex::new("test-token".into())), Arc::new(Notify::new()), Default::default(),
                ).await.unwrap();
                let (sender, mut receiver) = session.split();
                let request = PlatformDuplexFrame::Text(r#"{"type":"response.create","model":"test","input":"hello"}"#.into());
                sender.send(request.clone()).await.unwrap();
                assert_eq!(receiver.next().await.unwrap().unwrap(), PlatformDuplexFrame::Text("first".into()));
                idle_rx.await.unwrap();
                if active_close {
                    assert!(receiver.next().await.unwrap().unwrap_err().to_string().contains("without completing"));
                } else {
                    sender.send(request).await.unwrap();
                    assert_eq!(receiver.next().await.unwrap().unwrap(), PlatformDuplexFrame::Text("second".into()));
                }
                server.await.unwrap();
            }).await.expect("close recovery must be bounded");
        }
    }
}
