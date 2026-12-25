pub(crate) async fn handle_supplier_request(
    client: &Client,
    config: &SupplierConfig,
    msg: SupplierMessage,
    outbound: &SupplierOutbound,
    tasks: Option<&SupplierRequestTasks>,
) -> Result<()> {
    let id = msg.id.clone();
    if let Some(request) = msg.payload.get("public_search_v1") {
        // supplier_for_request has already matched the active registration.
        // Never accept the legacy implicit-primary route for a search.
        let targeted = !config.channel_id.is_empty()
            && msg.payload.get("target_channel_id").and_then(|v| v.as_str()) == Some(config.channel_id.as_str())
            && msg.payload.get("target_supplier_unit_id").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty());
        let results = if targeted && crate::runtime::supplier_search_enabled(config) {
            crate::web_search::shared_search(request, config.use_system_proxy).await
        } else { None };
        let mut payload = serde_json::Map::new();
        payload.insert("search_results".into(), serde_json::json!(results));
        return send_supplier_message(outbound, SupplierMessage {
            id, kind: "http_response".into(), payload, output_credit: None,
        }).await;
    }
    let wire =
        crate::surface_wire::SurfaceEnvelope::from_payload(&msg.payload).map_err(|error| {
            platform_execution_failure("request_surface_decode", "invalid_surface_wire", error)
        })?;
    let stream_requested = wire.stream.unwrap_or_else(|| {
        wire.body
            .utf8()
            .ok()
            .and_then(|body| top_level_json_bool(body.as_bytes(), "stream"))
            .unwrap_or(false)
    });
    let response = http_usage::INGRESS.scope("supplier_agent",
        forward_supplier_request(client, config, &msg, stream_requested, outbound)).await?;
    if let Some(payload) = response {
        if wire.operation == Some(crate::surface::ApiOperation::VideosCreate)
            && let Some(tasks) = tasks
        {
            tasks.accepted_videos().remember(config, &payload);
        }
        let msg = SupplierMessage {
            output_credit: None,
            id,
            kind: "http_response".to_string(),
            payload,
        };
        send_supplier_message(outbound, msg).await?;
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(crate) struct SupplierRequestTasks {
    accepted_videos: Arc<StdMutex<accepted_videos::AcceptedVideos>>,
    active: Arc<StdMutex<HashMap<String, (u64, tokio::task::AbortHandle)>>>,
    duplex_commands: Arc<StdMutex<HashMap<String, SupplierDuplexCommands>>>,
    completed: Arc<StdMutex<HashMap<String, Instant>>>,
    next_generation: Arc<std::sync::atomic::AtomicU64>,
    responses_ws_pool: crate::proxy::ResponsesWsPool,
}

struct SupplierDuplexCommands {
    channel_id: String,
    sender: mpsc::Sender<SupplierMessage>,
    accepting: tokio::sync::watch::Sender<bool>,
    input_overflow: tokio::sync::watch::Sender<bool>,
}

impl SupplierRequestTasks {
    fn accepted_videos(&self) -> std::sync::MutexGuard<'_, accepted_videos::AcceptedVideos> {
        self.accepted_videos.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn spawn(
        &self,
        client: Client,
        supplier: SupplierConfig,
        message: SupplierMessage,
        outbound: SupplierOutbound,
    ) {
        let request_id = message.id.clone();
        if self.should_ignore_duplicate(&request_id) {
            return;
        }
        let Some(update_activity_guard) =
            crate::update_activity::try_begin_supplier_request(&request_id)
        else {
            return;
        };
        let task_id = request_id.clone();
        let activity_request_id = request_id.clone();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let tasks = self.clone();
        let (start_tx, start_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _update_activity_guard = update_activity_guard;
            if start_rx.await.is_err() {
                return;
            }
            let panic_request_id = task_id.clone();
            let _guard = SupplierRequestTaskEntryGuard {
                request_id: task_id,
                generation,
                tasks: tasks.clone(),
            };
            let panic_outbound = outbound.clone();
            let guarded = crate::catch_runtime_panic(
                format!("supplier request {panic_request_id}"),
                scope_supplier_output_budget(crate::update_activity::scope_supplier_request_outputs(
                    activity_request_id,
                    // As with duplex requests, box the executor before the
                    // output-accounting and panic wrappers multiply its size.
                    Box::pin(execute_supplier_request_and_report(
                        &client, &supplier, message, &outbound, Some(&tasks),
                    )),
                )),
            )
            .await;
            if let Err(recovered) = guarded {
                let error = platform_execution_failure(
                    "supplier_request_execute",
                    "supplier_runtime_panic",
                    recovered.message,
                );
                let response = SupplierMessage {
                    output_credit: None,
                    id: panic_request_id,
                    kind: "error".to_string(),
                    payload: supplier_execution_error_payload(&error),
                };
                let _ = send_supplier_message(&panic_outbound, response).await;
            }
        });
        match self.active.lock() {
            Ok(mut active) => {
                if active.contains_key(&request_id) {
                    task.abort();
                    return;
                }
                active.insert(request_id, (generation, task.abort_handle()));
            }
            Err(_) => {
                task.abort();
            }
        }
        let _ = start_tx.send(());
    }

    pub(crate) fn spawn_duplex(
        &self,
        client: Client,
        supplier: SupplierConfig,
        message: SupplierMessage,
        outbound: SupplierOutbound,
    ) {
        let request_id = message.id.clone();
        if self.should_ignore_duplicate(&request_id) {
            return;
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let tasks = self.clone();
        let task_id = request_id.clone();
        let (commands_tx, commands_rx) = mpsc::channel(64);
        let (accepting, admission) = tokio::sync::watch::channel(true);
        let (input_overflow, mut overflow) = tokio::sync::watch::channel(false);
        let channel_id = supplier.channel_id.clone();
        let (start_tx, start_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            let panic_request_id = task_id.clone();
            let _guard = SupplierRequestTaskEntryGuard {
                request_id: task_id,
                generation,
                tasks: tasks.clone(),
            };
            let panic_outbound = outbound.clone();
            let execution = crate::catch_runtime_panic(
                format!("supplier duplex session {panic_request_id}"),
                scope_supplier_output_budget(crate::update_activity::scope_supplier_request_outputs(
                    panic_request_id.clone(),
                    // Box before applying task-local/panic/select wrappers: the
                    // protocol future is large even before its first poll.
                    Box::pin(crate::proxy::run_supplier_responses_duplex(
                        &client,
                        &supplier,
                        message,
                        commands_rx,
                        &outbound,
                        tasks.responses_ws_pool.clone(),
                        admission,
                    )),
                )),
            );
            // A slow output consumer must not stop the transport reader from
            // processing ACK/cancel. The existing bounded input mailbox rejects
            // overflow; this task reports the failure without blocking that reader.
            let guarded = tokio::select! {
                biased;
                _ = overflow.changed() => Ok(Err(platform_execution_failure(
                    "supplier_duplex_input", "duplex_input_backpressure",
                    "The duplex input queue is full; reconnect after the receiver catches up.",
                ))),
                result = execution => result,
            };
            let error = match guarded {
                Ok(Ok(())) => return,
                Ok(Err(error)) => error,
                Err(recovered) => platform_execution_failure(
                    "supplier_duplex_execute",
                    "supplier_runtime_panic",
                    recovered.message,
                ),
            };
            let evidence = execution_evidence_for_error(&error);
            log::warn!(
                "[const-api][supplier] duplex session failed request_id={} channel_id={} source_driver={:?} diagnostics={}",
                panic_request_id,
                supplier.channel_id,
                supplier.source_driver,
                serde_json::json!(evidence.diagnostics),
            );
            let mut payload = supplier_execution_error_payload(&error);
            if *overflow.borrow() {
                payload.insert("failure_scope".into(), "request".into());
            }
            if !payload.contains_key("failure_scope") {
                let scope = if matches!(
                    evidence.fault_domain_hint.as_str(),
                    "supplier_config" | "upstream_provider" | "transport"
                ) {
                    "channel"
                } else {
                    // A duplex operation can fail before any model request is
                    // sent (for example, an endpoint without Responses WS).
                    // Without channel-wide evidence, do not evict otherwise
                    // healthy HTTP/SSE routes that share the same channel.
                    "operation"
                };
                payload.insert(
                    "failure_scope".to_string(),
                    serde_json::Value::String(scope.to_string()),
                );
            }
            let response = SupplierMessage {
                output_credit: None,
                id: panic_request_id,
                kind: "duplex_error".to_string(),
                payload,
            };
            let _ = send_supplier_message(&panic_outbound, response).await;
        });
        match self.active.lock() {
            Ok(mut active) => {
                if active.contains_key(&request_id) {
                    task.abort();
                    return;
                }
                active.insert(request_id.clone(), (generation, task.abort_handle()));
            }
            Err(_) => {
                task.abort();
                return;
            }
        }
        match self.duplex_commands.lock() {
            Ok(mut commands) => {
                commands.insert(
                    request_id.clone(),
                    SupplierDuplexCommands {
                        channel_id,
                        sender: commands_tx,
                        accepting,
                        input_overflow,
                    },
                );
            }
            Err(_) => {
                task.abort();
                if let Ok(mut active) = self.active.lock() {
                    active.remove(&request_id);
                }
                return;
            }
        }
        let _ = start_tx.send(());
    }

    pub(crate) fn send_duplex(&self, message: SupplierMessage) -> bool {
        let entry = self
            .duplex_commands
            .lock()
            .ok()
            .and_then(|commands| commands.get(&message.id).map(|entry| {
                (entry.sender.clone(), entry.input_overflow.clone())
            }));
        let Some((sender, overflow)) = entry else { return false };
        if *overflow.borrow() {
            // A terminal error is already being queued by the owning task.
            return true;
        }
        match sender.try_send(message) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                overflow.send_replace(true);
                true
            }
        }
    }

    fn stop_removed_duplex_channels(&self, config: &SupplierAgentConfig) {
        let commands = self
            .duplex_commands
            .lock()
            .expect("supplier duplex commands poisoned");
        for entry in commands.values() {
            if config.supplier_for_target(&entry.channel_id, "").is_none() {
                // Never re-enable an old session on a quick restart. Its current turn
                // drains; another logical session must obtain fresh admission.
                entry.accepting.send_replace(false);
            }
        }
    }

    fn should_ignore_duplicate(&self, request_id: &str) -> bool {
        if self
            .active
            .lock()
            .is_ok_and(|active| active.contains_key(request_id))
        {
            return true;
        }
        let now = Instant::now();
        self.completed.lock().is_ok_and(|mut completed| {
            completed.retain(|_, expires_at| *expires_at > now);
            completed.contains_key(request_id)
        })
    }

    pub(crate) fn cancel(&self, request_id: &str) -> bool {
        if let Ok(mut commands) = self.duplex_commands.lock() {
            commands.remove(request_id);
        }
        let handle = self
            .active
            .lock()
            .ok()
            .and_then(|mut active| active.remove(request_id));
        if let Some((_, handle)) = handle {
            handle.abort();
            true
        } else {
            false
        }
    }

    pub(crate) fn abort_all(&self) {
        let handles = self
            .active
            .lock()
            .map(|mut active| {
                active
                    .drain()
                    .map(|(_, (_, handle))| handle)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for handle in handles {
            handle.abort();
        }
        if let Ok(mut commands) = self.duplex_commands.lock() {
            commands.clear();
        }
        if let Ok(mut completed) = self.completed.lock() {
            completed.clear();
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.active
            .lock()
            .map(|active| active.len())
            .unwrap_or_default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.active.lock().expect("supplier request tasks poisoned").is_empty()
    }
}

struct SupplierRequestTaskEntryGuard {
    request_id: String,
    generation: u64,
    tasks: SupplierRequestTasks,
}

impl Drop for SupplierRequestTaskEntryGuard {
    fn drop(&mut self) {
        // Publish the completion tombstone before the request can disappear
        // from `active`, so a replay can never slip through that transition.
        if let Ok(mut completed) = self.tasks.completed.lock() {
            if let Ok(mut active) = self.tasks.active.lock() {
                if active
                    .get(&self.request_id)
                    .is_some_and(|(generation, _)| *generation == self.generation)
                {
                    if let Ok(mut commands) = self.tasks.duplex_commands.lock() {
                        commands.remove(&self.request_id);
                    }
                    completed.insert(
                        self.request_id.clone(),
                        Instant::now() + SUPPLIER_TUNNEL_RESUME_WINDOW,
                    );
                    active.remove(&self.request_id);
                }
            }
        }
    }
}

pub(crate) struct SupplierRequestTaskGuard {
    tasks: SupplierRequestTasks,
}

impl SupplierRequestTaskGuard {
    pub(crate) fn new(tasks: SupplierRequestTasks) -> Self {
        Self { tasks }
    }
}

impl Drop for SupplierRequestTaskGuard {
    fn drop(&mut self) {
        self.tasks.abort_all();
        self.tasks.responses_ws_pool.shutdown();
    }
}

pub(crate) async fn execute_supplier_request_and_report(
    client: &Client,
    supplier: &SupplierConfig,
    message: SupplierMessage,
    outbound: &SupplierOutbound,
    tasks: Option<&SupplierRequestTasks>,
) {
    let error_id = message.id.clone();
    if let Err(err) = handle_supplier_request(client, supplier, message, outbound, tasks).await {
        let payload = supplier_execution_error_payload(&err);
        if let Some(diagnostics) = payload
            .get(EXECUTION_EVIDENCE_FIELD)
            .and_then(|evidence| evidence.get("diagnostics"))
        {
            log::warn!(
                "[const-api][supplier] execution_failed request_id={} diagnostics={}",
                error_id,
                diagnostics
            );
        }
        let response = SupplierMessage {
            output_credit: None,
            id: error_id,
            kind: "error".to_string(),
            payload,
        };
        let _ = send_supplier_message(outbound, response).await;
    }
}

fn supplier_execution_error_payload(
    error: &anyhow::Error,
) -> serde_json::Map<String, serde_json::Value> {
    // OAuth refresh happens before the inference request is sent. Preserve its
    // typed status so the server can fail over and mark an expired credential,
    // instead of turning a 401 invalid_grant into a generic 502 executor fault.
    if let Some(oauth) = oauth_wire_error_from_anyhow(error) {
        return subscription_wire_error_response(oauth.status, oauth.error_type, &oauth.message);
    }
    if let Some(mut payload) = crate::proxy::responses_websocket_connect_error_payload(error) {
        // The shared executor also serves HTTP bridges. Keep its ordinary
        // response envelope in addition to the native WS error frame.
        let data = payload.get("data").and_then(serde_json::Value::as_str).unwrap_or_default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::CONTENT_TYPE, reqwest::header::HeaderValue::from_static("application/json"));
        if let Ok(wire) = crate::surface_wire::http_response_payload(502, &headers, data.as_bytes()) {
            payload.extend(wire);
        }
        return payload;
    }
    let evidence = execution_evidence_for_error(error);
    if evidence.error_code == "concurrency_full" && !evidence.upstream_attempted {
        return subscription_structured_error_response(
            429,
            "concurrency_full",
            "channel concurrency limit reached locally",
            1,
            now_unix() + 1,
        );
    }
    let diagnostic_text = evidence.diagnostics.as_ref()
        .map(|diagnostics| {
            let reset = diagnostics.http2_peer_reset_code
                .map(|code| format!(", http2_peer_reset={:?} ({code})", h2::Reason::from(code)))
                .unwrap_or_default();
            format!(
                "supplier execution failed: class={}, phase={}, causes={}, os_error={:?}{reset}, diagnostic={}",
                diagnostics.error_class, diagnostics.phase, diagnostics.cause_codes.join(","),
                diagnostics.os_error, diagnostics.chain_fingerprint,
            )
        })
        .unwrap_or_default();
    let error_text = if evidence
        .diagnostics
        .as_ref()
        .is_some_and(|diagnostics| diagnostics.error_class != "unknown")
    {
        diagnostic_text.clone()
    } else {
        error.to_string()
    };
    let transport_interruption = matches!(evidence.error_code.as_str(), "ambiguous_transport" | "upstream_stream_read_failed");
    let before_dispatch = execution_failure_before_dispatch(&evidence);
    let structured = if before_dispatch && evidence.fault_domain_hint == "capability" {
        error.chain().find_map(|cause| structured_capability_mismatch(&cause.to_string()))
    } else {
        None
    };
    let context = crate::channel_executor::context_rejection(error);
    let (status, body) = if let Some((_, body)) = &context {
        (400, body.to_string())
    } else if transport_interruption {
        let message = if evidence.error_code == "ambiguous_transport" {
            format!("upstream request outcome is unknown; automatic replay was refused; {diagnostic_text}")
        } else {
            format!("upstream response body was interrupted; {diagnostic_text}")
        };
        (
            502,
            serde_json::json!({
                "error_kind": evidence.error_code,
                "safe_to_retry_other_channel": false,
                "safe_to_retry_same_channel": false,
                "error": {
                    "message": message,
                    "type": evidence.error_code,
                    "code": evidence.error_code,
                }
            })
            .to_string(),
        )
    } else if let Some(value) = structured.as_ref() {
        (422, serde_json::Value::Object(value.clone()).to_string())
    } else {
        let error_code = if evidence.error_code.trim().is_empty() {
            supplier_execution_error_code(&error_text)
        } else {
            evidence.error_code.as_str()
        };
        (
            502,
            serde_json::json!({
                "error_kind": "supplier_execution_error",
                "error": {
                    "message": error_text,
                    "type": "supplier_execution_error",
                    "code": error_code,
                }
            })
            .to_string(),
        )
    };
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some((code, _)) = context {
        headers.insert("x-const-error-code", reqwest::header::HeaderValue::from_static(code));
    }
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    let mut payload = crate::surface_wire::http_response_payload(status, &headers, body.as_bytes())
        .unwrap_or_default();
    payload.insert(
        "error_kind".to_string(),
        serde_json::Value::String(
            if context.is_some() {
                "request_error"
            } else if transport_interruption {
                &evidence.error_code
            } else {
                "supplier_execution_error"
            }
            .to_string(),
        ),
    );
    payload.insert(
        "code".to_string(),
        serde_json::Value::String(evidence.error_code.clone()),
    );
    attach_execution_evidence(&mut payload, &evidence);
    if let Some((code, _)) = context {
        payload.insert("error_code".into(), code.into());
        payload.insert("failure_scope".into(), "request".into());
    }
    if transport_interruption || evidence.response_started || evidence.usable_output_produced {
        payload.insert("safe_to_retry_other_channel".to_string(), false.into());
        payload.insert("safe_to_retry_same_channel".to_string(), false.into());
    } else if before_dispatch {
        // Keep rolling upgrades safe: current servers adjudicate the structured
        // evidence, while older servers understand this conservative top-level
        // hint. It is only emitted when the provider was definitely untouched.
        payload.insert("safe_to_retry_other_channel".to_string(), true.into());
        payload.insert("safe_to_retry_same_channel".to_string(), false.into());
    }
    if let Some(value) = structured {
        for key in [
            "error",
            "error_kind",
            "issue_code",
            "feature",
            "protocol",
            "target_protocol",
            "model",
        ] {
            if let Some(field) = value.get(key) {
                payload.insert(key.to_string(), field.clone());
            }
        }
    }
    if let Some(fault) = ImprovementFault::execution_error(&error_text) {
        attach_improvement_faults(&mut payload, &[fault]);
    }
    payload
}

pub(crate) fn structured_capability_mismatch(
    error_text: &str,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let value = serde_json::from_str::<serde_json::Value>(error_text).ok()?;
    let object = value.as_object()?;
    if !matches!(
        object.get("error_kind").and_then(serde_json::Value::as_str),
        Some("capability_mismatch" | "conversation_state_incompatible")
    ) || object
        .get("safe_to_retry_other_channel")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return None;
    }
    Some(object.clone())
}

