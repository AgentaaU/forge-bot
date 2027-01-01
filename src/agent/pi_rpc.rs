//! Long-lived Pi RPC agent pool.
//!
//! `pi --mode rpc` is a persistent JSONL-controlled process. Instead of
//! spawning a fresh `pi` per request, this adapter keeps a pool of them: an
//! incoming request reuses an idle agent, and a new agent is spawned when none
//! is available. The pool has no limit of its own; the single global
//! `[session] workers` count caps how many agents may live at once. Idle
//! agents are evicted after a configurable TTL.
//!
//! Reuse requires the same mounted thread directory, workspace, user
//! and model. A process keeps its mount namespace until it exits, even
//! when session sharing is enabled. Navigator tasks use their own sessions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::agent::prompt::{build_follow_up_prompt, build_prompt};
use crate::agent::session::SessionStore;
use crate::agent::{
    Agent, AgentContext, AgentOutcome, AgentRequest, LiveOutput, SteerReceipt, TokenUsage,
    conversation_key,
};
use crate::config::PiRpcConfig;
use crate::error::{BotError, Result};
use crate::executor::{ExecSpec, Prepared};

/// Environment variables from the caller (an AaaU session, an interactive
/// shell, ...) that must not leak into a managed agent.
const SCRUBBED_ENV: &[&str] = &[
    "AAAU_SESSION_ID",
    "AAAU_EDITOR_SOCKET",
    "TERM_PROGRAM",
    "EDITOR",
    "VISUAL",
];

/// Per-user settings that select which `pi` process a run may reuse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchSettings<'a> {
    /// `--model` for the process, from the user's model.
    pub model: Option<&'a str>,
    /// `--thinking` for the process, from the user's effort.
    pub effort: Option<&'a str>,
    pub explicit_model: bool,
    pub explicit_effort: bool,
}

fn has_thinking_arg(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--thinking" || arg.starts_with("--thinking="))
}

/// Arguments for a `pi --mode rpc` process.
///
/// `session_id` is only used when sessions are persisted (`no_session =
/// false`), so an evicted process resumes its conversation from disk. With
/// `no_session = true` the process is explicitly ephemeral.
fn rpc_arguments(
    config: &PiRpcConfig,
    session_id: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
    if config.approve {
        args.push("--approve".to_owned());
    }
    if config.no_session {
        args.push("--no-session".to_owned());
    } else if let Some(session_id) = session_id {
        args.push("--session-id".to_owned());
        args.push(session_id.to_owned());
    }
    args.extend(config.args.iter().cloned());
    // A per-user model is appended unless the operator already set one.
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty())
        && !args
            .iter()
            .any(|arg| arg == "--model" || arg.starts_with("--model="))
    {
        args.push("--model".to_owned());
        args.push(model.to_owned());
    }
    // Likewise a per-user reasoning effort, unless the operator set `--thinking`.
    if let Some(effort) = effort.map(str::trim).filter(|effort| !effort.is_empty())
        // Persistent may be a session-only extension, not a valid CLI flag.
        && effort != "persistent"
        && !has_thinking_arg(&args)
    {
        args.push("--thinking".to_owned());
        args.push(effort.to_owned());
    }
    args
}

/// A single `pi --mode rpc` subprocess.
pub struct PiRpcClient {
    child: Child,
    writer: mpsc::UnboundedSender<Value>,
    steering: Steering,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    workspace: PathBuf,
    /// Keep the cgroup and scratch directory for the lifetime of this child.
    guard: crate::executor::RunGuard,
}

/// A cloneable handle for injecting commands into a live `pi --mode rpc`
/// process without owning its reader.
#[derive(Clone)]
pub struct PiRpcWriter {
    tx: mpsc::UnboundedSender<Value>,
    steering: Steering,
}

#[derive(Default)]
struct SteeringState {
    accepting: bool,
    pending: HashMap<String, (Instant, tokio::sync::oneshot::Sender<bool>)>,
}

type Steering = Arc<Mutex<SteeringState>>;

/// Dropping the prompt also releases waiters on cancellation or disconnect.
struct ActivePrompt(Steering);

impl ActivePrompt {
    fn start(steering: &Steering) -> Self {
        steering
            .lock()
            .expect("pi steering mutex poisoned")
            .accepting = true;
        Self(steering.clone())
    }
}

impl Drop for ActivePrompt {
    fn drop(&mut self) {
        *self.0.lock().expect("pi steering mutex poisoned") = SteeringState::default();
    }
}

impl PiRpcWriter {
    fn send(&self, value: Value) -> Result<()> {
        self.tx.send(value).map_err(|_| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "pi process is no longer accepting input".into(),
        })
    }
}

/// Backend session state reported by the live process.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionState {
    /// Window size of the selected model, in tokens.
    pub context_window: Option<u64>,
    /// Reasoning effort returned by get_state.
    pub effort: Option<String>,
    /// Whether pi-extension-persistent supports this model and transport.
    pub persistent_model: bool,
    /// Whether pi-extension-fast can request priority on this transport.
    pub fast_model: bool,
    /// Model selected by the agent, `provider/id` when the protocol names both.
    pub model: Option<String>,
    /// Exact session id the process is currently on.
    pub id: Option<String>,
    /// Session file backing the current conversation, used to switch back to it.
    pub file: Option<String>,
}

/// Match pi-extension-persistent's provider/API pairs, not just a model ID.
pub(super) fn persistent_model(model: &Value) -> bool {
    model["id"] == "gpt-6.3-astra"
        && model["reasoning"] != false
        && matches!(
            (model["provider"].as_str(), model["api"].as_str()),
            (Some("openai-codex"), Some("openai-codex-responses"))
                | (Some("openai"), Some("openai-responses"))
        )
}

impl PiRpcClient {
    /// Send one JSON command and wait for its matching `response` record.
    ///
    /// `get_state`-style queries use this too; an explicit failure response is
    /// reported as an agent error so callers cannot mistake it for success.
    async fn command(&mut self, value: Value) -> Result<Value> {
        self.command_with_events(value, |_| {}).await
    }

