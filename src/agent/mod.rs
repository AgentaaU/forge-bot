//! Coding agent adapters.
//!
//! The gateway knows nothing about how an agent works: it builds an
//! [`AgentRequest`] from the webhook and hands it to an [`Agent`]. Adapters for
//! concrete CLIs (Codex, Pi RPC, Claude Code, AGY) live in submodules.

mod agy_acp;
pub mod capacity;
pub mod catalog;
pub mod claude;
mod claude_stream;
pub mod codex_app_server;
pub mod pi_rpc;
mod prompt;

pub use prompt::{build_prompt, estimate_preset_context_percent};
#[cfg(test)]
pub(crate) mod fixtures {
    use crate as forge_bot;
    include!("../../tests/support/agents.rs");

    pub fn orchestrator_targets() -> crate::identity::OrchestratorTargets {
        crate::identity::OrchestratorTargets {
            default: "worker".into(),
            planner: "planner".into(),
            orchestrator: "other-lead".into(),
        }
    }
}
pub mod registry;
pub mod session;
mod steering;
pub mod wire;

use std::collections::VecDeque;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::Result;
use crate::forge::{IssueRef, ReplyTarget};
use crate::location::ForgeKind;

pub(crate) use prompt::{build_follow_up_prompt, estimate_preset_tokens, role_prompts};
pub use registry::{AgentRegistry, UnavailableReason};

/// Reasoning effort levels shared by the supported adapters.
pub const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh"];
pub const CODEX_EFFORT_LEVELS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// Known levels for an adapter that supports effort selection.
pub fn effort_levels(agent: &str) -> &'static [&'static str] {
    if agent == "codex" {
        CODEX_EFFORT_LEVELS
    } else {
        EFFORT_LEVELS
    }
}

/// Who shifts a known effort baseline for Ascension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortOffsetOwner {
    Scheduler,
    Adapter,
}

/// When an accepted explicit effort becomes the conversation preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortConfirmation {
    Admission,
    Dispatch,
}

/// Shift a known baseline once. Persistent is a mode outside the ordered levels.
pub(crate) fn shifted_effort(agent: &str, baseline: String, offset: i8) -> String {
    let levels = effort_levels(agent);
    let ladder = levels.strip_suffix(&["persistent"]).unwrap_or(levels);
    shift_on_ladder(ladder, baseline, offset)
}

fn shift_on_ladder(ladder: &[&str], baseline: String, offset: i8) -> String {
    let Some(index) = ladder.iter().position(|level| *level == baseline) else {
        return baseline;
    };
    let shifted = index.saturating_add_signed(offset.into());
    ladder[shifted.min(ladder.len() - 1)].into()
}

#[test]
fn ascension_clamps_known_levels_only() {
    for (agent, level, n, expected) in [
        ("codex", "xhigh", 1, "max"),
        ("codex", "low", i8::MAX, "ultra"),
        ("codex", "ultra", i8::MIN, "low"),
        ("codex", "persistent", -1, "persistent"),
        ("claude", "medium", 0, "medium"),
        ("claude", "high", 4, "xhigh"),
        ("pi-rpc", "high", -1, "medium"),
        ("codex", "unknown", 2, "unknown"),
    ] {
        assert_eq!(shifted_effort(agent, level.into(), n), expected);
    }
}

/// Mentions can specify effort before the adapter is selected or inherited.
pub fn is_effort_level(value: &str) -> bool {
    CODEX_EFFORT_LEVELS.contains(&value) || EFFORT_LEVELS.contains(&value)
}

/// The only thing the gateway sends to an agent, exactly as in the design:
/// where the request came from and what was asked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRequest {
    pub location: Url,
    pub message: String,
}

/// Checkpoints store the topic by name. Prompts and forge markers use its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NavigatorStep {
    ProjectStatus = 1,
    ExpertResearch,
    FeedbackAndExercise,
}

impl NavigatorStep {
    pub(crate) const COUNT: u8 = Self::FeedbackAndExercise as u8;

    pub(crate) fn number(self) -> u8 {
        self as u8
    }

    pub(crate) fn is_final(self) -> bool {
        self == Self::FeedbackAndExercise
    }
}

/// New research steps never receive other steps’ reports.
#[derive(Clone, Debug)]
pub enum NavigatorTask {
    Research(NavigatorStep),
    Verify(NavigatorStep, String),
}

