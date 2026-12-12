//! Route follow-ups to the task that owns an agent's input stream.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use super::{
    AgentContext, AgentRequest, SteerReceipt, conversation_key, prompt::build_follow_up_prompt,
};

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
struct Key {
    conversation: String,
    workspace: std::path::PathBuf,
    account: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

impl From<&AgentContext> for Key {
    fn from(ctx: &AgentContext) -> Self {
        Self {
            conversation: conversation_key(ctx),
            workspace: ctx.workspace.clone(),
            account: ctx.host_user.clone(),
            model: ctx.model.clone(),
            effort: ctx.effort.clone(),
        }
    }
}

pub type Ack = oneshot::Sender<Option<SteerReceipt>>;

pub struct FollowUp {
    pub text: String,
    accepted: oneshot::Sender<oneshot::Receiver<Option<SteerReceipt>>>,
}

impl FollowUp {
    // Distinguish dropping an unread message (safe to queue) from losing
    // contact after starting the write (unsafe to replay).
    pub fn begin(self) -> Option<(String, Ack)> {
        let (ack, rx) = oneshot::channel();
        self.accepted.send(rx).ok()?;
        Some((self.text, ack))
    }
}

#[derive(Debug, Default)]
pub struct Steering(Mutex<HashMap<Key, mpsc::Sender<FollowUp>>>);

pub struct Inbox<'a> {
    registry: &'a Steering,
    key: Key,
    tx: mpsc::Sender<FollowUp>,
    pub rx: mpsc::Receiver<FollowUp>,
}

impl Drop for Inbox<'_> {
    fn drop(&mut self) {
        let mut live = self.registry.0.lock().unwrap();
        if live
            .get(&self.key)
            .is_some_and(|tx| tx.same_channel(&self.tx))
        {
            live.remove(&self.key);
        }
    }
}

