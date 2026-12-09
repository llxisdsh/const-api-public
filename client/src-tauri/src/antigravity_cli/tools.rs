//! A session-local MCP endpoint exposes caller functions to agy. A call is
//! returned to the API consumer; the supplier never executes its arguments.
use anyhow::{Context, Result};
use bytes::BufMut;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use warp::{Filter, Reply, http::StatusCode};

// agy shares its declaration budget with its own tools and may silently omit
// MCP tools. These are CONST's direct-mode budgets, not advertised CLI limits.
const MAX_DIRECT_TOOLS: usize = 16;
const MAX_DIRECT_BYTES: usize = 16 * 1024;
const MAX_INLINE_NAMES_BYTES: usize = 4 * 1024;
const CATALOG_TOOL: &str = "caller_tool";

pub(crate) struct ToolCatalog {
    caller: Vec<Value>,
    entry: Option<Value>,
}

impl ToolCatalog {
    pub(crate) fn new(caller: Vec<Value>) -> Self {
        let names: Vec<_> = caller
            .iter()
            .map(|tool| tool["name"].as_str().expect("validated tool name"))
            .collect();
        // A direct name also has to fit the model function name with the MCP
        // namespace attached. Indexed names travel as data and stay exact.
        let direct = names.len() <= MAX_DIRECT_TOOLS
            && names.iter().all(|name| {
                "mcp_consttools_".len() + name.len() <= 64
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            && serde_json::to_writer(Vec::new().limit(MAX_DIRECT_BYTES).writer(), &caller).is_ok();
        let entry = (!direct).then(|| {
            let mut name = json!({"type":"string"});
            if serde_json::to_writer(Vec::new().limit(MAX_INLINE_NAMES_BYTES).writer(), &names).is_ok() {
                name["enum"] = json!(names);
            }
            json!({
                "name":CATALOG_TOOL,
                "description":"Access all tools provided by the caller. Omit both fields to list tool names. Supply only name to read that tool's instructions and input schema. To call the tool, supply name and arguments_json.",
                "inputSchema":{"type":"object","properties":{
                    "name":name,
                    "arguments_json":{"type":"string","description":"The tool's input object encoded as JSON. Use {} for a tool with no arguments."}
                },"additionalProperties":false},
                "_meta":{"antigravity/alwaysLoad":true}
            })
        });
        Self { caller, entry }
    }

    pub(crate) fn advertised(&self) -> &[Value] {
        match &self.entry {
            Some(entry) => std::slice::from_ref(entry),
            None => &self.caller,
        }
    }

    async fn call(
        &self,
        params: &Value,
        tx: &mpsc::Sender<Value>,
    ) -> Result<Value, (i32, &'static str)> {
        let invalid = (-32602, "Unknown tool or invalid arguments");
        let empty = serde_json::Map::new();
        let args = match params.get("arguments") {
            Some(value) => value.as_object().ok_or(invalid)?,
            None => &empty,
        };
        let lookup = |name: &Value| {
            self.caller
                .iter()
                .find(|t| t["name"] == *name)
                .ok_or(invalid)
        };
        let (tool, args) = if self.entry.is_some() {
            if params["name"] != CATALOG_TOOL
                || args.keys().any(|k| k != "name" && k != "arguments_json")
            {
                return Err(invalid);
            }
            let metadata =
                |value: Value| json!({"content":[{"type":"text","text":value.to_string()}]});
            if args.is_empty() {
                let names: Vec<_> = self.caller.iter().map(|t| &t["name"]).collect();
                return Ok(metadata(json!(names)));
            }
            let tool = lookup(args.get("name").ok_or(invalid)?)?;
            let Some(input) = args.get("arguments_json") else {
                return Ok(metadata(
                    json!({"name":tool["name"],"description":tool["description"],"inputSchema":tool["inputSchema"]}),
                ));
            };
            let decoded = input
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .filter(Value::is_object)
                .ok_or((-32602, "arguments_json must encode a JSON object"))?;
            (tool, decoded)
        } else {
            (lookup(&params["name"])?, Value::Object(args.clone()))
        };
        let call = json!({"id":format!("call_{}",uuid::Uuid::new_v4().simple()),"name":tool["name"],"args":args});
        let _ = tx.send(call).await;
        // The real result belongs to the caller's next request. Keep the MCP
        // call pending until this turn stops instead of inventing a result.
        tx.closed().await;
        Err((-32800, "Turn ended"))
    }
}

pub(crate) struct ToolBridge {
    server: JoinHandle<()>,
    url: String,
    pub(super) names: Vec<String>,
    active: Arc<Mutex<Option<mpsc::Sender<Value>>>>,
    calls: Option<mpsc::Receiver<Value>>,
    listed: tokio::sync::watch::Receiver<bool>,
}

impl ToolBridge {
    pub(crate) async fn listen(tools: ToolCatalog) -> Result<Self> {
        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let url = format!("http://{}/{nonce}", socket.local_addr()?);
        let active = Arc::new(Mutex::new(None::<mpsc::Sender<Value>>));
        let endpoint = active.clone();
        let (listed_tx, listed) = tokio::sync::watch::channel(false);
        let catalog = std::sync::Arc::new(tools);
        let names = catalog
            .advertised()
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
            .collect();
        let handle_request = move |origin: Option<String>, msg: Value| {
            let catalog = catalog.clone();
            // Capture the owner on admission. A pending HTTP call can never
            // deliver a function to a subsequent API request on this listener.
            let tx = endpoint.lock().expect("agy tool turn").clone();
            let listed = listed_tx.clone();
            async move {
                if origin.is_some() {
                    return Ok::<_, Infallible>(StatusCode::FORBIDDEN.into_response());
                }
                let Some(id) = msg.get("id") else {
                    return Ok::<_, Infallible>(StatusCode::ACCEPTED.into_response());
                };
                let result = match msg["method"].as_str() {
                    Some("initialize") => Ok(json!({
                        "protocolVersion":match msg["params"]["protocolVersion"].as_str() {
                            Some(v @ ("2025-11-25"|"2025-06-18"|"2025-03-26"))=>v,_=>"2025-03-26"
                        }, "capabilities":{"tools":{}},
                        "serverInfo":{"name":"consttools","version":env!("CARGO_PKG_VERSION")}
                    })),
                    Some("ping") => Ok(json!({})),
                    Some("tools/list") => {
                        listed.send_replace(true);
                        Ok(json!({"tools":catalog.advertised()}))
                    }
                    Some("tools/call") => match tx {
                        Some(tx) => catalog.call(&msg["params"], &tx).await,
                        None => Err((-32800, "No active turn")),
                    },
                    _ => Err((-32601, "Unknown method")),
                };
                let reply = match result {
                    Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                    Err((code, message)) => {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
                    }
                };
                Ok(warp::reply::json(&reply).into_response())
            }
        };
        let api = warp::path(nonce)
            .and(warp::path::end())
            .and(warp::post())
            .and(warp::body::content_length_limit(super::MAX_RPC_LINE as u64))
            .and(warp::header::optional::<String>("origin"))
            .and(warp::body::json())
            .and_then(handle_request);
        let server = tokio::spawn(warp::serve(api).incoming(socket).run());
        Ok(Self {
            server,
            url,
            active,
            calls: None,
            names,
            listed,
        })
    }

    pub(crate) fn descriptor(&self) -> Value {
        json!({"type":"http","name":"consttools","url":self.url,"headers":[]})
    }

    pub(crate) fn start_turn(&mut self) {
        let (tx, rx) = mpsc::channel(1);
        *self.active.lock().expect("agy tool turn") = Some(tx);
        self.calls = Some(rx);
    }

    pub(super) fn end_turn(&mut self) {
        self.active.lock().expect("agy tool turn").take();
        self.calls.take();
    }

    pub(crate) async fn wait_for_list(&mut self) -> Result<()> {
        tokio::time::timeout(super::START_TIMEOUT, self.listed.wait_for(|listed| *listed))
            .await
            .context(super::native_text(
                "agy 在请求开始前未能加载工具。请确认 agy 可访问 CONST API 的本机回环连接，再重试工具检测。",
                "agy timed out loading tools before the request. Check that it can reach CONST API on the loopback interface, then retry the tool check.",
            ))??;
        Ok(())
    }
}

// Invoked by agy's PreToolUse hook before a tool can run inside its process.
// The only permitted namespace is served by our session-local loopback listener,
// which validates the declared name and returns the call to the API consumer.
pub(crate) fn run_gate() -> std::process::ExitCode {
    use std::io::{Read, Write};
    let input = std::io::stdin().lock().take(super::MAX_RPC_LINE as u64 + 1);
    let call = serde_json::from_reader::<_, Value>(input).ok();
    let allow = call
        .as_ref()
        .and_then(|v| v.pointer("/toolCall/name"))
        .and_then(Value::as_str)
        .is_some_and(|name| {
            name.strip_prefix("mcp_consttools_")
                .is_some_and(|suffix| !suffix.is_empty())
        });
    let decision = if allow {
        br#"{"decision":"allow"}"#.as_slice()
    } else {
        br#"{"decision":"deny","reason":"Only the supplied client tools are available."}"#
            .as_slice()
    };
    match std::io::stdout().lock().write_all(decision) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => std::process::ExitCode::FAILURE,
    }
}

pub(super) fn permission(params: &Value, session: &str, names: &[String]) -> Value {
    let call = &params["toolCall"];
    if !session.is_empty()
        && params["sessionId"] == session
        && ["name", "toolName", "title"]
            .into_iter()
            .find_map(|key| call[key].as_str().filter(|v| !v.trim().is_empty()))
            .is_some_and(|raw| {
                let label = raw.trim().trim_end_matches('?');
                let name = label
                    .strip_prefix("mcp_consttools_")
                    .or_else(|| label.strip_prefix("mcp(consttools/")?.strip_suffix(')'))
                    .or_else(|| {
                        label
                            .strip_prefix("mcp ")
                            .unwrap_or(label)
                            .trim_matches('"')
                            .strip_prefix("consttools/")
                    });
                name.is_some_and(|n| names.iter().any(|decl| decl == n))
            })
        && let Some(id) = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["kind"] == "allow_once")
            .and_then(|opt| opt["optionId"].as_str())
    {
        return json!({"outcome":{"outcome":"selected","optionId":id}});
    }
    json!({"outcome":{"outcome":"cancelled"}})
}

impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.end_turn();
        self.server.abort();
    }
}

pub(crate) async fn next_call(bridge: &mut Option<ToolBridge>) -> Result<Value> {
    match bridge {
        Some(bridge) => bridge
            .calls
            .as_mut()
            .expect("active agy tool turn")
            .recv()
            .await
            .context("agy MCP listener closed"),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_agy_indexes_a_single_tool_when_its_declaration_exceeds_the_budget() {
        let mut tool = json!({"name":"Read","description":"","inputSchema":{"type":"object"}});
        let overhead = serde_json::to_vec(&[&tool]).unwrap().len();
        let description = "a".repeat(MAX_DIRECT_BYTES - overhead);
        tool["description"] = json!(description);
        assert!(ToolCatalog::new(vec![tool.clone()]).entry.is_none());
        tool["description"] = json!(format!("{description}!"));
        assert!(ToolCatalog::new(vec![tool]).entry.is_some());
    }

    #[tokio::test]
    async fn antigravity_agy_tool_listener_has_a_separate_owner_each_turn() {
        let tools = ToolCatalog::new(vec![
            json!({"name":"weather","inputSchema":{"type":"object"}}),
        ]);
        let mut bridge = ToolBridge::listen(tools).await.unwrap();
        let url = bridge.url.clone();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let invoke = |turn| {
            let request = client
                .post(&url)
                .json(&json!({"jsonrpc":"2.0","id":turn,"method":"tools/call",
                "params":{"name":"weather","arguments":{"turn":turn}}}));
            async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
        };
        assert_eq!(invoke(0).await["error"]["code"], -32800);
        bridge.start_turn();
        let first = tokio::spawn(invoke(1));
        let call = bridge.calls.as_mut().unwrap().recv().await.unwrap();
        assert_eq!(call["args"]["turn"], 1);
        bridge.end_turn();
        bridge.start_turn();
        assert_eq!(first.await.unwrap()["error"]["code"], -32800);
        let second = tokio::spawn(invoke(2));
        let call = bridge.calls.as_mut().unwrap().recv().await.unwrap();
        assert_eq!(call["args"]["turn"], 2);
        bridge.end_turn();
        assert_eq!(second.await.unwrap()["error"]["code"], -32800);
    }

    #[tokio::test]
    async fn antigravity_agy_catalog_checks_names_and_arguments_before_handoff() {
        let declaration = json!({"name":CATALOG_TOOL,"inputSchema":{"type":"object"}});
        let direct = ToolCatalog::new(vec![declaration.clone()]);
        assert!(direct.entry.is_none());
        let long_name = "x".repeat(80);
        let mut indexed = vec![
            declaration,
            json!({"name":long_name,"inputSchema":{"type":"object"}}),
        ];
        assert!(ToolCatalog::new(indexed.clone()).entry.is_some());
        for i in 0..100 {
            indexed.push(json!({"name":format!("extension_{i}_{long_name}")}));
        }
        let catalog = ToolCatalog::new(indexed);
        let entry = &catalog.advertised()[0];
        assert!(
            entry["inputSchema"]["properties"]["name"]
                .get("enum")
                .is_none()
        );
        let (tx, mut rx) = mpsc::channel(1);
        for params in [
            json!({"name":long_name}),
            json!({"name":CATALOG_TOOL,"arguments":{"name":"undeclared","arguments_json":"{}"}}),
            json!({"name":CATALOG_TOOL,"arguments":{"name":long_name,"arguments_json":"[]"}}),
            json!({"name":CATALOG_TOOL,"arguments":{"arguments_json":"{}"}}),
        ] {
            assert_eq!(catalog.call(&params, &tx).await.unwrap_err().0, -32602);
        }
        let names = catalog
            .call(&json!({"name":CATALOG_TOOL}), &tx)
            .await
            .unwrap();
        let names: Vec<String> =
            serde_json::from_str(names["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(names.contains(&long_name));
        assert!(rx.try_recv().is_err());

        // The caller can itself declare a tool with our entry's name. Only an
        // explicit invocation returns that original tool, including empty input.
        let params =
            json!({"name":CATALOG_TOOL,"arguments":{"name":CATALOG_TOOL,"arguments_json":"{}"}});
        let (result, call) = tokio::join!(catalog.call(&params, &tx), async {
            let call = rx.recv().await.unwrap();
            rx.close();
            call
        });
        assert_eq!(result.unwrap_err().0, -32800);
        assert_eq!(call["name"], CATALOG_TOOL);
        assert_eq!(call["args"], json!({}));
    }
}
