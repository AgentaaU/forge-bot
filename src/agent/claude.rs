//! Claude Code uses bidirectional stream-json even for a single prompt.
//! Save a fresh session ID only after the first successful turn.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::session::SessionStore;
use super::steering::Steering;
use super::{
    Agent, AgentContext, AgentOutcome, AgentRequest, FollowUpFailure, LiveOutput, OriginalTurn,
    SteerReceipt, TokenUsage, build_prompt, conversation_key,
};
use crate::config::AgentConfig;
use crate::error::{BotError, Result};
use crate::executor::ExecSpec;

pub struct ClaudeAgent {
    program: String,
    args: Vec<String>,
    env: std::collections::BTreeMap<String, String>,
    timeout: Option<Duration>,
    sessions: Arc<SessionStore>,
    live: Steering,
}

pub fn build(config: &AgentConfig, sessions: Arc<SessionStore>) -> ClaudeAgent {
    let mut args = [
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
    ]
    .map(str::to_owned)
    .to_vec();
    if config.dangerously_skip_permissions.unwrap_or(true) {
        args.push("--dangerously-skip-permissions".into());
    }
    ClaudeAgent {
        program: config.command.clone().unwrap_or_else(|| "claude".into()),
        args,
        env: config.env.clone(),
        sessions,
        live: Steering::default(),
        timeout: config
            .timeout_secs
            .filter(|s| *s > 0)
            .map(Duration::from_secs),
    }
}

impl ClaudeAgent {
    fn launch_args(&self, ctx: &AgentContext, resume: bool, id: &str) -> Vec<String> {
        let mut args = self.args.clone();
        args.push(if resume { "--resume" } else { "--session-id" }.into());
        args.push(id.into());
        for (flag, value) in [("--model", &ctx.model), ("--effort", &ctx.effort)] {
            if let Some(value) = value.as_deref().filter(|v| !v.trim().is_empty()) {
                args.extend([flag.into(), value.into()]);
            }
        }
        args
    }
}

#[async_trait::async_trait]
impl Agent for ClaudeAgent {
    fn name(&self) -> &str {
        "claude"
    }
    fn supports_effort(&self) -> bool {
        true
    }

    async fn follow_up(
        &self,
        request: &AgentRequest,
        ctx: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        Ok(self.live.send(request, ctx).await)
    }

    async fn run(&self, request: &AgentRequest, ctx: &AgentContext) -> Result<AgentOutcome> {
        self.run_with_checkpoint(request, ctx, Box::pin(async { Ok(()) }))
            .await
    }