#[derive(Clone, Debug)]
pub struct NavigatorContext {
    pub sequence_id: uuid::Uuid,
    pub parent: String,
    pub round: u32,
    pub task: NavigatorTask,
    pub targets: crate::identity::NavigatorTargets,
}

/// Action selected from the freshly verified parent dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyAction {
    Dispatch,
    Accept,
}

/// Additional, non-authoritative context handed to an adapter. It is kept
/// separate from [`AgentRequest`] because the request is the stable contract,
/// while this is convenience metadata.
#[derive(Debug, Clone, Default)]
pub struct AgentContext {
    /// A different job already dispatched the first prompt in this user's session.
    pub follow_up: bool,
    /// The last dispatched --repeat job for this conversation, including on later turns.
    pub repeat_id: Option<uuid::Uuid>,
    pub dependency_action: Option<DependencyAction>,
    pub workspace: PathBuf,
    pub forge: Option<ForgeKind>,
    pub repository: String,
    /// Login of the forge user who requested this run.
    pub requester: String,
    /// This invocation comes from an automatic forge event, without a caller comment.
    pub automatic_event: bool,
    /// Peer-delivered reminders retain the review route without asking a human to respond.
    pub idle_reminder: bool,
    /// One configured reviewer selected for PR handoffs.
    pub reviewer: Option<String>,
    /// Whether this run belongs to an account with the reviewer role.
    pub is_reviewer: bool,
    /// This request introduces PR review into the reviewer's conversation.
    pub first_pr_review: bool,
    /// An issue assessment shares a conversation with an earlier PR review.
    pub issue_after_pr_review: bool,
    /// Effective default login, present only for a planner run.
    pub planner_target: Option<String>,
    /// Orchestrators pass effort offsets to children, even across ordinary follow-ups.
    pub is_orchestrator: bool,
    /// Required only by initial and acceptance prompts.
    pub orchestrator_targets: Option<crate::identity::OrchestratorTargets>,
    pub navigator: Option<NavigatorContext>,
    /// A discussion on the original thread, outside the structured research sequence.
    pub navigator_follow_up: bool,
    /// Role of the current comment author, when configured.
    pub requester_role: Option<crate::config::UserRole>,
    /// Human logins in configuration order. The first receives requests for help.
    pub humans: Vec<String>,
    /// PR submitter resolved by the gateway, distinct from the comment author.
    pub pull_request_author: Option<String>,
    pub issue_number: Option<u64>,
    pub is_pull_request: bool,
    /// Issue a pull request closes, when known. Used to prefer the same pooled
    /// agent for both threads; it is never exposed to the agent.
    pub linked_issue: Option<IssueRef>,
    pub title: Option<String>,
    /// Thread the agent should answer in when it posts its own reply.
    ///
    /// The gateway also uses this target for optional result summaries.
    /// Agents need the coordinates to reply in an inline review thread.
    pub reply_target: ReplyTarget,
    /// Environment variables carrying forge credentials.
    pub credentials: Vec<(String, String)>,
    /// Recent output from the current run, shared with the status page.
    pub live_output: Option<LiveOutput>,
    /// Shared with the status page while this run is active.
    pub reported_model: Arc<Mutex<Option<String>>>,
    /// Effective reasoning effort observed by the adapter, when known.
    pub reported_effort: Arc<Mutex<Option<String>>>,
    /// Context readings for this attempt, shared with the live status page.
    pub reported_context: Arc<Mutex<ContextReport>>,
    /// Launches this run's child process (cgroup executor).
    pub executor: Arc<crate::executor::Executor>,
    /// Linux account the agent runs as. Always set in production; only a
    /// test-only direct executor leaves it empty.
    pub host_user: Option<String>,
    /// Stable user id this run belongs to. It namespaces workspaces, sessions
    /// and replies.
    pub user_id: Option<String>,
    /// Model ID to pass to the agent, from the addressed user's `agent_model`
    /// or its `/admin` override, unless the caller selects one inline.
    pub model: Option<String>,
    /// The caller selected this model in the current or an earlier mention.
    pub explicit_model: bool,
    /// The caller selected this effort in the current or an earlier mention.
    pub explicit_effort: bool,
    /// Workflow offset retained for dispatch and late adapter defaults.
    pub ascension: i8,
    /// Reasoning effort from a mention, the saved conversation choice, `/admin`,
    /// or recovered history behind those choices. `None` leaves the agent's own
    /// default. Only adapters reporting [`Agent::supports_effort`] apply it.
    pub effort: Option<String>,
    /// Request fast service for this run only. False leaves the agent's tier alone.
    pub fast_mode: bool,
}

