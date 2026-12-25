//! Park only finished, caller-scoped ACP sessions. A private workspace has one
//! owner at a time; a miss, a branch or a concurrent checkout can start cold.
mod pool;
use super::{
    Home, Session,
    prompt::Prompt,
    tools::{ToolBridge, ToolCatalog},
};
pub(crate) use pool::clear_idle_workspaces;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::time::Instant;

type Hash = [u8; 32];

pub(crate) struct Snapshot {
    pub(super) home: Home,
    pub(super) session_id: String,
    pub(super) credential: Hash,
}

pub(crate) struct Running {
    pub(crate) session: Session,
    pub(crate) bridge: Option<ToolBridge>,
}

pub(crate) enum Saved {
    Running(Box<Running>),
    Disk(Snapshot),
}

pub(crate) enum StartError {
    Tools(anyhow::Error),
    Session(anyhow::Error),
    EmptyCatalog(anyhow::Error),
}

impl Running {
    pub(crate) async fn open(
        channel: &crate::model::ChannelConfig,
        tools: ToolCatalog,
        requires_tool: bool,
        saved: Option<Saved>,
    ) -> Result<(Self, serde_json::Map<String, Value>), StartError> {
        let started = Instant::now();
        let tools = (!tools.advertised().is_empty()).then(|| Arc::new(tools));
        // A reconnecting CLI can open an ACP session with no models. Only
        // restart before the first prompt, with a fresh bridge and full history.
        // A populated menu missing the requested model is a different error.
        match Self::open_once(channel, tools.clone(), requires_tool, saved).await {
            Err(StartError::EmptyCatalog(_))
                if !crate::upstream_transport::probe_budget_active()
                    && started.elapsed() < super::START_TIMEOUT =>
            {
                Self::open_once(channel, tools, requires_tool, None).await
            }
            result => result,
        }
    }

    async fn with_models(self) -> Result<(Self, serde_json::Map<String, Value>), StartError> {
        match super::catalog::offered(&self.session.info) {
            Ok(models) => Ok((self, models)),
            Err(error) => {
                self.session.finish().await.map_err(StartError::Session)?;
                Err(StartError::EmptyCatalog(error))
            }
        }
    }

    async fn open_once(
        channel: &crate::model::ChannelConfig,
        tools: Option<Arc<ToolCatalog>>,
        requires_tool: bool,
        saved: Option<Saved>,
    ) -> Result<(Self, serde_json::Map<String, Value>), StartError> {
        // Fallback is safe here because this turn has not submitted a prompt.
        // Opening a disk snapshot checks its owner again against the channel.
        let snapshot = match saved {
            Some(Saved::Running(mut live)) => {
                if live.session.reactivate(channel).await.unwrap_or(false) {
                    return live.with_models().await;
                }
                live.session.close_after_turn(true).await
            }
            Some(Saved::Disk(snapshot)) => Some(snapshot),
            None => None,
        };
        let bridge = match tools {
            None => None,
            Some(tools) => Some(ToolBridge::listen(tools).await.map_err(StartError::Tools)?),
        };
        let session = Session::open_or_resume(channel, bridge.as_ref(), requires_tool, snapshot)
            .await
            .map_err(StartError::Session)?;
        Self { session, bridge }.with_models().await
    }

    pub(crate) async fn finish_turn(mut self, keep: bool) -> Option<Saved> {
        if keep
            && self.session.resumable
            && self.session.can_list_sessions
            && self.session.park_token().await.is_ok()
        {
            if let Some(bridge) = &mut self.bridge {
                bridge.end_turn();
            }
            return Some(Saved::Running(Box::new(self)));
        }
        self.session.close_after_turn(keep).await.map(Saved::Disk)
    }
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
            if part["thought"] == true {
                if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty()) {
                    self.ordered_text.update(text);
                    self.has_thoughts = true;
                    self.thoughts.update(text);
                }
                continue;
            }
            if let Some(text) = part["text"].as_str() {
                self.ordered_text.update(text);
                self.text.update(text);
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

    fn matches(&self, other: &Self) -> bool {
        if self.tool != other.tool {
            return false;
        }
        let text = other.text.clone().finalize();
        if other.has_thoughts {
            return self.text.clone().finalize() == text
                && self.thoughts.clone().finalize() == other.thoughts.clone().finalize()
                && self.ordered_text.clone().finalize() == other.ordered_text.clone().finalize();
        }
        self.text.clone().finalize() == text
    }
}

pub(crate) struct Continuation {
    scope: Hash,
    history: Hash,
    turns: usize,
}

struct Idle {
    since: Instant,
    previous: Continuation,
    reply: AssistantReply,
    claim: oneshot::Sender<oneshot::Sender<Saved>>,
    cool: Option<oneshot::Sender<()>>,
}

impl Continuation {
    pub(crate) fn new(
        identity: Option<&str>,
        channel: &crate::model::ChannelConfig,
        model: &crate::antigravity_models::AcpModelRequest<'_>,
        protocol: &str,
        prompt: &Prompt,
        contents: &[Value],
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
            (model.id, &model.effort, model.disabled),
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
        })
    }

    pub(crate) async fn checkout(&self, contents: &[Value]) -> Option<(Saved, usize)> {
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
        let idle = pool::take_unique(|idle| {
            idle.previous.scope == self.scope
                && idle.previous.turns == n
                && idle.previous.history == prefix
                && idle.reply.matches(&reply)
        })?;
        let (owner, snapshot) = oneshot::channel();
        idle.claim.send(owner).ok()?;
        let saved = snapshot.await.ok()?;
        // A closed cooling signal means permanent eviction. Keep the pool's
        // sender until the old owner has handed off this exact checkout.
        drop(idle.cool);
        // CONST assigns the API tool-call ID. Echo the call with that ID before
        // its real result so agy can correlate the two after cancellation.
        Some((saved, if reply.tool.is_some() { n } else { n + 1 }))
    }

    pub(crate) fn park(self, reply: AssistantReply, saved: Saved) {
        let (claim, mut request) = oneshot::channel::<oneshot::Sender<Saved>>();
        let (cool, cooled) = oneshot::channel();
        let warm = matches!(saved, Saved::Running(_));
        tokio::spawn(async move {
            let disk = match saved {
                Saved::Disk(snapshot) => snapshot,
                Saved::Running(mut live) => {
                    let restore = tokio::select! {
                        biased;
                        restore = live.session.monitor_idle() => restore,
                        // Honor a pending eviction even if checkout raced the park task.
                        downgrade = cooled => downgrade.is_ok(),
                        owner = &mut request => {
                            if let Ok(owner) = owner {
                                let _ = owner.send(Saved::Running(live));
                            } else {
                                live.session.close_after_turn(false).await;
                            }
                            return;
                        }
                    };
                    let Some(snapshot) = live.session.close_after_turn(restore).await else {
                        return;
                    };
                    snapshot
                }
            };
            if let Ok(owner) = request.await {
                let _ = owner.send(Saved::Disk(disk));
            }
        });
        pool::insert(Idle {
            since: Instant::now(),
            previous: self,
            reply,
            claim,
            cool: warm.then_some(cool),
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
        };
        let park = || {
            let mut reply = AssistantReply::default();
            assert!(reply.observe(turns[1]["parts"].as_array().unwrap()));
            key().park(
                reply,
                Saved::Disk(Snapshot {
                    home: Home::new().unwrap(),
                    session_id: "fixture".into(),
                    credential: [0; 32],
                }),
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
