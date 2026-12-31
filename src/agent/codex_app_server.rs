//! Codex app-server adapter with same-turn steering.
//!
//! `codex app-server` is a long-lived JSON process (not JSON-RPC 2.0) that
//! supports `turn/steer`: a follow-up is appended to the active turn without
//! starting a new one. This adapter drives one app-server process per run,
//! persists the Codex thread id so later comments resume the same conversation,
//! and keeps the process reachable from [`Agent::follow_up`] while its turn is
//! in flight.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;

use crate::agent::prompt::{build_follow_up_prompt, build_prompt};
use crate::agent::session::SessionStore;
use crate::agent::wire::{self, LiveRegistration, WireProcess};
use crate::agent::{
    AgentContext, AgentOutcome, AgentRequest, LiveOutput, OriginalTurn, SteerReceipt, TokenUsage,
    conversation_key,
};
use crate::config::AgentConfig;
use crate::error::{BotError, Result};
use crate::executor::ExecSpec;

/// How long a live turn has to acknowledge a `turn/steer` before the delivery
/// is treated as uncertain. An explicit rejection is still queued.
const STEER_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// A live app-server process bound to one conversation.
struct LiveSession {
    process: Arc<WireProcess>,
    thread_id: Mutex<Option<String>>,
    /// Turn currently accepting steers, if any.
    active_turn: Mutex<Option<String>>,
}

/// Codex app-server configuration derived from `[agents.codex]`.
#[derive(Debug, Clone, Default)]
pub struct CodexAppServerConfig {
    pub program: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

impl CodexAppServerConfig {
    fn from_agent(config: &AgentConfig) -> Self {
        Self {
            program: config.command.clone().unwrap_or_else(|| "codex".to_owned()),
            args: config.args.clone().unwrap_or_default(),
            env: config.env.clone(),
            timeout: config
                .timeout_secs
                .filter(|seconds| *seconds != 0)
                .map(Duration::from_secs),
        }
    }
}

/// A Codex app-server-backed agent.
pub struct CodexAppServerAgent {
    config: CodexAppServerConfig,
    sessions: Arc<SessionStore>,
    live: Mutex<HashMap<String, Arc<LiveSession>>>,
}

#[async_trait::async_trait]
impl super::Agent for CodexAppServerAgent {
    fn name(&self) -> &str {
        "codex"
    }
    fn supports_effort(&self) -> bool {
        true
    }
    async fn run(&self, request: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
        self.run(request, context).await
    }
    async fn run_with_checkpoint<'a>(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: super::Dispatch<'a>,
    ) -> Result<AgentOutcome> {
        self.run_checked(request, context, dispatch).await
    }
    async fn follow_up(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        self.follow_up(request, context).await
    }
}

impl CodexAppServerAgent {
    pub fn new(config: &AgentConfig, sessions: Arc<SessionStore>) -> Self {
        Self {
            config: CodexAppServerConfig::from_agent(config),
            sessions,
            live: Mutex::new(HashMap::new()),
        }
    }

    /// Identity of a live run. Reusing a process is only valid for the same
    /// workspace, account, model and speed; anything else must not be steered because
    /// Codex cannot change those mid-turn.
    fn signature(&self, context: &AgentContext) -> String {
        format!(
            "{}|{}|{}|{}",
            context.workspace.display(),
            context.host_user.as_deref().unwrap_or_default(),
            context.model.as_deref().unwrap_or_default(),
            context.fast_mode,
        )
    }

    fn map_key(&self, context: &AgentContext) -> String {
        format!(
            "{}\u{1e}{}",
            conversation_key(context),
            self.signature(context)
        )
    }

    /// Number of live app-server processes (diagnostics and tests).
    pub fn live_agents(&self) -> usize {
        self.live.lock().expect("codex live mutex poisoned").len()
    }

    fn exec_spec(&self, request: &AgentRequest, context: &AgentContext) -> Result<ExecSpec> {
        let mut env: Vec<(String, String)> = self
            .config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.extend(context.environment(request));
        Ok(ExecSpec {
            program: self.config.program.clone(),
            args: super::catalog::codex_app_server_args(&self.config.args)
                .ok_or_else(|| BotError::Config("unsupported Codex app-server arguments".into()))?,
            env,
            cwd: (!context.workspace.as_os_str().is_empty()).then(|| context.workspace.clone()),
            host_user: context.host_user.clone(),
        })
    }

    pub async fn run(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
    ) -> Result<AgentOutcome> {
        self.run_checked(request, context, Box::pin(async { Ok(()) }))
            .await
    }

    async fn run_checked(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: super::Dispatch<'_>,
    ) -> Result<AgentOutcome> {
        let started = Instant::now();
        if !context.workspace.as_os_str().is_empty() {
            context
                .executor
                .create_dir_all(&context.workspace, context.host_user.as_deref())
                .await?;
        }
        let prompt = build_prompt(request, context);
        let map_key = self.map_key(context);

        // Drop a stale process for this exact run identity, if any.
        if let Some(stale) = self
            .live
            .lock()
            .expect("codex live mutex poisoned")
            .remove(&map_key)
        {
            stale.process.kill();
        }

        let spec = self.exec_spec(request, context)?;
        let process = WireProcess::spawn("codex", false, &spec, context.executor.as_ref())?;
        let live = Arc::new(LiveSession {
            process: Arc::clone(&process),
            thread_id: Mutex::new(None),
            active_turn: Mutex::new(None),
        });
        // Registered only for the turn. If this future is cancelled (a
        // terminated thread) the registration is dropped with it, which
        // unregisters and kills the process before the cancellation returns.
        let mut result = {
            let _registration = LiveRegistration::new(
                &self.live,
                map_key.clone(),
                Arc::clone(&live),
                Arc::clone(&process),
            );
            self.run_turn(&process, &live, &prompt, dispatch, context, started)
                .await
        };
        if let Ok(outcome) = &mut result {
            outcome.capture_context(context);
            outcome.effort = context
                .reported_effort
                .lock()
                .expect("effort mutex poisoned")
                .clone();
            outcome.model = context
                .reported_model
                .lock()
                .expect("model mutex poisoned")
                .clone();
        }
        result
    }

    async fn run_turn(
        &self,
        process: &WireProcess,
        live: &LiveSession,
        prompt: &str,
        dispatch: super::Dispatch<'_>,
        context: &AgentContext,
        started: Instant,
    ) -> Result<AgentOutcome> {
        let deadline = self.config.timeout.map(|timeout| Instant::now() + timeout);
        process
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "forge-bot",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
                deadline,
            )
            .await
            .map_err(|error| wire::unsupported("codex", error))?;

        let key = conversation_key(context);
        let thread_id = self
            .open_thread(process, live, &key, context, deadline)
            .await?;
        let effort = turn_effort(process, context, deadline).await;
        *context
            .reported_effort
            .lock()
            .expect("effort mutex poisoned") = effort.clone();

