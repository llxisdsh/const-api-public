use super::{Project, Transcript, clean_title};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub(super) fn visible_text(raw: &str) -> Option<String> {
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?is)<system-reminder\b[^>]*>.*?(?:</system-reminder>|$)|",
            r"<image_local_path>.*?(?:</image_local_path>|$)|",
            r"<(?:think|thinking)\b[^>]*>.*?(?:</(?:think|thinking)>|$)|data:[^,\s]+;base64,[a-z0-9+/=_-]+"
        ))
        .unwrap()
    });
    let cleaned = HIDDEN.replace_all(raw, "");
    let text = cleaned.trim();
    if text.is_empty()
        || [
            "<environment_context>",
            "<session_context>",
            "<permissions instructions>",
            "# AGENTS.md instructions for ",
            "<user_instructions>",
            "<skill>",
            "<turn_aborted>",
            "<local-command-",
            "<command-name>",
            "<task-notification>",
            "<incoming-mail ",
            "<teammate-message",
            "<subagent_notification>",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return None;
    }
    let text = text
        .strip_prefix("<user_query>")
        .and_then(|s| s.strip_suffix("</user_query>"))
        .unwrap_or(text);
    let text = text.trim();
    (!text.is_empty()).then(|| crate::outgoing_secrets::mask_history_text(text).into_owned())
}

// Never flatten arbitrary JSON. Only visible text parts from an identified speaker are eligible.
pub(super) fn content(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| {
                matches!(
                    p["type"].as_str(),
                    Some("text" | "Text" | "input_text" | "output_text") | None
                ) && p["thought"] != true
                    && p["synthetic"] != true
                    && p["ignored"] != true
                    && p.get("thoughtSignature").is_none()
            })
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[derive(Default)]
pub(super) struct Reader {
    pub(super) scoped: bool,
    pub(super) history: Transcript,
    custom_title: Option<String>,
    pub(super) active_id: Option<String>,
    pub(super) paginated: bool,
    pub(super) codex_id: Option<String>,
    // Older Codex versions emit both event_msg and response_item for the same turn.
    responses: Transcript,
    streamed: String,
}

impl Reader {
    pub(super) fn has_request(&self) -> bool {
        self.history.first.is_some() || self.responses.first.is_some()
    }

    pub(super) fn finish(mut self) -> Transcript {
        if self.custom_title.is_some() {
            self.history.title = self.custom_title;
        }
        if !self.streamed.is_empty() {
            self.history.push("assistant", &self.streamed);
        }
        if self.responses.first.is_some()
            && (self.history.first.is_none()
                || (!self.history.messages.iter().any(|m| m.role == "assistant")
                    && self
                        .responses
                        .messages
                        .iter()
                        .any(|m| m.role == "assistant")))
        {
            self.responses.truncated |= self.history.truncated;
            self.responses.title = self.history.title;
            self.responses
        } else {
            self.history
        }
    }

    // Session headers and rename records may appear before the first scoped message.
    // Never take a title from arbitrary tool output or treat it as project evidence.
    fn read_title(&mut self, source: &str, kind: &str, row: &Value) {
        let title = match (source, kind) {
            (
                "claude" | "openclaude" | "qoder" | "qoder-cn" | "qwencode" | "workbuddy"
                | "workbuddy-ai" | "codebuddy",
                "custom-title",
            ) => {
                self.custom_title = row["customTitle"].as_str().and_then(clean_title);
                return;
            }
            (
                "claude" | "openclaude" | "qoder" | "qoder-cn" | "qwencode" | "workbuddy"
                | "workbuddy-ai" | "codebuddy",
                "ai-title",
            ) => &row["aiTitle"],
            ("workbuddy" | "workbuddy-ai" | "codebuddy", "summary") => &row["summary"],
            ("pi" | "omp" | "prime-agent" | "openclaw", "session_info") => {
                self.custom_title = row["name"].as_str().and_then(clean_title);
                return;
            }
            ("omp", "session" | "title_change" | "title") => {
                if row["source"] == "user" || row["titleSource"] == "user" {
                    self.custom_title = row["title"].as_str().and_then(clean_title);
                    return;
                }
                &row["title"]
            }
            ("droid", "session_start") => &row["title"],
            ("deepseek-harness", "session/title") => &row["data"]["title"],
            ("gemini", "") => row["$set"].get("summary").unwrap_or(&row["summary"]),
            _ => return,
        };
        if let Some(title) = title.as_str().and_then(clean_title) {
            self.history.title = Some(title);
        }
    }