    async fn command_with_events(
        &mut self,
        mut value: Value,
        mut observe: impl FnMut(&Value),
    ) -> Result<Value> {
        let request_id = self.next_request_id();
        value["id"] = json!(request_id);
        self.send(&value).await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let record = self.next_record_before(Some(deadline)).await?;
            if record["type"] == "response" && record["id"].as_str() == Some(request_id.as_str()) {
                if record["success"].as_bool() == Some(false)
                    && record["data"]["cancelled"].as_bool() != Some(true)
                {
                    let reason = record["error"]
                        .as_str()
                        .unwrap_or("pi rejected the command")
                        .to_owned();
                    return Err(BotError::Agent {
                        name: "pi-rpc".into(),
                        reason,
                    });
                }
                return Ok(record);
            }
            observe(&record);
        }
    }

    /// Query the same model catalog used by Pi's model selector.
    pub async fn available_models(&mut self) -> Result<Vec<String>> {
        Ok(super::catalog::pi_models(&self.model_data().await?, false)?.models)
    }

    pub(super) async fn model_data(&mut self) -> Result<Value> {
        let mut record = self
            .command(json!({"type": "get_available_models"}))
            .await?;
        Ok(record["data"].take())
    }

    /// A slash command without its extension could become an ordinary model
    /// prompt. Require the registered handler, including when bundled in a distro.
    async fn has_extension_command(&mut self, name: &str, entry: &str) -> Result<bool> {
        let record = self.command(json!({"type":"get_commands"})).await?;
        let commands = record["data"]["commands"]
            .as_array()
            .ok_or_else(|| BotError::Agent {
                name: "pi-rpc".into(),
                reason: "Pi did not return a list of commands".into(),
            })?;
        Ok(commands.iter().any(|cmd| {
            cmd["name"] == name
                && cmd["source"] == "extension"
                && cmd["sourceInfo"]["path"]
                    .as_str()
                    .is_some_and(|path| Path::new(path).ends_with(entry))
        }))
    }

    pub(super) async fn has_persistent_extension(&mut self) -> bool {
        self.has_extension_command("thinking", "pi-extension-persistent/index.ts")
            .await
            .unwrap_or(false)
    }

    async fn apply_fast_mode(&mut self, state: &SessionState, enabled: bool) -> Result<()> {
        if !state.fast_model
            || !self
                .has_extension_command("fast", "pi-extension-fast/index.ts")
                .await?
        {
            if !enabled {
                return Ok(());
            }
            let reason = if state.fast_model {
                "Pi fast mode requires the pi-extension-fast /fast command"
            } else {
                "Pi fast mode requires an openai-codex model using openai-codex-responses"
            };
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: reason.into(),
            });
        }

        // The preference persists on the session branch. Never toggle it: a
        // resumed session may already be on, even after an Admin reset.
        let command = if enabled { "/fast on" } else { "/fast off" };
        let mut confirmed = false;
        let response = self
            .command_with_events(json!({"type":"prompt", "message":command}), |event| {
                // Only notify is emitted when the preference is unchanged.
                if event["type"] == "extension_ui_request"
                    && event["method"] == "notify"
                    && let Some(message) = event["message"].as_str()
                    && message.starts_with("Fast: ")
                {
                    confirmed = if enabled {
                        message.starts_with("Fast: on.")
                    } else {
                        message == "Fast: off"
                    };
                }
            })
            .await?;
        if response["success"] != true || response["data"]["disposition"] != "handled" || !confirmed
        {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: format!("Pi did not confirm {command} for this session"),
            });
        }
        Ok(())
    }

    async fn enable_persistent(&mut self) -> Result<()> {
        // The extension leaves get_state.thinkingLevel at the native level.
        // Require a fresh status from this command as well as local handling.
        let mut enabled = false;
        let response = self
            .command_with_events(
                json!({"type":"prompt", "message":"/thinking persistent"}),
                |event| {
                    if event["type"] == "extension_ui_request"
                        && event["method"] == "setStatus"
                        && event["statusKey"] == "persistent"
                    {
                        enabled = event["statusText"] == "persistent";
                    }
                },
            )
            .await?;
        if response["success"] != true || response["data"]["disposition"] != "handled" || !enabled {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: "Pi did not confirm persistent thinking for this session".into(),
            });
        }
        Ok(())
    }

    /// Read the live process's session state: the selected model, the exact
    /// session id, and the file backing it.
    pub async fn session_state(&mut self) -> Result<SessionState> {
        let record = self.command(json!({ "type": "get_state" })).await?;
        let data = &record["data"];
        let model = &data["model"];
        let provider = model["provider"].as_str().unwrap_or_default();
        let api = model["api"].as_str().unwrap_or_default();
        if record["success"] != true
            || data["cancelled"] == true
            || provider.is_empty()
            || (provider == "openai-codex" && api.is_empty())
        {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: "Pi did not confirm the active model transport in get_state".into(),
            });
        }
        let model = model["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| format!("{provider}/{id}"));
        Ok(SessionState {
            context_window: data["model"]["contextWindow"].as_u64(),
            persistent_model: persistent_model(&data["model"]),
            fast_model: provider == "openai-codex" && api == "openai-codex-responses",
            effort: data["thinkingLevel"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned),
            model,
            id: data["sessionId"].as_str().map(str::to_owned),
            file: data["sessionFile"].as_str().map(str::to_owned),
        })
    }

    pub(super) async fn available_thinking_levels(&mut self) -> Result<Vec<String>> {
        let response = self
            .command(json!({"type": "get_available_thinking_levels"}))
            .await?;
        Vec::deserialize(&response["data"]["levels"]).map_err(|_| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "Pi did not return a list of thinking levels".into(),
        })
    }

    async fn shifted_thinking_level(&mut self, baseline: &str, offset: i8) -> Result<String> {
        if offset == 0 {
            return Ok(baseline.to_owned());
        }
        let available = self.available_thinking_levels().await?;
        // Keep Ascension's ordering and bounds even if Pi also offers off,
        // minimal or max. Some models support only a subset of this ladder.
        let ladder: Vec<_> = super::EFFORT_LEVELS
            .iter()
            .copied()
            .filter(|level| available.iter().any(|name| name == level))
            .collect();
        Ok(super::shift_on_ladder(&ladder, baseline.into(), offset))
    }

    async fn apply_thinking_level(&mut self, state: &SessionState, level: &str) -> Result<()> {
        let available = self.available_thinking_levels().await?;
        if available.iter().any(|name| name == level) {
            if state.effort.as_deref() != Some(level) {
                self.set_thinking_level(level).await?;
            }
            Ok(())
        } else if level == "persistent"
            && state.persistent_model
            && self.has_persistent_extension().await
        {
            self.enable_persistent().await
        } else {
            Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: format!(
                    "Pi does not support the explicitly requested effort `{level}` for the active model"
                ),
            })
        }
    }

    async fn set_thinking_level(&mut self, level: &str) -> Result<()> {
        self.command(json!({"type": "set_thinking_level", "level": level}))
            .await?;
        // A successful response alone doesn't tell us which level Pi applied.
        if self.session_state().await?.effort.as_deref() != Some(level) {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: format!("Pi did not apply thinking level {level}"),
            });
        }
        Ok(())
    }

    /// Start a fresh session in this process, discarding the previous
    /// conversation's context. Used when a new thread is assigned to an already
    /// running pooled agent.
    pub async fn new_session(&mut self) -> Result<()> {
        let record = self.command(json!({ "type": "new_session" })).await?;
        if record["data"]["cancelled"].as_bool() == Some(true) {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: "pi canceled the new session".into(),
            });
        }
        Ok(())
    }

    /// Load `path` as the process's active session, restoring a conversation
    /// that ran on an earlier process.
    pub async fn switch_session(&mut self, path: &str) -> Result<()> {
        let record = self
            .command(json!({ "type": "switch_session", "sessionPath": path }))
            .await?;
        if record["data"]["cancelled"].as_bool() == Some(true) {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: "pi canceled the session switch".into(),
            });
        }
        Ok(())
    }
    /// Spawn a new RPC agent in `workspace`.
    ///
    /// When `session_id` is set (and sessions are persisted) the process is
    /// started with `--session-id <id>`, so an evicted or restarted agent can
    /// resume the same on-disk conversation instead of cold-starting.
    pub fn spawn(
        config: &PiRpcConfig,
        workspace: &Path,
        credentials: &[(String, String)],
        session_id: Option<&str>,
        executor: &crate::executor::Executor,
        host_user: Option<&str>,
        settings: LaunchSettings<'_>,
    ) -> Result<Self> {
        let mut env: Vec<(String, String)> = config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.extend(credentials.iter().cloned());
        let mut launch_config = config.clone();
        for (explicit, flag) in [
            (settings.explicit_model, "--model"),
            (settings.explicit_effort, "--thinking"),
        ] {
            if explicit {
                let mut args = std::mem::take(&mut launch_config.args).into_iter();
                while let Some(arg) = args.next() {
                    if arg == flag {
                        args.next();
                    } else if !arg.strip_prefix(flag).is_some_and(|v| v.starts_with('=')) {
                        launch_config.args.push(arg);
                    }
                }
            }
        }
        // Validate mentions over RPC after Pi selects or resumes the model.
        // An unsupported CLI level can abort startup or seed a new session.
        let launch_effort = settings.effort.filter(|_| !settings.explicit_effort);
        let spec = ExecSpec {
            program: config.command.clone(),
            args: rpc_arguments(&launch_config, session_id, settings.model, launch_effort),
            env,
            cwd: (!workspace.as_os_str().is_empty()).then(|| workspace.to_path_buf()),
            host_user: host_user.map(str::to_owned),
        };
        let Prepared {
            command: mut cmd,
            guard,
        } = executor.command(&spec).map_err(|error| BotError::Agent {
            name: "pi-rpc".into(),
            reason: error.to_string(),
        })?;
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|error| BotError::Agent {
            name: "pi-rpc".into(),
            reason: format!("failed to spawn `{}`: {error}", config.command),
        })?;

        let stdin = child.stdin.take().ok_or_else(|| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "pi stdin was not captured".into(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "pi stdout was not captured".into(),
        })?;

        // Own stdin from a small writer task so a follow-up can be injected
        // while this client's reader is checked out by a run in flight.
        let (writer, mut writer_rx) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(value) = writer_rx.recv().await {
                let Ok(mut line) = serde_json::to_string(&value) else {
                    continue;
                };
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    tracing::debug!("pi stdin closed; stopping writer task");
                    break;
                }
            }
        });

        tracing::debug!(workspace = %workspace.display(), "spawned pi rpc agent");

        Ok(Self {
            child,
            writer,
            steering: Steering::default(),
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
            workspace: workspace.to_path_buf(),
            guard,
        })
    }

    /// A cloneable handle that injects commands into this process.
    pub fn writer(&self) -> PiRpcWriter {
        PiRpcWriter {
            tx: self.writer.clone(),
            steering: self.steering.clone(),
        }
    }

    /// Process id of the child, while it is alive.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Whether the child is still running.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Terminate the child and every process in its cgroup.
    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
        self.guard.kill();
    }

    fn next_request_id(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("req-{id}")
    }

    async fn send(&mut self, value: &Value) -> Result<()> {
        self.writer
            .send(value.clone())
            .map_err(|_| BotError::Agent {
                name: "pi-rpc".into(),
                reason: "pi process is no longer accepting input".into(),
            })
    }

    /// Read the next JSONL record, skipping malformed lines.
    async fn next_record(&mut self) -> Result<Option<Value>> {
        loop {
            let Some(line) = self.lines.next_line().await? else {
                return Ok(None);
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => return Ok(Some(value)),
                Err(error) => {
                    tracing::debug!(%error, "ignoring non-JSON line from pi");
                }
            }
        }
    }

    async fn next_record_before(&mut self, deadline: Option<Instant>) -> Result<Value> {
        let record = match deadline {
            Some(deadline) => {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(|| self.timeout_error())?;
                match tokio::time::timeout(remaining, self.next_record()).await {
                    Err(_) => return Err(self.timeout_error()),
                    Ok(result) => result?,
                }
            }
            None => self.next_record().await?,
        };
        let record = record.ok_or_else(|| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "pi exited before the run settled".into(),
        })?;
        // Steer responses can arrive while fetching the final assistant text.
        if record["type"] == "response"
            && let Some(id) = record["id"].as_str()
            && let Some((_, reply)) = self
                .steering
                .lock()
                .expect("pi steering mutex poisoned")
                .pending
                .remove(id)
            && let Some(success) = record["success"].as_bool()
        {
            let _ = reply.send(success);
        }
        Ok(record)
    }

    async fn drain_steers(&mut self, deadline: Option<Instant>) {
        loop {
            let last = self
                .steering
                .lock()
                .expect("pi steering mutex poisoned")
                .pending
                .values()
                .map(|(until, _)| *until)
                .max();
            let Some(last) = last else { break };
            if self
                .next_record_before(Some(deadline.map_or(last, |end| end.min(last))))
                .await
                .is_err()
            {
                break;
            }
        }
    }

    fn timeout_error(&self) -> BotError {
        BotError::Agent {
            name: "pi-rpc".into(),
            reason: format!("pi timed out (workspace {})", self.workspace.display()),
        }
    }

    /// Send a prompt and wait until `agent_settled`, returning the assistant's
    /// final text. When `timeout` is `None` the wait is unbounded: the call
    /// only returns once the agent settles or its process exits.
    pub async fn prompt(&mut self, message: &str, timeout: Option<Duration>) -> Result<String> {
        self.prompt_with_output(message, timeout, None)
            .await
            .map(|(text, _)| text)
    }

    async fn prompt_with_output(
        &mut self,
        message: &str,
        timeout: Option<Duration>,
        telemetry: Option<(&AgentContext, Option<u64>)>,
    ) -> Result<(String, TokenUsage)> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let request_id = self.next_request_id();
        self.send(&json!({
            "id": request_id,
            "type": "prompt",
            "message": message,
        }))
        .await?;

        let _active = ActivePrompt::start(&self.steering);
        let result = self.drive_prompt(request_id, deadline, telemetry).await;
        // A terminal error can be immediately followed by a steer rejection.
        // Keep the responders alive until the existing deadlines on every exit.
        self.steering
            .lock()
            .expect("pi steering mutex poisoned")
            .accepting = false;
        self.drain_steers(deadline).await;
        result
    }

    async fn drive_prompt(
        &mut self,
        mut request_id: String,
        deadline: Option<Instant>,
        telemetry: Option<(&AgentContext, Option<u64>)>,
    ) -> Result<(String, TokenUsage)> {
        let live_output = telemetry.and_then(|(context, _)| context.live_output.as_ref());
        let mut streamed = String::new();
        let mut usage = TokenUsage::default();
        let mut streamed_usage = TokenUsage::default();
        let mut assistant_error = None;
        let mut connection_retried = false;
        loop {
            let record = self.next_record_before(deadline).await?;
            match record["type"].as_str().unwrap_or_default() {
                "response" => {
                    if record["id"].as_str() == Some(request_id.as_str())
                        && record["success"].as_bool() == Some(false)
                    {
                        let error = record["error"]
                            .as_str()
                            .unwrap_or("pi rejected the prompt")
                            .to_owned();
                        return Err(BotError::Agent {
                            name: "pi-rpc".into(),
                            reason: error,
                        });
                    }
                }
                "message_update" => {
                    if let Some(event) = record.get("assistantMessageEvent") {
                        match event["type"].as_str().unwrap_or_default() {
                            "text_delta" => {
                                if let Some(delta) = event["delta"].as_str() {
                                    streamed.push_str(delta);
                                    append_live(live_output, delta);
                                }
                            }
                            // Reasoning is not part of the final reply, but
                            // showing it keeps the live view moving while the
                            // model works instead of stalling on the last
                            // assistant sentence.
                            "thinking_start" => append_live(live_output, "\n[thinking] "),
                            "thinking_delta" => {
                                if let Some(delta) = event["delta"].as_str() {
                                    append_live(live_output, delta);
                                }
                            }
                            "thinking_end" => append_live(live_output, "\n"),
                            _ => {}
                        }
                    }
                    // The partial message carries the running usage; keep it
                    // as a fallback in case the final `message_end` is missed.
                    if let Some(partial) = assistant_usage(&record["usage"]) {
                        streamed_usage = partial;
                    }
                }
                // Tool calls are where a long run spends most of its time.
                // Without them the live output freezes on the last assistant
                // sentence for minutes or hours (issue #200).
                "tool_execution_start" => {
                    let name = record["toolName"].as_str().unwrap_or("tool");
                    let summary = format_tool_call(name, &record["args"]);
                    append_live(live_output, &format!("\n$ {summary}\n"));
                }
                "tool_execution_end" => {
                    if record["isError"].as_bool().unwrap_or(false) {
                        append_live(live_output, "  [tool error]\n");
                    } else if let Some(result) = summarize_tool_result(&record["result"]) {
                        for line in result.lines() {
                            append_live(live_output, &format!("  {line}\n"));
                        }
                    }
                }
                "compaction_end" | "auto_compaction_end" => {
                    if let Some((context, _)) = telemetry
                        && record["result"].is_object()
                        && record["aborted"] != true
                        && record["errorMessage"].is_null()
                    {
                        context.record_compression();
                    }
                }
                "message_end" => {
                    let message = &record["message"];
                    if message["role"] == "assistant" {
                        if let Some((context, window)) = telemetry {
                            // Pi emits empty usage even when a failed call never reached the model.
                            let failed =
                                matches!(message["stopReason"].as_str(), Some("error" | "aborted"));
                            let used = assistant_tokens(&message["usage"])
                                .filter(|&tokens| !failed || tokens > 0);
                            context.report_context(used, window);
                        }
                        assistant_error = if message["stopReason"] == "error" {
                            Some(
                                message["errorMessage"]
                                    .as_str()
                                    .unwrap_or("pi assistant failed")
                                    .to_owned(),
                            )
                        } else {
                            None
                        };
                        // A provider limit must reach the queue immediately, even
                        // if pi keeps its process alive or schedules local retries.
                        if let Some(error) = &assistant_error
                            && crate::agent::capacity::is_capacity_limited(error, &[])
                        {
                            return Err(BotError::Agent {
                                name: "pi-rpc".into(),
                                reason: error.clone(),
                            });
                        }
                    }
                    if let Some(settled) = assistant_usage(&record["message"]["usage"]) {
                        usage.prompt_tokens += settled.prompt_tokens;
                        usage.cached_tokens += settled.cached_tokens;
                    }
                }
                "auto_retry_start" => {
                    if let Some(error) = record["errorMessage"].as_str()
                        && crate::agent::capacity::is_capacity_limited(error, &[])
                    {
                        return Err(BotError::Agent {
                            name: "pi-rpc".into(),
                            reason: error.to_owned(),
                        });
                    }
                }
                "auto_retry_end" => {
                    if record["success"] == false {
                        let error = record["finalError"]
                            .as_str()
                            .unwrap_or("pi retries exhausted")
                            .to_owned();
                        if crate::agent::capacity::is_capacity_limited(&error, &[]) {
                            return Err(BotError::Agent {
                                name: "pi-rpc".into(),
                                reason: error,
                            });
                        }
                        // Exhausting one retry sequence does not settle the
                        // session: Pi can still recover through compaction,
                        // extensions, or queued work. Keep consuming events
                        // until agent_settled before failing this run.
                        assistant_error = Some(error);
                    } else if record["success"] == true {
                        assistant_error = None;
                    }
                }
                "agent_settled" => {
                    self.steering
                        .lock()
                        .expect("pi steering mutex poisoned")
                        .accepting = false;
                    if let Some(error) = assistant_error.take() {
                        // Pi may exhaust its own retries during a temporary
                        // outage. Give this session one chance to continue
                        // before the queue falls back to a different adapter.
                        if !connection_retried
                            && !record["aborted"].as_bool().unwrap_or(false)
                            && error.trim().eq_ignore_ascii_case("Connection error.")
                        {
                            self.drain_steers(deadline).await;
                            connection_retried = true;
                            append_live(
                                live_output,
                                "\n[connection error; retrying in the same session]\n",
                            );
                            tracing::warn!(%error, "retrying settled pi connection failure");
                            let delay = Duration::from_secs(1);
                            if let Some(deadline) = deadline {
                                let remaining = deadline
                                    .checked_duration_since(Instant::now())
                                    .ok_or_else(|| self.timeout_error())?;
                                if remaining <= delay {
                                    tokio::time::sleep(remaining).await;
                                    return Err(self.timeout_error());
                                }
                            }
                            tokio::time::sleep(delay).await;
                            request_id = self.next_request_id();
                            self.send(&json!({
                                "id": request_id,
                                "type": "prompt",
                                "message": "The previous assistant turn ended with a temporary connection error. Continue the existing task from the current session state, checking completed work before repeating any actions.",
                                "streamingBehavior": "followUp",
                            }))
                            .await?;
                            self.steering
                                .lock()
                                .expect("pi steering mutex poisoned")
                                .accepting = true;
                            streamed.clear();
                            streamed_usage = TokenUsage::default();
                            continue;
                        }
                        return Err(BotError::Agent {
                            name: "pi-rpc".into(),
                            reason: error,
                        });
                    }
                    break;
                }
                _ => {}
            }
        }

        // Prefer pi's authoritative final message; fall back to the stream.
        let text = match self.get_last_assistant_text(deadline).await {
            Ok(Some(text)) if !text.trim().is_empty() => text,
            _ => streamed,
        };
        if is_text_tool_call(&text) {
            return Err(BotError::Agent {
                name: "pi-rpc".into(),
                reason: "pi ended with an unexecuted tool call in its response".into(),
            });
        }
        if usage.prompt_tokens == 0 {
            usage = streamed_usage;
        }
        Ok((text, usage))
    }

    async fn get_last_assistant_text(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<String>> {
        let request_id = self.next_request_id();
        self.send(&json!({
            "id": request_id,
            "type": "get_last_assistant_text",
        }))
        .await?;

        loop {
            let record = self.next_record_before(deadline).await?;
            if record["type"] == "response" && record["id"].as_str() == Some(request_id.as_str()) {
                return Ok(record["data"]["text"].as_str().map(str::to_owned));
            }
        }
    }
}