    async fn run_with_checkpoint<'a>(
        &self,
        request: &AgentRequest,
        ctx: &AgentContext,
        dispatch: super::Dispatch<'a>,
    ) -> Result<AgentOutcome> {
        let start = Instant::now();
        if !ctx.workspace.as_os_str().is_empty() {
            ctx.executor
                .create_dir_all(&ctx.workspace, ctx.host_user.as_deref())
                .await?;
        }
        let key = conversation_key(ctx);
        let previous = self.sessions.try_get(self.name(), &key)?;
        dispatch.await?;
        let resume = previous.is_some();
        let id = previous.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut env: Vec<_> = self.env.clone().into_iter().collect();
        env.extend(ctx.environment(request));
        let spec = ExecSpec {
            program: self.program.clone(),
            args: self.launch_args(ctx, resume, &id),
            env,
            cwd: (!ctx.workspace.as_os_str().is_empty()).then(|| ctx.workspace.clone()),
            host_user: ctx.host_user.clone(),
        };
        *ctx.reported_effort.lock().unwrap() = ctx.effort.clone();
        *ctx.reported_model.lock().unwrap() = ctx.model.clone();
        let mut prepared = ctx.executor.command(&spec)?;
        let cmd = &mut prepared.command;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut original_completed = false;
        let prompt = build_prompt(request, ctx);
        let run = async {
            let mut child = spawn_retrying_busy(cmd, self.name(), &self.program).await?;
            let stdin = child.stdin.take().expect("stdin was piped");
            let stdout = child.stdout.take().expect("stdout was piped");
            let stderr = child.stderr.take().expect("stderr was piped");
            let mut diagnostics = Vec::new();
            let result = {
                let exchange = super::claude_stream::exchange(
                    &self.live,
                    ctx,
                    &prompt,
                    stdin,
                    stdout,
                    &mut original_completed,
                );
                let capture = capture_stream(stderr, ctx.live_output.clone(), &mut diagnostics);
                tokio::pin!(exchange, capture);
                let (result, drained) = tokio::select! {
                    result = &mut exchange => (result, false),
                    done = &mut capture => {
                        done?;
                        (exchange.await, true)
                    }
                };
                if result.is_err() {
                    // EOF does not mean the process exited. Reap it even without a run timeout.
                    child.kill().await?;
                    if !drained {
                        // A descendant may still hold stderr open.
                        let _ = tokio::time::timeout(Duration::from_millis(100), capture).await;
                    }
                } else if !drained {
                    capture.await?;
                }
                result
            };
            let event = match result {
                Ok(event) => event,
                Err(error) => {
                    return Ok((
                        AgentOutcome::failure(
                            summarize(&String::from_utf8_lossy(&diagnostics), &error.to_string()),
                            start.elapsed(),
                        ),
                        FollowUpFailure::Uncertain,
                    ));
                }
            };
            let text = event["result"].as_str().unwrap_or_default();
            let status = child.wait().await?;
            let mut outcome = if status.success() && event["is_error"] != true {
                AgentOutcome::success(text, start.elapsed())
            } else {
                let message = if text.trim().is_empty() {
                    event["errors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|error| error.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    text.to_owned()
                };
                let mut summary = summarize(&message, &String::from_utf8_lossy(&diagnostics));
                if summary.is_empty() {
                    summary = format!("Claude reported an error ({status})");
                }
                AgentOutcome::failure(summary, start.elapsed())
            };
            outcome.usage = normalize_usage(&event["usage"]);
            Ok::<_, BotError>((outcome, FollowUpFailure::Failed))
        };
        let result = match self.timeout {
            Some(timeout) => tokio::time::timeout(timeout, run)
                .await
                .unwrap_or_else(|_| {
                    Ok((
                        AgentOutcome::failure(
                            format!("agent timed out after {timeout:?}"),
                            start.elapsed(),
                        ),
                        FollowUpFailure::Uncertain,
                    ))
                }),
            None => run.await,
        };
        let (mut outcome, failure) = match result {
            Err(error) if original_completed => (
                AgentOutcome::failure(error.to_string(), start.elapsed()),
                FollowUpFailure::Uncertain,
            ),
            other => other?,
        };
        if original_completed && !outcome.success {
            outcome.original_turn = OriginalTurn::Completed;
            outcome.follow_up_failure = Some(failure);
        }
        if !resume
            && (original_completed || outcome.success)
            && let Err(error) = self.sessions.try_set(self.name(), &key, &id)
        {
            // The turn has already completed. Never invoke a fallback to
            // recover a failed checkpoint.
            outcome.success = false;
            outcome.replay_unsafe = true;
            outcome.original_turn = OriginalTurn::Completed;
            outcome.summary = format!(
                "Claude completed but its session could not be saved. Reconcile before continuing. {error}\n{}",
                outcome.summary
            );
        }
        let home = self.env.get("CLAUDE_CONFIG_DIR").map(Path::new);
        outcome.model = model_from_session(&id, home);
        outcome.effort = ctx.effort.clone();
        outcome.capture_context(ctx);
        *ctx.reported_model.lock().unwrap() = outcome.model.clone();
        Ok(outcome)
    }
}

fn normalize_usage(value: &serde_json::Value) -> Option<TokenUsage> {
    let input = value["input_tokens"].as_u64()?;
    let read = value["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let created = value["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    Some(TokenUsage {
        prompt_tokens: input.saturating_add(read).saturating_add(created),
        cached_tokens: read,
    })
}

/// Maximum number of characters of captured output kept in the summary.
const OUTPUT_LIMIT: usize = 4000;

async fn capture_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    live_output: Option<LiveOutput>,
    output: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        output.extend_from_slice(&chunk[..count]);
        if let Some(live_output) = &live_output {
            live_output.append(&chunk[..count]);
        }
    }
    Ok(())
}

/// Keep the tail of the output, preferring stdout over stderr.
fn summarize(stdout: &str, stderr: &str) -> String {
    let trimmed = stdout.trim();
    let source = if trimmed.is_empty() {
        stderr.trim()
    } else {
        trimmed
    };
    if source.len() <= OUTPUT_LIMIT {
        return source.to_owned();
    }
    let start = source.len() - OUTPUT_LIMIT;
    // Do not split a UTF-8 code point.
    let start = source
        .char_indices()
        .map(|(i, _)| i)
        .find(|&i| i >= start)
        .unwrap_or(source.len());
    format!("…{}", &source[start..])
}

/// Wait before retrying a spawn whose executable is still busy.
const BUSY_SPAWN_ATTEMPTS: usize = 5;