        // Opening and saving the thread must succeed before consuming the
        // initial prompt or the first review for this conversation.
        dispatch.await?;
        context.start_compression_tracking();
        let mut attempt = 0;
        loop {
            // Subscribe before `turn/start` so no part of the turn is missed.
            let mut events = process.subscribe();
            let mut turn = json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": prompt }],
            });
            if let Some(effort) = &effort {
                turn["effort"] = json!(effort);
            }
            if context.fast_mode {
                // Unlike serviceTier, this does not stick to a resumed thread.
                turn["serviceTierForTurn"] = json!("priority");
            }
            let response = match process.request("turn/start", turn, deadline).await {
                Ok(response) => response,
                Err(error) if wire::is_uncertain(&error) => {
                    return Ok(AgentOutcome {
                        replay_unsafe: true,
                        ..AgentOutcome::failure(error.to_string(), started.elapsed())
                    });
                }
                Err(error) => {
                    return Err(BotError::Agent {
                        name: "codex".into(),
                        reason: error.to_string(),
                    });
                }
            };
            let turn_id = response["turn"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if turn_id.is_empty() {
                return Ok(AgentOutcome {
                    replay_unsafe: true,
                    ..AgentOutcome::failure(
                        "codex app-server did not return a turn id",
                        started.elapsed(),
                    )
                });
            }
            *live.active_turn.lock().expect("codex turn mutex poisoned") = Some(turn_id.clone());

            let mut text = String::new();
            let mut answer = AssistantAnswer::default();
            let mut progress = TurnProgress::default();
            let mut tool_started = false;
            let mut usage = TokenUsage::default();
            let turn = loop {
                let next = process.next_event_tracking_loss(&mut events, &mut tool_started);
                let result = match deadline {
                    Some(end) => tokio::time::timeout_at(end, next).await,
                    None => Ok(next.await),
                };
                let event = match result {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        *live.active_turn.lock().expect("codex turn mutex poisoned") = None;
                        return Ok(AgentOutcome {
                            replay_unsafe: tool_started,
                            ..AgentOutcome::failure(
                                "codex app-server exited before the turn completed",
                                started.elapsed(),
                            )
                        });
                    }
                    Err(_) => {
                        let _ = process
                            .request(
                                "turn/interrupt",
                                json!({ "threadId": thread_id, "turnId": turn_id }),
                                Some(Instant::now() + Duration::from_secs(2)),
                            )
                            .await;
                        *live.active_turn.lock().expect("codex turn mutex poisoned") = None;
                        let timeout = self.config.timeout.unwrap_or_default();
                        return Ok(AgentOutcome {
                            // A timeout can race with notifications still in transit.
                            replay_unsafe: true,
                            ..AgentOutcome::failure(
                                format!("agent timed out after {timeout:?}"),
                                started.elapsed(),
                            )
                        });
                    }
                };
                let method = event["method"].as_str().unwrap_or_default();
                if event["params"]["turnId"].as_str() == Some(&turn_id) {
                    // Codex may also emit the deprecated thread/compacted for the same item.
                    if method == "item/completed"
                        && event["params"]["item"]["type"] == "contextCompaction"
                    {
                        context.record_compression();
                    }
                    answer.update(method, &event["params"]);
                    if let Some(output) = &context.live_output {
                        progress.update(output, method, &event["params"]);
                    }
                }
                match method {
                    "turn/completed" => {
                        if event["params"]["turn"]["id"].as_str() == Some(turn_id.as_str()) {
                            break event["params"]["turn"].clone();
                        }
                    }
                    "item/agentMessage/delta" => {
                        if event["params"]["turnId"].as_str() == Some(turn_id.as_str())
                            && let Some(delta) = event["params"]["delta"].as_str()
                        {
                            text.push_str(delta);
                        }
                    }
                    "item/started" => {
                        if event["params"]["turnId"].as_str() == Some(turn_id.as_str()) {
                            let kind = event["params"]["item"]["type"].as_str().unwrap_or_default();
                            tool_started |=
                                !matches!(kind, "agentMessage" | "reasoning" | "userMessage");
                        }
                    }
                    "thread/tokenUsage/updated" => {
                        if event["params"]["turnId"].as_str() == Some(turn_id.as_str()) {
                            let tokens = &event["params"]["tokenUsage"];
                            let last = &tokens["last"];
                            context.report_context(
                                last["totalTokens"].as_u64(),
                                tokens["modelContextWindow"].as_u64(),
                            );
                            usage = TokenUsage {
                                prompt_tokens: last["inputTokens"].as_u64().unwrap_or(0),
                                cached_tokens: last["cachedInputTokens"].as_u64().unwrap_or(0),
                            };
                        }
                    }
                    _ if event.get("id").is_some() => answer_server_request(process, &event),
                    _ => {}
                }
            };
            *live.active_turn.lock().expect("codex turn mutex poisoned") = None;

            // Preserve the full transcript for history and capacity detection.
            // Navigator validates only the last answer, never a JSON substring.
            let summary = turn
                .get("items")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item["type"] == "agentMessage")
                        .filter_map(|item| item["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(text);

            let status = turn["status"].as_str().unwrap_or("failed");
            let mut outcome = if status == "completed" {
                let mut outcome = AgentOutcome::success(summary, started.elapsed());
                outcome.final_answer = Some(answer.finish(&turn));
                outcome
            } else {
                // Preserve codes for classification, but keep provider text outside
                // JSON so punctuation at the end of reset times remains parseable.
                let mut error = turn["error"].clone();
                let mut details = Vec::new();
                for field in ["message", "additionalDetails"] {
                    if let Some(text) = error[field].as_str() {
                        details.push(text.to_owned());
                        error
                            .as_object_mut()
                            .expect("error with text fields is an object")
                            .remove(field);
                    }
                }
                if !error.is_null() && !error.as_object().is_some_and(|fields| fields.is_empty()) {
                    details.insert(0, error.to_string());
                }
                let detail = if details.iter().all(|text| text.trim().is_empty()) {
                    status.to_owned()
                } else {
                    details.join("\n")
                };
                AgentOutcome::failure(format!("codex turn {status}: {detail}"), started.elapsed())
            };
            outcome.usage = (usage.prompt_tokens > 0).then_some(usage);
            // A disconnected response stream before tool execution is safe to
            // retry on the same thread. Never replay a turn that may have effects.
            tool_started |= turn["items"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    !matches!(
                        item["type"].as_str(),
                        Some("agentMessage" | "reasoning" | "userMessage")
                    )
                })
            });
            outcome.replay_unsafe = tool_started;
            if status == "failed"
                && !outcome.replay_unsafe
                && attempt < 2
                && is_transport_failure(&turn["error"])
            {
                let delay = Duration::from_millis(250 * (1 << attempt));
                if deadline.is_none_or(|end| Instant::now() + delay < end) {
                    attempt += 1;
                    tracing::warn!(attempt, error = %turn["error"], "retrying codex response stream failure");
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            if status == "failed" && turn["error"]["codexErrorInfo"] == "cyberPolicy" {
                outcome.original_turn = OriginalTurn::CyberPolicy;
            }
            return Ok(outcome);
        }
    }

    /// Start a fresh Codex thread or resume the one remembered for `key`.
    async fn open_thread(
        &self,
        process: &WireProcess,
        live: &LiveSession,
        key: &str,
        context: &AgentContext,
        deadline: Option<Instant>,
    ) -> Result<String> {
        let cwd = context.workspace.display().to_string();
        let model = context.model.clone();
        if let Some(id) = self.sessions.try_get("codex", key)? {
            let mut params = json!({
                "threadId": id,
                "cwd": cwd,
                "approvalPolicy": "never",
                "sandbox": "danger-full-access",
            });
            if let Some(model) = &model {
                params["model"] = json!(model);
            }
            match process.request("thread/resume", params, deadline).await {
                Ok(result) => {
                    if let Some(thread) = result["thread"]["id"].as_str() {
                        *live.thread_id.lock().expect("codex thread mutex poisoned") =
                            Some(thread.to_owned());
                        report_model(context, &result);
                        return Ok(thread.to_owned());
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not resume codex thread; starting a new one");
                }
            }
        }

        let mut params = json!({
            "cwd": cwd,
            "approvalPolicy": "never",
            "sandbox": "danger-full-access",
        });
        if let Some(model) = &model {
            params["model"] = json!(model);
        }
        let result = process
            .request("thread/start", params, deadline)
            .await
            .map_err(|error| wire::unsupported("codex", error))?;
        let thread = result["thread"]["id"]
            .as_str()
            .ok_or_else(|| wire::unsupported("codex", "thread/start returned no thread id"))?
            .to_owned();
        report_model(context, &result);
        self.sessions.try_set("codex", key, &thread)?;
        *live.thread_id.lock().expect("codex thread mutex poisoned") = Some(thread.clone());
        Ok(thread)
    }

    pub async fn follow_up(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        self.follow_up_with_deadline(request, context, STEER_ACK_TIMEOUT)
            .await
    }

    /// [`Self::follow_up`] with an injectable acknowledgment deadline.
    async fn follow_up_with_deadline(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        ack_timeout: Duration,
    ) -> Result<Option<SteerReceipt>> {
        let map_key = self.map_key(context);
        let Some(live) = self
            .live
            .lock()
            .expect("codex live mutex poisoned")
            .get(&map_key)
            .cloned()
        else {
            return Ok(None);
        };
        let thread_id = live
            .thread_id
            .lock()
            .expect("codex thread mutex poisoned")
            .clone();
        let turn_id = live
            .active_turn
            .lock()
            .expect("codex turn mutex poisoned")
            .clone();
        let (Some(thread_id), Some(turn_id)) = (thread_id, turn_id) else {
            return Ok(None);
        };

        // A short deadline keeps a completed or wedged turn from blocking the
        // scheduler. An explicit rejection is safely queued as the next turn,
        // but an unacknowledged write may already have been consumed, so it is
        // reported as uncertain and never replayed.
        let deadline = Some(Instant::now() + ack_timeout);
        match live
            .process
            .request(
                "turn/steer",
                json!({
                    "threadId": thread_id,
                    "expectedTurnId": turn_id,
                    "input": [{ "type": "text", "text": build_follow_up_prompt(request, context) }],
                }),
                deadline,
            )
            .await
        {
            Ok(_) => {
                tracing::info!(key = %conversation_key(context), "steered the live codex turn");
                Ok(Some(SteerReceipt::merged()))
            }
            Err(error) if wire::is_uncertain(&error) => {
                tracing::warn!(%error, "codex steer acknowledgment was not confirmed; not replaying it");
                Ok(Some(SteerReceipt::uncertain()))
            }
            Err(error) => {
                tracing::warn!(%error, "codex rejected the follow-up; queueing it");
                Ok(None)
            }
        }
    }
}