/// Some models print a tool call as a Markdown block and report a normal stop.
/// Only classify a standalone call, since prose can legitimately quote one.
fn is_text_tool_call(text: &str) -> bool {
    let Some((opening, body)) = text.trim().split_once('\n') else {
        return false;
    };
    let Some((payload, closing)) = body.rsplit_once('\n') else {
        return false;
    };
    opening.trim_end() == "```tool_call"
        && closing.trim() == "```"
        && serde_json::from_str::<Value>(payload).is_ok_and(|call| {
            call["name"].as_str().is_some_and(|name| !name.is_empty())
                && call["arguments"].is_object()
        })
}

/// Pi can supply zero when the provider omits its total. Reconstruct it
/// from complete counters, including cache reads and writes exactly once.
fn assistant_tokens(usage: &Value) -> Option<u64> {
    let total = usage["totalTokens"].as_u64();
    let counters = ["input", "output", "cacheRead", "cacheWrite"];
    if total.is_some_and(|n| n > 0) || counters.iter().all(|key| usage.get(*key).is_none()) {
        return total;
    }
    counters
        .into_iter()
        .try_fold(0u64, |sum, key| sum.checked_add(usage[key].as_u64()?))
}

/// Read one pi usage object (`input` = cache miss, `cacheRead` = cache hit).
///
/// Returns `None` when the object carries neither field, so an unrelated
/// `message_end` (for example a tool result) does not count as a zero-token
/// model call.
fn assistant_usage(value: &Value) -> Option<TokenUsage> {
    let input = value["input"].as_u64();
    let cached = value["cacheRead"].as_u64();
    if input.is_none() && cached.is_none() {
        return None;
    }
    let input = input.unwrap_or(0);
    let cached = cached.unwrap_or(0);
    Some(TokenUsage {
        prompt_tokens: input + cached,
        cached_tokens: cached,
    })
}

/// Append to the shared live buffer when the status page is watching.
fn append_live(live_output: Option<&LiveOutput>, text: &str) {
    if let Some(live_output) = live_output {
        live_output.append(text.as_bytes());
    }
}

/// One-line label for a tool call, mirroring the labels the Pi CLI shows in
/// its own progress display. This is what keeps the live output useful while
/// the agent is busy inside a tool instead of producing assistant text.
fn format_tool_call(name: &str, args: &Value) -> String {
    let arg = |key: &str| args[key].as_str().unwrap_or("");
    let path = if arg("path").is_empty() {
        arg("file_path")
    } else {
        arg("path")
    };
    match name {
        "read" => {
            // Tool-start events arrive before argument validation, and Pi
            // accepts an offset of zero as the beginning of the file, so
            // normalize the offset before formatting the range.
            let offset = args["offset"].as_u64();
            let limit = args["limit"].as_u64();
            if offset.is_none() && limit.is_none() {
                format!("read {path}")
            } else {
                let start = offset.unwrap_or(1).max(1);
                match limit {
                    // A zero limit selects no lines, so show the start rather
                    // than an inverted `start-1` range.
                    Some(0) => format!("read {path}:{start}"),
                    Some(limit) => {
                        let end = start.saturating_add(limit.saturating_sub(1));
                        format!("read {path}:{start}-{end}")
                    }
                    None => format!("read {path}:{start}"),
                }
            }
        }
        "write" => format!("write {path}"),
        "edit" => format!("edit {path}"),
        "bash" => format!("bash {}", one_line(arg("command"), 80)),
        "grep" => format!("grep /{}/ in {}", arg("pattern"), or_dot(path)),
        "find" => format!("find {} in {}", arg("pattern"), or_dot(path)),
        "ls" => format!("ls {}", or_dot(path)),
        other => format!("{other} {}", one_line(&args.to_string(), 80)),
    }
}

/// Flatten a tool result's text blocks into a bounded block for the live view.
/// Returns `None` when the result has no text to show.
fn summarize_tool_result(result: &Value) -> Option<String> {
    let mut text = String::new();
    for block in result["content"].as_array().into_iter().flatten() {
        if block["type"] == "text"
            && let Some(part) = block["text"].as_str()
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(part);
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    // Bound one result so a large file read or command dump cannot push the
    // rest of the run out of the buffer.
    const MAX: usize = 1200;
    if text.chars().count() > MAX {
        let truncated: String = text.chars().take(MAX).collect();
        text = format!("{truncated}…");
    }
    Some(text)
}

/// Collapse whitespace and truncate a value for a one-line label.
fn one_line(value: &str, limit: usize) -> String {
    let flattened = value.replace(['\n', '\t'], " ");
    let flattened = flattened.trim();
    if flattened.chars().count() > limit {
        let truncated: String = flattened.chars().take(limit).collect();
        format!("{truncated}…")
    } else {
        flattened.to_owned()
    }
}

fn or_dot(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

/// State of the pool.
#[derive(Default)]
struct PoolState {
    reaping: bool,
    agents: Vec<PoolEntry>,
    /// Conversation (issue / pull request) key -> last agent id. Prefer that
    /// agent when idle, while allowing another one to handle a busy thread.
    conversations: HashMap<String, Uuid>,
    /// Conversation -> backend session file, learned from the live process.
    /// Lets a reused process switch back to a conversation's own session.
    session_paths: HashMap<String, String>,
}

struct PoolEntry {
    id: Uuid,
    key: String,
    /// Whether the current session may carry over to another conversation.
    share_session: bool,
    pid: Option<u32>,
    workspace: PathBuf,
    /// Linux account this process runs as, so a process spawned for one user
    /// is never reused for another.
    host_user: Option<String>,
    /// Model this process was started with, so a differently configured
    /// process is never reused.
    model: Option<String>,
    /// Reasoning effort this process was started with, for the same reason.
    effort: Option<String>,
    explicit_model: bool,
    explicit_effort: bool,
    client: Option<PiRpcClient>,
    /// Writer for the live process. Kept on the entry while `client` is
    /// checked out by a run in flight, so a follow-up can be injected without
    /// spawning another agent.
    writer: Option<PiRpcWriter>,
    busy: bool,
    last_used: Instant,
}

/// Shared pool internals.
struct PoolInner {
    config: PiRpcConfig,
    /// Cap on live `pi` processes. This is the single global
    /// `[session] workers` count, not a separate pool limit.
    max_agents: usize,
    /// Conversation -> backend session id, so evicted processes resume.
    sessions: Arc<SessionStore>,
    state: Mutex<PoolState>,
    notify: Notify,
}

impl PoolInner {
    fn ttl(&self) -> Duration {
        Duration::from_secs(self.config.idle_ttl_secs.max(1))
    }

    /// Start one timer on the first idle return. Later returns cannot have
    /// earlier deadlines. Never hold the pool alive while sleeping.
    fn schedule_reap(self: &Arc<Self>, state: &mut PoolState) {
        if state.reaping {
            return;
        }
        state.reaping = true;
        let pool = Arc::downgrade(self);
        let mut delay = self.ttl();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(delay).await;
                let Some(pool) = pool.upgrade() else { return };
                let mut state = pool.state.lock().expect("pi pool mutex poisoned");
                pool.reap(&mut state);
                let Some(oldest) = state
                    .agents
                    .iter()
                    .filter(|e| !e.busy)
                    .map(|e| e.last_used)
                    .min()
                else {
                    state.reaping = false;
                    return;
                };
                delay = pool.ttl().saturating_sub(oldest.elapsed());
            }
        });
    }

    /// Drop dead or expired idle agents, and any conversation mapping whose
    /// agent no longer exists. Callers hold the state lock.
    fn reap(&self, state: &mut PoolState) {
        let ttl = self.ttl();
        state.agents.retain_mut(|entry| {
            if entry.busy {
                return true;
            }

            // Reap an idle agent that already exited (`try_wait` on liveness).
            let alive = entry
                .client
                .as_mut()
                .map(PiRpcClient::is_alive)
                .unwrap_or(false);
            if !alive {
                entry.client = None;
                return false;
            }

            if entry.last_used.elapsed() >= ttl {
                tracing::info!(
                    key = %entry.key,
                    workspace = %entry.workspace.display(),
                    pid = ?entry.pid,
                    "evicting idle pi agent"
                );
                if let Some(client) = entry.client.as_mut() {
                    client.kill();
                }
                entry.client = None;
                return false;
            }
            true
        });

        // A mapping is stale once its agent is gone. Dropping it lets the next
        // mention in that thread start a fresh agent instead of waiting for a
        // process that will never return.
        let live: HashSet<Uuid> = state.agents.iter().map(|entry| entry.id).collect();
        let before = state.conversations.len();
        state.conversations.retain(|_, id| live.contains(id));
        let evicted = before - state.conversations.len();
        if evicted > 0 {
            tracing::debug!(evicted, "evicted stale conversation mappings");
        }
    }

    /// Check out a client for `key`, spawning one if necessary.
    async fn acquire(self: &Arc<Self>, key: &str, context: &AgentContext) -> Result<PoolGuard> {
        let workspace = context.workspace.as_path();
        let host_user = context.host_user.as_deref();
        let settings = LaunchSettings {
            explicit_model: context.explicit_model,
            explicit_effort: context.explicit_effort,
            model: context.model.as_deref(),
            effort: context.effort.as_deref(),
        };
        let share_session = !self.config.session_per_conversation
            && !context.is_navigator()
            && context.repeat_id.is_none();
        let deadline = (self.config.timeout_secs != 0)
            .then(|| Instant::now() + Duration::from_secs(self.config.timeout_secs));
        // The conversation's own persisted session, if it has run before. A
        // brand-new conversation falls back to a stable deterministic id so a
        // failed first attempt does not orphan the id it just created.
        let stored_session = self.sessions.try_get("pi-rpc", key)?;

        loop {
            // Register before inspecting the pool so a release between the
            // inspection and the wait cannot be missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock().expect("pi pool mutex poisoned");
                self.reap(&mut state);

                let preferred = state.conversations.get(key).copied();
                let reusable = |entry: &PoolEntry| {
                    entry.workspace == workspace
                        && entry.host_user.as_deref() == host_user
                        && entry.model.as_deref() == settings.model
                        && entry.effort.as_deref() == settings.effort
                        && entry.explicit_model == settings.explicit_model
                        && entry.explicit_effort == settings.explicit_effort
                        && !entry.busy
                        && entry.client.as_ref().is_some_and(|client| {
                            client.guard.thread_generation() == context.executor.thread_generation()
                        })
                };
                // Check both sides so an isolated task neither inherits another
                // conversation's history nor leaves its own for the next one.
                let needs_reset =
                    |entry: &PoolEntry| entry.key != key && !(entry.share_session && share_session);
                let can_switch = |entry: &PoolEntry| {
                    !needs_reset(entry)
                        || state.session_paths.contains_key(key)
                        || stored_session.is_none()
                };
                let idle = state
                    .agents
                    .iter()
                    .position(|entry| Some(entry.id) == preferred && reusable(entry))
                    .or_else(|| {
                        state
                            .agents
                            .iter()
                            .position(|entry| reusable(entry) && can_switch(entry))
                    });
                if let Some(index) = idle {
                    let entry = &mut state.agents[index];
                    let reset_session = needs_reset(entry);
                    entry.share_session = share_session;
                    entry.busy = true;
                    entry.key = key.to_owned();
                    let id = entry.id;
                    let pid = entry.pid;
                    let client = entry.client.take();
                    // This process now belongs to `key`; a stale mapping from
                    // its previous conversation would make the pool hand it
                    // back for the wrong session.
                    state.conversations.retain(|_, value| *value != id);
                    state.conversations.insert(key.to_owned(), id);
                    tracing::debug!(
                        key,
                        pid = ?pid,
                        reset_session,
                        "reusing idle pi agent"
                    );
                    return Ok(PoolGuard {
                        inner: Arc::clone(self),
                        id,
                        client,
                        reset_session,
                        session_ready: !reset_session,
                        completed: false,
                    });
                }

                // A live process cannot change its working directory. Make
                // room for this workspace when the pool is full of idle
                // processes belonging to other workspaces.
                if state.agents.len() >= self.max_agents
                    && let Some(index) = state.agents.iter().position(|entry| !entry.busy)
                {
                    let mut evicted = state.agents.remove(index);
                    if let Some(client) = evicted.client.as_mut() {
                        client.kill();
                    }
                    state.conversations.retain(|_, id| *id != evicted.id);
                }

                if state.agents.len() < self.max_agents {
                    let id = Uuid::new_v4();
                    let session_id = if self.config.no_session {
                        None
                    } else {
                        // Resume the exact session the conversation used last,
                        // including a fresh one created by `new_session`.
                        Some(
                            stored_session
                                .clone()
                                .unwrap_or_else(|| self.sessions.deterministic_id("pi-rpc", key)),
                        )
                    };
                    let client = PiRpcClient::spawn(
                        &self.config,
                        workspace,
                        &context.credentials,
                        session_id.as_deref(),
                        context.executor.as_ref(),
                        host_user,
                        settings,
                    )?;
                    let pid = client.pid();
                    let writer = Some(client.writer());
                    state.agents.push(PoolEntry {
                        id,
                        key: key.to_owned(),
                        share_session,
                        pid,
                        workspace: workspace.to_path_buf(),
                        host_user: host_user.map(str::to_owned),
                        model: settings.model.map(str::to_owned),
                        effort: settings.effort.map(str::to_owned),
                        explicit_model: settings.explicit_model,
                        explicit_effort: settings.explicit_effort,
                        client: None,
                        writer,
                        busy: true,
                        last_used: Instant::now(),
                    });
                    state.conversations.insert(key.to_owned(), id);
                    tracing::info!(key, pid = ?pid, max = self.max_agents, "spawned pi agent");
                    return Ok(PoolGuard {
                        inner: Arc::clone(self),
                        id,
                        client: Some(client),
                        reset_session: false,
                        session_ready: true,
                        completed: false,
                    });
                }
            }

            match deadline {
                Some(deadline) => {
                    let remaining =
                        deadline
                            .checked_duration_since(Instant::now())
                            .ok_or_else(|| BotError::Agent {
                                name: "pi-rpc".into(),
                                reason: "timed out waiting for an idle pi agent".into(),
                            })?;
                    if tokio::time::timeout(remaining, notified).await.is_err() {
                        return Err(BotError::Agent {
                            name: "pi-rpc".into(),
                            reason: "timed out waiting for an idle pi agent".into(),
                        });
                    }
                }
                None => notified.await,
            }
        }
    }
}