impl Steering {
    pub fn register(&self, ctx: &AgentContext) -> Inbox<'_> {
        let key = Key::from(ctx);
        let (tx, rx) = mpsc::channel(1);
        self.0.lock().unwrap().insert(key.clone(), tx.clone());
        Inbox {
            registry: self,
            key,
            tx,
            rx,
        }
    }

    pub async fn send(&self, request: &AgentRequest, ctx: &AgentContext) -> Option<SteerReceipt> {
        let tx = self.0.lock().unwrap().get(&Key::from(ctx)).cloned()?;
        let (accepted, rx) = oneshot::channel();
        tx.try_send(FollowUp {
            text: build_follow_up_prompt(request, ctx),
            accepted,
        })
        .ok()?;
        let ack = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .ok()?
            .ok()?;
        match tokio::time::timeout(Duration::from_secs(5), ack).await {
            Ok(Ok(receipt)) => receipt,
            _ => Some(SteerReceipt::uncertain()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agent::{
        Agent, FollowUpFailure, agy_acp::AgyAgent, claude, kimi, session::SessionStore,
    };
    use crate::config::AgentConfig;
    use std::sync::Arc;

    async fn exercise(name: &str, mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake_stream_agent.py"
            ),
            dir.path().join(name),
        )
        .unwrap();
        let config = AgentConfig {
            env: [
                (
                    "PATH".into(),
                    format!(
                        "{}:{}",
                        dir.path().display(),
                        std::env::var("PATH").unwrap()
                    ),
                ),
                ("FAKE_MODE".into(), mode.to_owned()),
            ]
            .into(),
            timeout_secs: Some(if mode.starts_with("slow_") { 20 } else { 4 }),
            dangerously_skip_permissions: Some(false),
            ..Default::default()
        };
        let agent: Arc<dyn Agent> = match name {
            "agy" => Arc::new(AgyAgent::new(&config)),
            "claude" => Arc::new(claude::build(
                &config,
                Arc::new(SessionStore::load(dir.path())),
            )),
            "kimi" => Arc::new(kimi::build(&config)),
            _ => unreachable!(),
        };
        let ctx = AgentContext {
            workspace: dir.path().to_owned(),
            model: (mode == "model" || name == "kimi").then(|| "selected".into()),
            ..Default::default()
        };
        let request = |msg: &str| AgentRequest {
            location: "https://example.com/o/r/issues/1".parse().unwrap(),
            message: msg.to_owned(),
        };
        let task = tokio::spawn({
            let agent = agent.clone();
            let ctx = ctx.clone();
            async move { agent.run(&request("INITIAL"), &ctx).await }
        });
        if mode == "legacy" {
            let outcome = task.await.unwrap().unwrap();
            assert!(outcome.success, "{outcome:?}");
            assert_eq!(outcome.summary, "legacy");
            return;
        }
        while !dir.path().join("ready").exists() {
            if task.is_finished() {
                panic!("early exit: {:?}", task.await);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let next = request("REDIRECT");
        if mode == "cancel" {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert_eq!(agent.follow_up(&next, &ctx).await.unwrap(), None);
            return;
        }
        let mut other = ctx.clone();
        other.model = Some("different".into());
        assert_eq!(agent.follow_up(&next, &other).await.unwrap(), None);
        let receipt = agent.follow_up(&next, &ctx).await.unwrap();
        let result = task.await.unwrap();
        assert_eq!(agent.follow_up(&next, &ctx).await.unwrap(), None);
        match mode {
            "slow_replay" => {
                assert_eq!(receipt, Some(SteerReceipt::uncertain()));
                let outcome = result.unwrap();
                assert!(outcome.success, "{outcome:?}");
                assert_eq!(outcome.summary, "redirected");
                let session = std::fs::read_to_string(dir.path().join("session")).unwrap();
                assert_eq!(
                    SessionStore::load(dir.path()).get("claude", &conversation_key(&ctx)),
                    Some(session)
                );
            }
            "slow_reject" => {
                assert_eq!(receipt, Some(SteerReceipt::uncertain()));
                let outcome = result.unwrap();
                assert!(outcome.success, "{outcome:?}");
                assert_eq!(outcome.summary.matches("original answer").count(), 1);
                assert!(outcome.summary.contains("rejected"));
                assert_eq!(
                    outcome.follow_up_failure,
                    Some(FollowUpFailure::LateRejection)
                );
                assert_eq!(
                    std::fs::read_to_string(dir.path().join("starts")).unwrap(),
                    "started\n"
                );
            }
            "quota" => {
                let outcome = result.unwrap();
                assert!(!outcome.success, "{outcome:?}");
                assert!(outcome.summary.contains("original answer"));
                assert!(outcome.summary.contains("Individual quota reached"));
                assert_eq!(outcome.follow_up_failure, Some(FollowUpFailure::Quota));
                assert_ne!(receipt, None);
                assert_ne!(receipt, Some(SteerReceipt::merged()));
            }
            "disconnect" => {
                assert_eq!(receipt, Some(SteerReceipt::uncertain()));
                assert!(!result.is_ok_and(|o| o.success));
            }
            "reject" => {
                assert_eq!(receipt, None);
                assert!(result.unwrap().success);
            }
            _ => {
                let expected = if mode == "late" {
                    SteerReceipt::next_turn()
                } else {
                    SteerReceipt::merged()
                };
                assert_eq!(receipt, Some(expected));
                let outcome = result.unwrap();
                assert!(outcome.success, "{outcome:?}");
                assert_eq!(outcome.summary, "redirected");
                assert_eq!(outcome.usage.unwrap().prompt_tokens, 42);
                if name == "agy" {
                    assert_eq!(
                        outcome.model.as_deref(),
                        Some(if mode == "model" {
                            "selected"
                        } else {
                            "reported"
                        })
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn agy_late_rejection_keeps_the_original_prompt_running() {
        exercise("agy", "slow_reject").await;
    }

    #[tokio::test]
    async fn agy_detects_quota_after_an_original_reply() {
        exercise("agy", "quota").await;
    }

    #[tokio::test]
    async fn claude_delayed_replay_preserves_reply_and_session() {
        exercise("claude", "slow_replay").await;
    }

    #[tokio::test]
    async fn agy_steers_and_waits_for_both_prompts() {
        for mode in ["normal", "model", "reject", "disconnect", "legacy"] {
            exercise("agy", mode).await;
        }
    }

    #[tokio::test]
    async fn claude_steers_and_correlates_replayed_messages() {
        for mode in ["normal", "model", "late", "disconnect"] {
            exercise("claude", mode).await;
        }
    }

    #[tokio::test]
    async fn cancelling_a_live_turn_unregisters_the_inbox() {
        for name in ["agy", "claude"] {
            exercise(name, "cancel").await;
        }
    }

    #[tokio::test]
    async fn kimi_code_without_wire_uses_prompt_after_model() {
        exercise("kimi", "legacy").await;
    }
}
