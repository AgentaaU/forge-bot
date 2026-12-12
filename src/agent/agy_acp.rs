//! Antigravity 1.5+ accepts another session/prompt to steer a running ACP turn.
//! Each request has its own reply. The original can finish before the steer,
//! so keep consuming updates until all outstanding prompts have settled.
use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use super::command::CommandAgent;
use super::prompt::build_prompt;
use super::steering::{Ack, Steering};
use super::wire::WireProcess;
use super::{
    Agent, AgentContext, AgentOutcome, AgentRequest, FollowUpFailure, OriginalTurn, SteerReceipt,
    TokenUsage, agy,
};
use crate::config::AgentConfig;
use crate::error::Result;
use crate::executor::ExecSpec;

pub(super) struct AgyAgent {
    config: AgentConfig,
    print: CommandAgent,
    live: Steering,
}

impl AgyAgent {
    pub fn new(config: &AgentConfig) -> Self {
        Self {
            config: config.clone(),
            print: agy::build(config),
            live: Steering::default(),
        }
    }

    async fn acp(
        &self,
        request: &AgentRequest,
        ctx: &AgentContext,
        original: &mut OriginalTurn,
    ) -> Result<Option<AgentOutcome>> {
        let started = Instant::now();
        let cwd = if ctx.workspace.as_os_str().is_empty() {
            std::env::current_dir()?
        } else {
            std::path::absolute(&ctx.workspace)?
        };
        ctx.executor
            .create_dir_all(&cwd, ctx.host_user.as_deref())
            .await?;
        let mut args = vec!["acp".into()];
        if self.config.dangerously_skip_permissions.unwrap_or(true) {
            args.push("--dangerously-skip-permissions".into());
        }
        let mut env: Vec<_> = self.config.env.clone().into_iter().collect();
        env.extend(ctx.environment(request));
        let spec = ExecSpec {
            program: "agy".into(),
            args,
            env,
            cwd: Some(cwd.clone()),
            host_user: ctx.host_user.clone(),
        };
        let process = match WireProcess::spawn("agy", true, &spec, &ctx.executor) {
            Ok(process) => process,
            Err(e) if super::wire::is_unsupported(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut events = process.subscribe();
        let setup = async {
            let init = process
                .request(
                    "initialize",
                    json!({"protocolVersion":1,"clientCapabilities":{}}),
                    None,
                )
                .await
                .ok()?;
            if init["protocolVersion"] != 1 {
                return None;
            }
            let session = process
                .request("session/new", json!({"cwd":cwd,"mcpServers":[]}), None)
                .await
                .ok()?;
            let id = session["sessionId"].as_str()?.to_owned();
            let model = if let Some(model) = ctx.model.as_deref() {
                process
                    .request(
                        "session/set_model",
                        json!({"sessionId":id,"modelId":model}),
                        None,
                    )
                    .await
                    .ok()?;
                Some(model.to_owned())
            } else {
                session["models"]["currentModelId"]
                    .as_str()
                    .map(str::to_owned)
            };
            Some((id, model))
        };
        // Only fall back before submitting work, even if the server disappears.
        let Ok(Some((id, model))) = tokio::time::timeout(Duration::from_secs(30), setup).await
        else {
            process.kill();
            return Ok(None);
        };
        *ctx.reported_model.lock().unwrap() = model.clone();
        let mut inbox = self.live.register(ctx);
        let prompt = |text: String| {
            process.request_in_stream(
                "session/prompt",
                json!({
                    "sessionId": id, "prompt": [{"type": "text", "text": text}]
                }),
            )
        };
        let mut pending: HashMap<String, Option<Ack>> = HashMap::new();
        pending.insert(prompt(build_prompt(request, ctx))?, None);
        let mut text = String::new();
        let mut response_start = 0;
        let mut usage = None;
        let mut follow_up_failure = None;
        while !pending.is_empty() {
            let event = tokio::select! {
                biased;
                event = process.next_ordered_event(&mut events) => {
                    let Some(event) = event else {
                        return Ok(Some(interrupted("agy lost the prompt stream", started, original)));
                    };
                    event
                }
                Some(follow) = inbox.rx.recv() => {
                    if let Some((text, ack)) = follow.begin() {
                        match prompt(text) {
                            Ok(request_id) => { pending.insert(request_id, Some(ack)); }
                            Err(_) => { let _ = ack.send(None); }
                        }
                    }
                    continue;
                }
            };
            if event.get("method").is_some() {
                handle_event(ctx, &process, &id, event, &mut text);
                continue;
            }
            let Some(ack) = event["id"].as_str().and_then(|id| pending.remove(id)) else {
                continue;
            };
            if let Some(error) = event.get("error") {
                if let Some(ack) = ack {
                    // Close admission before waking the scheduler. Unlike
                    // startup, this run can never accept the rejected queue
                    // head, and later comments must not bypass it.
                    inbox.rx.close();
                    if ack.send(None).is_err() {
                        // After the receipt timeout the job is no longer queued.
                        tracing::warn!(%error, "agy rejected a follow-up after the delivery notice");
                        follow_up_failure.get_or_insert(FollowUpFailure::LateRejection);
                    }
                    continue;
                }
                return Ok(Some(AgentOutcome::failure(
                    format!("agy rejected prompt: {error}"),
                    started.elapsed(),
                )));
            }
            let result = &event["result"];
            if result["stopReason"] != "end_turn" {
                let reason = format!("agy stopped: {}", result["stopReason"]);
                let mut outcome = AgentOutcome::failure(reason, started.elapsed());
                if let Some(ack) = ack {
                    outcome.follow_up_failure = Some(FollowUpFailure::Failed);
                    let _ = ack.send(Some(SteerReceipt {
                        notice: "⚠ The agent stopped before completing the follow-up.".into(),
                    }));
                }
                return Ok(Some(outcome));
            }
            // The server can return end_turn even for quota failures. Check
            // only the response it just closed, including split text chunks.
            let response = text[response_start..].trim_start();
            let limited = response.starts_with("⚠ Individual quota reached");
            response_start = text.len();
            if let Some(ack) = ack {
                let receipt = if limited {
                    follow_up_failure = Some(FollowUpFailure::Quota);
                    SteerReceipt {
                        notice: "⚠ The agent hit its quota while processing the follow-up.".into(),
                    }
                } else {
                    SteerReceipt::merged()
                };
                let _ = ack.send(Some(receipt));
            } else {
                *original = if limited {
                    OriginalTurn::Quota(response.to_owned())
                } else {
                    OriginalTurn::Completed
                };
            }
            if let Some(input) = result["usage"]["inputTokens"].as_u64() {
                usage = Some(TokenUsage {
                    prompt_tokens: input,
                    cached_tokens: result["usage"]["cachedReadTokens"]
                        .as_u64()
                        .unwrap_or_default(),
                });
            }
        }
        if follow_up_failure == Some(FollowUpFailure::LateRejection) {
            text.push_str("\n\nThe agent rejected a follow-up after the delivery notice. It was not replayed.");
        }
        let mut outcome = if matches!(original, OriginalTurn::Quota(_))
            || follow_up_failure == Some(FollowUpFailure::Quota)
        {
            AgentOutcome::failure(text, started.elapsed())
        } else {
            AgentOutcome::success(text, started.elapsed())
        };
        outcome.follow_up_failure = follow_up_failure;
        outcome.model = model;
        outcome.usage = usage;
        Ok(Some(outcome))
    }
}

fn interrupted(reason: &str, started: Instant, original: &OriginalTurn) -> AgentOutcome {
    let mut outcome = AgentOutcome::failure(reason, started.elapsed());
    // Once the original has answered, any outstanding prompt is a follow-up.
    if *original != OriginalTurn::Unconfirmed {
        outcome.follow_up_failure = Some(FollowUpFailure::Uncertain);
    }
    outcome
}

fn handle_event(
    ctx: &AgentContext,
    process: &WireProcess,
    id: &str,
    event: Value,
    text: &mut String,
) {
    if let Some(request) = event.get("id") {
        // Auto-approval is controlled by the launch flag. Never grant extra
        // permissions or answer interactive questions on the user's behalf.
        process.respond(request, json!({"outcome":{"outcome":"cancelled"}}));
    } else if event["method"] == "session/update" && event["params"]["sessionId"] == id {
        let update = &event["params"]["update"];
        if update["sessionUpdate"] == "agent_message_chunk"
            && update["content"]["type"] == "text"
            && let Some(chunk) = update["content"]["text"].as_str()
        {
            text.push_str(chunk);
            if let Some(out) = &ctx.live_output {
                out.append(chunk.as_bytes());
            }
        }
    }
}

#[async_trait::async_trait]
impl Agent for AgyAgent {
    fn name(&self) -> &str {
        "agy"
    }
    async fn run(&self, request: &AgentRequest, ctx: &AgentContext) -> Result<AgentOutcome> {
        if self.config.command.is_some()
            || self.config.args.is_some()
            || self.config.prompt.is_some()
            || self.config.output_format.is_some()
        {
            return self.print.run(request, ctx).await;
        }
        let started = Instant::now();
        // This state outlives the timed future. A later prompt cannot
        // change whether the original completed or exhausted its quota.
        let mut original = OriginalTurn::Unconfirmed;
        let run = async {
            match self.acp(request, ctx, &mut original).await? {
                Some(outcome) => Ok(outcome),
                None => self.print.run(request, ctx).await,
            }
        };
        let mut outcome = match self.config.timeout_secs {
            Some(seconds) if seconds > 0 => tokio::time::timeout(Duration::from_secs(seconds), run)
                .await
                .unwrap_or_else(|_| Ok(interrupted("agy timed out", started, &original))),
            _ => run.await,
        }?;
        if original != OriginalTurn::Unconfirmed {
            if let OriginalTurn::Quota(message) = &original
                && !outcome.summary.contains(message)
            {
                outcome.summary = format!("{message}\n{}", outcome.summary);
            }
            outcome.original_turn = original;
        }
        Ok(outcome)
    }

    async fn follow_up(
        &self,
        request: &AgentRequest,
        ctx: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        Ok(self.live.send(request, ctx).await)
    }
}
