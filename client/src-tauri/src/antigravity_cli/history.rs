use super::{
    Frame, Session,
    message_text::MessageText,
    prompt::gemini_usage,
    tools::{ToolBridge, next_call},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) const PROMPT_BYTES: usize = 128 * 1024;
// Bound the number of ACP submissions for a cold history, as in Magpie.
// An already confirmed prefix does not consume this budget.
const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
const CONTINUES: &str =
    "[The supplied conversation continues in the next message. Wait for the rest.]";

fn block_bytes(block: &Value) -> usize {
    block["text"].as_str().map_or(0, str::len) + 1 // agy joins ACP blocks with newlines
}

pub(crate) struct Submission {
    pub(crate) history: Vec<Vec<Value>>,
    pub(crate) current: Vec<Value>,
}

impl Submission {
    pub(crate) fn plan(mut blocks: Vec<Value>, has_format: bool) -> Result<Self> {
        let bytes: usize = blocks.iter().map(block_bytes).sum();
        if bytes <= PROMPT_BYTES {
            return Ok(Self {
                history: Vec::new(),
                current: blocks,
            });
        }
        ensure!(
            bytes <= MAX_REPLAY_BYTES,
            "new agy conversation text exceeds the 4 MiB replay budget; compact the conversation before continuing"
        );
        // Keep the complete response schema on the turn that actually answers.
        let format = has_format.then(|| blocks.pop().expect("format reminder at end"));
        let room = PROMPT_BYTES - CONTINUES.len() - 1;
        let mut history = Vec::new();
        let mut current = Vec::new();
        let mut used = 0;
        for block in blocks {
            let size = block_bytes(&block);
            if size <= room {
                if used + size > room {
                    history.push(std::mem::take(&mut current));
                    used = 0;
                }
                used += size;
                current.push(block);
                continue;
            }
            // A single paste or tool result can exceed the entire frame.
            let mut text = block["text"].as_str().expect("oversized text block");
            while !text.is_empty() {
                let available = room.saturating_sub(used + 1);
                let end = text.floor_char_boundary(available.min(text.len()));
                if end > 0 {
                    current.push(json!({"type":"text", "text":&text[..end]}));
                    used += end + 1;
                    text = &text[end..];
                }
                if !text.is_empty() {
                    history.push(std::mem::take(&mut current));
                    used = 0;
                }
            }
        }
        if let Some(format) = format {
            if used + block_bytes(&format) > PROMPT_BYTES {
                history.push(std::mem::take(&mut current));
            }
            current.push(format);
        }
        for seed in &mut history {
            seed.push(json!({"type":"text", "text":CONTINUES}));
        }
        Ok(Self { history, current })
    }
}

#[derive(Default)]
pub(crate) struct TurnUsage {
    pub(crate) metadata: Value,
    pub(crate) cache_write: Option<u64>,
    missing_reads: bool,
    missing_writes: bool,
}

impl TurnUsage {
    pub(crate) fn record(&mut self, receipt: &Value) {
        let raw = &receipt["usage"];
        let counts = gemini_usage(raw);
        if counts["promptTokenCount"].as_u64().is_some_and(|n| n > 0) {
            self.missing_reads |= counts["cachedContentTokenCount"].is_null();
            self.missing_writes |= raw["cachedWriteTokens"].as_u64().is_none();
        }
        for (key, value) in counts.as_object().expect("usage counters object") {
            let sum = self.metadata[key]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(value.as_u64().expect("numeric usage counter"));
            self.metadata[key] = sum.into();
        }
        // A partial cache reading has no whole-request denominator.
        if self.missing_reads
            && let Some(metadata) = self.metadata.as_object_mut()
        {
            metadata.remove("cachedContentTokenCount");
        }
        if self.missing_writes {
            self.cache_write = None;
        } else if let Some(writes) = raw["cachedWriteTokens"].as_u64() {
            self.cache_write = Some(self.cache_write.unwrap_or(0).saturating_add(writes));
        }
    }
}

impl Session {
    // agy >= 1.5.17 retains the submitted user message when the ACP prompt
    // is cancelled. Only a confirmed cancellation may precede another prompt.
    pub(crate) async fn seed_history(
        &mut self,
        seeds: Vec<Vec<Value>>,
        bridge: &mut Option<ToolBridge>,
        usage: &mut TurnUsage,
    ) -> Result<()> {
        if seeds.is_empty() {
            return Ok(());
        }
        for seed in seeds {
            let id = self
                .begin("session/prompt", json!({"sessionId":self.id,"prompt":seed}))
                .await?;
            let period = Duration::from_millis(25);
            let mut cancel = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            cancel.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut notice = MessageText::default();
            let mut answered = false;
            loop {
                let message = tokio::select! {
                    message = self.read_message() => message?,
                    call = next_call(bridge) => {
                        call?;
                        answered = true;
                        self.cancel().await?;
                        continue;
                    }
                    _ = cancel.tick() => {
                        self.cancel().await?;
                        continue;
                    }
                };
                if let Some(frame) = self.dispatch(message, id).await? {
                    match frame {
                        Frame::Update(update) => match update["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") => {
                                let text = update["content"]["text"].as_str().unwrap_or("");
                                answered |= !text.is_empty();
                                let _ = notice.push(text);
                            }
                            Some("agent_thought_chunk") => {
                                answered |= update["content"]["text"]
                                    .as_str()
                                    .is_some_and(|s| !s.is_empty());
                            }
                            Some("tool_call") => answered = true,
                            _ => {}
                        },
                        Frame::Done(result) => {
                            usage.record(&result);
                            notice.finish(true)?;
                            ensure!(
                                result["stopReason"] == "cancelled" && !answered,
                                "agy did not confirm a history-only prompt before generation; stopped before submitting the remaining conversation"
                            );
                            break;
                        }
                    }
                }
            }
        }
        // A late cancellation must settle before the real user turn begins.
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(())
    }
}