fn supplier_execution_error_code(error_text: &str) -> &'static str {
    let normalized = error_text.to_ascii_lowercase();
    if normalized.contains("surface wire")
        || (normalized.contains("unknown variant") && normalized.contains("expected one of"))
    {
        return "invalid_surface_wire";
    }
    if normalized.contains("timeout") || normalized.contains("timed out") {
        return "upstream_timeout";
    }
    if normalized.contains("supplier transport closed") {
        return "supplier_transport_closed";
    }
    "supplier_execution_failed"
}

#[cfg(test)]
mod request_task_tests {
    use super::*;
    use crate::surface::{ApiOperation, ApiSurface};
    use crate::surface_wire::{SurfaceEnvelope, WireBody};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static RETAINED_SUBSCRIPTION_E2E_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();

    #[tokio::test]
    async fn active_and_recently_completed_request_ids_are_not_reexecuted() {
        let tasks = SupplierRequestTasks::default();
        let pending = tokio::spawn(std::future::pending::<()>());
        tasks
            .active
            .lock()
            .unwrap()
            .insert("same-request".to_string(), (1, pending.abort_handle()));
        assert!(tasks.should_ignore_duplicate("same-request"));
        tasks.active.lock().unwrap().clear();
        pending.abort();

        tasks.completed.lock().unwrap().insert(
            "same-request".to_string(),
            Instant::now() + SUPPLIER_TUNNEL_RESUME_WINDOW,
        );
        assert!(tasks.should_ignore_duplicate("same-request"));
        assert!(!tasks.should_ignore_duplicate("different-request"));
    }