/// Bounded output buffer for a run in progress. It is never persisted.
#[derive(Debug, Clone, Default)]
pub struct LiveOutput(Arc<Mutex<LiveBuffer>>);

#[derive(Debug, Default)]
pub(crate) struct LiveBuffer {
    pub bytes: Vec<u8>,
    // Absolute stream positions keep time ranges valid when old bytes are drained.
    dropped: usize,
    // Only bot-generated timestamps may be localized. Assistant text can
    // contain identical-looking log lines.
    pub times: VecDeque<(Range<usize>, chrono::DateTime<chrono::Utc>)>,
}

impl LiveBuffer {
    fn append(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() > LiveOutput::LIMIT {
            let excess = self.bytes.len() - LiveOutput::LIMIT;
            self.bytes.drain(..excess);
            self.dropped += excess;
        }
    }
}

impl LiveOutput {
    const LIMIT: usize = 1024 * 1024;
    // Each activity ends in a newline, so older timestamps cannot be visible.
    pub(crate) const VISIBLE_LINES: usize = 24;

    pub fn append(&self, bytes: &[u8]) {
        self.0
            .lock()
            .expect("live output mutex poisoned")
            .append(bytes);
    }

    pub(crate) fn activity(&self, at: chrono::DateTime<chrono::Utc>, message: &str) {
        let time = at.format("%H:%M:%S UTC").to_string();
        let mut output = self.0.lock().expect("live output mutex poisoned");
        let start = output.dropped + output.bytes.len() + 1;
        if output.times.len() == Self::VISIBLE_LINES {
            output.times.pop_front();
        }
        output.times.push_back((start..start + time.len(), at));
        output.append(format!("[{time}] {message}\n").as_bytes());
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("live output mutex poisoned").bytes)
            .into_owned()
    }

    /// Skip a trailing newline when counting the most recent lines.
    pub(crate) fn tail_start(bytes: &[u8], max: usize) -> usize {
        if max == 0 {
            return bytes.len();
        }
        bytes
            .strip_suffix(b"\n")
            .unwrap_or(bytes)
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(max - 1)
            .map_or(0, |(index, _)| index + 1)
    }

    pub(crate) fn recent(&self) -> LiveBuffer {
        let output = self.0.lock().expect("live output mutex poisoned");
        let bytes = &output.bytes;
        let start = Self::tail_start(bytes, Self::VISIBLE_LINES);
        let offset = output.dropped + start;
        LiveBuffer {
            bytes: bytes[start..].to_vec(),
            dropped: 0,
            times: output
                .times
                .iter()
                .filter(|(range, _)| range.start >= offset)
                .map(|(range, time)| (range.start - offset..range.end - offset, *time))
                .collect(),
        }
    }
}

impl AgentContext {
    pub(crate) fn is_navigator(&self) -> bool {
        self.navigator.is_some() || self.navigator_follow_up
    }

    /// Ascension for this run. Coordinators pass the offset on to their children.
    pub fn effort_offset(&self) -> i8 {
        if self.is_navigator() || self.is_orchestrator {
            0
        } else {
            self.ascension
        }
    }

    pub(crate) fn report_context(&self, used: Option<u64>, capacity: Option<u64>) {
        self.reported_context
            .lock()
            .expect("context mutex poisoned")
            .usage = used
            .zip(capacity.filter(|&size| size > 0))
            .map(|(used, capacity)| ContextUsage { used, capacity });
    }

    pub(crate) fn start_compression_tracking(&self) {
        self.reported_context
            .lock()
            .expect("context mutex poisoned")
            .compressions = Some(0);
    }

    pub(crate) fn record_compression(&self) {
        let mut report = self
            .reported_context
            .lock()
            .expect("context mutex poisoned");
        *report.compressions.get_or_insert(0) += 1;
    }