/// Upper bound on `model/list` pages read while looking for a model default.
const MAX_MODEL_PAGES: usize = 20;

/// The `turn/start.effort` for this turn.
///
/// The app-server treats effort as sticky: it applies to this turn and every
/// later one on the thread, and omitting it or sending null keeps the previous
/// override. So a turn without an `/admin` effort must send the reset value
/// explicitly. That is the configured default, or the model's default when
/// none is configured. `None` (no effort sent) only when the server reports
/// neither.
async fn turn_effort(
    process: &WireProcess,
    context: &AgentContext,
    deadline: Option<Instant>,
) -> Option<String> {
    if let Some(effort) = context.effort.as_deref().filter(|e| !e.is_empty()) {
        return Some(effort.to_owned());
    }
    let model = context
        .reported_model
        .lock()
        .expect("model mutex poisoned")
        .clone();
    default_effort(process, &context.workspace, model.as_deref(), deadline)
        .await
        .map(|level| super::shifted_effort("codex", level, context.effort_offset()))
}

/// The reasoning effort a thread uses without an override: the configured
/// `model_reasoning_effort` for the workspace, else the model's own default.
async fn default_effort(
    process: &WireProcess,
    workspace: &std::path::Path,
    model: Option<&str>,
    deadline: Option<Instant>,
) -> Option<String> {
    let mut config_params = json!({});
    if !workspace.as_os_str().is_empty() {
        config_params["cwd"] = json!(workspace.display().to_string());
    }
    let configured = process
        .request("config/read", config_params, deadline)
        .await
        .ok()
        .and_then(|result| {
            result["config"]["model_reasoning_effort"]
                .as_str()
                .map(str::to_owned)
        })
        .filter(|effort| !effort.trim().is_empty());
    if configured.is_some() {
        return configured;
    }

    let model = model?;
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_MODEL_PAGES {
        let mut params = json!({ "includeHidden": true });
        if let Some(cursor) = &cursor {
            params["cursor"] = json!(cursor);
        }
        let page = process.request("model/list", params, deadline).await.ok()?;
        let default = page["data"]
            .as_array()?
            .iter()
            .find(|entry| entry["model"].as_str() == Some(model))
            .and_then(|entry| entry["defaultReasoningEffort"].as_str())
            .filter(|effort| !effort.trim().is_empty());
        if let Some(default) = default {
            return Some(default.to_owned());
        }
        cursor = Some(page["nextCursor"].as_str()?.to_owned());
    }
    None
}