    #[test]
    fn supplier_execution_errors_have_stable_safe_codes() {
        assert_eq!(
            supplier_execution_error_code(
                "unknown variant `openai`, expected one of `open_ai`, `anthropic`, `gemini`"
            ),
            "invalid_surface_wire"
        );
        assert_eq!(
            supplier_execution_error_code("upstream stream inactivity timeout"),
            "upstream_timeout"
        );
        assert_eq!(
            supplier_execution_error_code("supplier transport closed"),
            "supplier_transport_closed"
        );
    }

    #[test]
    fn expired_subscription_refresh_is_not_hidden_as_a_502_executor_error() {
        let error = anyhow::Error::new(SubscriptionOAuthError::from_response(
            "claude",
            400,
            &serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Refresh token expired"
            }),
        ));
        let payload = supplier_execution_error_payload(&error);
        let wire = SurfaceEnvelope::from_payload(&payload).expect("OAuth error wire");
        let body: serde_json::Value =
            serde_json::from_str(wire.body.utf8().expect("OAuth error body"))
                .expect("OAuth error JSON");

        assert_eq!(wire.status, Some(401));
        assert_eq!(payload["error_kind"], "auth_error");
        assert_eq!(payload["safe_to_retry_other_channel"], true);
        assert_eq!(payload["safe_to_retry_same_channel"], false);
        assert_eq!(body["error"]["type"], "subscription_credential_expired");
    }

    #[test]
    fn subscription_adapter_rejection_can_reroute_before_dispatch() {
        for message in [
            "Cursor account catalog has no matching model/reasoning route for claude-sonnet-5",
            "Kiro cannot execute hosted/provider tools",
        ] {
            let payload = supplier_execution_error_payload(&request_conversion_failure(format!("capability_mismatch: {message}")));
            let wire = crate::surface_wire::SurfaceEnvelope::from_payload(&payload).unwrap();
            assert_eq!(wire.status, Some(422));
            assert_eq!(payload["error_kind"], "capability_mismatch");
            assert_eq!(payload["error"], message);
            assert_eq!(payload["safe_to_retry_other_channel"], true);
            assert_eq!(payload["safe_to_retry_same_channel"], false);
            assert_eq!(payload[EXECUTION_EVIDENCE_FIELD]["upstream_attempted"], false);
            assert!(failure_payload_skips_attempt_budget(&payload));
        }
    }

    #[test]
    fn route_mismatches_survive_supplier_error_reporting() {
        for (error_kind, issue_code, feature) in [
            (
                "capability_mismatch",
                "unsupported_required_feature",
                "video",
            ),
            (
                "conversation_state_incompatible",
                "conversation_state_incompatible",
                "protocol_continuation",
            ),
        ] {
            let error_text = format!("{issue_code}: route cannot preserve the request");
            let error = serde_json::json!({
                "error": error_text,
                "error_kind": error_kind,
                "issue_code": issue_code,
                "feature": feature,
                "protocol": "gemini_native",
                "target_protocol": "openai_chat",
                "model": "code-cheap",
                "safe_to_retry_other_channel": true
            })
            .to_string();

            for failure in [anyhow!(error.clone()), request_conversion_failure(&error)] {
                let payload = supplier_execution_error_payload(&failure);
                let wire = SurfaceEnvelope::from_payload(&payload).expect("route mismatch wire");
                let body: serde_json::Value =
                    serde_json::from_str(wire.body.utf8().expect("route mismatch body"))
                        .expect("route mismatch json");

                assert_eq!(wire.status, Some(422));
                assert_eq!(payload["error_kind"], error_kind);
                assert_eq!(payload["error"], error_text);
                assert_eq!(payload["feature"], feature);
                assert_eq!(payload["safe_to_retry_other_channel"], true);
                assert_eq!(body["error_kind"], error_kind);
                assert_eq!(body["issue_code"], issue_code);
                let evidence = &payload[EXECUTION_EVIDENCE_FIELD];
                assert_eq!(evidence["error_code"], issue_code);
                assert_eq!(evidence["fault_domain_hint"], "capability");
                assert_eq!(evidence["upstream_attempted"], false);
                assert!(failure_payload_skips_attempt_budget(&payload));
            }
        }
    }

    #[test]
    fn execution_failure_payload_exposes_versioned_accounting_evidence() {
        let error = response_conversion_failure(false, false, "invalid provider response");
        let payload = supplier_execution_error_payload(&error);
        let evidence = &payload[EXECUTION_EVIDENCE_FIELD];

        assert_eq!(payload["error_kind"], "supplier_execution_error");
        assert_eq!(payload["code"], "response_conversion_failed");
        assert_eq!(evidence["version"], 1);
        assert_eq!(evidence["stage"], "response_protocol_convert");
        assert_eq!(evidence["recommendation"]["consumer_charge"], "deny");
        assert_eq!(evidence["recommendation"]["supplier_settlement"], "review");
        assert_eq!(evidence["recommendation"]["supplier_penalty"], "review");
    }

    #[test]
    fn pre_upstream_surface_rejection_is_retryable_for_old_and_new_servers() {
        let error = crate::channel_executor::surface_operation_not_supported_error(
            "channel does not implement this resource family",
        );
        let payload = supplier_execution_error_payload(&error);
        let evidence = &payload[EXECUTION_EVIDENCE_FIELD];

        assert_eq!(payload["safe_to_retry_other_channel"], true);
        assert_eq!(payload["safe_to_retry_same_channel"], false);
        assert_eq!(evidence["upstream_attempted"], false);
        assert_eq!(evidence["recommendation"]["retry"], "other_channel");
        assert_eq!(evidence["recommendation"]["supplier_penalty"], "ineligible");
    }

    #[test]
    fn ambiguous_transport_payload_forbids_every_automatic_replay() {
        let error = crate::channel_executor::ambiguous_transport_error("outcome unknown");
        let payload = supplier_execution_error_payload(&error);
        let wire = SurfaceEnvelope::from_payload(&payload).expect("ambiguous transport wire");
        let body: serde_json::Value =
            serde_json::from_str(wire.body.utf8().expect("ambiguous transport body"))
                .expect("ambiguous transport json");
        let evidence = &payload[EXECUTION_EVIDENCE_FIELD];

        assert_eq!(wire.status, Some(502));
        assert_eq!(payload["error_kind"], "ambiguous_transport");
        assert_eq!(payload["code"], "ambiguous_transport");
        assert_eq!(payload["safe_to_retry_other_channel"], false);
        assert_eq!(payload["safe_to_retry_same_channel"], false);
        assert_eq!(body["error_kind"], "ambiguous_transport");
        assert_eq!(body["safe_to_retry_other_channel"], false);
        assert_eq!(evidence["stage"], "upstream_transport");
        assert_eq!(evidence["recommendation"]["supplier_settlement"], "review");
        assert_eq!(evidence["recommendation"]["supplier_penalty"], "ineligible");
        assert_eq!(evidence["recommendation"]["retry"], "none");
    }

    #[test]
    fn capability_context_cannot_override_execution_evidence() {
        let mismatch = serde_json::json!({
            "error_kind": "capability_mismatch",
            "safe_to_retry_other_channel": true,
        });
        for (error, expected_kind, replay_hint) in [
            (crate::channel_executor::ambiguous_transport_error("outcome unknown"), "ambiguous_transport", Some(false)),
            (response_conversion_failure(true, true, "output already started"), "supplier_execution_error", Some(false)),
            (response_conversion_failure(false, false, "unusable response"), "supplier_execution_error", None),
        ] {
            let payload = supplier_execution_error_payload(&error.context(mismatch.to_string()));
            let wire = SurfaceEnvelope::from_payload(&payload).unwrap();
            assert_eq!(wire.status, Some(502));
            assert_eq!(payload["error_kind"], expected_kind);
            assert_eq!(payload.get("safe_to_retry_other_channel").and_then(serde_json::Value::as_bool), replay_hint);
            assert!(!failure_payload_skips_attempt_budget(&payload));
        }
    }

    fn request_message(id: &str, raw_query: &str, stream: bool) -> SupplierMessage {
        let body = format!(r#"{{"model":"code-cheap","messages":[],"stream":{stream}}}"#);
        let wire = SurfaceEnvelope {
            surface: Some(ApiSurface::OpenAi),
            operation: Some(ApiOperation::ChatCompletions),
            protocol: Some("openai_chat".to_string()),
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            raw_query: raw_query.to_string(),
            has_query: !raw_query.is_empty(),
            body: WireBody::from_bytes(body.as_bytes()),
            stream: Some(stream),
            ..SurfaceEnvelope::default()
        };
        SupplierMessage {
            output_credit: None,
            id: id.to_string(),
            kind: "http_request".to_string(),
            payload: crate::surface_wire::wire_payload(wire).expect("wire payload"),
        }
    }

    fn cancel_message(id: &str) -> String {
        serde_json::to_string(&SupplierMessage {
            output_credit: None,
            id: id.to_string(),
            kind: "request_cancel".to_string(),
            payload: serde_json::Map::new(),
        })
        .expect("cancel json")
    }

    async fn wait_for_task_count(tasks: &SupplierRequestTasks, expected: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tasks.len() == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("request task count timeout");
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut expected_len = None;
        loop {
            let mut chunk = [0_u8; 1024];
            let read = stream.read(&mut chunk).await.expect("read request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if expected_len.is_none() {
                if let Some(header_end) =
                    request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    let content_length = String::from_utf8_lossy(&request[..header_end])
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_len = Some(header_end + 4 + content_length);
                }
            }
            if expected_len.is_some_and(|expected| request.len() >= expected) {
                break;
            }
        }
        request
    }

    fn supplier_for(address: std::net::SocketAddr) -> SupplierConfig {
        let mut supplier = default_supplier_config();
        supplier.api_format = "openai_chat".to_string();
        supplier.upstream_base_url = format!("http://{address}");
        supplier.surface_bindings = crate::source_driver_surface_bindings(
            crate::source_driver::SourceDriverId::CustomEndpoint,
            &supplier.upstream_base_url,
        );
        supplier.public_model = "code-cheap".to_string();
        supplier.upstream_model = "code-cheap".to_string();
        supplier
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn platform_subscription_images_preserve_media_and_report_usage() {
        let _guard = RETAINED_SUBSCRIPTION_E2E_LOCK
            .get_or_init(|| StdMutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (provider, streaming, edit, api) in [
            ("openai", false, false, false),
            ("openai", false, true, false),
            ("openai", true, true, true),
            ("antigravity", false, false, false),
            ("antigravity", true, false, false),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let model = if provider == "openai" {
                "gpt-image-2"
            } else {
                "gemini-3-pro-image"
            };
            // The streaming image and its usage share an event larger than
            // the generic usage-line reader's 1 MiB budget.
            let image = if streaming {
                "AAAA".repeat(512 * 1024)
            } else {
                "AA==".into()
            };
            let response_body = if provider == "openai" && streaming {
                serde_json::json!({"type":"image_edit.completed","b64_json":image,
                    "usage":{"input_tokens":15,"output_tokens":20,"input_tokens_details":{"image_tokens":5}},
                    "future_image_field":{"keep":true}})
            } else if provider == "openai" {
                serde_json::json!({"created":1,"data":[{"b64_json":"AA==","generation_id":"image-1"}],
                    "usage":{"input_tokens":15,"output_tokens":20,"input_tokens_details":{"image_tokens":5},
                    "output_tokens_details":{"image_tokens":20}},"future_image_field":{"keep":true}})
            } else {
                serde_json::json!({"response":{"candidates":[{"content":{"role":"model","parts":[
                    {"inlineData":{"mimeType":"image/png","data":image},"thoughtSignature":"opaque-signature"}]} ,"finishReason":"STOP"}],
                    "usageMetadata":{"promptTokenCount":15,"candidatesTokenCount":20,
                        "promptTokensDetails":[{"modality":"IMAGE","tokenCount":5},{"modality":"TEXT","tokenCount":10}],
                        "candidatesTokensDetails":[{"modality":"IMAGE","tokenCount":20}]},
                    "future_image_field":{"keep":true}}})
            };
            let expected = response_body
                .get("response")
                .unwrap_or(&response_body)
                .clone();
            let upstream = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                let body = if streaming {
                    format!("data: {response_body}\n\ndata: [DONE]\n\n")
                } else {
                    response_body.to_string()
                };
                let content_type = if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nSet-Cookie: private=1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                for chunk in body.as_bytes().chunks(64 * 1024) {
                    socket.write_all(chunk).await.unwrap();
                }
                request
            });
            let credentials = tempfile::tempdir().unwrap();
            let credential = credentials.path().join("account.json");
            fs::write(
                &credential,
                serde_json::json!({"access_token":"fixture-token","project_id":"fixture-project",
                "account_id":"supplier-account","expired":now_unix()+3600})
                .to_string(),
            )
            .unwrap();
            let mut config =
                retained_subscription_supplier(provider, credential.to_string_lossy().to_string());
            config.kind = "subscription_adapter".into();
            if api {
                let channel = crate::coding_gateway::tests::channel(
                    crate::source_driver::SourceDriverId::OpenAiApi, &format!("http://{address}/v1"));
                config = supplier_from_channel_unfiltered(&channel);
            }
            config.models = vec![model.into()];
            config.upstream_model = model.into();
            let (path, surface, operation, protocol, body) = if provider == "openai" {
                (
                    if edit { "/v1/images/edits" } else { "/v1/images/generations" }.to_string(),
                    ApiSurface::OpenAi,
                    if edit { ApiOperation::ImagesEdits } else { ApiOperation::ImagesGenerations },
                    None,
                    serde_json::json!({"model":model,"prompt":"one dot","size":"1024x1024","stream":streaming,
                        "images":[{"image_url":"data:image/png;base64,AA=="}],"future_image_option":true}),
                )
            } else {
                let action = if streaming {
                    "streamGenerateContent"
                } else {
                    "generateContent"
                };
                let operation = if streaming {
                    ApiOperation::StreamGenerateContent
                } else {
                    ApiOperation::GenerateContent
                };
                (
                    format!("/v1beta/models/retired-image-alias:{action}"),
                    ApiSurface::Gemini,
                    operation,
                    Some("gemini_native".into()),
                    serde_json::json!({"contents":[{"role":"user","parts":[{"text":"one dot"}]}],
                        "generationConfig":{"responseModalities":["IMAGE"],"imageConfig":{"imageSize":"1K"}}}),
                )
            };
            let wire = SurfaceEnvelope {
                surface: Some(surface),
                operation: Some(operation),
                protocol,
                method: "POST".into(),
                path,
                body: WireBody::from_bytes(body.to_string().as_bytes()),
                stream: Some(streaming),
                selected_upstream_model: Some(model.into()),
                ..Default::default()
            };
            let request = SupplierMessage {
                output_credit: None,
                id: format!("{provider}-image-{streaming}"),
                kind: "http_request".into(),
                payload: crate::surface_wire::wire_payload(wire).unwrap(),
            };
            set_retained_subscription_upstream_override(
                provider,
                Some(&format!("http://{address}/responses")),
            );
            let (outbound, mut inbound) = mpsc::channel(4);
            let tasks = SupplierRequestTasks::default();
            handle_supplier_inbound_text_with_tasks(
                &Client::new().into(),
                &SupplierAgentConfig::single(config),
                &outbound,
                &outbound,
                Some(&tasks),
                &serde_json::to_string(&request).unwrap(),
            )
            .await;
            let mut output = Vec::new();
            let mut saw_start = false;
            let usage = loop {
                let response = tokio::time::timeout(Duration::from_secs(10), inbound.recv())
                    .await
                    .unwrap()
                    .unwrap();
                match response.kind.as_str() {
                    "http_response" | "stream_start" => {
                        let response_wire = SurfaceEnvelope::from_payload(&response.payload).unwrap();
                        assert_eq!(
                            response_wire.status,
                            Some(200),
                            "{provider}: {:?}",
                            response.payload
                        );
                        assert_eq!(
                            response_wire
                                .header_map()
                                .unwrap()
                                .contains_key("set-cookie"),
                            api,
                            "subscription cookies are private; native API headers are preserved"
                        );
                        assert!(!saw_start);
                        saw_start = true;
                        if response.kind == "http_response" {
                            assert!(!streaming);
                            output.extend_from_slice(&response_wire.body.decode().unwrap());
                            break response.payload["upstream_usage"].clone();
                        }
                        assert!(streaming);
                    }
                    "stream_chunk" => {
                        let response_wire = SurfaceEnvelope::from_payload(&response.payload).unwrap();
                        assert!(saw_start && streaming);
                        output.extend_from_slice(&response_wire.body.decode().unwrap());
                    }
                    "stream_end" => {
                        assert!(saw_start && streaming);
                        break response.payload["upstream_usage"].clone();
                    }
                    other => panic!("unexpected image response: {provider} streaming={streaming} edit={edit} {other} {:?}", response.payload),
                }
            };
            wait_for_task_count(&tasks, 0).await;
            set_retained_subscription_upstream_override(provider, None);
            let output = String::from_utf8(output).unwrap();
            let actual: serde_json::Value = if streaming {
                output
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .find_map(|data| serde_json::from_str(data).ok())
                    .expect("native image event")
            } else {
                serde_json::from_str(&output).unwrap()
            };
            assert_eq!(actual["future_image_field"], expected["future_image_field"]);
            if provider == "openai" {
                if streaming { assert_eq!(actual["b64_json"], expected["b64_json"]); }
                else { assert_eq!(actual["data"], expected["data"]); }
            } else {
                assert!(
                    actual["candidates"] == expected["candidates"],
                    "native image data/signature changed"
                );
            }
            assert_eq!(usage["input_tokens"], 15);
            assert_eq!(usage["output_tokens"], 20);
            for (kind, quantity) in [("image_input_tokens", 5), ("image_output_tokens", 20)] {
                assert!(
                    usage["usage_meters"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["meter_kind"] == kind && m["quantity"] == quantity),
                    "{provider}: {usage}"
                );
            }
            let sent = upstream.await.unwrap();
            let split = sent.windows(4).position(|p| p == b"\r\n\r\n").unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&sent[split + 4..]).unwrap();
            if provider == "openai" {
                let expected_path: &[u8] = if api { b"POST /v1/images/edits " }
                    else if edit { b"POST /images/edits " } else { b"POST /images/generations " };
                assert!(sent.starts_with(expected_path));
                assert_eq!(payload, body);
            } else {
                assert_eq!(payload["model"], model);
                assert_eq!(
                    payload["request"]["generationConfig"]["imageConfig"],
                    body["generationConfig"]["imageConfig"]
                );
                assert_eq!(
                    payload["request"]["generationConfig"]["responseModalities"],
                    body["generationConfig"]["responseModalities"]
                );
            }
        }
    }

    fn retained_subscription_supplier(provider: &str, credential_ref: String) -> SupplierConfig {
        let mut supplier = default_supplier_config();
        supplier.enabled = true;
        let source_driver = match provider {
            "openai" => crate::source_driver::SourceDriverId::OpenAiSubscription,
            "claude" => crate::source_driver::SourceDriverId::ClaudeSubscription,
            "antigravity" => crate::source_driver::SourceDriverId::GeminiSubscription,
            "grok" => crate::source_driver::SourceDriverId::GrokSubscription,
            other => panic!("unsupported retained subscription provider: {other}"),
        };
        let contract = crate::channel_v2_contract_for_source(source_driver);
        supplier.source_driver = source_driver;
        supplier.executor = contract.executor;
        supplier.default_target = contract.default_target;
        supplier.discovery = contract.discovery;
        supplier.surface_bindings = crate::source_driver_surface_bindings(source_driver, "");
        supplier.kind = "custom_endpoint".to_string();
        supplier.api_format = "openai_chat".to_string();
        supplier.upstream_base_url = "https://legacy-conflict.invalid/v1".to_string();
        supplier.upstream_model = match provider {
            "antigravity" => "gemini-2.0-flash".to_string(),
            "grok" => "grok-4.5".to_string(),
            _ => "gpt-5-codex".to_string(),
        };
        supplier.models = vec![supplier.upstream_model.clone()];
        supplier.credential_ref = credential_ref.clone();
        supplier.subscription = SubscriptionAdapterConfig {
            platform: match provider {
                "openai" => "gemini",
                "claude" => "openai",
                "antigravity" => "claude",
                "grok" => "antigravity",
                _ => unreachable!(),
            }
            .to_string(),
            credential_ref,
            audit_enabled: false,
            ..default_subscription_adapter_config()
        };
        supplier
    }

    fn retained_subscription_request(
        id: &str,
        surface: ApiSurface,
        operation: ApiOperation,
        protocol: &str,
        path: &str,
        body: &str,
    ) -> SupplierMessage {
        let wire = SurfaceEnvelope {
            surface: Some(surface),
            operation: Some(operation),
            protocol: Some(protocol.to_string()),
            method: "POST".to_string(),
            path: path.to_string(),
            body: WireBody::from_bytes(body.as_bytes()),
            stream: Some(false),
            ..SurfaceEnvelope::default()
        };
        SupplierMessage {
            output_credit: None,
            id: id.to_string(),
            kind: "http_request".to_string(),
            payload: crate::surface_wire::wire_payload(wire).expect("wire request"),
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // Serializes a test-only process-wide upstream fixture.
    async fn typed_retained_subscription_transport_ignores_legacy_conflicts_for_all_providers() {
        let _guard = RETAINED_SUBSCRIPTION_E2E_LOCK
            .get_or_init(|| StdMutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind subscription upstream");
        let address = listener.local_addr().expect("subscription address");
        let response_body = br#"{"error":{"message":"retained subscription unavailable"}}"#;
        let upstream = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.expect("accept subscription");
                let _ = read_http_request(&mut stream).await;
                let headers = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nX-Repeated: first\r\nX-Repeated: second\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response_body.len()
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(response_body).await.unwrap();
            }
        });
        let endpoint = format!("http://{address}/subscription");
        for provider in ["openai", "claude", "antigravity", "grok"] {
            set_retained_subscription_upstream_override(provider, Some(&endpoint));
        }
        let credentials = tempfile::tempdir().expect("credential dir");
        let cases = [
            (
                "openai",
                ApiSurface::OpenAi,
                ApiOperation::Responses,
                "openai_responses",
                "/v1/responses",
                r#"{"model":"gpt-5-codex","input":"hi","stream":false}"#,
            ),
            (
                "claude",
                ApiSurface::Anthropic,
                ApiOperation::Messages,
                "anthropic_messages",
                "/v1/messages",
                r#"{"model":"gpt-5-codex","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}"#,
            ),
            (
                "antigravity",
                ApiSurface::Gemini,
                ApiOperation::GenerateContent,
                "gemini_native",
                "/v1beta/models/gemini-2.0-flash:generateContent",
                r#"{"contents":[{"parts":[{"text":"hi"}]}]}"#,
            ),
            (
                "grok",
                ApiSurface::OpenAi,
                ApiOperation::Responses,
                "openai_responses",
                "/v1/responses",
                r#"{"model":"grok-4.5","input":"hi","stream":false}"#,
            ),
        ];
        for (provider, surface, operation, protocol, path, body) in cases {
            let credential = credentials.path().join(format!("{provider}.json"));
            fs::write(
                &credential,
                serde_json::to_vec(&serde_json::json!({
                    "access_token": format!("{provider}-token"),
                    "refresh_token": format!("{provider}-refresh"),
                    "project_id": "test-project",
                    "expired": now_unix() + 3600,
                }))
                .unwrap(),
            )
            .unwrap();
            let agent = SupplierAgentConfig::single(retained_subscription_supplier(
                provider,
                credential.to_string_lossy().to_string(),
            ));
            let request =
                retained_subscription_request(provider, surface, operation, protocol, path, body);
            let (outbound, mut inbound) = mpsc::channel(4);
            handle_supplier_inbound_text(
                &Client::new(),
                &agent,
                &outbound,
                &serde_json::to_string(&request).unwrap(),
            )
            .await;
            let response = inbound.recv().await.expect("subscription response");
            assert_eq!(response.kind, "http_response", "provider={provider}");
            for legacy in ["status", "headers", "body", "start", "chunk"] {
                assert!(
                    !response.payload.contains_key(legacy),
                    "provider={provider} leaked {legacy}"
                );
            }
            let wire = SurfaceEnvelope::from_payload(&response.payload).expect("response wire");
            let headers = wire.header_map().expect("response headers");
            assert_eq!(
                wire.status,
                Some(503),
                "provider={provider} body={}",
                String::from_utf8_lossy(&wire.body.decode().unwrap())
            );
            assert_eq!(
                wire.body.decode().unwrap(),
                response_body,
                "provider={provider}"
            );
            assert!(!headers.contains_key("set-cookie"), "provider={provider}");
            assert_eq!(
                headers
                    .get_all("x-repeated")
                    .iter()
                    .map(|value| value.to_str().unwrap())
                    .collect::<Vec<_>>(),
                ["first", "second"],
                "provider={provider}"
            );
            assert_eq!(
                headers.get("content-length").unwrap().to_str().unwrap(),
                response_body.len().to_string(),
                "provider={provider}"
            );
        }
        for provider in ["openai", "claude", "antigravity", "grok"] {
            set_retained_subscription_upstream_override(provider, None);
        }
        upstream.await.expect("subscription upstream");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_remain_concurrent_and_cancel_removes_pending_task() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let slow_entered = Arc::new(Notify::new());
        let release_slow = Arc::new(Notify::new());
        let server = {
            let slow_entered = slow_entered.clone();
            let release_slow = release_slow.clone();
            tokio::spawn(async move {
                let mut handlers = Vec::new();
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().await.expect("accept request");
                    let slow_entered = slow_entered.clone();
                    let release_slow = release_slow.clone();
                    handlers.push(tokio::spawn(async move {
                        let request = read_http_request(&mut stream).await;
                        if request.starts_with(b"POST /v1/chat/completions?slow=1 ") {
                            slow_entered.notify_one();
                            release_slow.notified().await;
                            return;
                        }
                        let body = br#"{"id":"fast","choices":[]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        stream.write_all(response.as_bytes()).await.expect("write headers");
                        stream.write_all(body).await.expect("write body");
                    }));
                }
                for handler in handlers {
                    let _ = handler.await;
                }
            })
        };
        let agent = SupplierAgentConfig::single(supplier_for(address));
        let tasks = SupplierRequestTasks::default();
        let (outbound, mut outbound_rx) = mpsc::channel(8);

        let slow = serde_json::to_string(&request_message("slow", "slow=1", false)).unwrap();
        handle_supplier_inbound_text_with_tasks(
            &Client::new().into(),
            &agent,
            &outbound,
            &outbound,
            Some(&tasks),
            &slow,
        )
        .await;
        slow_entered.notified().await;
        wait_for_task_count(&tasks, 1).await;

        let fast = serde_json::to_string(&request_message("fast", "fast=1", false)).unwrap();
        handle_supplier_inbound_text_with_tasks(
            &Client::new().into(),
            &agent,
            &outbound,
            &outbound,
            Some(&tasks),
            &fast,
        )
        .await;
        let response = tokio::time::timeout(Duration::from_secs(2), outbound_rx.recv())
            .await
            .expect("fast response timeout")
            .expect("fast response");
        assert_eq!(response.id, "fast");
        assert_eq!(
            response.kind, "http_response",
            "fast response payload: {:?}",
            response.payload
        );
        wait_for_task_count(&tasks, 1).await;

        handle_supplier_inbound_text_with_tasks(
            &Client::new().into(),
            &agent,
            &outbound,
            &outbound,
            Some(&tasks),
            &cancel_message("slow"),
        )
        .await;
        wait_for_task_count(&tasks, 0).await;
        release_slow.notify_one();
        server.await.expect("upstream server");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), outbound_rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_after_first_chunk_aborts_remaining_stream() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind upstream");
        let address = listener.local_addr().expect("upstream address");
        let release = Arc::new(Notify::new());
        let server = {
            let release = release.clone();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept request");
                let _ = read_http_request(&mut stream).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await
                    .expect("write stream headers");
                let first = b"data: first\n\n";
                stream
                    .write_all(format!("{:x}\r\n", first.len()).as_bytes())
                    .await
                    .unwrap();
                stream.write_all(first).await.unwrap();
                stream.write_all(b"\r\n").await.unwrap();
                stream.flush().await.unwrap();
                release.notified().await;
                let _ = stream.write_all(b"0\r\n\r\n").await;
            })
        };
        let agent = SupplierAgentConfig::single(supplier_for(address));
        let tasks = SupplierRequestTasks::default();
        let (outbound, mut outbound_rx) = mpsc::channel(8);
        let request = serde_json::to_string(&request_message("stream", "", true)).unwrap();
        handle_supplier_inbound_text_with_tasks(
            &Client::new().into(),
            &agent,
            &outbound,
            &outbound,
            Some(&tasks),
            &request,
        )
        .await;
        let start = tokio::time::timeout(Duration::from_secs(2), outbound_rx.recv())
            .await
            .expect("stream start timeout")
            .expect("stream start");
        let chunk = tokio::time::timeout(Duration::from_secs(2), outbound_rx.recv())
            .await
            .expect("stream chunk timeout")
            .expect("stream chunk");
        assert_eq!(start.kind, "stream_start");
        assert_eq!(chunk.kind, "stream_chunk");

        handle_supplier_inbound_text_with_tasks(
            &Client::new().into(),
            &agent,
            &outbound,
            &outbound,
            Some(&tasks),
            &cancel_message("stream"),
        )
        .await;
        wait_for_task_count(&tasks, 0).await;
        release.notify_one();
        server.await.expect("upstream server");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), outbound_rx.recv())
                .await
                .is_err()
        );
    }
}