    pub(crate) fn context_report(&self) -> ContextReport {
        *self
            .reported_context
            .lock()
            .expect("context mutex poisoned")
    }

    /// Whether the triggering mention came from an issue rather than a pull request.
    pub fn is_issue(&self) -> bool {
        !self.is_pull_request
    }

    /// Variables exported to the agent process.
    pub fn environment(&self, request: &AgentRequest) -> Vec<(String, String)> {
        let mut env = vec![
            (
                "FORGE_BOT_LOCATION".to_owned(),
                request.location.to_string(),
            ),
            ("FORGE_BOT_MESSAGE".to_owned(), request.message.clone()),
            (
                "FORGE_BOT_WORKSPACE".to_owned(),
                self.workspace.display().to_string(),
            ),
            ("FORGE_BOT_REPOSITORY".to_owned(), self.repository.clone()),
        ];

        if let Some(forge) = self.forge {
            env.push(("FORGE_BOT_FORGE".to_owned(), forge.as_str().to_owned()));
        }
        if let Some(number) = self.issue_number {
            env.push(("FORGE_BOT_ISSUE_NUMBER".to_owned(), number.to_string()));
        }
        env.push((
            "FORGE_BOT_IS_PULL_REQUEST".to_owned(),
            self.is_pull_request.to_string(),
        ));

        env.extend(self.credentials.iter().cloned());
        env
    }
}

/// Stable conversation key used to route one thread to a backend session and
/// prefer its most recently used pooled agent.
///
/// A pull request is folded onto the issue it closes when the description
/// references one, so both threads share a routing key and backend session. This
/// is internal routing data and is deliberately never rendered into a prompt.
pub fn conversation_key(context: &AgentContext) -> String {
    // Verification belongs to the goal conversation so the next question
    // can resume the verifier's thread. Each research step starts fresh.
    let base = if let Some(nav) = &context.navigator
        && let NavigatorTask::Research(step) = &nav.task
    {
        let forge = context.forge.map(ForgeKind::as_str).unwrap_or_default();
        format!(
            "{forge}:{}:navigator:{}:{}:{}",
            context.repository,
            nav.sequence_id,
            nav.round,
            step.number()
        )
    } else if context.repository.is_empty() {
        context.workspace.to_string_lossy().into_owned()
    } else {
        crate::forge::backend_conversation_key(
            context.forge,
            &context.repository,
            context.issue_number,
            context.is_pull_request,
            context.linked_issue.as_ref(),
        )
    };
    let base = match context.repeat_id {
        Some(id) => format!("{base}:repeat:{id}"),
        None => base,
    };
    // Every user gets its own key so two accounts never share a session.
    match &context.user_id {
        Some(user) => format!("user:{user}:{base}"),
        None => base,
    }
}

/// Provider-reported prompt token usage for one agent run.
///
/// The two adapters report this differently: Codex counts
/// `cached_input_tokens` as a subset of `input_tokens`, while Pi reports the
/// cache miss (`input`) and the cache hit (`cacheRead`) separately. Both are
/// normalised here to (total prompt, cached subset) so the hit rate is
/// `cached / prompt` either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Whole prompt billed for the run (cache hits plus fresh input).
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Part of `prompt_tokens` the provider served from its prompt cache.
    #[serde(default)]
    pub cached_tokens: u64,
}

impl TokenUsage {
    /// Percentage of prompt tokens served from cache, or `None` when the
    /// provider reported no prompt tokens at all.
    pub fn hit_rate(&self) -> Option<f64> {
        (self.prompt_tokens > 0)
            .then(|| 100.0 * self.cached_tokens as f64 / self.prompt_tokens as f64)
    }
}

/// A completed compression can be reported even when the window size is unknown.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextReport {
    pub usage: Option<ContextUsage>,
    pub compressions: Option<u64>,
}

/// Tokens occupied at the latest model call, independent of prompt cache totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub used: u64,
    pub capacity: u64,
}

impl ContextUsage {
    pub fn percent(self) -> Option<f64> {
        (self.capacity > 0).then(|| 100.0 * self.used as f64 / self.capacity as f64)
    }
}

/// The original prompt can finish before the rest of a streaming run.
/// Keep the provider's reset message even if the stream later disappears.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OriginalTurn {
    #[default]
    Unconfirmed,
    Completed,
    Quota(String),
    /// Reported for the terminal failure reply only.
    CyberPolicy,
}