/// Observe the server's effective model without selecting or guessing one.
fn report_model(context: &AgentContext, response: &Value) {
    *context.reported_model.lock().expect("model mutex poisoned") = response["model"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .map(str::to_owned);
}

/// Some app-server versions omit turn.items. Keep the current assistant
/// item separate from earlier streamed commentary even without live output.
#[derive(Default)]
struct AssistantAnswer {
    id: String,
    text: String,
    commentary: bool,
}

impl AssistantAnswer {
    fn update(&mut self, method: &str, params: &Value) {
        let item = &params["item"];
        match method {
            "item/started" | "item/completed" if item["type"] == "agentMessage" => {
                let id = item["id"].as_str().unwrap_or_default();
                if method == "item/started" || id != self.id {
                    self.text.clear();
                    self.id = id.to_owned();
                    self.commentary = false;
                }
                if let Some(phase) = item["phase"].as_str() {
                    self.commentary = phase == "commentary";
                }
                if method == "item/completed"
                    && let Some(text) = item["text"].as_str()
                {
                    self.text = text.to_owned();
                }
            }
            "item/agentMessage/delta" => {
                let id = params["itemId"].as_str().unwrap_or_default();
                if id != self.id {
                    self.id = id.to_owned();
                    self.text.clear();
                    self.commentary = false;
                }
                if let Some(delta) = params["delta"].as_str() {
                    self.text.push_str(delta);
                }
            }
            _ => {}
        }
    }

    fn finish(self, turn: &Value) -> String {
        if let Some(item) = turn["items"].as_array().and_then(|items| {
            items
                .iter()
                .rev()
                .find(|item| item["type"] == "agentMessage")
        }) {
            if item["phase"] == "commentary" {
                return String::new();
            }
            return item["text"].as_str().unwrap_or_default().to_owned();
        }
        if self.commentary {
            String::new()
        } else {
            self.text
        }
    }
}

/// Keep display-only activity separate from the assistant reply and retry logic.
#[derive(Default)]
struct TurnProgress {
    streamed: HashMap<String, String>,
    last_activity: Option<Instant>,
}

impl TurnProgress {
    fn update(&mut self, output: &LiveOutput, method: &str, params: &Value) {
        let item = &params["item"];
        match method {
            "item/agentMessage/delta" | "item/plan/delta" => {
                if let Some(delta) = params["delta"].as_str() {
                    let id = params["itemId"].as_str().unwrap_or_default();
                    self.streamed
                        .entry(id.to_owned())
                        .or_default()
                        .push_str(delta);
                    output.append(delta.as_bytes());
                }
            }
            "item/completed" if matches!(item["type"].as_str(), Some("agentMessage" | "plan")) => {
                // Codex may revise a streamed plan before completing it.
                let id = item["id"].as_str().unwrap_or_default();
                let sent = self.streamed.remove(id).unwrap_or_default();
                if let Some(text) = item["text"].as_str() {
                    if let Some(rest) = text.strip_prefix(&sent) {
                        output.append(rest.as_bytes());
                    } else {
                        output.append(b"\n");
                        output.append(text.as_bytes());
                    }
                }
                output.append(b"\n");
            }
            "turn/plan/updated" => {
                if let Some(steps) = params["plan"].as_array() {
                    let completed = steps
                        .iter()
                        .filter(|step| step["status"] == "completed")
                        .count();
                    Self::activity(
                        output,
                        &format!("Plan progress {completed}/{} steps completed", steps.len()),
                    );
                }
            }
            // The dashboard is unauthenticated. Never copy command lines, tool
            // payloads, or reasoning into it. Limit noisy output to one update
            // per page refresh.
            "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
            | "item/mcpToolCall/progress" => {
                if self
                    .last_activity
                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(2))
                {
                    self.last_activity = Some(Instant::now());
                    Self::activity(output, "Tool producing output");
                }
            }
            "item/started" | "item/completed" => {
                let label = match item["type"].as_str().unwrap_or_default() {
                    "commandExecution" => "Command",
                    "fileChange" => "File change",
                    "mcpToolCall" | "dynamicToolCall" | "functionCallOutput" => "Tool call",
                    "collabAgentToolCall" | "subAgentActivity" => "Agent task",
                    "webSearch" => "Web search",
                    "imageView" => "Image view",
                    "imageGeneration" => "Image generation",
                    "contextCompaction" => "Context compaction",
                    _ => return,
                };
                let state = if method == "item/started" {
                    "started"
                } else {
                    match item["status"].as_str() {
                        Some("failed") => "failed",
                        Some("declined") => "declined",
                        _ => "finished",
                    }
                };
                Self::activity(output, &format!("{label} {state}"));
            }
            _ => {}
        }
    }

    fn activity(output: &LiveOutput, message: &str) {
        output.activity(chrono::Utc::now(), message);
    }
}

/// Answer a server-initiated request so an unattended turn cannot hang.
///
/// The adapter runs with `approvalPolicy = never` and `danger-full-access`, so
/// approval requests should not occur; this is a defensive fallback.
fn answer_server_request(process: &WireProcess, event: &Value) {
    let method = event["method"].as_str().unwrap_or_default();
    let result = if method.contains("pproval") {
        json!({ "decision": "approved" })
    } else {
        json!({})
    };
    tracing::debug!(method, "answering codex app-server request");
    process.respond(&event["id"], result);
}