/// A checked-out agent. Returning it to the pool happens on drop.
pub struct PoolGuard {
    inner: Arc<PoolInner>,
    id: Uuid,
    client: Option<PiRpcClient>,
    /// Set when an idle process was handed to a different conversation and
    /// must be pointed at that conversation's own session before prompting.
    reset_session: bool,
    /// False until the process has actually been moved onto this
    /// conversation's session. A guard dropped before that (a failed or
    /// interrupted reset) kills the process instead of returning it, so a
    /// retry can never prompt the previous conversation's session.
    session_ready: bool,
    /// Set only once the prompt has completed. A guard dropped before that
    /// (a cancelled run whose prompt may still be active) kills the process
    /// instead of returning it to the pool, so a later run can never reuse a
    /// process that is still working on the previous prompt.
    completed: bool,
}

impl PoolGuard {
    fn client_mut(&mut self) -> Result<&mut PiRpcClient> {
        self.client.as_mut().ok_or_else(|| BotError::Agent {
            name: "pi-rpc".into(),
            reason: "agent was invalidated".into(),
        })
    }

    /// Drop the underlying client instead of returning it to the pool.
    fn invalidate(&mut self) {
        if let Some(mut client) = self.client.take() {
            client.kill();
        }
    }
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        let client = self.client.take();
        {
            let mut state = self.inner.state.lock().expect("pi pool mutex poisoned");
            if let Some(entry) = state.agents.iter_mut().find(|entry| entry.id == self.id) {
                entry.last_used = Instant::now();
                entry.busy = false;

                let kept = match client {
                    Some(client) => {
                        let mut client = client;
                        if !self.completed {
                            // Never returned to the pool: the run ended before
                            // its prompt completed (failed or cancelled), so
                            // the process may still be busy with it.
                            client.kill();
                            entry.client = None;
                            false
                        } else if self.reset_session && !self.session_ready {
                            // Never returned to the pool: the process was
                            // reused but never moved onto the new
                            // conversation's session, so returning it would
                            // let a retry prompt the previous conversation.
                            client.kill();
                            entry.client = None;
                            false
                        } else if client.is_alive() {
                            entry.client = Some(client);
                            true
                        } else {
                            entry.client = None;
                            false
                        }
                    }
                    None => {
                        entry.client = None;
                        false
                    }
                };
                if kept {
                    self.inner.schedule_reap(&mut state);
                } else {
                    state.agents.retain(|entry| entry.id != self.id);
                    state.conversations.retain(|_, id| *id != self.id);
                }
            }
        }
        self.inner.notify.notify_waiters();
    }
}

/// Pooled Pi RPC adapter.
pub struct PiPoolAgent {
    inner: Arc<PoolInner>,
}

impl PiPoolAgent {
    /// Build the pool. `max_agents` is the single global `[session] workers`
    /// count; there is no separate pool limit.
    pub fn new(config: &PiRpcConfig, sessions: Arc<SessionStore>, max_agents: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                config: config.clone(),
                max_agents: max_agents.max(1),
                sessions,
                state: Mutex::new(PoolState::default()),
                notify: Notify::new(),
            }),
        }
    }

    /// Number of live agents (mainly useful for tests/diagnostics).
    pub fn live_agents(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("pi pool mutex poisoned")
            .agents
            .len()
    }

    /// Agent currently bound to a conversation key, if any. Internal data used
    /// to keep a thread on one instance; it is never sent to an agent.
    pub fn conversation_binding(&self, key: &str) -> Option<Uuid> {
        self.inner
            .state
            .lock()
            .expect("pi pool mutex poisoned")
            .conversations
            .get(key)
            .copied()
    }
}

#[async_trait::async_trait]
impl Agent for PiPoolAgent {
    fn name(&self) -> &str {
        "pi-rpc"
    }

    async fn run(&self, request: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
        self.run_with_checkpoint(request, context, Box::pin(async { Ok(()) }))
            .await
    }

