//! Park only finished, caller-scoped ACP sessions. A private workspace has one
//! owner at a time; a miss, a branch or a concurrent checkout can start cold.
use super::{Home, prompt::Prompt};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, io, sync::Mutex, time::Duration};
use tokio::sync::oneshot;

type Hash = [u8; 32];

pub(crate) struct Snapshot {
    pub(super) home: Home,
    pub(super) session_id: String,
    pub(super) credential: Hash,
}

struct HashWriter(Sha256);
impl io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn fingerprint(value: impl Serialize) -> Hash {
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, &value).expect("JSON history is serializable");
    writer.0.finalize().into()
}

// Streaming and buffered callers can echo different text block boundaries.
// Only compare the complete text; clients can also omit the optional thoughts.
#[derive(Default)]
pub(crate) struct AssistantReply {
    text: Sha256,
    thoughts: Sha256,
    ordered_text: Sha256,
    has_thoughts: bool,
    tool: Option<Hash>,
}

impl AssistantReply {
    pub(crate) fn observe(&mut self, parts: &[Value]) -> bool {
        for part in parts {
            if let Some(text) = part["text"].as_str() {
                self.ordered_text.update(text);
                if part["thought"] == true {
                    self.has_thoughts = true;
                    self.thoughts.update(text);
                } else {
                    self.text.update(text);
                }
            } else if let Some(call) = part
                .get("functionCall")
                .or_else(|| part.get("function_call"))
            {
                if self.tool.replace(fingerprint(call)).is_some() {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    fn matches(&self, other: &Self, anthropic: bool) -> bool {
        if self.tool != other.tool {
            return false;
        }
        let text = other.text.clone().finalize();
        if other.has_thoughts {
            return self.text.clone().finalize() == text
                && self.thoughts.clone().finalize() == other.thoughts.clone().finalize()
                && self.ordered_text.clone().finalize() == other.ordered_text.clone().finalize();
        }
        // Buffered Messages projects foreign unsigned reasoning as ordinary
        // text. Compare that exact public rendering as well as answer-only.
        self.text.clone().finalize() == text
            || (anthropic && self.has_thoughts && self.ordered_text.clone().finalize() == text)
    }
}

pub(crate) struct Continuation {
    scope: Hash,
    history: Hash,
    turns: usize,
    anthropic: bool,
}

struct Idle {
    previous: Continuation,
    reply: AssistantReply,
    claim: oneshot::Sender<oneshot::Sender<Snapshot>>,
}
static IDLE: Mutex<VecDeque<Idle>> = Mutex::new(VecDeque::new());
const MAX_IDLE: usize = 16;
const IDLE_TTL: Duration = Duration::from_secs(10 * 60);

pub(crate) async fn clear_idle_workspaces() {
    let parked = std::mem::take(&mut *IDLE.lock().expect("agy continuation lock"));
    for idle in parked {
        let (owner, snapshot) = oneshot::channel();
        if idle.claim.send(owner).is_ok() {
            drop(snapshot.await);
        }
    }
}

impl Continuation {
    pub(crate) fn new(
        identity: Option<&str>,
        channel: &crate::model::ChannelConfig,
        model: &str,
        protocol: &str,
        prompt: &Prompt,
        contents: &[Value],
        body: &str,
    ) -> Option<Self> {
        let identity = identity?;
        // Only the user/model-scoped routing key can authorize a checkout.
        let digest = identity.strip_prefix("c1_")?;
        if digest.len() != 40 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let reminder =
            &prompt.blocks[*prompt.turn_offsets.last().expect("conversation boundary")..];
        let scope = fingerprint((
            identity,
            &channel.id,
            &channel.v2.credential_ref,
            channel.v2.use_system_proxy,
            crate::antigravity_models::requested_acp_model(model, body),
            protocol,
            &prompt.tools,
            prompt.requires_tool,
            // The first turn starts after any caller system instructions.
            &prompt.blocks[..prompt.turn_offsets[0]],
            reminder,
        ));
        Some(Self {
            scope,
            history: fingerprint(contents),
            turns: contents.len(),
            anthropic: protocol == "anthropic_messages",
        })
    }

    pub(crate) async fn checkout(&self, contents: &[Value]) -> Option<(Snapshot, usize)> {
        let n = contents.iter().rposition(|turn| turn["role"] == "model")?;
        if !contents
            .get(n + 1)
            .is_some_and(|next| next["role"].as_str().unwrap_or("user") == "user")
        {
            return None;
        }
        let mut reply = AssistantReply::default();
        if !reply.observe(contents[n]["parts"].as_array()?) {
            return None;
        }
        let prefix = fingerprint(&contents[..n]);
        let idle = {
            let mut entries = IDLE.lock().expect("agy continuation lock");
            let mut matches = entries.iter().enumerate().filter(|(_, idle)| {
                idle.previous.scope == self.scope
                    && idle.previous.turns == n
                    && idle.previous.history == prefix
                    && idle.reply.matches(&reply, self.anthropic)
                    && !idle.claim.is_closed()
            });
            let (position, _) = matches.next()?;
            // Two independently completed copies of the same public transcript
            // can carry different private CLI state. Neither owns this branch.
            if matches.next().is_some() {
                return None;
            }
            entries.remove(position)?
        };
        let (owner, snapshot) = oneshot::channel();
        idle.claim.send(owner).ok()?;
        // CONST assigns the API tool-call ID. Echo the call with that ID before
        // its real result so agy can correlate the two after cancellation.
        Some((
            snapshot.await.ok()?,
            if reply.tool.is_some() { n } else { n + 1 },
        ))
    }

    pub(crate) fn park(self, reply: AssistantReply, snapshot: Snapshot) {
        let (claim, request) = oneshot::channel::<oneshot::Sender<Snapshot>>();
        // The task owns the TempDir. Timeout, eviction and runtime shutdown
        // drop it even if the caller never makes another request.
        tokio::spawn(async move {
            if let Ok(Ok(owner)) = tokio::time::timeout(IDLE_TTL, request).await {
                let _ = owner.send(snapshot);
            }
        });
        let mut entries = IDLE.lock().expect("agy continuation lock");
        entries.retain(|entry| !entry.claim.is_closed());
        if entries.len() == MAX_IDLE {
            entries.pop_front();
        }
        entries.push_back(Idle {
            previous: self,
            reply,
            claim,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn antigravity_agy_checkout_is_exclusive_and_ambiguous_branches_start_cold() {
        let turns = [
            json!({"role":"user","parts":[{"text":"fixture"}]}),
            json!({"role":"model","parts":[{"text":"answer"}]}),
            json!({"role":"user","parts":[{"text":"continue"}]}),
        ];
        let key = || Continuation {
            scope: [173; 32],
            history: fingerprint(&turns[..1]),
            turns: 1,
            anthropic: false,
        };
        let park = || {
            let mut reply = AssistantReply::default();
            assert!(reply.observe(turns[1]["parts"].as_array().unwrap()));
            key().park(
                reply,
                Snapshot {
                    home: Home::new().unwrap(),
                    session_id: "fixture".into(),
                    credential: [0; 32],
                },
            );
        };
        crate::tool_config::with_temp_home_async(|_| async {
            park();
            let current = key();
            let (a, b) = tokio::join!(current.checkout(&turns), current.checkout(&turns));
            assert_ne!(a.is_some(), b.is_some());
            park();
            park();
            assert!(current.checkout(&turns).await.is_none());
        })
        .await;
    }
}