/// Spawn `cmd`, retrying while the kernel reports the program is still being
/// written. Linux returns `ETXTBSY` (`ExecutableFileBusy`) when a just-written
/// executable is still held open by a concurrent `fork`, which parallel tests
/// that write a fake CLI hit by chance, and when an operator replaces the
/// binary while a run starts. Retrying briefly resolves both.
async fn spawn_retrying_busy(
    cmd: &mut Command,
    name: &str,
    program: &str,
) -> Result<tokio::process::Child> {
    let mut attempt = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < BUSY_SPAWN_ATTEMPTS =>
            {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10 * attempt as u64)).await;
            }
            Err(error) => {
                return Err(BotError::Agent {
                    name: name.to_owned(),
                    reason: format!("failed to spawn `{program}`: {error}"),
                });
            }
        }
    }
}

/// Read the model used by the latest assistant turn in a Claude session.
/// The print-mode result does not identify it, but the session transcript does.
pub(crate) fn model_from_session(session_id: &str, config_dir: Option<&Path>) -> Option<String> {
    let root = config_dir.map(Path::to_path_buf).or_else(|| {
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
    })?;
    let entries = std::fs::read_dir(root.join("projects")).ok()?;
    for entry in entries.flatten() {
        let path = entry.path().join(format!("{session_id}.jsonl"));
        let Ok(contents) = std::fs::read_to_string(path) else {
            continue;
        };
        return contents.lines().rev().find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            if value["type"] != "assistant" {
                return None;
            }
            value["message"]["model"]
                .as_str()
                .filter(|model| !model.is_empty() && *model != "<synthetic>")
                .map(str::to_owned)
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, AgentContext, AgentRequest, TokenUsage};

    fn store() -> Arc<SessionStore> {
        Arc::new(SessionStore::default())
    }

    #[cfg(unix)]
    async fn run_failure_fixture(body: &str) -> AgentOutcome {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nIFS= read -r prompt || exit 2\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = build(
            &AgentConfig {
                command: Some(script.display().to_string()),
                ..Default::default()
            },
            store(),
        );
        let request = AgentRequest {
            location: "https://forge.example.com/o/r/issues/1".parse().unwrap(),
            message: "go".into(),
        };
        let ctx = AgentContext {
            workspace: dir.path().to_owned(),
            ..Default::default()
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), agent.run(&request, &ctx))
            .await
            .expect("Claude worker still occupied")
            .unwrap();
        assert!(!outcome.success);
        outcome
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broken_stdout_releases_worker_and_keeps_stderr() {
        let outcome = run_failure_fixture("echo broken >&2\nexec 1>&-\nexec sleep 30").await;
        assert_eq!(outcome.summary, "broken");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn structured_errors_preserve_quota_and_retry_hint() {
        use crate::agent::capacity::{is_capacity_limited, retry_after};
        let outcome = run_failure_fixture(r#"echo '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Usage limit reached. Try again in 30 seconds."]}'
exit 1"#).await;
        assert!(
            is_capacity_limited(&outcome.summary, &[]),
            "{}",
            outcome.summary
        );
        assert_eq!(
            retry_after(&outcome.summary, chrono::Utc::now()),
            Some(Duration::from_secs(30))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_completed_claude_compressions_on_failure() {
        let outcome = run_failure_fixture(
            r#"echo '{"type":"system","subtype":"status","status":"compacting"}'
echo '{"type":"system","subtype":"compact_boundary"}'
echo '{"type":"result","is_error":true,"result":"failed"}'"#,
        )
        .await;
        assert_eq!(outcome.context_compressions, Some(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn empty_error_has_a_diagnostic() {
        let outcome = run_failure_fixture(
            r#"echo '{"type":"result","is_error":true,"result":" ","errors":[]}'
exit 1"#,
        )
        .await;
        assert!(outcome.summary.contains("Claude"), "{}", outcome.summary);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_creation_does_not_collide_on_retry_and_success_resumes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
IFS= read -r prompt || exit 2
while [ $# -gt 0 ]; do
    case "$1" in
        --session-id|--resume) mode=$1; id=$2; break ;;
    esac
    shift
done
printf '%s %s\n' "$mode" "$id" >> "$FAKE_STATE/args.log"
if [ "$mode" = --session-id ]; then
    if [ -e "$FAKE_STATE/session-$id" ]; then
        echo "Error: Session ID $id is already in use." >&2
        exit 1
    fi
    touch "$FAKE_STATE/session-$id"
    if [ ! -e "$FAKE_STATE/failed-once" ]; then
        touch "$FAKE_STATE/failed-once"
        echo 'Not logged in · Please run /login' >&2
        exit 1
    fi
elif [ ! -e "$FAKE_STATE/session-$id" ]; then
    echo 'No session to resume' >&2
    exit 1
fi
echo '{"type":"result","result":"ok"}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = AgentConfig {
            command: Some(script.display().to_string()),
            env: [("FAKE_STATE".into(), dir.path().display().to_string())].into(),
            ..Default::default()
        };
        let request = AgentRequest {
            location: "https://forge.invalid/o/r/issues/2".parse().unwrap(),
            message: "research".into(),
        };
        let context = AgentContext {
            explicit_model: false,
            explicit_effort: false,
            workspace: dir.path().to_owned(),
            repository: "o/r".into(),
            issue_number: Some(2),
            user_id: Some("reviewer".into()),
            ..Default::default()
        };
        let agent = build(&config, Arc::new(SessionStore::load(dir.path())));
        let failed = agent.run(&request, &context).await.unwrap();
        assert!(!failed.success);
        assert!(failed.summary.contains("Not logged in"));
        // Simulate restarting the gateway after the failed creation: the CLI
        // has retained its session, but the gateway has no successful mapping.
        let agent = build(&config, Arc::new(SessionStore::load(dir.path())));
        let retry = agent.run(&request, &context).await.unwrap();
        assert!(retry.success, "{}", retry.summary);
        // Successful sessions still survive gateway restarts and resume.
        let agent = build(&config, Arc::new(SessionStore::load(dir.path())));
        assert!(agent.run(&request, &context).await.unwrap().success);
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 3);
        let first = lines[0].strip_prefix("--session-id ").unwrap();
        let retry = lines[1].strip_prefix("--session-id ").unwrap();
        assert_ne!(first, retry);
        assert_eq!(lines[2], format!("--resume {retry}"));

        // Claude issues its first usable ID only after completing a turn.
        // A failed checkpoint must not allow fallback or a fresh session.
        let other = AgentContext {
            issue_number: Some(3),
            ..context
        };
        let db = agent.sessions.database().unwrap().unwrap();
        db.block_inserts("agent_sessions");
        let outcome = agent.run(&request, &other).await.unwrap();
        assert!(!outcome.success && outcome.replay_unsafe);
        assert_eq!(outcome.original_turn, OriginalTurn::Completed);
        assert!(matches!(
            agent.run(&request, &other).await,
            Err(BotError::BackendSession(_))
        ));
        db.unblock_inserts();
        assert!(agent.run(&request, &other).await.unwrap().success);
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        let lines: Vec<_> = log.lines().skip(3).collect();
        let id = lines[0].strip_prefix("--session-id ").unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], format!("--resume {id}"));
    }

    #[test]
    fn reads_last_assistant_model_from_session() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/-tmp-project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("session-123.jsonl"),
            "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-old\"}}\n{\"type\":\"user\"}\n{\"type\":\"assistant\",\"message\":{\"model\":\"claude-new\"}}\n").unwrap();
        assert_eq!(
            model_from_session("session-123", Some(dir.path())).as_deref(),
            Some("claude-new")
        );
        assert_eq!(model_from_session("missing", Some(dir.path())), None);
    }

    #[test]
    fn skips_permissions_by_default() {
        let agent = build(&AgentConfig::default(), store());
        assert!(
            agent
                .args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
    }

    #[test]
    fn can_opt_out_of_skipping_permissions() {
        let config = AgentConfig {
            dangerously_skip_permissions: Some(false),
            ..Default::default()
        };
        let agent = build(&config, store());
        assert!(
            !agent
                .args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn records_model_from_session_and_usage_from_json_result() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(&script, "#!/bin/sh\nIFS= read -r prompt || exit 2\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = --session-id ] || [ \"$1\" = --resume ]; then id=$2; break; fi\n  shift\ndone\nmkdir -p \"$CLAUDE_CONFIG_DIR/projects/test\"\nprintf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"model\":\"claude-test-model\"}}' > \"$CLAUDE_CONFIG_DIR/projects/test/$id.jsonl\"\nprintf '{\"type\":\"result\",\"result\":\"CLAUDE-REPLY\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":800,\"cache_creation_input_tokens\":100}}'\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = build(
            &AgentConfig {
                command: Some(script.display().to_string()),
                env: [("CLAUDE_CONFIG_DIR".into(), dir.path().display().to_string())].into(),
                ..Default::default()
            },
            Arc::new(SessionStore::load(dir.path())),
        );
        let request = AgentRequest {
            location: "https://forge.example.com/o/r/issues/1".parse().unwrap(),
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
        let outcome = agent.run(&request, &context).await.unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.summary, "CLAUDE-REPLY");
        assert_eq!(outcome.model.as_deref(), Some("claude-test-model"));
        assert_eq!(
            outcome.usage,
            Some(TokenUsage {
                prompt_tokens: 1_000,
                cached_tokens: 800,
            })
        );
    }
}