    async fn run_with_dispatch<'a>(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: Box<dyn FnOnce() + Send + 'a>,
    ) -> Result<AgentOutcome> {
        self.run_with_checkpoint(
            request,
            context,
            Box::pin(async move {
                dispatch();
                Ok(())
            }),
        )
        .await
    }

    async fn run_with_checkpoint<'a>(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: super::Dispatch<'a>,
    ) -> Result<AgentOutcome> {
        let started = Instant::now();
        let key = conversation_key(context);

        let mut guard = self.inner.acquire(&key, context).await?;
        let prompt = build_prompt(request, context);
        let timeout = (self.inner.config.timeout_secs != 0)
            .then(|| Duration::from_secs(self.inner.config.timeout_secs));

        // A conversation with a saved session must resume it; a failed switch
        // is not a reason to silently discard its history, so the error is
        // propagated (the guard then kills the process and the saved mapping
        // survives for the next attempt). Only a genuinely new conversation
        // starts a fresh session.
        if guard.reset_session {
            let path = self
                .inner
                .state
                .lock()
                .expect("pi pool mutex poisoned")
                .session_paths
                .get(&key)
                .cloned();
            match path {
                Some(path) => guard.client_mut()?.switch_session(&path).await?,
                None => guard.client_mut()?.new_session().await?,
            }
            guard.session_ready = true;
        }

        // A failed lookup does not mean the transport lacks Fast support.
        // The branch may still need /fast off before it is safe to dispatch.
        let mut state = guard.client_mut()?.session_state().await?;
        // Remember the exact session the conversation is on so a later process
        // can resume it and a later reuse of this one can switch back to it.
        if let Some(id) = &state.id {
            self.inner.sessions.try_set("pi-rpc", &key, id)?;
        }
        if let Some(file) = &state.file {
            self.inner
                .state
                .lock()
                .expect("pi pool mutex poisoned")
                .session_paths
                .insert(key.clone(), file.clone());
        }

        let model = state.model.clone();
        *context.reported_model.lock().expect("model mutex poisoned") = model.clone();
        // An explicit request covers both the baseline and its Ascension
        // target. Neither failure may dispatch the task to a fallback.
        let effort_error = |level: &str, source| {
            if context.explicit_effort {
                BotError::RequestedEffort {
                    level: level.to_owned(),
                    source: Box::new(source),
                }
            } else {
                source
            }
        };
        let sessions = &self.inner.sessions;
        let session = state.id.as_deref().unwrap_or(&key);
        let mut saved = sessions.pi_baseline(session)?;
        // Pi writes a new level to its own session during preflight. Until
        // dispatch confirms the choice, preserve the old native baseline,
        // including any earlier interrupted Ascension adjustment.
        if context.explicit_effort
            && saved.is_none()
            && let Some(current) = state.effort.as_deref()
            && context.effort.as_deref() != Some(current)
        {
            sessions.set_pi_baseline(session, Some(current))?;
            saved = Some(current.to_owned());
        }
        // A resumed session can retain a level the active model doesn't offer.
        // Check every explicit request, even when get_state echoes that level.
        if let Some(level) = context.effort.as_ref()
            && (context.explicit_effort
                || (state.effort.as_ref() != Some(level)
                    && !has_thinking_arg(&self.inner.config.args)))
        {
            guard
                .client_mut()?
                .apply_thinking_level(&state, level)
                .await
                .map_err(|error| effort_error(level, error))?;
            state.effort = Some(level.clone());
        }

        guard
            .client_mut()?
            .apply_fast_mode(&state, context.fast_mode)
            .await?;

        // Pi starts with the unshifted launch effort or its session default.
        // After interruption the session may still hold our temporary level.
        let mut restore = None;
        if let Some(current) = state.effort.as_deref()
            && (super::EFFORT_LEVELS.contains(&current)
                || (context.effort.is_none() && saved.is_some()))
        {
            let baseline = if context.effort.is_some() {
                current
            } else {
                saved.as_deref().unwrap_or(current)
            };
            let target = guard
                .client_mut()?
                .shifted_thinking_level(baseline, context.effort_offset())
                .await
                .map_err(|error| effort_error(baseline, error))?;
            if target != baseline {
                if !context.explicit_effort || saved.is_none() {
                    sessions.set_pi_baseline(session, Some(baseline))?;
                }
                restore = Some(baseline.to_owned());
            }
            if target != current {
                guard
                    .client_mut()?
                    .set_thinking_level(&target)
                    .await
                    .map_err(|error| effort_error(&target, error))?;
                state.effort = Some(target);
            }
            if !context.explicit_effort && restore.is_none() && saved.is_some() {
                sessions.set_pi_baseline(session, None)?;
            }
        }
        *context
            .reported_effort
            .lock()
            .expect("effort mutex poisoned") = state.effort.clone();
        dispatch.await?;
        // Only a confirmed choice may replace the rollback value. If
        // cleanup fails, the confirmed selection still takes precedence
        // over the stale baseline on the next checkout.
        if context.explicit_effort
            && saved.is_some()
            && let Err(error) = sessions.set_pi_baseline(session, restore.as_deref())
        {
            tracing::warn!(%error, "could not replace Pi rollback baseline");
        }
        context.start_compression_tracking();
        match guard
            .client_mut()?
            .prompt_with_output(&prompt, timeout, Some((context, state.context_window)))
            .await
        {
            Ok((text, usage)) => {
                // Restore before returning the process to the pool. A cleanup
                // failure must not replay a prompt that already completed.
                if let Some(level) = restore {
                    match guard.client_mut()?.set_thinking_level(&level).await {
                        Ok(()) => {
                            if let Err(error) = sessions.set_pi_baseline(session, None) {
                                tracing::warn!(%error, "could not clear restored Pi baseline");
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not restore Pi thinking level");
                            guard.invalidate();
                        }
                    }
                }
                guard.completed = true;
                let mut outcome = AgentOutcome::success(text, started.elapsed());
                outcome.capture_context(context);
                outcome.model = model;
                outcome.effort = state.effort.clone();
                outcome.usage = (usage.prompt_tokens > 0).then_some(usage);
                Ok(outcome)
            }
            Err(error) => {
                guard.invalidate();
                let mut outcome = AgentOutcome::failure(error.to_string(), started.elapsed());
                outcome.capture_context(context);
                outcome.model = model;
                outcome.effort = state.effort.clone();
                Ok(outcome)
            }
        }
    }

    fn supports_effort(&self) -> bool {
        true
    }

    fn effort_offset_owner(&self) -> super::EffortOffsetOwner {
        super::EffortOffsetOwner::Adapter
    }

    fn effort_confirmation(&self, level: &str) -> Option<super::EffortConfirmation> {
        // The live model and extensions determine which mention levels work.
        super::is_effort_level(level).then_some(super::EffortConfirmation::Dispatch)
    }

    async fn follow_up(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        let key = conversation_key(context);
        let writer = {
            let state = self.inner.state.lock().expect("pi pool mutex poisoned");
            state
                .agents
                .iter()
                .find(|entry| entry.busy && entry.key == key)
                .and_then(|entry| entry.writer.clone())
        };
        let Some(writer) = writer else {
            return Ok(None);
        };

        let id = Uuid::new_v4().to_string();
        let (reply, response) = tokio::sync::oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut steering = writer.steering.lock().expect("pi steering mutex poisoned");
            if !steering.accepting {
                return Ok(None);
            }
            writer.send(json!({
                "id": id,
                "type": "steer",
                "message": build_follow_up_prompt(request, context),
            }))?;
            steering.pending.insert(id.clone(), (deadline, reply));
        }
        match tokio::time::timeout_at(deadline.into(), response).await {
            Ok(Ok(true)) => Ok(Some(SteerReceipt::merged())),
            Ok(Ok(false)) => Ok(None),
            _ => {
                writer
                    .steering
                    .lock()
                    .expect("pi steering mutex poisoned")
                    .pending
                    .remove(&id);
                Ok(Some(SteerReceipt::uncertain()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::IssueRef;
    use crate::location::ForgeKind;

    fn cfg() -> PiRpcConfig {
        PiRpcConfig {
            command: "cat".into(),
            timeout_secs: 5,
            ..Default::default()
        }
    }

    fn store() -> Arc<SessionStore> {
        Arc::new(SessionStore::default())
    }

    #[test]
    fn pi_context_requires_a_total_or_complete_counters() {
        assert_eq!(assistant_tokens(&json!({"totalTokens": 0})), Some(0));
        assert_eq!(assistant_tokens(&json!({"input": 10})), None);
        assert_eq!(
            assistant_tokens(
                &json!({"totalTokens": 0, "input": u64::MAX, "output": 1, "cacheRead": 0, "cacheWrite": 0})
            ),
            None
        );
        assert_eq!(
            assistant_tokens(&json!({"input": 10, "cacheRead": 80, "cacheWrite": 10, "output": 5})),
            Some(105)
        );
    }

    #[test]
    fn normalizes_pi_usage() {
        let usage =
            assistant_usage(&json!({"input": 100, "cacheRead": 900, "output": 12})).unwrap();
        assert_eq!(usage.prompt_tokens, 1_000);
        assert_eq!(usage.cached_tokens, 900);
        assert!((usage.hit_rate().unwrap() - 90.0).abs() < f64::EPSILON);
        // A tool-result message carries no prompt usage and must be ignored.
        assert_eq!(assistant_usage(&json!({"output": 1})), None);
    }

    #[test]
    fn migrated_permission_opt_out_omits_approve() {
        for key in ["dangerously_skip_permissions", "approve"] {
            let config: crate::config::Config =
                toml::from_str(&format!("[pi_rpc]\n{key} = false")).unwrap();
            config.validate_agent_backends().unwrap();
            let args = rpc_arguments(&config.pi_rpc, None, None, None);
            assert!(!args.iter().any(|arg| arg == "--approve"), "{key}");
        }
    }

    #[test]
    fn rpc_arguments_persist_a_session_id_by_default() {
        let config = PiRpcConfig {
            approve: true,
            no_session: false,
            ..Default::default()
        };
        let args = rpc_arguments(&config, Some("session-123"), None, None);
        assert_eq!(&args[..2], ["--mode", "rpc"]);
        assert!(args.contains(&"--approve".to_owned()));
        assert!(args.contains(&"--session-id".to_owned()));
        assert!(args.contains(&"session-123".to_owned()));
        assert!(!args.contains(&"--no-session".to_owned()));
    }

    #[test]
    fn rpc_arguments_apply_a_per_user_model() {
        let config = PiRpcConfig::default();
        let args = rpc_arguments(&config, None, Some("gpt-fast"), None);
        assert!(args.windows(2).any(|w| w == ["--model", "gpt-fast"]));

        // An operator-configured model wins.
        let config = PiRpcConfig {
            args: vec!["--model".into(), "operator".into()],
            ..Default::default()
        };
        let args = rpc_arguments(&config, None, Some("gpt-fast"), None);
        assert!(!args.contains(&"gpt-fast".to_owned()));
        assert!(args.contains(&"operator".to_owned()));
    }

    #[test]
    fn rpc_arguments_apply_a_per_user_effort() {
        let config = PiRpcConfig::default();
        let args = rpc_arguments(&config, None, None, Some("high"));
        assert!(args.windows(2).any(|w| w == ["--thinking", "high"]));
        assert!(!rpc_arguments(&config, None, None, Some("  ")).contains(&"--thinking".to_owned()));
        assert!(!rpc_arguments(&config, None, None, None).contains(&"--thinking".to_owned()));

        // An operator-configured thinking level wins.
        let config = PiRpcConfig {
            args: vec!["--thinking=off".into()],
            ..Default::default()
        };
        let args = rpc_arguments(&config, None, None, Some("high"));
        assert!(!args.contains(&"high".to_owned()));
        assert!(args.contains(&"--thinking=off".to_owned()));
    }

    #[test]
    fn rpc_arguments_are_ephemeral_when_sessions_are_disabled() {
        let config = PiRpcConfig {
            no_session: true,
            ..Default::default()
        };
        let args = rpc_arguments(&config, Some("session-123"), None, None);
        assert!(args.contains(&"--no-session".to_owned()));
        assert!(!args.iter().any(|arg| arg == "--session-id"));
    }

    #[test]
    fn session_ids_are_deterministic_per_conversation() {
        let agent = PiPoolAgent::new(&cfg(), store(), 1);
        let first = agent
            .inner
            .sessions
            .deterministic_id("pi-rpc", "forgejo:o/r:1");
        let again = agent
            .inner
            .sessions
            .deterministic_id("pi-rpc", "forgejo:o/r:1");
        let other = agent
            .inner
            .sessions
            .deterministic_id("pi-rpc", "forgejo:o/r:2");
        assert_eq!(first, again);
        assert_ne!(first, other);
    }

    #[test]
    fn prompt_includes_request() {
        let request = AgentRequest {
            location: url::Url::parse("https://forge.example.com/o/r/issues/1").unwrap(),
            message: "fix the bug".into(),
        };
        let context = AgentContext {
            repository: "o/r".into(),
            requester: "alice".into(),
            workspace: "/srv/worker/ws".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        insta::assert_snapshot!(build_prompt(&request, &context));
    }

    #[test]
    fn reaps_dead_idle_agents_but_keeps_busy_ones() {
        let agent = PiPoolAgent::new(&cfg(), store(), 1);
        let mut state = agent.inner.state.lock().unwrap();
        state.agents.push(PoolEntry {
            id: Uuid::new_v4(),
            key: "dead".into(),
            share_session: false,
            pid: None,
            workspace: PathBuf::from("/tmp"),
            host_user: None,
            model: None,
            effort: None,
            explicit_model: false,
            explicit_effort: false,
            client: None,
            writer: None,
            busy: false,
            last_used: Instant::now(),
        });
        state.agents.push(PoolEntry {
            id: Uuid::new_v4(),
            key: "busy".into(),
            share_session: false,
            pid: None,
            workspace: PathBuf::from("/tmp"),
            host_user: None,
            model: None,
            effort: None,
            explicit_model: false,
            explicit_effort: false,
            client: None,
            writer: None,
            busy: true,
            last_used: Instant::now(),
        });
        agent.inner.reap(&mut state);
        assert_eq!(state.agents.len(), 1);
        assert_eq!(state.agents[0].key, "busy");
    }

    #[test]
    fn reaps_stale_conversation_mappings() {
        let agent = PiPoolAgent::new(&cfg(), store(), 1);
        let mut state = agent.inner.state.lock().unwrap();
        let kept = Uuid::new_v4();
        state.agents.push(PoolEntry {
            id: kept,
            key: "live".into(),
            share_session: false,
            pid: None,
            workspace: PathBuf::from("/tmp"),
            host_user: None,
            model: None,
            effort: None,
            explicit_model: false,
            explicit_effort: false,
            client: None,
            writer: None,
            busy: true,
            last_used: Instant::now(),
        });
        state.conversations.insert("live".into(), kept);
        state.conversations.insert("stale".into(), Uuid::new_v4());

        agent.inner.reap(&mut state);

        assert_eq!(state.conversations.len(), 1);
        assert_eq!(state.conversations.get("live"), Some(&kept));
        assert!(!state.conversations.contains_key("stale"));
    }

    // This executable is checked in, so concurrent tests never fork while
    // another test is still writing the inode they are about to execute.
    fn fake_pi_command() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into()
    }

    fn pool_context(workspace: &Path) -> AgentContext {
        AgentContext {
            workspace: workspace.to_owned(),
            ..Default::default()
        }
    }

    /// Return a checkout to the pool the way a finished run does.
    fn release(mut guard: PoolGuard) {
        guard.completed = true;
        drop(guard);
    }

    #[tokio::test]
    async fn idle_timer_preserves_busy_client_then_reclaims_scratch_and_resumes() {
        use crate::agent::wire::test_support::wait_until_exited;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("scratch");
        let sessions = dir.path().join("sessions");
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            idle_ttl_secs: 1,
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_SCRATCH_LOG".into(), log.display().to_string());
        config
            .env
            .insert("FAKE_PI_SESSION_LOG".into(), sessions.display().to_string());
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: "http://forge.local/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            workspace: dir.path().to_owned(),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        assert!(agent.run(&request, &context).await.unwrap().success);
        let scratch = PathBuf::from(&read_sessions(&log)[0]);
        let key = conversation_key(&context);
        let id = agent.conversation_binding(&key).unwrap();
        let busy = agent.inner.acquire(&key, &context).await.unwrap();
        assert_eq!(busy.id, id);
        let pid = busy.client.as_ref().unwrap().pid().unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(agent.live_agents(), 1);
        assert!(scratch.exists());
        release(busy);
        tokio::time::timeout(Duration::from_secs(5), async {
            while agent.live_agents() != 0 || scratch.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        wait_until_exited(pid).await;
        assert!(agent.conversation_binding(&key).is_none());
        assert!(agent.run(&request, &context).await.unwrap().success);
        let ids = read_sessions(&sessions);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
        let next = PathBuf::from(&read_sessions(&log)[1]);
        assert_ne!(scratch, next);
        assert!(next.exists());
        let weak = Arc::downgrade(&agent.inner);
        drop(agent);
        assert!(weak.upgrade().is_none());
        tokio::time::timeout(Duration::from_secs(5), async {
            while next.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn busy_thread_spawns_another_agent_then_reuses_idle_one() {
        let dir = tempfile::tempdir().unwrap();

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 10,
            // Legacy workspace-level reuse: an idle process may serve a
            // different conversation and carry its session.
            session_per_conversation: false,
            ..Default::default()
        };
        config.env.insert("FAKE_PI_DELAY".into(), "1".into());
        let agent = Arc::new(PiPoolAgent::new(&config, store(), 4));

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        let key = conversation_key(&context);

        let spawn = |agent: Arc<PiPoolAgent>| {
            let request = request.clone();
            let context = context.clone();
            tokio::spawn(async move { agent.run(&request, &context).await })
        };

        let first = spawn(Arc::clone(&agent));
        // Wait for the first request to spawn and bind its agent. Poll
        // instead of sleeping a fixed amount, so the test is not
        // timing-sensitive when the suite runs under load.
        let mut bound = None;
        for _ in 0..500 {
            if let Some(id) = agent.conversation_binding(&key) {
                bound = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let bound = bound.expect("agent should be bound to the thread");
        assert_eq!(agent.live_agents(), 1);

        // The bound agent is busy, so the second request starts another one.
        let second = spawn(Arc::clone(&agent));
        for _ in 0..500 {
            if agent.live_agents() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(agent.live_agents(), 2);
        assert_ne!(agent.conversation_binding(&key), Some(bound));

        assert!(first.await.unwrap().unwrap().success);
        assert!(second.await.unwrap().unwrap().success);
        assert_eq!(agent.live_agents(), 2);

        // A different thread in the same workspace uses a free process.
        let mut other_context = context.clone();
        other_context.issue_number = Some(2);
        let outcome = agent.run(&request, &other_context).await.unwrap();
        assert!(outcome.success);
        assert_eq!(agent.live_agents(), 2);
        assert!(
            agent
                .conversation_binding(&conversation_key(&other_context))
                .is_some()
        );
    }

    #[tokio::test]
    async fn waits_only_when_pool_is_full() {
        let dir = tempfile::tempdir().unwrap();

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 10,
            ..Default::default()
        };
        config.env.insert("FAKE_PI_DELAY".into(), "1".into());
        let agent = Arc::new(PiPoolAgent::new(&config, store(), 1));
        let workspace = dir.path();
        let first = agent
            .inner
            .acquire("first", &pool_context(workspace))
            .await
            .unwrap();
        let first_id = first.id;

        let waiting_agent = Arc::clone(&agent);
        let waiting_workspace = workspace.to_path_buf();
        let waiter = tokio::spawn(async move {
            waiting_agent
                .inner
                .acquire("second", &pool_context(&waiting_workspace))
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        assert_eq!(agent.live_agents(), 1);

        release(first);
        let second = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // The freed process is reused for `second`; the new conversation's
        // session is started in the agent (see `run`) rather than by spawning
        // a second process.
        assert_eq!(second.id, first_id);
        assert_eq!(agent.conversation_binding("first"), None);
        assert_eq!(agent.conversation_binding("second"), Some(first_id));
        assert_eq!(agent.live_agents(), 1);
    }

    #[tokio::test]
    async fn reuses_idle_agent_before_spawning_for_busy_thread() {
        let dir = tempfile::tempdir().unwrap();

        let config = PiRpcConfig {
            command: fake_pi_command(),
            // Legacy workspace-level reuse, enabled explicitly here.
            session_per_conversation: false,
            ..Default::default()
        };
        let agent = PiPoolAgent::new(&config, store(), 3);
        let workspace = dir.path();
        let bound = agent
            .inner
            .acquire("thread", &pool_context(workspace))
            .await
            .unwrap();
        let other = agent
            .inner
            .acquire("other", &pool_context(workspace))
            .await
            .unwrap();
        let other_id = other.id;
        release(other);

        let reused = agent
            .inner
            .acquire("thread", &pool_context(workspace))
            .await
            .unwrap();
        assert_eq!(reused.id, other_id);
        assert_eq!(agent.live_agents(), 2);
        assert_eq!(agent.conversation_binding("thread"), Some(other_id));
        release(bound);
    }

    #[tokio::test]
    async fn interrupted_pi_shift_recovers_the_original_baseline_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("thinking");
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_THINKING_LOG".into(), log.display().to_string());
        config
            .env
            .insert("FAKE_PI_WAIT_FOR_STEER".into(), "1".into());
        let request = AgentRequest {
            location: "http://forge.local/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        };
        let mut context = AgentContext {
            workspace: dir.path().to_path_buf(),
            repository: "o/r".into(),
            issue_number: Some(1),
            ascension: 1,
            ..Default::default()
        };
        {
            let agent = PiPoolAgent::new(&config, Arc::new(SessionStore::load(dir.path())), 1);
            tokio::select! {
                result = agent.run(&request, &context) => panic!("unexpected completion: {result:?}"),
                _ = async {
                    while std::fs::read_to_string(&log).unwrap_or_default().is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => (),
                _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("prompt never arrived"),
            }
        }
        config.env.remove("FAKE_PI_WAIT_FOR_STEER");
        let sessions = Arc::new(SessionStore::load(dir.path()));
        let id = sessions.get("pi-rpc", &conversation_key(&context)).unwrap();
        assert_eq!(
            sessions.pi_baseline(&id).unwrap().as_deref(),
            Some("medium")
        );
        let agent = PiPoolAgent::new(&config, sessions.clone(), 1);
        assert!(agent.run(&request, &context).await.unwrap().success);
        assert_eq!(sessions.pi_baseline(&id).unwrap(), None);
        context.is_orchestrator = true;
        context.orchestrator_targets = Some(crate::agent::fixtures::orchestrator_targets());
        assert!(agent.run(&request, &context).await.unwrap().success);
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            format!("{id} high\n{id} high\n{id} medium\n")
        );
    }

    #[tokio::test]
    async fn pi_rejects_an_unsupported_extended_effort_before_prompting() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("thinking");
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_THINKING_LOG".into(), log.display().to_string());
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: "http://forge.local/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        };
        let mut context = AgentContext {
            workspace: dir.path().to_path_buf(),
            ..Default::default()
        };
        agent.run(&request, &context).await.unwrap();
        context.effort = Some("persistent".into());
        let error = agent.run(&request, &context).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support the explicitly requested effort `persistent`")
        );
        assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn pi_leaves_unknown_effort_alone_and_shifts_launch_effort_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config.env.insert("FAKE_PI_THINKING".into(), "off".into());
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: "http://forge.local/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        };
        let mut context = AgentContext {
            workspace: dir.path().to_path_buf(),
            ascension: 1,
            ..Default::default()
        };
        for (launch, expected) in [(None, "off"), (Some("high"), "xhigh")] {
            context.effort = launch.map(str::to_owned);
            let outcome = agent.run(&request, &context).await.unwrap();
            assert_eq!(outcome.effort.as_deref(), Some(expected));
        }
    }

    #[tokio::test]
    async fn starts_a_new_session_for_a_new_conversation_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let command_log = dir.path().join("commands.log");
        let session_log = dir.path().join("sessions.log");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        assert!(config.session_per_conversation);
        config.env.insert(
            "FAKE_PI_COMMAND_LOG".into(),
            command_log.display().to_string(),
        );
        config.env.insert(
            "FAKE_PI_SESSION_LOG".into(),
            session_log.display().to_string(),
        );
        let agent = PiPoolAgent::new(&config, store(), 3);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = |number: u64| AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(number),
            ..Default::default()
        };

        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        assert_eq!(agent.live_agents(), 1);
        let bound = agent
            .conversation_binding(&conversation_key(&context(1)))
            .expect("first conversation should bind its process");

        // A different conversation reuses the process rather than spawning a
        // new one, but must start a fresh session instead of inheriting the
        // first conversation's context.
        assert!(agent.run(&request, &context(2)).await.unwrap().success);
        assert_eq!(agent.live_agents(), 1);
        assert_eq!(
            agent.conversation_binding(&conversation_key(&context(2))),
            Some(bound)
        );
        assert_eq!(
            agent.conversation_binding(&conversation_key(&context(1))),
            None
        );
        let logged = std::fs::read_to_string(&command_log).unwrap();
        assert!(logged.contains("new_session"), "{logged}");
        assert!(!logged.contains("switch_session"), "{logged}");
        let prompted_sessions = read_sessions(&session_log);
        assert_eq!(prompted_sessions.len(), 2);
        assert_ne!(prompted_sessions[0], prompted_sessions[1]);
    }

    #[tokio::test]
    async fn switches_back_to_a_conversations_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let command_log = dir.path().join("commands.log");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config.env.insert(
            "FAKE_PI_COMMAND_LOG".into(),
            command_log.display().to_string(),
        );
        config.env.insert(
            "FAKE_PI_SESSION_ID".into(),
            "aaaaaaaa-1111-5111-8111-111111111111".into(),
        );
        let agent = PiPoolAgent::new(&config, store(), 3);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = |number: u64| AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(number),
            ..Default::default()
        };

        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        // A different conversation takes over the idle process and starts a
        // fresh session.
        assert!(agent.run(&request, &context(2)).await.unwrap().success);
        // The first conversation returns to the same process; the pool must
        // switch it back to that conversation's own session file.
        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        assert_eq!(agent.live_agents(), 1);
        let logged = std::fs::read_to_string(&command_log).unwrap();
        assert!(logged.contains("switch_session"), "{logged}");
        assert!(
            logged.contains("aaaaaaaa-1111-5111-8111-111111111111"),
            "{logged}"
        );
    }

    fn read_sessions(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn repeat_isolates_a_new_session_even_when_pi_shares_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("sessions.log");
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            session_per_conversation: false,
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_SESSION_LOG".into(), log.display().to_string());
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: "http://forge.local/o/r/issues/1".parse().unwrap(),
            message: "check".into(),
        };
        let mut context = AgentContext {
            workspace: dir.path().to_owned(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        let repeat = Uuid::new_v4();
        for (id, follow_up) in [(None, false), (Some(repeat), false), (Some(repeat), true)] {
            context.repeat_id = id;
            context.follow_up = follow_up;
            assert!(agent.run(&request, &context).await.unwrap().success);
        }
        let sessions = read_sessions(&log);
        assert_ne!(sessions[0], sessions[1]);
        assert_eq!(sessions[1], sessions[2]);
    }

    #[tokio::test]
    async fn navigator_shares_verification_with_goal_discussion_and_isolates_research() {
        use crate::agent::{NavigatorContext, NavigatorStep, NavigatorTask};

        for session_per_conversation in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("sessions.log");
            let mut config = PiRpcConfig {
                command: fake_pi_command(),
                session_per_conversation,
                ..Default::default()
            };
            config
                .env
                .insert("FAKE_PI_SESSION_LOG".into(), log.display().to_string());
            let agent = PiPoolAgent::new(&config, store(), 1);
            let request = AgentRequest {
                location: "http://forge.local/o/r/issues/1".parse().unwrap(),
                message: "assess setup".into(),
            };
            let mut context = AgentContext {
                workspace: dir.path().to_owned(),
                forge: Some(ForgeKind::Forgejo),
                repository: "o/r".into(),
                issue_number: Some(1),
                ..Default::default()
            };
            assert!(agent.run(&request, &context).await.unwrap().success);
            let worker = agent
                .conversation_binding(&conversation_key(&context))
                .unwrap();
            let sequence_id = Uuid::new_v4();
            for (issue, task) in [
                (2, NavigatorTask::Research(NavigatorStep::ProjectStatus)),
                (3, NavigatorTask::Research(NavigatorStep::ExpertResearch)),
                (
                    4,
                    NavigatorTask::Research(NavigatorStep::FeedbackAndExercise),
                ),
                (
                    4,
                    NavigatorTask::Verify(NavigatorStep::FeedbackAndExercise, "report".into()),
                ),
            ] {
                context.issue_number = Some(issue);
                context.navigator = Some(NavigatorContext {
                    sequence_id,
                    parent: request.location.to_string(),
                    round: 1,
                    task,
                    targets: Default::default(),
                });
                assert!(agent.run(&request, &context).await.unwrap().success);
                assert_eq!(
                    agent.conversation_binding(&conversation_key(&context)),
                    Some(worker)
                );
            }
            context.navigator = None;
            context.navigator_follow_up = true;
            context.follow_up = true;
            assert!(agent.run(&request, &context).await.unwrap().success);
            context.navigator_follow_up = false;
            context.follow_up = false;
            for issue in [5, 6] {
                context.issue_number = Some(issue);
                assert!(agent.run(&request, &context).await.unwrap().success);
            }

            let sessions = read_sessions(&log);
            assert_eq!(sessions.len(), 8);
            assert_eq!(
                sessions[4], sessions[5],
                "discussion must resume verification"
            );
            let navigator: HashSet<_> = sessions[1..5].iter().collect();
            assert_eq!(
                navigator.len(),
                4,
                "session_per_conversation={session_per_conversation}: {sessions:?}"
            );
            assert!(!navigator.contains(&sessions[0]));
            assert!(!navigator.contains(&sessions[6]));
            assert_eq!(sessions[6] != sessions[7], session_per_conversation);
        }
    }

    /// Reviewer finding 1: a reused process whose `new_session` reset fails
    /// must not be returned to the pool under the new key, or a retry would
    /// prompt the previous conversation's session.
    #[tokio::test]
    async fn failed_session_reset_is_not_reused_for_the_next_thread() {
        let dir = tempfile::tempdir().unwrap();
        let session_log = dir.path().join("sessions.log");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config.env.insert(
            "FAKE_PI_SESSION_LOG".into(),
            session_log.display().to_string(),
        );
        config
            .env
            .insert("FAKE_PI_CANCEL_ONCE".into(), "new_session".into());
        let agent = PiPoolAgent::new(&config, store(), 3);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = |number: u64| AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(number),
            ..Default::default()
        };

        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        let first_session = read_sessions(&session_log).pop().unwrap();

        // The new thread reuses the process, but its `new_session` is
        // cancelled. The process must be killed rather than returned under the
        // new key carrying the first thread's session.
        assert!(agent.run(&request, &context(2)).await.is_err());
        assert_eq!(agent.live_agents(), 0);

        // The retry starts a new process and must not resume the first
        // conversation's session.
        assert!(agent.run(&request, &context(2)).await.unwrap().success);
        let sessions = read_sessions(&session_log);
        assert_eq!(sessions.len(), 2, "{sessions:?}");
        assert_eq!(sessions[0], first_session);
        assert_ne!(sessions[1], first_session);
    }

    /// Reviewer finding 2: a cancelled `switch_session` back to an existing
    /// conversation must not be turned into a fresh session that overwrites the
    /// conversation's saved mapping.
    #[tokio::test]
    async fn failed_session_switch_preserves_the_saved_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let session_log = dir.path().join("sessions.log");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config.env.insert(
            "FAKE_PI_SESSION_LOG".into(),
            session_log.display().to_string(),
        );
        config
            .env
            .insert("FAKE_PI_CANCEL_ONCE".into(), "switch_session".into());
        let agent = PiPoolAgent::new(&config, store(), 3);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = |number: u64| AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(number),
            ..Default::default()
        };

        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        let first = read_sessions(&session_log).pop().unwrap();
        // Another conversation takes over the process with a fresh session.
        assert!(agent.run(&request, &context(2)).await.unwrap().success);
        // The first conversation returns but the switch is cancelled: the run
        // must fail rather than silently discard its history.
        assert!(agent.run(&request, &context(1)).await.is_err());
        assert_eq!(agent.live_agents(), 0);
        // The retry must resume the first conversation's original session.
        assert!(agent.run(&request, &context(1)).await.unwrap().success);
        let sessions = read_sessions(&session_log);
        assert_eq!(sessions.len(), 3, "{sessions:?}");
        assert_eq!(sessions[0], first);
        assert_eq!(sessions[2], first);
    }

    /// Cancelling a run mid-prompt (an operator terminating the thread) must
    /// kill its process. A process still working on the prompt must not go
    /// back to the pool, where the next run would reuse it.
    #[tokio::test]
    async fn cancelling_an_active_prompt_kills_its_process_instead_of_pooling_it() {
        use crate::agent::wire::test_support::{read_pid, wait_until_exited};
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let prompt_log = dir.path().join("prompt.log");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_WAIT_FOR_STEER".into(), "1".into());
        config
            .env
            .insert("FAKE_PI_PID_FILE".into(), pid_file.display().to_string());
        config.env.insert(
            "FAKE_PI_PROMPT_LOG".into(),
            prompt_log.display().to_string(),
        );
        let agent = Arc::new(PiPoolAgent::new(&config, store(), 3));

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        let run = {
            let agent = Arc::clone(&agent);
            let request = request.clone();
            let context = context.clone();
            tokio::spawn(async move { agent.run(&request, &context).await })
        };
        // The prompt is held open once the fake records it.
        for _ in 0..500 {
            if prompt_log.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(prompt_log.exists(), "the prompt never reached pi");
        let pid = read_pid(&pid_file).await;

        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());

        assert_eq!(agent.live_agents(), 0, "the busy process was pooled");
        assert!(
            agent.follow_up(&request, &context).await.unwrap().is_none(),
            "a cancelled prompt must not accept steers"
        );
        wait_until_exited(pid).await;
    }

    #[tokio::test]
    async fn replays_a_conversation_on_its_own_process() {
        let dir = tempfile::tempdir().unwrap();

        let config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        let agent = PiPoolAgent::new(&config, store(), 3);
        let workspace = dir.path();

        let first = agent
            .inner
            .acquire("thread", &pool_context(workspace))
            .await
            .unwrap();
        let first_id = first.id;
        release(first);

        // The same conversation always comes back to its own process, so its
        // session stays warm.
        let again = agent
            .inner
            .acquire("thread", &pool_context(workspace))
            .await
            .unwrap();
        assert_eq!(again.id, first_id);
        assert_eq!(agent.live_agents(), 1);
    }

    #[tokio::test]
    async fn replaces_idle_agent_from_another_workspace_when_full() {
        let dir = tempfile::tempdir().unwrap();

        let config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        let agent = PiPoolAgent::new(&config, store(), 1);
        let first_workspace = dir.path();
        let second_workspace = dir.path().join("second");
        std::fs::create_dir(&second_workspace).unwrap();
        let first = agent
            .inner
            .acquire("first", &pool_context(first_workspace))
            .await
            .unwrap();
        let first_id = first.id;
        release(first);

        let second = agent
            .inner
            .acquire("second", &pool_context(&second_workspace))
            .await
            .unwrap();
        assert_ne!(second.id, first_id);
        assert_eq!(agent.live_agents(), 1);
        assert_eq!(agent.conversation_binding("first"), None);
    }

    async fn run_rpc_events(events: Value) -> (AgentOutcome, usize) {
        run_rpc_events_with_timeout(events, 0).await
    }

    async fn run_rpc_events_with_timeout(
        events: Value,
        timeout_secs: u64,
    ) -> (AgentOutcome, usize) {
        let (outcome, live, _) = run_rpc_event_batches(json!([events]), timeout_secs).await;
        (outcome, live)
    }

    async fn run_rpc_event_batches(
        batches: Value,
        timeout_secs: u64,
    ) -> (AgentOutcome, usize, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let session_log = dir.path().join("sessions.log");
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs,
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_EVENT_BATCHES".into(), batches.to_string());
        config.env.insert(
            "FAKE_PI_SESSION_LOG".into(),
            session_log.display().to_string(),
        );
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };
        let outcome = tokio::time::timeout(Duration::from_secs(5), agent.run(&request, &context))
            .await
            .expect("RPC error must not wait indefinitely")
            .unwrap();
        (outcome, agent.live_agents(), read_sessions(&session_log))
    }

    fn settled_connection_error() -> Value {
        json!([
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "Connection error."
            }},
            {"type": "auto_retry_end", "success": false, "finalError": "Connection error."},
            {"type": "agent_settled"}
        ])
    }

    #[tokio::test]
    async fn settled_connection_failure_recovers_in_same_session() {
        let (outcome, live, sessions) = run_rpc_event_batches(
            json!([
                settled_connection_error(),
                [
                    {"type": "message_end", "message": {"role": "assistant", "stopReason": "stop"}},
                    {"type": "agent_settled"}
                ]
            ]),
            0,
        )
        .await;
        assert!(outcome.success, "{}", outcome.summary);
        assert_eq!(outcome.summary, "fake-result");
        assert_eq!(live, 1);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0], sessions[1]);
    }

    #[tokio::test]
    async fn settled_connection_recovery_is_bounded() {
        let (outcome, live, sessions) =
            run_rpc_event_batches(json!([settled_connection_error()]), 0).await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("Connection error."));
        assert_eq!(live, 0);
        assert_eq!(sessions.len(), 2);
    }

    #[tokio::test]
    async fn connection_recovery_preserves_original_deadline() {
        let (outcome, live, sessions) =
            run_rpc_event_batches(json!([settled_connection_error()]), 1).await;
        assert!(!outcome.success);
        assert!(
            outcome.summary.contains("pi timed out"),
            "{}",
            outcome.summary
        );
        assert_eq!(live, 0);
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn aborted_connection_failure_is_not_retried() {
        let mut events = settled_connection_error();
        events[2]["aborted"] = json!(true);
        let (outcome, live, sessions) = run_rpc_event_batches(json!([events]), 0).await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("Connection error."));
        assert_eq!(live, 0);
        assert_eq!(sessions.len(), 1);
    }

    #[tokio::test]
    async fn capacity_error_without_settled_fails_and_invalidates_process() {
        let error = r#"429: {"type":"GoUsageLimitError","message":"Go usage limit exceeded"}"#;
        let (outcome, live) = run_rpc_events(json!([{
            "type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": error
            }
        }]))
        .await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains(error));
        assert!(crate::agent::capacity::is_capacity_limited(
            &outcome.summary,
            &[]
        ));
        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn capacity_retry_notice_without_settled_fails() {
        let (outcome, _) = run_rpc_events(json!([{
            "type": "auto_retry_start", "errorMessage": "429 Too Many Requests"
        }]))
        .await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("429 Too Many Requests"));
    }

    #[tokio::test]
    async fn exhausted_retries_fail_when_settled() {
        let (outcome, live) = run_rpc_events(json!([
            {"type": "auto_retry_end", "success": false, "finalError": "connection reset"},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("connection reset"));
        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn retry_failure_can_recover_before_settling() {
        let (outcome, live) = run_rpc_events(json!([
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "connection reset"
            }},
            {"type": "auto_retry_end", "success": false, "finalError": "connection reset"},
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "stop"
            }},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(outcome.success, "{}", outcome.summary);
        assert_eq!(outcome.summary, "fake-result");
        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn retry_failure_without_settlement_still_obeys_timeout() {
        let (outcome, live) = run_rpc_events_with_timeout(
            json!([{
                "type": "auto_retry_end", "success": false, "finalError": "connection reset"
            }]),
            1,
        )
        .await;
        assert!(!outcome.success);
        assert!(
            outcome.summary.contains("pi timed out"),
            "{}",
            outcome.summary
        );
        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn successful_retry_notice_clears_transient_error() {
        let (outcome, live) = run_rpc_events(json!([
            {"type": "auto_retry_end", "success": false, "finalError": "connection reset"},
            {"type": "auto_retry_end", "success": true},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(outcome.success, "{}", outcome.summary);
        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn capacity_retry_failure_without_settled_fails() {
        let (outcome, live) = run_rpc_events(json!([{
            "type": "auto_retry_end", "success": false, "finalError": "429 Too Many Requests"
        }]))
        .await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("429 Too Many Requests"));
        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn counts_only_completed_pi_compactions_across_usage_updates() {
        let (outcome, _) = run_rpc_events(json!([
            {"type": "compaction_start", "reason": "overflow"},
            {"type": "compaction_end", "result": {"tokensBefore": 3800},
             "aborted": false, "willRetry": true},
            {"type": "message_end", "message": {
                "role": "assistant", "usage": {"totalTokens": 500}
            }},
            {"type": "compaction_end", "aborted": true},
            {"type": "compaction_end", "aborted": false, "errorMessage": "failed"},
            {"type": "auto_compaction_end", "result": {"tokensBefore": 3700}, "aborted": false},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(outcome.success);
        assert_eq!(outcome.context_compressions, Some(2));
        assert_eq!(outcome.context_usage.unwrap().used, 500);
    }

    #[tokio::test]
    async fn pi_context_distinguishes_missing_totals_and_failed_calls() {
        for (reason, input, expected) in [
            ("stop", 30, Some(7.75)),
            ("stop", 0, Some(0.0)),
            ("error", 0, None),
            ("aborted", 0, None),
            ("error", 30, Some(7.75)),
        ] {
            let (outcome, _) = run_rpc_events(json!([
                {"type": "message_end", "message": {
                    "role": "assistant", "stopReason": reason,
                    "usage": {"totalTokens": 0, "input": input, "cacheRead": input * 9,
                              "cacheWrite": 0, "output": input / 3}
                }},
                {"type": "agent_settled"}
            ]))
            .await;
            assert_eq!(
                outcome.context_usage.and_then(|usage| usage.percent()),
                expected,
                "{reason} with {input} input tokens"
            );
        }
    }

    #[tokio::test]
    async fn settled_assistant_error_is_not_success() {
        let (outcome, _) = run_rpc_events(json!([
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "connection reset"
            }},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(!outcome.success);
        assert!(outcome.summary.contains("connection reset"));
    }

    #[tokio::test]
    async fn successful_retry_clears_transient_error() {
        let (outcome, live) = run_rpc_events(json!([
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "connection reset"
            }},
            {"type": "auto_retry_start", "errorMessage": "connection reset"},
            {"type": "message_end", "message": {
                "role": "assistant", "stopReason": "stop"
            }},
            {"type": "auto_retry_end", "success": true},
            {"type": "agent_settled"}
        ]))
        .await;
        assert!(outcome.success);
        assert_eq!(outcome.summary, "fake-result");
        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn disabled_timeout_lets_a_slow_agent_finish() {
        let dir = tempfile::tempdir().unwrap();

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 0,
            ..Default::default()
        };
        config.env.insert("FAKE_PI_DELAY".into(), "1".into());
        let agent = PiPoolAgent::new(&config, store(), 1);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };

        // With the limit disabled the run has no deadline and must wait for
        // the fake agent to settle instead of failing.
        let outcome = agent.run(&request, &context).await.unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.summary, "fake-result");
    }

    #[tokio::test]
    async fn reports_pi_prompt_cache_usage() {
        let dir = tempfile::tempdir().unwrap();
        let config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 5,
            ..Default::default()
        };
        let agent = PiPoolAgent::new(&config, store(), 1);

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };

        let outcome = agent.run(&request, &context).await.unwrap();
        assert_eq!(outcome.context_usage, context.context_report().usage);
        assert_eq!(outcome.context_usage.unwrap().percent(), Some(7.75));
        let usage = outcome.usage.expect("pi reports prompt usage");
        assert_eq!(usage.prompt_tokens, 1_000);
        assert_eq!(usage.cached_tokens, 900);
        assert_eq!(usage.hit_rate(), Some(90.0));
    }

    #[tokio::test]
    async fn tool_activity_is_streamed_to_live_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 5,
            ..Default::default()
        };
        config.env.insert(
            "FAKE_PI_EVENTS".into(),
            json!([
                {"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "working"}},
                {"type": "message_update", "assistantMessageEvent": {"type": "thinking_start", "contentIndex": 0}},
                {"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": "weighing options"}},
                {"type": "message_update", "assistantMessageEvent": {"type": "thinking_end", "content": "weighing options"}},
                {"type": "tool_execution_start", "toolName": "bash", "args": {"command": "make prove"}},
                {"type": "tool_execution_end", "toolName": "bash", "isError": false,
                 "result": {"content": [{"type": "text", "text": "proof ok"}]}},
                {"type": "tool_execution_start", "toolName": "read",
                 "args": {"path": "Engine.tla", "offset": 10, "limit": 5}},
                {"type": "tool_execution_end", "toolName": "read", "isError": true,
                 "result": {"content": []}},
                {"type": "tool_execution_start", "toolName": "read",
                 "args": {"path": "Empty.tla", "offset": 0, "limit": 0}},
                {"type": "tool_execution_end", "toolName": "read", "isError": false,
                 "result": {"content": [{"type": "text", "text": "nothing to read"}]}},
                {"type": "tool_execution_start", "toolName": "read",
                 "args": {"path": "Huge.tla", "offset": u64::MAX, "limit": u64::MAX}},
                {"type": "tool_execution_end", "toolName": "read", "isError": false,
                 "result": {"content": [{"type": "text", "text": "huge"}]}},
                {"type": "agent_settled"}
            ])
            .to_string(),
        );
        let agent = PiPoolAgent::new(&config, store(), 1);
        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let output = LiveOutput::default();
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            live_output: Some(output.clone()),
            ..Default::default()
        };

        let outcome = agent.run(&request, &context).await.unwrap();
        assert!(outcome.success);
        let live = output.text();
        assert!(live.contains("working"), "{live}");
        assert!(live.contains("[thinking] weighing options"), "{live}");
        assert!(live.contains("bash make prove"), "{live}");
        assert!(live.contains("proof ok"), "{live}");
        assert!(live.contains("read Engine.tla:10-14"), "{live}");
        assert!(live.contains("[tool error]"), "{live}");
        assert!(live.contains("read Empty.tla:1"), "{live}");
        assert!(
            live.contains("read Huge.tla:18446744073709551615-18446744073709551615"),
            "{live}"
        );
    }

    #[test]
    fn tool_call_labels_are_compact() {
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla", "offset": 3, "limit": 4})),
            "read a/b.tla:3-6"
        );
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla", "offset": 3})),
            "read a/b.tla:3"
        );
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla"})),
            "read a/b.tla"
        );
        // Pi treats offset zero as the first line, and a zero limit selects
        // no lines; neither may underflow the displayed range.
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla", "offset": 0, "limit": 0})),
            "read a/b.tla:1"
        );
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla", "offset": 0, "limit": 5})),
            "read a/b.tla:1-5"
        );
        assert_eq!(
            format_tool_call("read", &json!({"path": "a/b.tla", "limit": 0})),
            "read a/b.tla:1"
        );
        // Tool-start events arrive before validation, so non-numeric or
        // negative arguments must fall back to the bare path.
        assert_eq!(
            format_tool_call(
                "read",
                &json!({"path": "a/b.tla", "offset": -1, "limit": "nope"})
            ),
            "read a/b.tla"
        );
        // Huge arguments arrive before validation and must saturate instead
        // of panicking or wrapping the endpoint.
        assert_eq!(
            format_tool_call(
                "read",
                &json!({"path": "a/b.tla", "offset": u64::MAX, "limit": u64::MAX})
            ),
            "read a/b.tla:18446744073709551615-18446744073709551615"
        );
        assert_eq!(
            format_tool_call(
                "read",
                &json!({"path": "a/b.tla", "offset": 0, "limit": u64::MAX})
            ),
            "read a/b.tla:1-18446744073709551615"
        );
        assert_eq!(format_tool_call("write", &json!({"path": "x"})), "write x");
        assert_eq!(
            format_tool_call("edit", &json!({"file_path": "y"})),
            "edit y"
        );
        assert_eq!(
            format_tool_call("bash", &json!({"command": "make\nprove"})),
            "bash make prove"
        );
        assert_eq!(
            format_tool_call("grep", &json!({"pattern": "foo", "path": "src"})),
            "grep /foo/ in src"
        );
        assert_eq!(
            format_tool_call("find", &json!({"pattern": "*.tla"})),
            "find *.tla in ."
        );
        assert_eq!(format_tool_call("ls", &json!({})), "ls .");
        assert_eq!(
            format_tool_call("custom", &json!({"a": 1})),
            "custom {\"a\":1}"
        );
        let long = format_tool_call("bash", &json!({"command": "x".repeat(200)}));
        assert!(long.ends_with('…'), "{long}");
        assert_eq!(long.chars().count(), "bash ".len() + 80 + 1);
    }

    #[test]
    fn tool_results_are_bounded() {
        assert_eq!(summarize_tool_result(&json!({"content": []})), None);
        assert_eq!(
            summarize_tool_result(&json!({"content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"}
            ]})),
            Some("one\ntwo".to_owned())
        );
        let long = summarize_tool_result(
            &json!({"content": [{"type": "text", "text": "z".repeat(1500)}]}),
        )
        .unwrap();
        assert!(long.ends_with('…'), "{long}");
        assert_eq!(long.chars().count(), 1201);
    }

    #[tokio::test]
    async fn injects_a_follow_up_into_a_waiting_run_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let state_gate = dir.path().join("state.gate");
        let steer_log = dir.path().join("steer.log");
        let prompt_log = dir.path().join("prompt.log");
        let result = dir.path().join("result.txt");

        let mut config = PiRpcConfig {
            command: fake_pi_command(),
            timeout_secs: 10,
            ..Default::default()
        };
        config
            .env
            .insert("FAKE_PI_WAIT_FOR_STEER".into(), "1".into());
        config.env.insert(
            "FAKE_PI_STATE_GATE".into(),
            state_gate.display().to_string(),
        );
        config
            .env
            .insert("FAKE_PI_STEER_LOG".into(), steer_log.display().to_string());
        config.env.insert(
            "FAKE_PI_PROMPT_LOG".into(),
            prompt_log.display().to_string(),
        );
        config
            .env
            .insert("FAKE_PI_RESULT".into(), result.display().to_string());
        config
            .env
            .insert("FAKE_PI_STREAM_TEXT".into(), "working now".into());
        let agent = Arc::new(PiPoolAgent::new(&config, store(), 2));

        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let output = LiveOutput::default();
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_path_buf(),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(1),
            live_output: Some(output.clone()),
            ..Default::default()
        };
        let key = conversation_key(&context);

        let run = {
            let agent = Arc::clone(&agent);
            let request = request.clone();
            let context = context.clone();
            tokio::spawn(async move { agent.run(&request, &context).await })
        };

        // Wait until the run has acquired the process and is waiting for input.
        let mut bound = None;
        for _ in 0..500 {
            if let Some(id) = agent.conversation_binding(&key) {
                bound = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bound.expect("agent should be bound to the thread");
        assert!(agent.follow_up(&request, &context).await.unwrap().is_none());
        std::fs::write(state_gate, "").unwrap();
        for _ in 0..500 {
            if prompt_log.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(prompt_log.exists(), "agent should have received the prompt");

        for _ in 0..100 {
            if output.text().contains("working now") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(output.text().contains("working now"));
        assert!(!run.is_finished(), "Pi text should appear during the run");

        let rejected = AgentRequest {
            location: request.location.clone(),
            message: "reject this steer".into(),
        };
        assert!(
            agent
                .follow_up(&rejected, &context)
                .await
                .unwrap()
                .is_none()
        );

        let follow_up_request = AgentRequest {
            location: request.location.clone(),
            message: "also run the linter".into(),
        };
        let receipt = agent
            .follow_up(&follow_up_request, &context)
            .await
            .unwrap()
            .expect("a live run should accept the follow-up");
        assert!(receipt.notice.contains("Merged"));

        let outcome = run.await.unwrap().unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.model.as_deref(), Some("test/fake-pi"));
        assert_eq!(outcome.effort.as_deref(), Some("medium"));
        assert_eq!(
            context.reported_effort.lock().unwrap().as_deref(),
            Some("medium")
        );
        // The follow-up went to the same process; no second agent was spawned.
        assert_eq!(agent.live_agents(), 1);
        let logged = std::fs::read_to_string(&steer_log).unwrap();
        assert!(logged.contains("also run the linter"), "{logged}");
        assert!(
            outcome.summary.contains("also run the linter"),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn follow_up_without_a_live_run_is_not_accepted() {
        let config = PiRpcConfig {
            command: fake_pi_command(),
            ..Default::default()
        };
        let agent = PiPoolAgent::new(&config, store(), 2);
        let request = AgentRequest {
            location: url::Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            message: "go".into(),
        };
        let context = AgentContext {
            repository: "o/r".into(),
            issue_number: Some(1),
            ..Default::default()
        };

        // Nothing is running, so the adapter defers to the queue.
        assert!(agent.follow_up(&request, &context).await.unwrap().is_none());
    }

    #[test]
    fn conversation_key_folds_pr_onto_linked_issue() {
        let pr = AgentContext {
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(12),
            is_pull_request: true,
            linked_issue: Some(IssueRef {
                repository: None,
                number: 5,
            }),
            ..Default::default()
        };
        assert_eq!(conversation_key(&pr), "forgejo:o/r:5");

        let unlinked = AgentContext {
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(12),
            is_pull_request: true,
            linked_issue: None,
            ..Default::default()
        };
        assert_eq!(conversation_key(&unlinked), "forgejo:o/r:12");

        let issue = AgentContext {
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(5),
            ..Default::default()
        };
        assert_eq!(conversation_key(&issue), "forgejo:o/r:5");

        // A cross-repository link keeps the linked issue's owner/repo, so the
        // PR and the issue it closes share one key.
        let cross_repo = AgentContext {
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            issue_number: Some(12),
            is_pull_request: true,
            linked_issue: Some(IssueRef {
                repository: Some("other/repo".into()),
                number: 5,
            }),
            ..Default::default()
        };
        assert_eq!(conversation_key(&cross_repo), "forgejo:other/repo:5");
    }
}