/// A follow-up failed separately from the original work. Retrying the
/// original job cannot recover this input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpFailure {
    LateRejection,
    Quota,
    /// A follow-up returned an error.
    Failed,
    /// Contact was lost while a follow-up was pending.
    Uncertain,
}

/// What an agent reports back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentOutcome {
    /// Replaying the instruction could duplicate side effects.
    #[serde(default)]
    pub replay_unsafe: bool,
    /// Dispatcher-only status. The summary records the details in history.
    #[serde(skip)]
    pub original_turn: OriginalTurn,
    #[serde(skip)]
    pub follow_up_failure: Option<FollowUpFailure>,
    pub success: bool,
    pub summary: String,
    /// The complete final assistant item for protocols whose summary also
    /// contains progress. An empty answer must not fall back to commentary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_answer: Option<String>,
    pub duration: Duration,
    /// Model reported by the agent, when its protocol exposes one.
    #[serde(default)]
    pub model: Option<String>,
    /// Effective reasoning effort observed by the adapter, when known.
    #[serde(default)]
    pub effort: Option<String>,
    /// Provider prompt-cache accounting, when the adapter can read it.
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub context_usage: Option<ContextUsage>,
    #[serde(default)]
    pub context_compressions: Option<u64>,
}
impl AgentOutcome {
    pub(crate) fn capture_context(&mut self, context: &AgentContext) {
        let report = context.context_report();
        self.context_usage = self.context_usage.or(report.usage);
        self.context_compressions = self.context_compressions.or(report.compressions);
    }

    pub fn success(summary: impl Into<String>, duration: Duration) -> Self {
        Self {
            replay_unsafe: false,
            original_turn: OriginalTurn::Completed,
            success: true,
            final_answer: None,
            summary: summary.into(),
            duration,
            model: None,
            effort: None,
            usage: None,
            context_usage: None,
            context_compressions: None,
            follow_up_failure: None,
        }
    }

    pub fn failure(summary: impl Into<String>, duration: Duration) -> Self {
        Self {
            replay_unsafe: false,
            original_turn: OriginalTurn::Unconfirmed,
            success: false,
            final_answer: None,
            summary: summary.into(),
            duration,
            model: None,
            effort: None,
            usage: None,
            context_usage: None,
            context_compressions: None,
            follow_up_failure: None,
        }
    }
}

/// Confirmation that a follow-up was delivered into an agent run in flight.
///
/// Returned by [`Agent::follow_up`] so the scheduler can post a short notice
/// instead of silently dropping the comment or queueing a second run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerReceipt {
    /// Short status posted in the thread, e.g. `📎 merged into the current run`.
    pub notice: String,
}

impl SteerReceipt {
    /// The default receipt for a follow-up merged into the live run.
    pub fn merged() -> Self {
        Self {
            notice: "📎 Merged into the current run.".to_owned(),
        }
    }

    /// The CLI accepted the input after the original turn ended.
    pub fn next_turn() -> Self {
        Self {
            notice: "📎 The agent received the follow-up for a new turn in the same session."
                .into(),
        }
    }

    /// Receipt for a follow-up that was written to a live agent but whose
    /// acceptance could not be confirmed (the acknowledgment timed out or the
    /// process disconnected). The scheduler surfaces this and drops the job
    /// instead of starting a second run, because the agent may already have
    /// acted on it.
    pub fn uncertain() -> Self {
        Self {
            notice: "📎 Follow-up sent to the running agent, but its acknowledgment was not confirmed; not replaying it.".to_owned(),
        }
    }
}

/// Commit dispatch metadata after preflight, before sending the prompt.
pub type Dispatch<'a> = std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// A coding agent.
#[async_trait::async_trait]
pub trait Agent: Send + Sync {
    /// Adapter name, e.g. `codex`.
    fn name(&self) -> &str;

    /// Run the agent for one request. Implementations should be idempotent and
    /// must not panic on agent failure.
    async fn run(&self, request: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome>;

    /// Record dispatch only after any adapter-specific preflight checks.
    async fn run_with_dispatch<'a>(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: Box<dyn FnOnce() + Send + 'a>,
    ) -> Result<AgentOutcome> {
        dispatch();
        self.run(request, context).await
    }

