// Test-only processes simulate success, delays, and provider failures. They
// are injected explicitly and never registered by the production config.
use forge_bot::agent::{
    Agent, AgentContext, AgentOutcome, AgentRegistry, AgentRequest, build_prompt,
    registry::BUILTIN_AGENTS,
};
use forge_bot::config::{AgentConfig, Config};
use forge_bot::error::{BotError, Result};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub fn registry(config: &Config) -> AgentRegistry {
    let agents = config.agents.overrides.iter().filter_map(|(name, cfg)| {
        if BUILTIN_AGENTS.contains(&name.as_str()) || cfg.enabled == Some(false) {
            return None;
        }
        let command = cfg.command.clone()?;
        Some(Arc::new(Fixture(name.clone(), command, cfg.clone())) as Arc<dyn Agent>)
    });
    AgentRegistry::with_agents(config, agents)
}

struct Fixture(String, String, AgentConfig);
#[async_trait::async_trait]
impl Agent for Fixture {
    fn name(&self) -> &str {
        &self.0
    }
    async fn run(&self, request: &AgentRequest, ctx: &AgentContext) -> Result<AgentOutcome> {
        let start = std::time::Instant::now();
        let mut cmd = tokio::process::Command::new(&self.1);
        if !ctx.workspace.as_os_str().is_empty() {
            std::fs::create_dir_all(&ctx.workspace)?;
            cmd.current_dir(&ctx.workspace);
        }
        cmd.args(self.2.args.iter().flatten())
            .envs(&self.2.env)
            .envs(ctx.environment(request));
        cmd.env(
            "FIXTURE_CONVERSATION",
            forge_bot::agent::conversation_key(ctx),
        )
        .env(
            "FIXTURE_HOST_USER",
            ctx.host_user.as_deref().unwrap_or_default(),
        );
        if let Some(model) = &ctx.model {
            cmd.arg("--model").arg(model);
        }
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| BotError::Agent {
                name: self.0.clone(),
                reason: format!("failed to spawn `{}`: {e}", self.1),
            })?;
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(build_prompt(request, ctx).as_bytes())
            .await;
        let mut stdout = child.stdout.take().unwrap();
        let mut bytes = Vec::new();
        loop {
            let before = bytes.len();
            if stdout.read_buf(&mut bytes).await? == 0 {
                break;
            }
            if let Some(out) = &ctx.live_output {
                out.append(&bytes[before..]);
            }
        }
        let output = child.wait_with_output().await?;
        bytes.extend(output.stderr);
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        Ok(if output.status.success() {
            AgentOutcome::success(text, start.elapsed())
        } else {
            AgentOutcome::failure(text, start.elapsed())
        })
    }
}