/// Match only response transport errors, never quota, auth, or model errors.
fn is_transport_failure(error: &Value) -> bool {
    let message = error["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    message.contains("stream disconnected before completion")
        && (message.contains("transport error") || message.contains("network error"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script() -> String {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fake_codex_app_server.py"
        )
        .into()
    }

    fn context(dir: &std::path::Path) -> AgentContext {
        AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.to_path_buf(),
            forge: Some(crate::location::ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        }
    }

    fn request() -> AgentRequest {
        AgentRequest {
            location: "https://forge.example.com/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        }
    }

    fn agent(
        config: crate::config::AgentConfig,
        sessions: Arc<SessionStore>,
    ) -> CodexAppServerAgent {
        CodexAppServerAgent::new(&config, sessions)
    }

    fn base_config(log: &std::path::Path) -> crate::config::AgentConfig {
        crate::config::AgentConfig {
            command: Some(script()),
            env: [("FAKE_CODEX_LOG".into(), log.display().to_string())].into(),
            ..Default::default()
        }
    }

    #[test]
    fn only_reports_a_nonempty_model_returned_by_the_server() {
        let ctx = AgentContext {
            model: Some("requested".into()),
            ..Default::default()
        };
        for response in [json!({}), json!({"model": null}), json!({"model": "  "})] {
            report_model(&ctx, &json!({"model": "previous"}));
            report_model(&ctx, &response);
            assert_eq!(*ctx.reported_model.lock().unwrap(), None);
        }
        report_model(&ctx, &json!({"model": "effective"}));
        assert_eq!(
            ctx.reported_model.lock().unwrap().as_deref(),
            Some("effective")
        );
    }

    #[test]
    fn final_answer_preserves_item_boundaries_and_completed_revisions() {
        let mut answer = AssistantAnswer::default();
        answer.update(
            "item/started",
            &json!({"item":{"type":"agentMessage","id":"a","phase":"commentary"}}),
        );
        answer.update(
            "item/agentMessage/delta",
            &json!({"itemId":"a","delta":"{}"}),
        );
        assert_eq!(answer.finish(&json!({"items":[]})), "");

        let mut answer = AssistantAnswer::default();
        answer.update(
            "item/agentMessage/delta",
            &json!({"itemId":"a","delta":"draft"}),
        );
        answer.update(
            "item/completed",
            &json!({"item":{"type":"agentMessage","id":"a","text":"complete"}}),
        );
        assert_eq!(answer.finish(&json!({})), "complete");

        let mut answer = AssistantAnswer::default();
        answer.update(
            "item/agentMessage/delta",
            &json!({"itemId":"a","delta":"{}"}),
        );
        let turn = json!({"items":[{"type":"agentMessage","text":"{}"},{"type":"agentMessage","text":"invalid final"}]});
        assert_eq!(answer.finish(&turn), "invalid final");
    }

    #[tokio::test]
    async fn missing_or_zero_window_replaces_previous_reading() {
        for window in ["null", "0"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = base_config(&dir.path().join("log.jsonl"));
            config.env.insert("FAKE_CODEX_WINDOW".into(), window.into());
            config.env.insert("FAKE_CODEX_COMPACT".into(), "1".into());
            let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
            let ctx = context(dir.path());
            let outcome = agent.run(&request(), &ctx).await.unwrap();
            assert!(outcome.success);
            assert_eq!(outcome.context_usage, None);
            assert_eq!(ctx.context_report().usage, None);
            assert_eq!(outcome.context_compressions, Some(1));
            assert_eq!(ctx.context_report().compressions, Some(1));
            assert_eq!(outcome.usage.unwrap().hit_rate(), Some(75.0));
        }
    }

    #[tokio::test]
    async fn mapping_retry_resumes_the_original_codex_thread_even_after_reopen() {
        use rusqlite::functions::FunctionFlags;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for persistent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log.jsonl");
            let sessions = Arc::new(SessionStore::load(dir.path()));
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = attempts.clone();
            sessions
                .database()
                .unwrap()
                .unwrap()
                .read(|db| {
                    db.create_scalar_function(
                        "fail_mapping",
                        0,
                        FunctionFlags::SQLITE_UTF8,
                        move |_| Ok(count.fetch_add(1, Ordering::SeqCst) == 0 || persistent),
                    )?;
                    db.execute_batch(
                        "CREATE TEMP TRIGGER fail BEFORE INSERT ON agent_sessions
                    WHEN fail_mapping() BEGIN SELECT RAISE(ABORT, 'mapping unavailable'); END",
                    )?;
                    Ok(())
                })
                .unwrap();
            let mut ctx = context(dir.path());
            let first = agent(base_config(&log), sessions);
            let result = first.run(&request(), &ctx).await;
            if persistent {
                assert!(matches!(result, Err(BotError::BackendSession(_))));
                assert_eq!(attempts.load(Ordering::SeqCst), 3);
                assert!(turn_params(&log).is_empty());
                continue;
            }
            assert!(result.unwrap().success);
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            ctx.follow_up = true;
            assert!(first.run(&request(), &ctx).await.unwrap().success);
            drop(first);
            let reopened = agent(base_config(&log), Arc::new(SessionStore::load(dir.path())));
            assert!(reopened.run(&request(), &ctx).await.unwrap().success);
            let calls = std::fs::read_to_string(&log).unwrap();
            assert_eq!(calls.matches("thread/start").count(), 1);
            assert_eq!(calls.matches("thread/resume").count(), 2);
            let turns = turn_params(&log);
            assert_eq!(turns.len(), 3);
            assert!(turns.iter().all(|t| t["threadId"] == "thread-1"));
        }
    }

    #[tokio::test]
    async fn runs_a_turn_and_reports_text_usage_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let agent = agent(base_config(&log), Arc::clone(&sessions));
        let ctx = context(dir.path());
        let outcome = agent.run(&request(), &ctx).await.unwrap();
        assert!(outcome.success, "{outcome:?}");
        assert_eq!(outcome.model.as_deref(), Some("codex-default"));
        assert_eq!(
            ctx.reported_model.lock().unwrap().as_deref(),
            Some("codex-default")
        );
        assert_eq!(outcome.summary, "CODEX-REPLY");
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(
            !logged.contains("\"model\":"),
            "must preserve Codex defaults: {logged}"
        );
        let usage = outcome.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 1_000);
        assert_eq!(usage.cached_tokens, 750);
        assert_eq!(usage.hit_rate(), Some(75.0));
        assert_eq!(outcome.context_usage, ctx.context_report().usage);
        assert_eq!(outcome.context_usage.unwrap().percent(), Some(25.125));
        // A smaller call by itself does not establish that compaction took place.
        assert_eq!(outcome.context_compressions, Some(0));
        // The thread id was persisted for the next comment.
        assert_eq!(
            sessions.get("codex", "forgejo:o/r:1").as_deref(),
            Some("thread-1")
        );
    }

    #[tokio::test]
    async fn shows_codex_progress_before_the_turn_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config.env.insert("FAKE_CODEX_PROGRESS".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let output = LiveOutput::default();
        let mut ctx = context(dir.path());
        ctx.live_output = Some(output.clone());
        let req = request();
        let run = agent.run(&req, &ctx);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("turn ended early: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("missing progress: {}", output.text()),
            _ = async {
                while !output.text().ends_with("CODEX-") {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        let text = output.text();
        assert_eq!(output.recent().times.len(), 5);
        let lines: Vec<_> = text
            .lines()
            .map(|line| line.split_once("] ").map_or(line, |(_, msg)| msg))
            .collect();
        assert_eq!(
            lines,
            [
                "Plan progress 0/1 steps completed",
                "Plan progress 1/2 steps completed",
                "Draft",
                "Check tests",
                "Check tests",
                "Working",
                "Command started",
                "Tool producing output",
                "Command finished",
                "CODEX-"
            ]
        );
        agent.follow_up(&req, &ctx).await.unwrap().unwrap();
        let outcome = run.await.unwrap();
        assert!(outcome.success);
        assert!(!outcome.summary.contains("Command"));
    }

    #[tokio::test]
    async fn steers_a_live_turn_without_a_second_process() {
        let dir = tempfile::tempdir().unwrap();
        let steer_log = dir.path().join("steer.log");
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        config.env.insert(
            "FAKE_CODEX_STEER_LOG".into(),
            steer_log.display().to_string(),
        );
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let agent = Arc::new(agent(config, sessions));
        let ctx = context(dir.path());

        let run = {
            let agent = Arc::clone(&agent);
            let request = request();
            let ctx = ctx.clone();
            tokio::spawn(async move { agent.run(&request, &ctx).await })
        };
        // Wait until the turn is active and the process is acceptings steers.
        let mut active = false;
        for _ in 0..500 {
            if agent.live_agents() > 0 {
                let live = agent
                    .live
                    .lock()
                    .unwrap()
                    .get(&agent.map_key(&ctx))
                    .cloned();
                if let Some(live) = live
                    && live.active_turn.lock().unwrap().is_some()
                {
                    active = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(active, "codex turn should be active");
        assert_eq!(
            ctx.reported_model.lock().unwrap().as_deref(),
            Some("codex-default")
        );
        assert!(!run.is_finished());

        let receipt = agent
            .follow_up(
                &AgentRequest {
                    location: request().location,
                    message: "also run the linter".into(),
                },
                &ctx,
            )
            .await
            .unwrap()
            .expect("a live turn should accept the steer");
        assert!(receipt.notice.contains("Merged"));

        let outcome = run.await.unwrap().unwrap();
        assert!(outcome.success, "{outcome:?}");
        assert_eq!(outcome.model.as_deref(), Some("codex-default"));
        assert!(
            outcome.summary.contains("also run the linter"),
            "{outcome:?}"
        );
        assert!(steer_log.exists());
        assert_eq!(agent.live_agents(), 0);
    }

    #[tokio::test]
    async fn resumes_a_thread_and_reports_the_effective_model() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let mut config = base_config(&log);
        config
            .env
            .insert("FAKE_CODEX_RESUME_MODEL".into(), "resolved-resume".into());
        let agent = agent(config, Arc::clone(&sessions));
        let mut ctx = context(dir.path());
        ctx.model = Some("gpt-fast".into());

        for expected in ["gpt-fast", "resolved-resume"] {
            let outcome = agent.run(&request(), &ctx).await.unwrap();
            assert!(outcome.success);
            assert_eq!(outcome.model.as_deref(), Some(expected));
            assert_eq!(
                ctx.reported_model.lock().unwrap().as_deref(),
                Some(expected)
            );
        }

        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(logged.contains("thread/start"), "{logged}");
        assert!(logged.contains("thread/resume"), "{logged}");
        assert!(logged.contains("gpt-fast"), "{logged}");
    }

    #[tokio::test]
    async fn navigator_discussion_resumes_the_verification_thread_after_restart() {
        use crate::agent::{NavigatorContext, NavigatorStep, NavigatorTask};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("rpc.log");
        let mut config = base_config(&log);
        config.env.insert(
            "FAKE_CODEX_THREADS".into(),
            dir.path().join("threads.json").display().to_string(),
        );
        let start = || agent(config.clone(), Arc::new(SessionStore::load(dir.path())));
        let mut verify = context(&dir.path().join("verify"));
        verify.navigator = Some(NavigatorContext {
            sequence_id: uuid::Uuid::new_v4(),
            parent: request().location.to_string(),
            round: 1,
            task: NavigatorTask::Verify(NavigatorStep::ProjectStatus, "report".into()),
            targets: Default::default(),
        });
        assert!(start().run(&request(), &verify).await.unwrap().success);

        let mut discussion = context(&dir.path().join("goal"));
        discussion.navigator_follow_up = true;
        discussion.follow_up = true;
        assert!(start().run(&request(), &discussion).await.unwrap().success);

        let turns = turn_params(&log);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["threadId"], turns[1]["threadId"]);
        assert!(
            std::fs::read_to_string(log)
                .unwrap()
                .contains("thread/resume")
        );
    }

    #[tokio::test]
    async fn new_conversations_start_distinct_sessions_and_resume_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let mut config = base_config(&log);
        config.env.insert(
            "FAKE_CODEX_THREADS".into(),
            dir.path().join("threads.json").display().to_string(),
        );
        let agent = agent(config, Arc::clone(&sessions));

        // Both forge conversations use the same workspace and adapter. Each
        // must start its own backend thread, then resume only that thread.
        for number in [1, 2, 1, 2] {
            let mut ctx = context(dir.path());
            ctx.issue_number = Some(number);
            let mut req = request();
            req.location = format!("https://forge.example.com/o/r/issues/{number}")
                .parse()
                .unwrap();
            assert!(agent.run(&req, &ctx).await.unwrap().success);
        }

        let first = sessions.get("codex", "forgejo:o/r:1").unwrap();
        let second = sessions.get("codex", "forgejo:o/r:2").unwrap();
        assert_ne!(first, second);
        let calls: Vec<Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|call| {
                matches!(
                    call["method"].as_str(),
                    Some("thread/start" | "thread/resume")
                )
            })
            .collect();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0]["method"], "thread/start");
        assert_eq!(calls[1]["method"], "thread/start");
        for (call, expected) in calls[2..].iter().zip([&first, &second]) {
            assert_eq!(call["method"], "thread/resume");
            assert_eq!(call["params"]["threadId"].as_str(), Some(expected.as_str()));
        }
        let turns = turn_params(&log);
        let ids: Vec<_> = turns
            .iter()
            .map(|turn| turn["threadId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                first.as_str(),
                second.as_str(),
                first.as_str(),
                second.as_str()
            ]
        );
    }

    fn turn_params(log: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|request| request["method"] == "turn/start")
            .map(|request| request["params"].clone())
            .collect()
    }

    /// The effective effort the server reported on each `thread/resume`.
    fn resumed_efforts(effective_log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(effective_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn sends_the_requested_effort_on_each_turn() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let mut config = base_config(&log);
        config
            .env
            .insert("FAKE_CODEX_CONFIG_EFFORT".into(), "low".into());
        let agent = agent(config, Arc::clone(&sessions));

        let mut ctx = context(dir.path());
        for effort in ["max", "ultra", "persistent"] {
            ctx.effort = Some(effort.into());
            let outcome = agent.run(&request(), &ctx).await.unwrap();
            assert!(outcome.success);
            assert_eq!(outcome.effort.as_deref(), Some(effort));
        }
        // Without an effort the turn sends the configured default explicitly.
        ctx.effort = None;
        assert!(agent.run(&request(), &ctx).await.unwrap().success);

        let turns = turn_params(&log);
        assert_eq!(turns.len(), 4, "{turns:?}");
        assert_eq!(ctx.reported_effort.lock().unwrap().as_deref(), Some("low"));
        assert_eq!(turns[0]["effort"], "max");
        assert_eq!(turns[1]["effort"], "ultra");
        assert_eq!(turns[2]["effort"], "persistent");
        assert_eq!(turns[3]["effort"], "low", "{turns:?}");
    }

    #[tokio::test]
    async fn clearing_an_effort_restores_the_default_on_a_resumed_thread() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let effective_log = dir.path().join("effective.log");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let mut config = base_config(&log);
        config
            .env
            .insert("FAKE_CODEX_CONFIG_EFFORT".into(), "low".into());
        config.env.insert(
            "FAKE_CODEX_STATE".into(),
            dir.path().join("state.json").display().to_string(),
        );
        config.env.insert(
            "FAKE_CODEX_EFFECTIVE_LOG".into(),
            effective_log.display().to_string(),
        );
        let agent = agent(config, Arc::clone(&sessions));
        let mut ctx = context(dir.path());

        // Set `high`, then clear it. Each run is a new app-server process that
        // resumes the same thread.
        ctx.effort = Some("high".into());
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        ctx.effort = None;
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        assert!(agent.run(&request(), &ctx).await.unwrap().success);

        // The resume before the clearing turn still sees `high`; after the
        // clearing turn the thread is back on the configured `low`.
        assert_eq!(resumed_efforts(&effective_log), ["high", "low"]);
        let turns = turn_params(&log);
        assert_eq!(turns[1]["effort"], "low", "{turns:?}");
        assert_eq!(turns[2]["effort"], "low", "{turns:?}");
        ctx.ascension = 2;
        for _ in 0..2 {
            let outcome = agent.run(&request(), &ctx).await.unwrap();
            assert_eq!(outcome.effort.as_deref(), Some("high"));
        }
        let turns = turn_params(&log);
        assert_eq!(turns[3]["effort"], "high");
        assert_eq!(turns[4]["effort"], "high");
        ctx.is_orchestrator = true;
        ctx.orchestrator_targets = Some(crate::agent::fixtures::orchestrator_targets());
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        assert_eq!(turn_params(&log)[5]["effort"], "low");
        // The conversation itself was kept.
        assert_eq!(
            sessions.get("codex", "forgejo:o/r:1").as_deref(),
            Some("thread-1")
        );
    }

    #[tokio::test]
    async fn clearing_an_effort_falls_back_to_the_model_default() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log.jsonl");
        let effective_log = dir.path().join("effective.log");
        let mut config = base_config(&log);
        config
            .env
            .insert("FAKE_CODEX_MODEL_EFFORT".into(), "medium".into());
        config.env.insert(
            "FAKE_CODEX_STATE".into(),
            dir.path().join("state.json").display().to_string(),
        );
        config.env.insert(
            "FAKE_CODEX_EFFECTIVE_LOG".into(),
            effective_log.display().to_string(),
        );
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let mut ctx = context(dir.path());

        ctx.effort = Some("high".into());
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        // No `model_reasoning_effort` is configured, so the model's own default
        // is restored.
        ctx.effort = None;
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        assert!(agent.run(&request(), &ctx).await.unwrap().success);
        assert_eq!(resumed_efforts(&effective_log), ["high", "medium"]);

        // A model the server does not list has no known default: nothing is
        // sent rather than a guessed value.
        let mut unlisted = context(dir.path());
        unlisted.model = Some("gpt-unlisted".into());
        assert!(agent.run(&request(), &unlisted).await.unwrap().success);
        let turns = turn_params(&log);
        assert_eq!(turns.len(), 4, "{turns:?}");
        assert_eq!(turns[1]["effort"], "medium", "{turns:?}");
        assert!(turns[3].get("effort").is_none(), "{turns:?}");
    }

    #[tokio::test]
    async fn missing_server_model_remains_unknown_on_start_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_OMIT_MODEL".into(), "1".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let mut ctx = context(dir.path());
        ctx.model = Some("requested".into());
        for _ in 0..2 {
            *ctx.reported_model.lock().unwrap() = Some("stale".into());
            let outcome = agent.run(&request(), &ctx).await.unwrap();
            assert!(outcome.success);
            assert_eq!(outcome.model, None);
            assert_eq!(*ctx.reported_model.lock().unwrap(), None);
        }
    }

    #[tokio::test]
    async fn response_stream_retries_are_bounded_and_do_not_replay_tools() {
        for (failures, tool, expected, success) in [
            (1, false, 2, true),
            (9, false, 3, false),
            (1, true, 1, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log.jsonl");
            let mut config = base_config(&log);
            config
                .env
                .insert("FAKE_CODEX_TRANSPORT_FAILURES".into(), failures.to_string());
            if tool {
                config
                    .env
                    .insert("FAKE_CODEX_TOOL_STARTED".into(), "1".into());
            }
            let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
            let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
            assert_eq!(outcome.success, success, "{outcome:?}");
            assert_eq!(outcome.replay_unsafe, tool);
            let calls = std::fs::read_to_string(log).unwrap();
            assert_eq!(
                calls
                    .lines()
                    .filter(|line| line.contains("turn/start"))
                    .count(),
                expected
            );
            assert_eq!(
                calls
                    .lines()
                    .filter(|line| line.contains("thread/start"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn failed_turn_is_reported_with_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_STATUS".into(), "failed".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.model.as_deref(), Some("codex-default"));
        assert!(outcome.summary.contains("failed"), "{outcome:?}");
        assert!(outcome.summary.contains("refused"), "{outcome:?}");
    }

    #[tokio::test]
    async fn failed_turn_preserves_structured_quota_and_retry_details() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_STATUS".into(), "failed".into());
        config.env.insert(
            "FAKE_CODEX_ERROR".into(),
            json!({
                "message": "Request cannot be completed",
                "codexErrorInfo": "usageLimitExceeded",
                "additionalDetails": "Try again in 2 minutes"
            })
            .to_string(),
        );
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
        assert!(!outcome.success);
        assert!(outcome.summary.contains("Request cannot be completed"));
        assert!(crate::agent::capacity::is_capacity_limited(
            &outcome.summary,
            &[]
        ));
        assert_eq!(
            crate::agent::capacity::retry_after(&outcome.summary, chrono::Utc::now()),
            Some(Duration::from_secs(120))
        );
    }

    #[tokio::test]
    async fn failed_turn_preserves_local_reset_times_in_text_fields() {
        use chrono::{Local, TimeZone};
        let now = Local
            .with_ymd_and_hms(2026, 9, 13, 18, 11, 0)
            .single()
            .unwrap()
            .to_utc();
        for field in ["message", "additionalDetails"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = base_config(&dir.path().join("log.jsonl"));
            config
                .env
                .insert("FAKE_CODEX_STATUS".into(), "failed".into());
            let mut error =
                json!({"message": "Request failed", "codexErrorInfo": "usageLimitExceeded"});
            error[field] = json!("Try again at Sep 13th, 2026 7:11 PM.");
            config
                .env
                .insert("FAKE_CODEX_ERROR".into(), error.to_string());
            let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
            let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
            assert!(!outcome.success);
            assert!(crate::agent::capacity::is_capacity_limited(
                &outcome.summary,
                &[]
            ));
            assert_eq!(
                crate::agent::capacity::retry_after(&outcome.summary, now),
                Some(Duration::from_secs(3600)),
                "{field}: {}",
                outcome.summary
            );
        }
    }

    #[tokio::test]
    async fn a_slow_turn_times_out_and_is_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config.timeout_secs = Some(1);
        config.env.insert("FAKE_CODEX_DELAY".into(), "10".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
        assert!(!outcome.success);
        assert!(outcome.summary.contains("timed out"), "{outcome:?}");
    }

    #[tokio::test]
    async fn a_server_request_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config.env.insert("FAKE_CODEX_APPROVAL".into(), "1".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let outcome = agent.run(&request(), &context(dir.path())).await.unwrap();
        assert!(outcome.success, "{outcome:?}");
    }

    #[tokio::test]
    async fn a_rejected_steer_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_REJECT_STEER".into(), "1".into());
        let agent = Arc::new(agent(config, Arc::new(SessionStore::load(dir.path()))));
        let ctx = context(dir.path());
        let run = {
            let agent = Arc::clone(&agent);
            let request = request();
            let ctx = ctx.clone();
            tokio::spawn(async move { agent.run(&request, &ctx).await })
        };
        wait_for_active_turn(&agent, &ctx).await;
        assert!(agent.follow_up(&request(), &ctx).await.unwrap().is_none());
        run.await.unwrap().unwrap();
    }

    /// Wait until the spawned run has an active turn accepting steers.
    async fn wait_for_active_turn(agent: &Arc<CodexAppServerAgent>, ctx: &AgentContext) {
        for _ in 0..500 {
            let live = agent.live.lock().unwrap().get(&agent.map_key(ctx)).cloned();
            if live.is_some_and(|live| live.active_turn.lock().unwrap().is_some()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("codex turn did not become active");
    }

    /// Cancelling the run (an operator terminating the thread) must stop the
    /// app-server process and unregister it. A turn that is still held open
    /// must not stay steerable or running after the cancellation returns.
    #[tokio::test]
    async fn cancelling_a_held_turn_stops_its_process_and_unregisters_it() {
        use crate::agent::wire::test_support::{read_pid, wait_until_exited};
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_PID_FILE".into(), pid_file.display().to_string());
        let agent = Arc::new(agent(config, Arc::new(SessionStore::load(dir.path()))));
        let ctx = context(dir.path());
        let run = {
            let agent = Arc::clone(&agent);
            let request = request();
            let ctx = ctx.clone();
            tokio::spawn(async move { agent.run(&request, &ctx).await })
        };
        wait_for_active_turn(&agent, &ctx).await;
        let pid = read_pid(&pid_file).await;

        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        assert_eq!(
            agent.live_agents(),
            0,
            "the cancelled process stays registered"
        );
        assert!(agent.follow_up(&request(), &ctx).await.unwrap().is_none());
        wait_until_exited(pid).await;
    }

    #[tokio::test]
    async fn a_turn_dying_after_start_fails_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_EXIT_AFTER_TURN_START".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_TOOL_STARTED".into(), "1".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            agent.run(&request(), &context(dir.path())),
        )
        .await
        .expect("a dead app-server must not hang the turn")
        .unwrap();
        assert!(!outcome.success);
        assert!(outcome.summary.contains("exited"), "{outcome:?}");
        assert!(outcome.replay_unsafe);
    }

    #[tokio::test]
    async fn an_unacknowledged_steer_is_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_STEER_DELAY".into(), "1".into());
        let agent = Arc::new(agent(config, Arc::new(SessionStore::load(dir.path()))));
        let ctx = context(dir.path());
        let run = {
            let agent = Arc::clone(&agent);
            let request = request();
            let ctx = ctx.clone();
            tokio::spawn(async move { agent.run(&request, &ctx).await })
        };
        wait_for_active_turn(&agent, &ctx).await;

        let receipt = agent
            .follow_up_with_deadline(&request(), &ctx, Duration::from_millis(200))
            .await
            .unwrap()
            .expect("an unacknowledged steer must not be queued for replay");
        assert!(!receipt.notice.contains("Merged"), "{}", receipt.notice);
        assert!(
            receipt.notice.contains("not confirmed"),
            "{}",
            receipt.notice
        );
        let outcome = run.await.unwrap().unwrap();
        assert!(outcome.success, "{outcome:?}");
    }

    #[tokio::test]
    async fn a_steer_disconnect_is_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config
            .env
            .insert("FAKE_CODEX_WAIT_FOR_STEER".into(), "1".into());
        config
            .env
            .insert("FAKE_CODEX_STEER_EXIT".into(), "1".into());
        let agent = Arc::new(agent(config, Arc::new(SessionStore::load(dir.path()))));
        let ctx = context(dir.path());
        let run = {
            let agent = Arc::clone(&agent);
            let request = request();
            let ctx = ctx.clone();
            tokio::spawn(async move { agent.run(&request, &ctx).await })
        };
        wait_for_active_turn(&agent, &ctx).await;

        let receipt = agent
            .follow_up_with_deadline(&request(), &ctx, Duration::from_millis(500))
            .await
            .unwrap()
            .expect("a disconnected steer must not be queued for replay");
        assert!(!receipt.notice.contains("Merged"), "{}", receipt.notice);
        let outcome = run.await.unwrap().unwrap();
        assert!(!outcome.success, "{outcome:?}");
    }

    #[tokio::test]
    async fn a_turn_start_error_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config(&dir.path().join("log.jsonl"));
        config.env.insert("FAKE_CODEX_FAIL_TURN".into(), "1".into());
        let agent = agent(config, Arc::new(SessionStore::load(dir.path())));
        let error = agent
            .run(&request(), &context(dir.path()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("turn start failed"), "{error}");
    }

    #[tokio::test]
    async fn follow_up_without_a_live_turn_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let agent = agent(base_config(&dir.path().join("log.jsonl")), sessions);
        assert!(
            agent
                .follow_up(&request(), &context(dir.path()))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn registry_uses_app_server_overrides_without_retrying_exec() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake.sh");
        std::fs::write(&fake, "#!/bin/sh\necho \"$*\" >> launches\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = crate::config::AgentConfig {
            command: Some(fake.display().to_string()),
            args: Some(vec!["-c".into(), "model_provider=test".into()]),
            ..Default::default()
        };
        let mut cfg = crate::config::Config::default();
        cfg.session.dir = dir.path().to_owned();
        cfg.agents.overrides.insert("codex".into(), config);
        cfg.validate_agent_backends().unwrap();
        let registry = crate::agent::AgentRegistry::from_config(&cfg);
        let agent = registry.get("codex").unwrap();
        let error = agent
            .run(&request(), &context(dir.path()))
            .await
            .unwrap_err();
        assert!(wire::is_unsupported(&error), "{error}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("launches")).unwrap(),
            "app-server --listen stdio:// -c model_provider=test\n"
        );
    }
}
