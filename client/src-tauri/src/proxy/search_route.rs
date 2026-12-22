//! Short-lived, in-memory binding between the local agent and its last model
//! supplier. A search never selects a new model, supplier, account or shard.
use super::{ProxyShared, infer_tool_from_headers};
use crate::web_search::{self, SearchResults};
use http::HeaderMap;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const HEADER: &str = "x-const-search";
pub(super) const PATH: &str = "/api/supplier/search";

#[derive(Clone)]
pub(super) struct Grant {
    endpoint: String,
    key_hash: [u8; 32],
    ticket: String,
}

impl Grant {
    pub(super) fn new(endpoint: &str, key: &str, ticket: &str) -> Option<Self> {
        if ticket.len() != 24
            || !ticket
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            endpoint: endpoint.to_owned(),
            key_hash: Sha256::digest(key.trim()).into(),
            ticket: ticket.to_owned(),
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Agent {
    tool: String,
    session: Option<[u8; 32]>,
}

impl Agent {
    fn new(tool: &str, session: Option<&str>) -> Option<Self> {
        if tool == "unknown"
            || tool.is_empty()
            || tool.len() > 64
            || !tool.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return None;
        }
        let session = session.map(|s| Sha256::digest(s.trim()).into());
        Some(Self {
            tool: tool.to_owned(),
            session,
        })
    }

    // A standalone helper has a different first message from its parent.
    // Only use explicit session IDs here, or require a unique recent turn.
    pub(super) fn helper(
        tool: &str,
        headers: &HeaderMap,
        body: &serde_json::Value,
    ) -> Option<Self> {
        let session = crate::supplier::subscription_header_cache_identity(headers)
            .or_else(|| crate::supplier::subscription_body_cache_identity_from_value(body));
        Self::new(tool, session.as_deref())
    }

    pub(super) fn from_request(headers: &HeaderMap, body: &[u8]) -> Option<Self> {
        let tool = infer_tool_from_headers(headers);
        let session = crate::supplier::subscription_header_cache_identity(headers);
        if session.is_some() && !matches!(tool, "unknown" | "workbuddy") {
            return Self::new(tool, session.as_deref());
        }
        // Avoid parsing a second large copy of the conversation for a search hint.
        if body.len() > 256 * 1024 {
            return Self::new(tool, session.as_deref());
        }
        let text = std::str::from_utf8(body).ok()?;
        if tool == "unknown" && !text.contains("CONST_API_SEARCH_TOOL") {
            return None;
        }
        let value = serde_json::from_str(text).ok()?;
        let tool = match tool {
            "unknown" => skill_tool(&value)?,
            "workbuddy" if skill_tool(&value) == Some("workbuddy-ai") => "workbuddy-ai",
            _ => tool,
        };
        let session = session
            .or_else(|| crate::supplier::subscription_body_cache_identity_from_value(&value))
            .or_else(|| {
                crate::supplier::derived_subscription_cache_root_from_value(&value)
                    .map(|root| format!("derived:{root}"))
            });
        Self::new(tool, session.as_deref())
    }
}

// Only recognize the installed invocation in instructions or tool results.
// A user quoting a skill in ordinary chat must not change another tool's route.
fn skill_tool(body: &serde_json::Value) -> Option<&str> {
    use serde_json::Value;
    fn tag(value: &Value) -> Option<&str> {
        match value {
            Value::String(s) => {
                let (_, tail) = s.split_once(r#""CONST_API_SEARCH_TOOL":""#)?;
                let (tool, _) = tail.split_once('"')?;
                if tool.len() > 64 {
                    return None;
                }
                let invocation = web_search::invocation(Some(tool)).ok()?;
                s.contains(&invocation).then_some(tool)
            }
            Value::Array(items) => items.iter().find_map(tag),
            Value::Object(_) => ["text", "content", "parts", "output"]
                .iter()
                .find_map(|key| tag(&value[*key])),
            _ => None,
        }
    }
    ["system", "instructions", "systemInstruction"]
        .iter()
        .find_map(|key| tag(&body[*key]))
        .or_else(|| {
            ["messages", "input", "contents"]
                .iter()
                .filter_map(|key| body[*key].as_array())
                .flatten()
                .find_map(|item| {
                    if matches!(item["role"].as_str(), Some("system" | "developer" | "tool"))
                        || item["type"] == "function_call_output"
                    {
                        return tag(item);
                    }
                    item["content"]
                        .as_array()?
                        .iter()
                        .filter(|block| block["type"] == "tool_result")
                        .find_map(tag)
                })
        })
}

#[derive(Default)]
pub(super) struct Routes(Mutex<HashMap<Agent, (Instant, Option<Grant>)>>);
impl Routes {
    pub(super) fn observe(&self, agent: Agent, grant: Option<Grant>) {
        let Ok(mut routes) = self.0.lock() else {
            return;
        };
        routes.retain(|_, (when, _)| when.elapsed() < Duration::from_secs(120));
        if routes.len() >= 128 && !routes.contains_key(&agent) {
            return;
        }
        // Remember local turns too, so they cannot accidentally inherit an
        // earlier supplier or be ignored when two sessions share one tool.
        let grant = grant.filter(|_| agent.session.is_some());
        routes.insert(agent, (Instant::now(), grant));
    }

    fn find(&self, agent: &Agent) -> Option<Grant> {
        let routes = self.0.lock().ok()?;
        let mut matching = routes.iter().filter(|(other, (when, _))| {
            when.elapsed() < Duration::from_secs(120)
                && other.tool == agent.tool
                && (agent.session.is_none() || other.session == agent.session)
        });
        let grant = matching.next()?.1.1.clone()?;
        matching.next().is_none().then_some(grant)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    tool: String,
    session: Option<String>,
    query: String,
    sources: String,
}

pub(super) async fn skill(shared: &ProxyShared, body: &[u8]) -> Option<SearchResults> {
    if body.len() > 4096 {
        return None;
    }
    let input: Lookup = serde_json::from_slice(body).ok()?;
    let agent = Agent::new(&input.tool, input.session.as_deref())?;
    let query = web_search::public_query(&input.query).ok()?;
    web_search::public_sources(&input.sources)?;
    lookup(shared, &agent, &query, &input.sources).await
}

pub(super) async fn lookup(
    shared: &ProxyShared,
    agent: &Agent,
    query: &str,
    sources: &str,
) -> Option<SearchResults> {
    let cfg = shared.config_snapshot();
    if !cfg.platform_supply_enabled {
        return None;
    }
    let grant = shared.search_routes.find(agent)?;
    let key = shared.platform_api_key.lock().ok()?.clone();
    if grant.key_hash != <[u8; 32]>::from(Sha256::digest(key.trim()))
        || !cfg
            .endpoints
            .iter()
            .any(|e| e.enabled && e.base_url == grant.endpoint)
    {
        return None;
    }
    request(&grant, key.trim(), query, sources).await
}

async fn request(grant: &Grant, key: &str, query: &str, sources: &str) -> Option<SearchResults> { None }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_skips_ambiguous_expired_and_local_sessions() {
        let routes = Routes::default();
        let grant = Grant::new("https://example.test", "device", "abcdefghijklmnopqrstuvwx");
        assert!(grant.is_some());
        let first = Agent::new("claude", Some("one")).unwrap();
        let second = Agent::new("claude", Some("two")).unwrap();
        let skill = Agent::new("claude", None).unwrap();
        routes.observe(first.clone(), grant.clone());
        assert!(routes.find(&skill).is_some());
        assert!(routes.find(&second).is_none());
        assert!(routes.find(&Agent::new("codex", None).unwrap()).is_none());
        routes.observe(second.clone(), None);
        assert!(routes.find(&skill).is_none());
        assert!(routes.find(&first).is_some());
        routes.observe(first.clone(), None);
        assert!(routes.find(&first).is_none());
        routes.observe(second.clone(), grant);
        routes.0.lock().unwrap().get_mut(&second).unwrap().0 -= Duration::from_secs(121);
        assert!(routes.find(&second).is_none());
    }

    #[test]
    fn web_search_routes_separate_anonymous_conversations_and_ignore_quoted_tags() {
        use serde_json::json;
        // The dev invocation includes the config path under the shared test home.
        let _home = crate::tool_config::test_home_lock()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let invocation = web_search::invocation(Some("workbuddy-ai")).unwrap();
        let body = |q: &str| {
            json!({"messages":[{"role":"user","content":q},
            {"role":"tool","content":invocation}]})
            .to_string()
        };
        let mut headers = HeaderMap::new();
        let quote = json!({"messages":[{"role":"user","content":invocation}]}).to_string();
        assert!(Agent::from_request(&headers, quote.as_bytes()).is_none());
        let first = Agent::from_request(&headers, body("one").as_bytes()).unwrap();
        assert_eq!(first.tool, "workbuddy-ai");
        headers.insert("user-agent", "WorkBuddy/1".parse().unwrap());
        let second = Agent::from_request(&headers, body("two").as_bytes()).unwrap();
        let skill = Agent::new("workbuddy-ai", None).unwrap();
        let routes = Routes::default();
        let grant = Grant::new("https://example.test", "device", "abcdefghijklmnopqrstuvwx");
        routes.observe(first.clone(), grant.clone());
        assert!(routes.find(&skill).is_some());
        routes.observe(second, grant.clone());
        assert!(routes.find(&skill).is_none());
        assert!(routes.find(&first).is_some());
        let routes = Routes::default();
        routes.observe(skill.clone(), grant);
        assert!(routes.find(&skill).is_none());
    }
}