    fn muse_record(&mut self, project: &Project, row: &Value) -> bool {
        let kind = row["payload_type"].as_str().unwrap_or_default();
        let payload = &row["payload"];
        let record = &payload["record"];
        match kind {
            "runtime.session.metadata" | "runtime.session.route_facts" => {
                let key = if kind == "runtime.session.metadata" {
                    "workspace_root"
                } else {
                    "cwd"
                };
                if let Some(dir) = record[key].as_str() {
                    if !project.matches(dir) {
                        return false;
                    }
                    self.scoped = true;
                }
            }
            "runtime.user_intent.accepted" if self.scoped => {
                self.history
                    .push("user", &content(&payload["refill_blocks"]));
            }
            "runtime.session" if self.scoped => {
                let event = &payload["event"];
                match event["kind"].as_str() {
                    Some("started")
                        if self
                            .history
                            .messages
                            .back()
                            .is_none_or(|m| m.role != "user") =>
                    {
                        self.history.push("user", &content(&event["prompt"]))
                    }
                    Some("assistant_message_committed") => {
                        self.history.push("assistant", &content(&event["text"]))
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        true
    }

    // false rejects an unscoped/mixed-project session. Never use a lossy directory slug as proof.
    pub(super) fn consume(
        &mut self,
        project: &Project,
        source: &str,
        row: &Value,
        preview: bool,
    ) -> bool {
        if source == "muse-code" {
            if let Some(children) = row["children"].as_array() {
                for child in children {
                    let record = &child["record_json"];
                    if let Some(json) = record.as_str() {
                        if let Ok(record) = serde_json::from_str::<Value>(json)
                            && !self.muse_record(project, &record)
                        {
                            return false;
                        }
                    } else if !self.muse_record(project, record) {
                        return false;
                    }
                }
                return true;
            }
            return self.muse_record(project, row);
        }
        let kind = row["type"].as_str().unwrap_or_default();
        let payload = &row["payload"];
        let data = &row["data"];
        let message = &row["message"];
        let provider = &row["providerData"];
        if let Some(active) = &self.active_id {
            let session = match (source, kind) {
                ("codex", "session_meta") => payload["id"].as_str(),
                ("claude", _) => row["sessionId"].as_str(),
                _ => None,
            };
            if session == Some(active.as_str()) {
                return false;
            }
        }
        if row["isSidechain"] == true
            || row["isMeta"] == true
            || row["isApiErrorMessage"] == true
            || provider["isMeta"] == true
            || provider["skipRun"] == true
            || row["isSynthetic"] == true
        {
            return true;
        }
        let cwd = match (source, kind) {
            ("codex", "session_meta") => {
                if payload["source"].get("subagent").is_some()
                    || payload["source"] == "subagent"
                    || payload["parent_thread_id"].is_string()
                {
                    return false;
                }
                self.paginated = payload["history_mode"] == "paginated";
                self.codex_id = payload["id"].as_str().map(str::to_owned);
                self.history.title = ["thread_name", "threadName", "title"]
                    .iter()
                    .find_map(|key| payload[*key].as_str().and_then(clean_title));
                payload["cwd"].as_str()
            }
            ("codex", "turn_context") => payload["cwd"].as_str(),
            ("codex", "event_msg") if payload["type"] == "thread_settings_applied" => {
                payload["thread_settings"]["cwd"].as_str()
            }
            ("copilot", "session.start") => data["context"]["cwd"]
                .as_str()
                .or_else(|| data["context"]["gitRoot"].as_str()),
            ("qoder" | "qoder-cn", "workspace-directories") => {
                let Some([dir]) = row["directories"].as_array().map(Vec::as_slice) else {
                    return false;
                };
                dir.as_str()
            }
            ("gemini", _) if row["projectHash"].is_string() => {
                if row["projectHash"] != project.hash {
                    return false;
                }
                self.scoped = true;
                None
            }
            ("deepseek-harness", "session")
                if row["origin"] == "subagent"
                    || row["delegationDepth"].as_u64().unwrap_or(0) > 0 =>
            {
                return false;
            }
            _ => row["cwd"].as_str(),
        };
        if let Some(cwd) = cwd {
            if !project.matches(cwd) {
                return false;
            }
            self.scoped = true;
        }
        self.read_title(source, kind, row);
        if !self.scoped || (preview && self.has_request()) {
            return true;
        }
        let history = &mut self.history;
        match source {
            "codex" => match kind {
                "event_msg" => match payload["type"].as_str() {
                    Some("item_completed") if self.paginated => {
                        let item = &payload["item"];
                        match item["type"].as_str() {
                            Some("UserMessage" | "user_message") => {
                                history.push("user", &content(&item["content"]))
                            }
                            Some("AgentMessage" | "agent_message") => {
                                history.push("assistant", &content(&item["content"]))
                            }
                            _ => {}
                        }
                    }
                    Some("user_message") => history.push("user", &content(&payload["message"])),
                    Some("agent_message") => {
                        history.push("assistant", &content(&payload["message"]))
                    }
                    _ => {}
                },
                "response_item" if !self.paginated && payload["type"] == "message" => {
                    self.responses.push(
                        payload["role"].as_str().unwrap_or_default(),
                        &content(&payload["content"]),
                    );
                }
                "compacted" => history.push("summary", &content(&payload["message"])),
                _ => {}
            },
            "claude" | "openclaude" | "qoder" | "qoder-cn" | "qwencode"
                if matches!(kind, "user" | "assistant") =>
            {
                let role = if row["isCompactSummary"] == true {
                    "summary"
                } else {
                    kind
                };
                let body = if source == "qwencode" {
                    &message["parts"]
                } else {
                    &message["content"]
                };
                history.push(role, &content(body));
            }
            "workbuddy" | "workbuddy-ai" | "codebuddy" if kind == "message" => {
                let role = row["role"].as_str().unwrap_or_default();
                let body = content(&row["content"]);
                // WorkBuddy can prepend workspace context in a separate input_text part.
                if role == "user"
                    && let Some((_, rest)) = body.rsplit_once("<user_query>")
                    && let Some((prompt, _)) = rest.split_once("</user_query>")
                {
                    history.push(role, prompt);
                } else {
                    history.push(role, &body);
                }
            }
            "pi" | "omp" | "prime-agent" | "openclaw" | "droid" if kind == "message" => {
                let role = message["role"]
                    .as_str()
                    .or(row["role"].as_str())
                    .unwrap_or_default();
                history.push(
                    role,
                    &content(message.get("content").unwrap_or(&row["text"])),
                );
            }
            "gemini" if matches!(kind, "user" | "gemini") => {
                history.push(
                    if kind == "user" { "user" } else { "assistant" },
                    &content(&row["content"]),
                );
            }
            "copilot" => match kind {
                "user.message" if data["source"].is_null() || data["source"] == "user" => {
                    history.push("user", &content(&data["content"]))
                }
                "assistant.message" => history.push("assistant", &content(&data["content"])),
                _ => {}
            },
            "deepseek-harness" => match kind {
                "user/message"
                    if data["source"]["kind"].is_null() || data["source"]["kind"] == "user" =>
                {
                    history.push("user", &content(&data["content"]))
                }
                "assistant/message" => {
                    history.push("assistant", &content(&data["message"]["content"]))
                }
                _ => {}
            },
            "mistral-vibe" => {
                history.push(
                    row["role"].as_str().unwrap_or_default(),
                    &content(&row["content"]),
                );
            }
            "kimicode" => {
                let event = &row["event"];
                if kind == "context.append_message"
                    && message["role"] == "user"
                    && message["origin"]["kind"] == "user"
                {
                    history.push("assistant", &self.streamed);
                    self.streamed.clear();
                    history.push("user", &content(&message["content"]));
                } else if kind == "context.append_loop_event" {
                    if event["type"] == "step.end" {
                        history.push("assistant", &self.streamed);
                        self.streamed.clear();
                    } else if event["type"] == "content.part" && event["part"]["type"] == "text" {
                        self.streamed
                            .push_str(event["part"]["text"].as_str().unwrap_or_default());
                    }
                }
            }
            "grok-build"
                if row["synthetic_reason"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty() =>
            {
                history.push(
                    row["role"].as_str().unwrap_or(kind),
                    &content(message.get("content").unwrap_or(&row["content"])),
                );
            }
            "antigravity" => {
                let text = row["content"].as_str().unwrap_or_default();
                match (row["source"].as_str(), kind) {
                    (Some("USER" | "USER_EXPLICIT"), "USER_INPUT" | "REQUEST") => {
                        let request = text
                            .split_once("<USER_REQUEST>")
                            .map(|(_, s)| s.split("</USER_REQUEST>").next().unwrap_or_default())
                            .unwrap_or(text);
                        history.push("user", request);
                    }
                    (Some("MODEL"), "PLANNER_RESPONSE") => history.push("assistant", text),
                    _ => {}
                }
            }
            _ => {}
        }
        true
    }
}