    /// The queue must commit its checkpoint before an adapter receives input.
    /// Adapters with preflight work await the checkpoint once validation passes.
    async fn run_with_checkpoint<'a>(
        &self,
        request: &AgentRequest,
        context: &AgentContext,
        dispatch: Dispatch<'a>,
    ) -> Result<AgentOutcome> {
        dispatch.await?;
        self.run_with_dispatch(request, context, Box::new(|| {}))
            .await
    }

    /// Deliver a follow-up into a conversation that already has a run in
    /// flight, without starting another agent.
    ///
    /// `Ok(None)` means the adapter has nothing live to steer,
    /// so the caller queues the job exactly as before. The
    /// default implementation does exactly that.
    async fn follow_up(
        &self,
        _request: &AgentRequest,
        _context: &AgentContext,
    ) -> Result<Option<SteerReceipt>> {
        Ok(None)
    }

    /// Whether this adapter applies [`AgentContext::effort`]. `/admin` only
    /// accepts an effort for an agent that reports support.
    fn supports_effort(&self) -> bool {
        false
    }

    /// Adapters that need live model information receive the unshifted level
    /// and apply the offset themselves.
    fn effort_offset_owner(&self) -> EffortOffsetOwner {
        EffortOffsetOwner::Scheduler
    }

    /// Return `None` for unsupported mentions. For [`EffortConfirmation::Dispatch`],
    /// validate the baseline and target in [`Agent::run_with_checkpoint`] before
    /// awaiting the checkpoint. Reject invalid levels with
    /// [`crate::error::BotError::RequestedEffort`].
    fn effort_confirmation(&self, level: &str) -> Option<EffortConfirmation> {
        (self.supports_effort() && effort_levels(self.name()).contains(&level))
            .then_some(EffortConfirmation::Admission)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_contains_request_and_credentials() {
        let request = AgentRequest {
            location: Url::parse("https://forge.example.com/o/r/issues/1").unwrap(),
            message: "do it".into(),
        };
        let ctx = AgentContext {
            repeat_id: None,
            follow_up: false,
            dependency_action: None,
            explicit_model: false,
            explicit_effort: false,
            ascension: 0,
            workspace: PathBuf::from("/tmp/ws"),
            forge: Some(ForgeKind::Forgejo),
            repository: "o/r".into(),
            requester: "alice".into(),
            automatic_event: false,
            idle_reminder: false,
            reviewer: None,
            is_reviewer: false,
            first_pr_review: false,
            issue_after_pr_review: false,
            planner_target: None,
            is_orchestrator: false,
            orchestrator_targets: None,
            navigator: None,
            navigator_follow_up: false,
            requester_role: None,
            humans: Vec::new(),
            pull_request_author: None,
            issue_number: Some(1),
            is_pull_request: false,
            linked_issue: None,
            title: None,
            reply_target: ReplyTarget::Conversation,
            credentials: vec![("FORGEJO_TOKEN".into(), "secret".into())],
            live_output: None,
            reported_model: Default::default(),
            reported_effort: Default::default(),
            reported_context: Default::default(),
            executor: Default::default(),
            host_user: None,
            user_id: None,
            model: None,
            effort: None,
            fast_mode: false,
        };
        let env = ctx.environment(&request);
        assert!(
            env.iter()
                .any(|(k, v)| k == "FORGEJO_TOKEN" && v == "secret")
        );
        assert!(env.iter().any(|(k, _)| k == "FORGE_BOT_LOCATION"));
        assert!(
            env.iter()
                .any(|(k, v)| k == "FORGE_BOT_ISSUE_NUMBER" && v == "1")
        );
    }

    #[test]
    fn live_output_keeps_only_recent_bytes() {
        let output = LiveOutput::default();
        output.append(&vec![b'a'; LiveOutput::LIMIT]);
        output.append(b"end");
        let text = output.text();
        assert_eq!(text.len(), LiveOutput::LIMIT);
        assert!(text.ends_with("end"));

        output.activity(chrono::Utc::now(), "Command finished");
        output.append(b"more");
        let recent = output.recent();
        let (range, time) = &recent.times[0];
        assert_eq!(
            &recent.bytes[range.clone()],
            time.format("%H:%M:%S UTC").to_string().as_bytes()
        );
    }
}
