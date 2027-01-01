//! Bounded job scheduler.
//!
//! One conversation (repository + issue/PR) runs at most one agent at a time,
//! so a follow-up mention does not race the run it is meant to continue. The
//! `[session] workers` limit is the single global cap on concurrent agent
//! runs: it bounds how many *different* conversations run in parallel, and
//! because a conversation never runs more than one agent at a time it also
//! bounds how many agent processes may be in flight.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::agent::capacity::is_capacity_limited;
use crate::agent::{
    Agent, AgentContext, AgentOutcome, AgentRegistry, AgentRequest, ContextReport,
    EffortConfirmation, EffortOffsetOwner, FollowUpFailure, OriginalTurn, UnavailableReason,
    build_follow_up_prompt, build_prompt, estimate_preset_tokens,
};
use crate::auto_trigger::{AUTO_TRIGGER_AUTHOR, AutoTrigger};
use crate::config::{Config, UserRole};
use crate::error::{BotError, Result};
use crate::executor::Executor;
use crate::forge::ForgeMessage;
use crate::forge_api::{ForgeApi, HttpForgeApi};
use crate::identity::Identities;
use crate::mention::{Mention, RequestOptions, parse_options};
use crate::notify::{Notifier, RecentComments, delivery_key};
use crate::pet::PetService;
use crate::policy::Policy;
use crate::session::status::{self, ThreadStatus};
use crate::session::{Job, SessionStore, UserAgentSettings, store::Receipt};
use crate::workspace::WorkspaceManager;

pub(super) mod idle;
mod issues;
pub mod navigator;
mod pressure;
mod thread_tmp;
mod zombies;
use navigator::Navigation;

/// Routes jobs from webhooks to agents.
pub struct Dispatcher {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Admissions {
    /// Durable acceptance order until the scheduler receives each job. Forge
    /// acknowledgements may finish out of order within a conversation.
    order: HashMap<String, VecDeque<Uuid>>,
    /// Cancellable jobs from acceptance through dispatch or live delivery.
    /// A recovered Navigator halt still needs cleanup but is no longer waiting.
    waiting: HashMap<Uuid, String>,
    /// Cancellation releases input capacity even during the forge acknowledgement.
    permits: HashMap<Uuid, mpsc::OwnedPermit<Job>>,
    /// At most one legacy checkpoint per session, always first in its queue.
    rechecks: HashMap<String, Recheck>,
    // Keep the worker visible through final replies, after claim_outcome.
    executing: HashSet<String>,
    /// Issue keys learned while work still uses the original, user-scoped PR key.
    pr_links: HashMap<String, HashSet<String>>,
}

impl Admissions {
    fn issue_running(&self, key: &str) -> bool {
        // A repeat affects one user's session, but any agent working on
        // the issue (including via a linked PR) makes the issue busy.
        let issue = status::conversation_key(key);
        self.executing.iter().any(|running| {
            status::conversation_key(running).eq_ignore_ascii_case(issue)
                || self.pr_links.get(running).is_some_and(|links| {
                    links
                        .iter()
                        .any(|linked| linked.eq_ignore_ascii_case(issue))
                })
        })
    }

    fn admit(&mut self, job: &Job) {
        let key = job.session_key();
        // Publish links at acceptance, before the acknowledgement or scheduler
        // can delay the linked job. Earlier PR jobs keep their original key.
        if job.message.is_pull_request && job.message.linked_issue.is_some() {
            let pr = SessionStore::object_key(&job.message, None);
            for old in self.executing.iter().chain(self.waiting.values()) {
                if status::conversation_key(old).eq_ignore_ascii_case(&pr) {
                    self.pr_links
                        .entry(old.clone())
                        .or_default()
                        .insert(status::conversation_key(&key).to_owned());
                }
            }
        }
        if !job.navigator.as_deref().is_some_and(Navigation::halting) {
            self.waiting.insert(job.id, key.clone());
        }
        self.order.entry(key).or_default().push_back(job.id);
    }
}

struct Recheck {
    id: Uuid,
    superseded: bool,
}

struct Inner {
    auto: AutoTrigger,
    config: Arc<Config>,
    agents: Arc<AgentRegistry>,
    sessions: Arc<SessionStore>,
    api: Arc<dyn ForgeApi>,
    workspaces: WorkspaceManager,
    /// Serialize persisting new jobs with workspace cleanup's pending-job
    /// snapshot and checkout moves. The trash is purged outside this lock.
    workspace_cleanup: tokio::sync::Mutex<()>,
    policy: Policy,
    /// Resolved user identities. At least one `[users.*]` table is required.
    identities: Arc<Identities>,
    /// Launches agents, the Pi pool, and workspace git under the right account.
    executor: Arc<Executor>,
    /// Per-user Forgejo API clients, keyed by user id, so a reply uses the
    /// addressed account's token.
    user_apis: HashMap<String, Arc<dyn ForgeApi>>,
    /// In-memory log backing `/notifications`, shared by the webhook and poll
    /// ingesters so both record the same human mentions.
    notifier: Notifier,
    push: Option<Arc<crate::web_push::PushService>>,
    /// Best-effort alerts to the desktop pet, when configured.
    pet: Option<Arc<PetService>>,
    /// Bounded set of delivery keys already notified, so a comment seen by both
    /// ingesters (or redelivered) notifies a human only once.
    notified: Mutex<RecentComments>,
    accepted: Mutex<RecentComments>,
    /// Active adapter choices, initialized from explicitly saved defaults.
    user_agents: Mutex<HashMap<String, String>>,
    tx: mpsc::Sender<Job>,
    wake_after: mpsc::UnboundedSender<String>,
    cancel_queue: mpsc::Sender<CancelQueue>,
    /// Serialize forge reconciliation and coalesce pending CI timers per PR.
    reconciliation: tokio::sync::Mutex<HashMap<(String, u64), crate::forge_api::MergeTarget>>,
    pressure: pressure::Gate,
    admissions: Mutex<Admissions>,
    /// Conversation key -> agent currently running for it, so a follow-up can
    /// be delivered into the live run instead of queueing a second one.
    running: Mutex<HashMap<String, RunningAgent>>,
    /// Conversation key -> the job currently executing for it and the signal
    /// that terminates it. Populated when a job is spawned and cleared when it
    /// ends, so [`Dispatcher::terminate`] only reaches in-flight runs.
    active: Mutex<HashMap<String, ActiveRun>>,
    /// Worker slots running a conversation. Updated when a job is spawned and
    /// when it ends, so the admin page never waits on the scheduler loop.
    busy_workers: AtomicUsize,
}

/// A snapshot of worker-pool occupancy for the admin page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// Configured `[session] workers` limit.
    pub workers: usize,
    /// Worker slots currently running a conversation.
    pub busy: usize,
    /// Jobs waiting for a free slot (several may belong to one conversation).
    pub queued: usize,
}

impl Capacity {
    /// Slots that can start a conversation right now.
    pub fn free(&self) -> usize {
        self.workers.saturating_sub(self.busy)
    }
}

enum RepeatRejection {
    Invalid(&'static str),
    Busy,
}

const QUEUE_TERMINATED: &str = "🛑 Queued request terminated by an administrator.";

struct CancelQueue {
    key: String,
    reply: oneshot::Sender<Result<bool>>,
}

/// An in-flight job that an operator can terminate.
struct ActiveRun {
    job_id: Uuid,
    started_at: chrono::DateTime<Utc>,
    cancel: oneshot::Sender<()>,
    /// Coalesce dependency events while the orchestrator owns the handoffs.
    recheck_parent: Option<oneshot::Sender<ForgeMessage>>,
}

/// The agent currently running a conversation, with the context it was given.
#[derive(Clone)]
struct RunningAgent {
    job_id: Uuid,
    /// Registry name, which can differ from the adapter implementation name.
    name: String,
    /// Adapter selected before capacity/startup fallback.
    requested_agent: String,
    agent: Arc<dyn Agent>,
    context: AgentContext,
}

/// Registers a running agent in [`Inner::running`] until the guard drops, even
/// if the job panics.
struct RunningGuard<'a> {
    running: &'a Mutex<HashMap<String, RunningAgent>>,
    key: String,
}

impl<'a> RunningGuard<'a> {
    fn enter(
        running: &'a Mutex<HashMap<String, RunningAgent>>,
        key: String,
        entry: RunningAgent,
    ) -> Self {
        running
            .lock()
            .expect("running agent mutex poisoned")
            .insert(key.clone(), entry);
        Self { running, key }
    }
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.running
            .lock()
            .expect("running agent mutex poisoned")
            .remove(&self.key);
    }
}

impl Job {
    pub(super) fn is_idle_reminder(&self) -> bool {
        self.message.forge == crate::location::ForgeKind::Forgejo
            && idle::marked(&self.message.body)
    }

    pub(super) fn delivery_to_cancel(&self) -> Option<&str> {
        // Navigator steps reuse the original delivery after it has started.
        self.auto_key.as_deref().filter(|key| {
            (key.starts_with("delivery:") || key.starts_with("handoff:"))
                && self.navigator.as_ref().is_none_or(|nav| nav.id == self.id)
        })
    }

    fn needs_assignment_check(&self, user: &crate::identity::UserRuntime) -> bool {
        self.is_assignment()
            && self.navigator.is_none()
            && (user.role != UserRole::Reviewer
                || user.login.eq_ignore_ascii_case(&self.message.author))
    }

    fn is_assignment(&self) -> bool {
        !self.message.is_pull_request
            && self.message.reply_target == crate::forge::ReplyTarget::Conversation
            && self
                .auto_key
                .as_deref()
                .is_some_and(|key| key.starts_with("handoff:"))
    }
}

fn delivery_receipt(key: &str, author_is_agent: bool) -> String {
    if author_is_agent {
        format!("handoff:{key}")
    } else {
        format!("delivery:{key}")
    }
}

// Keep the scheduling protocol on the delivery itself. A separate receipt
// could be evicted while the delivery (or its parked job) still survives.
fn queue_only_receipt(key: &str) -> String {
    format!("{key}:queue-only")
}

pub(super) fn cancelled_receipt(key: &str) -> String {
    // Retain the protocol so a cancelled legacy wait still identifies a
    // possible scheduling link, while a queue-only wait never creates one.
    format!("cancelled:{key}")
}

impl Inner {
    async fn report_repeat_rejection(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
        reason: RepeatRejection,
    ) {
        let detail = match reason {
            RepeatRejection::Invalid(detail) => detail,
            RepeatRejection::Busy => {
                "An agent is already running on this issue. Post a new --repeat request after it finishes."
            }
        };
        self.reply(message, &format!("{detail} No job started."), user_id)
            .await;
        // A prerequisite close may have deferred a handoff on this comment.
        // Both admission paths have already persisted the rejection and
        // released any --after guard before reaching this point.
        if matches!(reason, RepeatRejection::Busy)
            && message.forge == crate::location::ForgeKind::Forgejo
        {
            let _guard = self.reconciliation.lock().await;
            if let Err(error) = self.retry_deferred_child(message).await {
                tracing::warn!(%error, "could not recheck deferred handoff after busy repeat");
            }
        }
    }

    fn already_submitted(
        &self,
        accepted: &RecentComments,
        delivery: Option<&str>,
        auto_key: Option<&str>,
    ) -> Result<bool> {
        if delivery.is_some_and(|d| accepted.contains(d)) {
            return Ok(true);
        }
        match auto_key {
            Some(key) => self.delivery_recorded(key),
            None => Ok(false),
        }
    }

    fn delivery_recorded(&self, key: &str) -> Result<bool> {
        Ok(self.delivery_seen(key)? || self.delivery_cancelled(key)?)
    }

    fn delivery_cancelled(&self, key: &str) -> Result<bool> {
        let base = key.strip_suffix(":queue-only").unwrap_or(key);
        self.delivery_seen(&cancelled_receipt(base))
    }

    fn delivery_seen(&self, key: &str) -> Result<bool> {
        Ok(self.auto.is_seen(key)? || self.auto.is_seen(&queue_only_receipt(key))?)
    }
}

impl Dispatcher {
    /// Create the dispatcher and start its worker pool.
    pub fn new(
        config: Arc<Config>,
        agents: Arc<AgentRegistry>,
        sessions: Arc<SessionStore>,
        api: Arc<dyn ForgeApi>,
        policy: Policy,
    ) -> Result<Arc<Self>> {
        #[cfg(not(test))]
        let sample = crate::load::sample;
        // Unit tests inject pressure explicitly. Do not depend on CI host load.
        #[cfg(test)]
        let sample = || crate::load::Readings {
            cpu_busy: Some(0.),
            memory_available: Some(80.),
            io_some_avg10: Some(0.),
        };
        Self::with_sampler(config, agents, sessions, api, policy, sample)
    }

    /// Construct a dispatcher with a blocking host sampler.
    pub fn with_sampler(
        config: Arc<Config>,
        agents: Arc<AgentRegistry>,
        sessions: Arc<SessionStore>,
        api: Arc<dyn ForgeApi>,
        policy: Policy,
        sampler: impl Fn() -> crate::load::Readings + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        let capacity = config.session.queue_capacity.max(1);
        let (tx, rx) = mpsc::channel(capacity);
        let (wake_after, wake_rx) = mpsc::unbounded_channel();
        let (cancel_queue, cancel_rx) = mpsc::channel(capacity);

        // Resolve identities before the pool starts so an invalid `[users.*]`
        // configuration fails fast instead of accepting webhooks it cannot
        // route.
        let identities = Arc::new(Identities::resolve(&config, &agents.names())?);

        // Build the executor and validate every host account before serving.
        // A systemd deployment with an unknown/root host_user is rejected here
        // rather than at the first mention.
        let executor = Arc::new(Executor::from_config(&config.executor)?);
        executor.validate_users(&identities)?;

        // One API client per configured user so gateway replies use that
        // user's own token. A user without a token (only the default may
        // inherit the global token) gets an unauthenticated client. A direct
        // (test) executor keeps the injected `api` for every user so tests can
        // record replies.
        let mut user_apis: HashMap<String, Arc<dyn ForgeApi>> = HashMap::new();
        if !config.executor.direct {
            let global_token = config
                .forges
                .forgejo
                .as_ref()
                .and_then(|forgejo| forgejo.token.clone());
            for user in identities.users() {
                let token = user
                    .effective_token(global_token.as_deref())
                    .map(str::to_owned);
                let api = HttpForgeApi::with_forgejo_token((*config).clone(), token)?;
                user_apis.insert(user.id.clone(), Arc::new(api));
            }
        }

        let mut user_agents = sessions.persistent_agents()?;
        user_agents.retain(|id, agent| {
            config
                .users
                .get(id)
                .is_some_and(|user| user.role.is_agent())
                && agents.get(agent).is_ok()
        });
        let inner = Arc::new(Inner {
            auto: AutoTrigger::new(sessions.db.clone()),
            workspaces: WorkspaceManager::new(&config.workspace, executor.clone())
                .with_users(&identities),
            workspace_cleanup: tokio::sync::Mutex::new(()),
            config: config.clone(),
            agents,
            sessions,
            api,
            policy,
            identities,
            executor,
            user_apis,
            notifier: Notifier::new(),
            push: crate::web_push::PushService::new(&config)?,
            pet: PetService::new(&config)?,
            notified: Mutex::new(RecentComments::new(1024)),
            accepted: Mutex::new(RecentComments::new(1024)),
            user_agents: Mutex::new(user_agents),
            tx,
            wake_after,
            cancel_queue,
            reconciliation: Default::default(),
            pressure: pressure::Gate::new(sampler),
            admissions: Mutex::default(),
            running: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            busy_workers: AtomicUsize::new(0),
        });

        // Start the consumer before feeding persisted jobs. Recovery can exceed
        // the bounded channel capacity, so await space instead of dropping jobs.
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        tokio::spawn(scheduler_loop(
            inner.clone(),
            rx,
            done_tx,
            done_rx,
            wake_rx,
            cancel_rx,
        ));
        if config.session.recover {
            match inner.sessions.recover_jobs(|job| {
                inner
                    .user_for(job.user_id.as_deref())
                    .is_ok_and(|user| user.role == UserRole::Orchestrator)
            }) {
                Ok(records) if !records.is_empty() => {
                    let mut jobs = Vec::with_capacity(records.len());
                    {
                        let mut accepted = inner.accepted.lock().expect("delivery mutex poisoned");
                        let mut admissions = inner.admissions.lock().unwrap();
                        for record in records {
                            let job = &record.job;
                            // Complete a cancellation interrupted after replacing
                            // the legacy receipt but before retiring its job.
                            let cleanup = job.navigator.as_deref().is_some_and(Navigation::halting);
                            if !cleanup
                                && let Some(key) = job.delivery_to_cancel()
                                && inner.delivery_cancelled(key)?
                            {
                                inner.remove_waiting(job, false, Receipt::Keep)?;
                                continue;
                            }
                            let key = job.session_key();
                            if record.load_recheck.is_some() {
                                admissions.rechecks.insert(
                                    key.clone(),
                                    Recheck {
                                        id: job.id,
                                        superseded: false,
                                    },
                                );
                            }
                            admissions.admit(job);
                            if let Some(key) = &job.auto_key {
                                // A halted cursor is only a cleanup obligation.
                                // Never restore its former plan authorization.
                                if !cleanup {
                                    inner.auto.remember(key)?;
                                }
                            } else if !is_auto_trigger(&job.message) {
                                accepted.insert(&delivery_key(&job.message));
                            }
                            jobs.push(record.job);
                        }
                    }
                    tracing::info!(count = jobs.len(), "recovering pending jobs");
                    let recovery = inner.clone();
                    tokio::spawn(async move {
                        for job in jobs {
                            if let Err(error) = recovery.tx.send(job).await {
                                tracing::warn!(%error, "could not requeue recovered job");
                                break;
                            }
                        }
                    });
                }
                Ok(_) => {}
                Err(error) => return Err(error),
            }
        }
        // Thread status is rebuilt from the persisted sessions, so an
        // always-on process would otherwise accumulate one record per thread
        // forever and eventually run out of memory (issue #119). Drop the
        // idle threads past the retention window now, then keep doing so in
        // the background.
        if inner.config.session.retention_secs > 0 {
            if let Err(error) = evict_stale_sessions(&inner) {
                tracing::warn!(%error, "failed to evict stale thread status at startup");
            }
            tokio::spawn(session_eviction_loop(inner.clone()));
        }
        if inner.config.workspace.retention_secs > 0 {
            tokio::spawn(workspace_eviction_loop(inner.clone()));
        }

        if !config.executor.direct {
            tokio::spawn(thread_tmp::sweep_loop(inner.clone()));
        }
        let cleanup = inner.clone();
        start_tmp_cleanup(&config, move || {
            crate::executor::tmp::sweep(&cleanup.config, &cleanup.executor, &cleanup.identities)
        });

        let dispatcher = Arc::new(Self { inner });
        if config.session.recover {
            let recovery = dispatcher.clone();
            tokio::spawn(async move { recovery.recover_issues().await });
        }
        if config.session.idle_timeout_secs > 0 {
            tokio::spawn(idle::monitor(Arc::downgrade(&dispatcher)));
        }
        Ok(dispatcher)
    }

    pub(crate) fn database(&self) -> &crate::database::Database {
        &self.inner.sessions.db
    }

    pub(crate) fn auto(&self) -> &AutoTrigger {
        &self.inner.auto
    }

    /// Authorize and enqueue a delivery. A recently accepted duplicate returns `None`.
    pub async fn submit(
        &self,
        message: ForgeMessage,
        mention: Mention,
        agent_name: &str,
    ) -> Result<Option<Uuid>> {
        let author = (message.forge == crate::location::ForgeKind::Forgejo)
            .then(|| self.inner.identities.by_login(&message.author))
            .flatten();
        // Only a configured *agent* may hand off work. A configured
        // human is a notification recipient, not an agent, so it must clear
        // the normal user allow-list like any other author.
        let author_is_agent = author.as_ref().is_some_and(|user| user.is_agent());
        self.inner
            .policy
            .authorize_with_agent(&message, author_is_agent)?;
        if author_is_agent {
            let recipient = self.inner.identities.recipient(&message.body)?;
            if recipient.login.eq_ignore_ascii_case(&message.author)
                && !self.inner.is_child_handoff(&message, recipient).await?
            {
                return Err(BotError::Unauthorized(
                    "agent self-mention is ignored".into(),
                ));
            }
        }
        let key = delivery_key(&message);
        let durable = (message.forge == crate::location::ForgeKind::Forgejo)
            .then(|| delivery_receipt(&key, author_is_agent));
        self.enqueue(message, mention, agent_name, Some(key), durable)
            .await
    }

    pub(crate) fn authorize_pr_author(&self, repo: &str, pr_author: &str) -> Result<()> {
        let agent = self
            .identities()
            .by_login(pr_author)
            .is_some_and(|user| user.is_agent());
        self.policy().authorize_pr(repo, pr_author, agent)
    }

    pub(crate) fn authorize_ci(&self, repo: &str, pr_author: &str) -> Result<()> {
        if !self.policy().repo_in_scope(repo) {
            return Err(BotError::Unauthorized(
                "repository is not enabled for automatic CI recovery".into(),
            ));
        }
        self.authorize_pr_author(repo, pr_author)
    }

    // Exercise recovery and acknowledgements for jobs queued by older versions.
    #[cfg(test)]
    async fn submit_auto(
        &self,
        message: ForgeMessage,
        mention: Mention,
        agent_name: &str,
        pr_author: &str,
        key: String,
    ) -> Result<bool> {
        self.authorize_ci(&message.repository, pr_author)?;
        Ok(self
            .enqueue(message, mention, agent_name, None, Some(key))
            .await?
            .is_some())
    }

    async fn enqueue(
        &self,
        message: ForgeMessage,
        mention: Mention,
        agent_name: &str,
        delivery: Option<String>,
        auto_key: Option<String>,
    ) -> Result<Option<Uuid>> {
        let user = self.inner.recipient_for(&message);
        let settings = self
            .inner
            .sessions
            .try_repository_settings(&message.repository, &user.id)?;
        let override_agent = self.inner.agent_override(&user.id, settings.as_ref());
        let agent_name = if mention.agent.as_deref().is_none_or(str::is_empty)
            && (!is_auto_trigger(&message) || settings.is_some())
        {
            override_agent.as_deref().unwrap_or(agent_name)
        } else {
            agent_name
        };
        let user_id = Some(user.id.clone());
        self.inner
            .sessions
            .reconcile_linked_session(&message, user_id.as_deref())?;

        // A mention that lands while its conversation is busy will wait for the
        // run already in flight instead of starting, so say that rather than
        // claiming the agent is running.
        let key = SessionStore::key(&message, user_id.as_deref());
        let waiting = self.inner.thread_is_busy(&key);
        let configured_agent = user
            .agent
            .clone()
            .unwrap_or_else(|| self.inner.agents.default_name());
        let mut id = Uuid::new_v4();
        let mut navigator = None;
        // Scheduling options belong only to this authorized delivery. Synthetic
        // updates and later conversation selections never inherit them.
        let mut bounds = RequestOptions::default();
        if delivery.is_some()
            && let Some(range) = crate::mention::find_user_mention(&message.body, &user.login)
        {
            parse_options(
                &message.body,
                range,
                user.role == UserRole::Navigator,
                &mut bounds,
            );
        }
        let repeat = bounds.repeat;
        let repeat_receipt = delivery
            .as_ref()
            .filter(|_| repeat)
            .map(|delivery| format!("rejected:{}", auto_key.as_ref().unwrap_or(delivery)));
        if let Some(receipt) = &repeat_receipt {
            // Check before waiting for queue capacity or reading prerequisites.
            // Redeliveries of an accepted comment must not report a conflict.
            let error = if user.role != UserRole::Default
                || message.is_pull_request
                || message.number.is_none_or(|n| n == 0)
                || message.comment_id.is_none_or(|id| id <= 0)
                || message.reply_target != crate::forge::ReplyTarget::Conversation
            {
                Some(RepeatRejection::Invalid(
                    "Use --repeat in an issue comment addressed to the default agent.",
                ))
            } else if !bounds.valid() {
                Some(RepeatRejection::Invalid(
                    "Supply --repeat once, without a value.",
                ))
            } else if self.inner.admissions.lock().unwrap().issue_running(&key) {
                Some(RepeatRejection::Busy)
            } else {
                None
            };
            if let Some(error) = error {
                let rejected = {
                    let accepted = self.inner.accepted.lock().expect("delivery mutex poisoned");
                    if self.inner.already_submitted(
                        &accepted,
                        delivery.as_deref(),
                        auto_key.as_deref(),
                    )? {
                        return Ok(None);
                    }
                    self.inner.auto.remember(receipt)?
                };
                if rejected {
                    self.inner
                        .report_repeat_rejection(&message, user_id.as_deref(), error)
                        .await;
                }
                return Ok(None);
            }
        }
        let after = bounds.after;
        let invalid_after = bounds.invalid_after;
        let mut navigator_follow_up = false;
        if user.role == UserRole::Navigator
            && let Some(delivery) = &delivery
        {
            id = Navigation::sequence_id(&user.id, delivery);
            if !bounds.valid() {
                if self.inner.sessions.reject_navigation(id)? {
                    let error = if bounds.follow_up {
                        "Supply --follow-up once, without a value, round bounds or --after. No job started."
                    } else {
                        "Invalid Navigator bounds. Supply each of --min_round and --max_round at most once, as positive integers up to 4294967295, with minimum <= maximum."
                    };
                    self.inner.reply(&message, error, user_id.as_deref()).await;
                }
                return Ok(None);
            }
            // Decide before creating a cursor, which would move the prompt to
            // a fresh research issue. Only prior prompts on the goal itself
            // count here. Scheduling options explicitly start new research.
            navigator_follow_up = bounds.follow_up
                || (bounds.allows_discussion()
                    && (message.comment_id.is_some() || message.review_id.is_some())
                    && self
                        .inner
                        .sessions
                        .follows_prompt(&message, user_id.as_deref(), id)?);
            if !navigator_follow_up {
                navigator = Some(Box::new(Navigation::new(id, message.clone(), bounds)));
            }
        }
        let mut job = Job {
            repeat,
            after,
            navigator,
            navigator_follow_up,
            auto_key,
            recovered_effort: None,
            configured_model_agent: Some(configured_agent),
            model_agent: Some(
                override_agent
                    .clone()
                    .or_else(|| user.agent.clone())
                    .unwrap_or_else(|| self.inner.agents.default_name()),
            ),
            id,
            message,
            mention,
            agent: agent_name.to_owned(),
            user_id,
            created_at: Utc::now(),
            status_comment: None,
            waiting,
        };

        // Keep the cycle check and publication of the job atomic with
        // respect to other --after admissions, including concurrent webhooks.
        let sequential_guard = if invalid_after || after.is_some() {
            let guard = self.inner.reconciliation.lock().await;
            if !self.inner.admit_after(&job, invalid_after).await? {
                return Ok(None);
            }
            Some(guard)
        } else {
            None
        };
        // Read the goal before taking admission locks. A concurrent local
        // selection takes precedence when we commit the discussion below.
        let history = self.inner.discussion_selection(&job, &user).await?;
        let saved = 'admit: {
            // Release the slot on rejection before reacquiring reconciliation.
            // Another --after admission may hold that lock while waiting for a slot.
            let permit = self
                .inner
                .tx
                .clone()
                .reserve_owned()
                .await
                .map_err(|_| BotError::Other(anyhow::anyhow!("job queue is closed")))?;
            let _cleanup = self.inner.workspace_cleanup.lock().await;
            let mut accepted = self.inner.accepted.lock().expect("delivery mutex poisoned");
            if self.inner.already_submitted(
                &accepted,
                delivery.as_deref(),
                job.auto_key.as_deref(),
            )? || (user.role == UserRole::Navigator
                && self.inner.sessions.navigation_exists(id)?)
            {
                return Ok(None);
            }
            // Serialize the check and durable acceptance with other deliveries.
            // No reservation survives cancellation while awaiting queue space.
            let message = &job.message;
            let description = delivery.is_some()
                && message.event == "issues"
                && message.comment_id.is_none()
                && message.review_id.is_none();
            if description
                && self
                    .inner
                    .auto
                    .cancelled_description(message, &message.body)?
            {
                return Ok(None);
            }
            let mut admissions = self.inner.admissions.lock().unwrap();
            // Serialize the running check with worker startup. Never publish
            // the request or change launch preferences on rejection.
            if let Some(receipt) = &repeat_receipt {
                if self.inner.auto.is_seen(receipt)? {
                    return Ok(None);
                }
                if admissions.issue_running(&key) {
                    self.inner.auto.remember(receipt)?;
                    break 'admit Ok(Some(RepeatRejection::Busy));
                }
            }
            // Recovery sorts by this timestamp, so stamp under the same lock.
            job.created_at = Utc::now();
            // History only seeds a fresh conversation. Check under the
            // admission lock so a newer explicit choice always wins.
            if user.role == UserRole::Navigator
                && (job.message.event == issues::UPDATE || history.is_some())
            {
                let existing = self
                    .inner
                    .sessions
                    .try_conversation_selection(&job.message, job.user_id.as_deref())?;
                if existing.is_some() && job.message.event == issues::UPDATE {
                    job.mention.agent = None;
                    job.mention.model = None;
                } else if existing.is_none()
                    && let Some(history) = history
                {
                    history.seed_discussion(&mut job);
                }
            }
            if after.is_some()
                && matches!(
                    user.role,
                    UserRole::Planner | UserRole::Orchestrator | UserRole::Navigator
                )
                && let Some(key) = &mut job.auto_key
            {
                *key = queue_only_receipt(key);
            }
            let superseded = admissions
                .rechecks
                .get(&key)
                .filter(|r| !r.superseded)
                .map(|r| r.id);
            let saved = self
                .inner
                .sessions
                .accept_job(&mut job, superseded, |name, level| {
                    let agent = self.inner.agents.get(name)?;
                    Ok(level.and_then(|level| agent.effort_confirmation(level)))
                });
            if saved.is_ok() {
                // Replace a held checkpoint at durable acceptance, before the
                // forge acknowledgement can block. Its queue slot transfers
                // to this update even if the recovery producer is still busy.
                if let Some(check) = admissions.rechecks.get_mut(&key)
                    && !check.superseded
                {
                    check.superseded = true;
                    let superseded = check.id;
                    admissions.waiting.remove(&superseded);
                }
                admissions.admit(&job);
                admissions.permits.insert(job.id, permit);
                if let Some(delivery) = delivery {
                    accepted.insert(&delivery);
                }
            }
            saved.map(|()| None)
        };
        drop(sequential_guard);
        if let Ok(Some(error)) = saved {
            self.inner
                .report_repeat_rejection(&job.message, job.user_id.as_deref(), error)
                .await;
            return Ok(None);
        }
        if let Err(error) = saved {
            if let BotError::UnknownAgent(name) = &error {
                self.inner
                    .reply(
                        &job.message,
                        &unknown_agent_message(name, &self.inner.agents.names()),
                        job.user_id.as_deref(),
                    )
                    .await;
            }
            return Err(error);
        }

        // Acknowledge as soon as the job is accepted. When the forge can edit
        // the comment, remember its id so each fallback notice can be appended
        // to the same comment (issue #77). Otherwise the worker buffers the
        // notices and posts them together.
        let id = job.id;
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if job.navigator.is_none() {
                inner.acknowledge(&mut job).await;
            }
            {
                let mut admissions = inner.admissions.lock().unwrap();
                if let Some(permit) = admissions.permits.remove(&id) {
                    if job.status_comment.is_some() && let Err(error) = inner.sessions.save_job(&job) {
                        tracing::warn!(%error, job = %id, "could not persist acknowledgement id");
                    }
                    tracing::info!(job = %id, agent = %job.agent, repo = %job.message.repository, "job queued");
                    permit.send(job);
                    return;
                }
            }
            // The queue released the permit during acknowledgement. Only this
            // task knows whether to edit the late reply or post a new notice.
            if job.navigator.is_none() {
                inner.update_ack(&job, QUEUE_TERMINATED).await;
            }
        })
        .await
        .map_err(|error| BotError::Other(error.into()))?;
        Ok(Some(id))
    }

    /// Access to the policy (used by tests and the HTTP layer).
    pub fn policy(&self) -> &Policy {
        &self.inner.policy
    }

    /// Executor shared by runs and read-only model discovery.
    pub fn executor(&self) -> &Executor {
        &self.inner.executor
    }

    /// The resolved user identities.
    pub fn identities(&self) -> &Identities {
        &self.inner.identities
    }

    /// The in-memory log of human notifications served by `/notifications`.
    pub fn notifier(&self) -> &Notifier {
        &self.inner.notifier
    }

    pub fn push(&self) -> Option<&Arc<crate::web_push::PushService>> {
        self.inner.push.as_ref()
    }

    /// Best-effort desktop pet alerts, when `[pet] url` is configured.
    pub fn pet(&self) -> Option<&Arc<PetService>> {
        self.inner.pet.as_ref()
    }

    /// Record a web-page notification for every configured human an agent
    /// comment mentions.
    ///
    /// Both the webhook receiver and the poller call this before their own
    /// ignore rules, so an agent's request reaches `/notifications` even when
    /// the comment is skipped for routing, and a comment seen by both
    /// ingesters is recorded once. Only comments authored by a configured
    /// agent user can notify, so a human mentioning another human does not.
    pub fn record_human_notifications(&self, message: &ForgeMessage) {
        let identities = &self.inner.identities;
        let Some(author) = identities.by_login(&message.author) else {
            return;
        };
        if !author.is_agent() {
            return;
        }
        let mentions = identities.human_mentions(&message.body);
        let base = delivery_key(message);
        for human in mentions {
            if human.login.eq_ignore_ascii_case(&message.author) {
                continue;
            }
            let key = format!("{base}:{}", human.login.to_ascii_lowercase());
            if self
                .inner
                .notified
                .lock()
                .expect("dedupe mutex poisoned")
                .insert(&key)
            {
                continue;
            }
            let id = self.inner.notifier.record(
                &human.login,
                &message.author,
                &message.repository,
                message.location.as_str(),
                &message.body,
            );
            if let Some(id) = id
                && let Some(notification) = self
                    .inner
                    .notifier
                    .since(&human.login, id - 1, None)
                    .into_iter()
                    .find(|n| n.id == id)
            {
                if let Some(push) = &self.inner.push {
                    push.enqueue(notification.clone());
                }
                if let Some(pet) = &self.inner.pet {
                    pet.enqueue_human(&notification);
                }
            }
            tracing::info!(
                notification = ?id,
                recipient = %human.login,
                author = %message.author,
                "recorded human notification"
            );
        }
    }

    /// Check the command syntax before a polled PR's conversation is known.
    /// Only route the request after resolving the PR's issue link.
    pub(crate) fn has_agent_request(&self, body: &str) -> bool {
        matches!(self.inner.parse_recipient(body), Ok(Some(_)))
    }

    /// Resolve the mention and adapter for a message.
    ///
    /// A configured user is addressed by its derived login; the adapter
    /// precedence is `--agent` → conversation selection → admin/user defaults.
    ///
    /// Returns `Ok(None)` when the message does not address a configured user.
    /// A comment that addresses more than one configured user is rejected
    /// rather than routed arbitrarily.
    pub fn route(&self, message: &ForgeMessage) -> Result<Option<(Mention, String)>> {
        let Some((recipient, mention, _)) = self.inner.parse_recipient(&message.body)? else {
            return Ok(None);
        };
        let agent = if let Some(name) = mention.agent.as_ref().filter(|name| !name.is_empty()) {
            name.clone()
        } else if let Some(selection) = self
            .inner
            .sessions
            .try_conversation_selection(message, Some(&recipient.id))?
        {
            selection.agent
        } else {
            self.inner.initial_agent(&message.repository, recipient)?
        };
        Ok(Some((mention, agent)))
    }

    /// The agent selected for mentions without an explicit adapter name.
    pub fn default_agent_name(&self) -> String {
        self.inner.agents.default_name()
    }

    /// Adapter to use for a signed forge event that has no user mention.
    ///
    /// A legacy automatic trigger without a mention continues the
    /// conversation the thread already started, so it reuses the adapter that
    /// most recently ran for that conversation instead of jumping back to the
    /// registry default. The registry default is used for a thread with no
    /// history and when the remembered adapter is no longer registered, so a
    /// removed/renamed adapter cannot leave an automatic trigger unroutable.
    pub fn auto_trigger_agent(&self, message: &ForgeMessage) -> String {
        let user = self.inner.recipient_for(message);
        let key = SessionStore::key(message, Some(&user.id));
        self.inner
            .sessions
            .get(&key)
            .map(|session| session.agent)
            .filter(|agent| self.inner.agents.get(agent).is_ok())
            .unwrap_or_else(|| self.inner.agents.default_name().to_owned())
    }

    /// Local activity only. Public status views also verify issue mentions
    /// asynchronously via `status_threads`.
    pub fn threads(&self) -> Result<Vec<ThreadStatus>> {
        Ok(self.thread_snapshot(self.inner.sessions.status_snapshot(false, None)?, false))
    }

    /// Status includes persisted work even when recovery is disabled. Admin
    /// must offer actions and counts only for jobs this process can stop.
    pub(crate) fn admin_threads(&self) -> Result<Vec<ThreadStatus>> {
        Ok(self.thread_snapshot(self.inner.sessions.status_snapshot(false, None)?, true))
    }

    fn thread_snapshot(
        &self,
        snapshot: super::store::StatusSnapshot,
        admin: bool,
    ) -> Vec<ThreadStatus> {
        let super::store::StatusSnapshot {
            mut sessions,
            counts,
            mut pending,
            ..
        } = snapshot;
        let mut starting = HashMap::new();
        if admin {
            let admissions = self.inner.admissions.lock().unwrap();
            let active = self.inner.active.lock().unwrap();
            // Only show running sessions that still accept termination.
            let mut running = HashSet::new();
            sessions.retain(|session| {
                if !session.is_running() {
                    return true;
                }
                if let Some(run) = active.get(&session.key)
                    && session
                        .runs
                        .last()
                        .is_some_and(|last| last.job_id == run.job_id)
                {
                    running.insert(run.job_id);
                    return true;
                }
                false
            });
            pending.retain_mut(|job| {
                if running.contains(&job.id) || admissions.waiting.contains_key(&job.id) {
                    return true;
                }
                // Startup can block on forge I/O before sessions.begin.
                // Keep the worker's job for the row even without a session.
                let key = job.session_key();
                if let Some(run) = active.get(&key)
                    && run.job_id == job.id
                    && !job.navigator.as_deref().is_some_and(Navigation::halting)
                {
                    job.after = None;
                    starting.insert(key, (run.started_at, job.agent.clone()));
                    return true;
                }
                false
            });
        }
        // Overlay live readings on the matching run before computing both window shares.
        let running = self
            .inner
            .running
            .lock()
            .expect("running agent mutex poisoned");
        for session in &mut sessions {
            if let Some(entry) = running.get(&session.key)
                && let Some(run) = session.runs.last_mut()
                && run.job_id == entry.job_id
                && run.finished_at.is_none()
            {
                run.model = entry
                    .context
                    .reported_model
                    .lock()
                    .expect("model mutex poisoned")
                    .clone();
                let report = entry.context.context_report();
                run.context_usage = report.usage;
                run.context_compressions = report.compressions;
                run.effort = entry
                    .context
                    .reported_effort
                    .lock()
                    .expect("effort mutex poisoned")
                    .clone();
            }
        }
        drop(running);
        let mut threads = status::snapshot(sessions, pending);
        for thread in &mut threads {
            thread.runs = counts.get(&thread.key).copied().unwrap_or(0);
            if let Some((since, agent)) = starting.remove(&thread.key) {
                thread.state = status::ThreadState::Running;
                thread.running_since = Some(since);
                thread.agent = agent;
                thread.queued -= 1; // The starting job is already owned by the worker.
            }
            if let Some(user_id) = thread.worker.as_deref() {
                if let Some(user) = self.inner.config.users.get(user_id) {
                    thread.worker = Some(self.inner.config.effective_login(user_id, user.role));
                }
            } else {
                thread.worker = self
                    .inner
                    .config
                    .forges
                    .forgejo
                    .as_ref()
                    .and_then(|forgejo| forgejo.bot_username.as_deref())
                    .map(str::trim)
                    .filter(|login| !login.is_empty())
                    .map(str::to_owned);
            }
        }
        // Locations built from the internal API base (auto-triggers) must link
        // to the public web UI when the two differ.
        if let Some(forgejo) = self.inner.config.forges.forgejo.as_ref() {
            let web = forgejo.web_base();
            if web.trim_end_matches('/') != forgejo.base_url.trim_end_matches('/') {
                for thread in &mut threads {
                    thread.location =
                        status::public_location(&thread.location, &forgejo.base_url, web);
                }
            }
        }
        threads
    }

    /// Models paired with the adapter that actually reported them. Thread
    /// snapshots may name a queued adapter while retaining a previous model,
    /// so they cannot supply this association.
    pub fn reported_models(&self) -> Vec<(String, String)> {
        let mut models = self
            .inner
            .sessions
            .reported_models()
            .expect("read reported models");
        let running = self
            .inner
            .running
            .lock()
            .expect("running agent mutex poisoned");
        for entry in running.values() {
            if let Some(model) = entry
                .context
                .reported_model
                .lock()
                .expect("model mutex poisoned")
                .clone()
            {
                models.push((entry.agent.name().to_owned(), model));
            }
        }
        models
    }

    /// Read the persisted run history for one conversation.
    pub fn session(&self, key: &str) -> Option<crate::session::Session> {
        self.inner.sessions.get(key)
    }

    /// Every persisted session, for the token statistics page.
    pub fn sessions(&self) -> Vec<crate::session::Session> {
        self.inner.sessions.list()
    }

    /// Map a stored thread location to the public web URL, as the status page
    /// does, so links keep working when the API and web hosts differ.
    pub fn web_location(&self, location: &str) -> String {
        match self.inner.config.forges.forgejo.as_ref() {
            Some(forgejo) => {
                status::public_location(location, &forgejo.base_url, forgejo.web_base())
            }
            None => location.to_owned(),
        }
    }

    pub fn live_output(&self, job_id: Uuid) -> Option<crate::agent::LiveOutput> {
        self.inner.sessions.live_output(job_id)
    }

    /// Current worker-pool occupancy and queue depth.
    pub fn capacity(&self) -> Capacity {
        Capacity {
            workers: self.inner.config.session.workers.max(1),
            busy: self.inner.busy_workers.load(Ordering::SeqCst),
            queued: self.inner.admissions.lock().unwrap().waiting.len(),
        }
    }

    /// Operator overrides (model, effort) for an agent user, set from `/admin`.
    pub fn user_settings(&self, user_id: &str) -> UserAgentSettings {
        self.inner.sessions.user_settings(user_id)
    }

    /// Check one user's access for saves, or any configured agent user's
    /// access for the shared administration page.
    pub async fn repository_exists(&self, repository: &str, user: Option<&str>) -> Result<bool> {
        if let Some(user) = user {
            return self
                .inner
                .api_for(Some(user))
                .repository_exists(repository)
                .await;
        }
        let mut failure = None;
        for user in self
            .inner
            .identities
            .users()
            .iter()
            .filter(|user| user.is_agent())
        {
            match self
                .inner
                .api_for(Some(&user.id))
                .repository_exists(repository)
                .await
            {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(false),
        }
    }

    pub fn repository_settings(&self, repository: &str, user: &str) -> Option<UserAgentSettings> {
        self.inner.sessions.repository_settings(repository, user)
    }

    pub fn set_repository_settings(
        &self,
        repository: &str,
        user: &str,
        settings: Option<UserAgentSettings>,
    ) -> Result<()> {
        self.inner
            .sessions
            .set_repository_settings(repository, user, settings)
    }

    pub fn clear_repository_settings(&self, repository: &str) -> Result<()> {
        self.inner.sessions.clear_repository_settings(repository)
    }

    pub fn repository_agent(&self, repository: &str, user: &str) -> Option<String> {
        self.inner
            .agent_override(user, self.repository_settings(repository, user).as_ref())
    }

    /// Runtime adapter override for a configured user.
    pub fn user_agent(&self, user_id: &str) -> Option<String> {
        self.inner.user_agent(user_id)
    }

    /// Serialize admin writes with runtime changes so a failed save never
    /// switches the active adapter.
    pub(crate) fn save_admin_settings(
        &self,
        user_id: &str,
        settings: UserAgentSettings,
        agent: Option<&str>,
        persist: bool,
    ) -> Result<()> {
        let mut agents = self
            .inner
            .user_agents
            .lock()
            .expect("user agents mutex poisoned");
        self.inner
            .sessions
            .save_user_settings(user_id, settings, agent.filter(|_| persist))?;
        match agent {
            Some("") => {
                agents.remove(user_id);
            }
            Some(name) => {
                agents.insert(user_id.to_owned(), name.to_owned());
            }
            None => {}
        }
        Ok(())
    }

    /// Set or clear a runtime adapter override. The caller validates the user.
    pub fn set_user_agent(&self, user_id: &str, agent: Option<String>) {
        let mut agents = self
            .inner
            .user_agents
            .lock()
            .expect("user agents mutex poisoned");
        if let Some(agent) = agent {
            agents.insert(user_id.to_owned(), agent);
        } else {
            agents.remove(user_id);
        }
    }

    /// Replace an agent user's overrides. They apply from the next run; runs
    /// already in flight keep the settings they started with.
    pub fn set_user_settings(&self, user_id: &str, mut settings: UserAgentSettings) -> Result<()> {
        if !settings.is_empty() && settings.agent.is_none() {
            let user = self.inner.user_for(Some(user_id))?;
            settings.agent = Some(
                self.user_agent(user_id)
                    .or_else(|| user.agent.clone())
                    .unwrap_or_else(|| self.inner.agents.default_name()),
            );
        }
        self.inner.sessions.set_user_settings(user_id, settings)
    }

    /// Let the scheduler serialize cancellation with launch, steering and
    /// prerequisite checks. A stale queued action must never stop a live run.
    pub async fn terminate_queued(&self, key: &str) -> Result<bool> {
        let (reply, response) = oneshot::channel();
        let closed = || BotError::Other(anyhow::anyhow!("job queue is closed"));
        self.inner
            .cancel_queue
            .send(CancelQueue {
                key: key.into(),
                reply,
            })
            .await
            .map_err(|_| closed())?;
        response.await.map_err(|_| closed())?
    }

    /// Terminate the run in flight for conversation `key`.
    /// The job future is dropped, which kills the agent process and its
    /// cgroup, records the run as failed and tells the thread. Returns `false`
    /// when nothing is running for `key`. Jobs waiting in the queue are not
    /// removed; the scheduler starts the next one once the slot frees.
    pub fn terminate(&self, key: &str) -> bool {
        // Removal and the signal happen under one lock. The send is a
        // nonblocking oneshot, so the lock is never held across a wait, and a
        // completion that takes the lock next sees either an empty entry (the
        // run is already settled) or a delivered signal, never a removed entry
        // whose signal is still in flight.
        let mut active = self.inner.active.lock().expect("active run mutex poisoned");
        match active.remove(key) {
            Some(run) => run.cancel.send(()).is_ok(),
            None => false,
        }
    }
}

/// Whether work for one object key is still running or queued.
///
/// A PR that only gained its issue link after being enqueued still runs under
/// its old object key. Linked work must wait for all of it, including jobs that
/// are queued but not started yet.
fn object_has_work(
    inner: &Inner,
    key: &str,
    running: &HashSet<String>,
    queues: &HashMap<String, VecDeque<Job>>,
) -> bool {
    running.contains(key)
        || queues.get(key).is_some_and(|queue| !queue.is_empty())
        // Includes parked work and slow acknowledgements.
        || inner.admissions.lock().unwrap().waiting.values().any(|k| k == key)
        || inner.sessions.has_active_run(key).unwrap_or_else(|error| {
            tracing::warn!(%error, key, "deferring linked work until activity can be checked");
            true
        })
}

/// Release linked conversations whose old object key just settled.
fn settle_dependencies(
    inner: &Inner,
    settled: &str,
    running: &HashSet<String>,
    queues: &HashMap<String, VecDeque<Job>>,
    ready: &mut VecDeque<String>,
    blocked: &mut HashMap<String, HashSet<String>>,
) {
    // Completion and cancellation both come through here. Forget a late
    // link only after the last job admitted under the PR key has settled.
    if !running.contains(settled) {
        let mut admissions = inner.admissions.lock().unwrap();
        if admissions.pr_links.contains_key(settled)
            && !admissions.waiting.values().any(|key| key == settled)
        {
            admissions.pr_links.remove(settled);
        }
    }
    // The old key may still have queued jobs; wait for all of them.
    if !blocked.values().any(|keys| keys.contains(settled))
        || object_has_work(inner, settled, running, queues)
    {
        return;
    }
    let waiting: Vec<String> = blocked
        .iter()
        .filter(|(_, dependencies)| dependencies.contains(settled))
        .map(|(key, _)| key.clone())
        .collect();
    for key in waiting {
        if let Some(job) = queues.get(&key).and_then(|queue| {
            queue.iter().find(|job| {
                SessionStore::object_key(&job.message, job.user_id.as_deref()) == settled
            })
        }) && let Err(error) = inner
            .sessions
            .reconcile_linked_session(&job.message, job.user_id.as_deref())
        {
            tracing::warn!(%error, key, "failed to reconcile linked session");
            continue;
        }
        let Some(dependencies) = blocked.get_mut(&key) else {
            continue;
        };
        dependencies.remove(settled);
        if !dependencies.is_empty() {
            continue;
        }
        blocked.remove(&key);
        if !running.contains(&key)
            && queues.get(&key).is_some_and(|queue| !queue.is_empty())
            && !ready.contains(&key)
        {
            ready.push_back(key);
        }
    }
}

/// Buffer only acknowledgements that overtook an earlier delivery. Keep
/// draining the bounded channel so other conversations can make progress.
#[derive(Default)]
struct OrderedInbox {
    early: HashMap<Uuid, Job>,
    next: VecDeque<Job>,
}

impl OrderedInbox {
    async fn recv(&mut self, inner: &Inner, rx: &mut mpsc::Receiver<Job>) -> Option<Job> {
        loop {
            let job = match self.next.pop_front() {
                Some(job) => job,
                None => rx.recv().await?,
            };
            let key = job.session_key();
            let mut admissions = inner.admissions.lock().unwrap();
            // A cancelled job may still arrive from a slow acknowledgement
            // or the recovery producer, even after a new request for this key.
            let Some(order) = admissions.order.get_mut(&key) else {
                continue;
            };
            if order.front() != Some(&job.id) {
                if order.contains(&job.id) {
                    self.early.insert(job.id, job);
                }
                continue;
            }
            order.pop_front();
            self.advance(&mut admissions, &key);
            return Some(job);
        }
    }

    fn advance(&mut self, admissions: &mut Admissions, key: &str) {
        if let Some(id) = admissions.order[key].front() {
            self.next.extend(self.early.remove(id));
        } else {
            admissions.order.remove(key);
        }
    }

    /// Cancel only jobs owned by this scheduler. A pending row alone may
    /// belong to a completed run, a disabled recovery or a Navigator cleanup.
    fn cancel(
        &mut self,
        inner: &Arc<Inner>,
        key: &str,
        queues: &mut HashMap<String, VecDeque<Job>>,
        parked: &mut HashMap<String, Vec<Job>>,
    ) -> Result<bool> {
        let mut admissions = inner.admissions.lock().unwrap();
        let mut cancelled = HashSet::new();
        if let Some(check) = admissions.rechecks.get(key)
            && check.superseded
        {
            // Its file and queue slot were already transferred to the update.
            cancelled.insert(check.id);
        }

        // Only scan disk for accepted jobs still awaiting acknowledgement or
        // channel delivery. The scheduler already owns all other waiting jobs.
        let mut incoming = Vec::new();
        if let Some(order) = admissions.order.get(key) {
            let mut ids: HashSet<_> = order.iter().copied().collect();
            ids.retain(|id| !cancelled.contains(id));
            for job in inner.sessions.pending_jobs()? {
                if ids.remove(&job.id) {
                    incoming.push(job);
                }
            }
            if !ids.is_empty() {
                return Err(BotError::Other(anyhow::anyhow!(
                    "missing persisted queued job"
                )));
            }
        }
        let waiting = queues
            .get(key)
            .into_iter()
            .flatten()
            .chain(
                parked
                    .values()
                    .flatten()
                    .filter(|job| job.session_key() == key),
            )
            .chain(&incoming);
        // Only discard jobs whose cancellation is durable. A failed removal
        // stays runnable and the operator can retry it.
        let mut error = None;
        for job in waiting {
            if !admissions.waiting.contains_key(&job.id) {
                continue;
            }
            match inner.cancel_waiting(job, admissions.permits.contains_key(&job.id)) {
                Ok(()) => {
                    cancelled.insert(job.id);
                    admissions.waiting.remove(&job.id);
                    admissions.permits.remove(&job.id);
                }
                Err(err) => error = Some(err),
            }
        }
        if admissions
            .rechecks
            .get(key)
            .is_some_and(|check| cancelled.contains(&check.id))
        {
            admissions.rechecks.remove(key);
        }
        if let Some(order) = admissions.order.get_mut(key) {
            order.retain(|id| !cancelled.contains(id));
            self.early.retain(|id, _| !cancelled.contains(id));
            self.next.retain(|job| !cancelled.contains(&job.id));
            self.advance(&mut admissions, key);
        }
        if let Some(queue) = queues.get_mut(key) {
            queue.retain(|job| !cancelled.contains(&job.id));
            if queue.is_empty() {
                queues.remove(key);
            }
        }
        parked.retain(|_, jobs| {
            jobs.retain(|job| !cancelled.contains(&job.id));
            !jobs.is_empty()
        });
        error.map_or(Ok(!cancelled.is_empty()), Err)
    }
}

/// Receive jobs and run them with bounded concurrency.
///
/// Jobs are scheduled per conversation: at most one run per session key, and
/// up to `[session] workers` distinct conversations at a time. A slot is held
/// for the whole job (workspace preparation, agent run and reply). Because a
/// conversation runs at most one agent at a time, that same limit is the
/// global cap on how many agent processes may be in flight, so a burst of
/// mentions can never start more agents than `workers` even across adapters.
async fn scheduler_loop(
    inner: Arc<Inner>,
    mut rx: mpsc::Receiver<Job>,
    done_tx: mpsc::UnboundedSender<Completion>,
    mut done_rx: mpsc::UnboundedReceiver<Completion>,
    mut wake_rx: mpsc::UnboundedReceiver<String>,
    mut cancel_rx: mpsc::Receiver<CancelQueue>,
) {
    let mut inbox = OrderedInbox::default();
    // A parked delivery still owns its queue entry and receipt, but no worker
    // or place at the head of an otherwise runnable conversation.
    let mut parked: HashMap<String, Vec<Job>> = HashMap::new();
    let mut probes = tokio::task::JoinSet::new();
    let mut probing = HashMap::new();
    let concurrency = inner.config.session.workers.max(1);
    tracing::info!(concurrency, "agent worker pool started");

    // Sessions with a run in flight.
    let mut running: HashSet<String> = HashSet::new();
    // Follow-up jobs waiting for their conversation to become free.
    let mut queues: HashMap<String, VecDeque<Job>> = HashMap::new();
    // Conversations with queued work that are not running, in arrival order.
    let mut ready: VecDeque<String> = VecDeque::new();
    // Canonical conversation -> old PR object keys that must settle first.
    // A PR can gain its issue link while its pre-link run is still active. The
    // linked job's key is already canonical, so remember the dependency until
    // every job under the old key has finished.
    let mut blocked: HashMap<String, HashSet<String>> = HashMap::new();

    // A failed start stays at the front of its conversation. The retry
    // timer makes it eligible again without reserving a worker.
    let mut retry_at = HashMap::new();

    // Keep the same sampling future alive across incoming jobs and completions.
    // No checkout or worker is needed to wait out a hold.
    let mut check = Box::pin(inner.pressure.wait());
    let mut checking = false;
    let mut retry = tokio::time::interval(Duration::from_millis(100));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = &mut check, if checking => {
                checking = false;
                check.set(inner.pressure.wait());
                // A follow-up can also call an agent. Only offer queued heads
                // to runs that were live before this batch started.
                let steer: Vec<_> = queues.keys()
                    .filter(|key| running.contains(*key) && !blocked.contains_key(*key))
                    .cloned().collect();
                while running.len() < concurrency {
                    let Some(position) = ready.iter().position(|key| !running.contains(key)
                        && !blocked.contains_key(key)
                        && retry_at.get(key).is_none_or(|until| *until <= tokio::time::Instant::now())) else {
                        break;
                    };
                    let key = ready.remove(position).expect("ready key");
                    let Some(queue) = queues.get_mut(&key) else { continue };
                    if probing.contains_key(&key) {
                        continue;
                    }
                    // Serialize launch with acceptance. If the update is still
                    // awaiting acknowledgement, it will make this key ready
                    // again when it arrives through the ordered inbox.
                    let mut admissions = inner.admissions.lock().unwrap();
                    if let Some(check) = admissions.rechecks.remove(&key)
                        && check.superseded
                        && queue.front().is_some_and(|job| job.id == check.id)
                    {
                        queue.pop_front();
                    }
                    if let Some(job) = queue.front() && let Some(after) = job.after {
                        // Leave the head in place to serialize this conversation,
                        // but keep draining unrelated work during forge reads.
                        let job = job.clone();
                        let inner = inner.clone();
                        let holds = inner.pressure.holds();
                        let probe_key = key.clone();
                        let probe = probes.spawn(async move {
                            let result = inner.after_ready(&job, after, false).await;
                            // A slow forge can outlive a clear sample. Refresh
                            // load without repeating successful reads unless
                            // the host actually held dispatch in the meantime.
                            if matches!(result, Ok(true)) && !inner.pressure.recently_clear() {
                                inner.pressure.wait().await;
                            }
                            (key, result, holds)
                        });
                        probing.insert(probe_key, probe);
                        continue;
                    }
                    let job = queue.pop_front();
                    if queue.is_empty() {
                        queues.remove(&key);
                    }
                    let Some(job) = job else { continue };
                    running.insert(key.clone());
                    let retrying = retry_at.contains_key(&key);
                    spawn_job(&inner, &mut admissions, job, key, &done_tx, retrying);
                }
                for key in steer {
                    if !inner.pressure.recently_clear() {
                        break;
                    }
                    let queue = queues.get_mut(&key).expect("queue exists");
                    if let Some(job) = queue.front() && inner.try_merge_follow_up(job).await {
                        queue.pop_front();
                    }
                    if queue.is_empty() {
                        queues.remove(&key);
                    }
                }
                continue;
            }
            // A queued head can join a live turn once its adapter is ready.
            _ = retry.tick(), if !checking && !queues.is_empty() => {
                // A failed activity read or reconciliation has no worker
                // completion to wake it once storage recovers.
                let dependencies: HashSet<_> = blocked.values().flatten().cloned().collect();
                for old in dependencies {
                    settle_dependencies(&inner, &old, &running, &queues, &mut ready, &mut blocked);
                }
            }
            incoming = inbox.recv(&inner, &mut rx) => {
                let Some(job) = incoming else { break };
                let key = job.session_key();
                // Register the old PR dependency before deciding whether this
                // job can steer or start. The issue may already have a run, in
                // which case its queue would otherwise bypass the old PR work.
                let old_key = SessionStore::object_key(&job.message, job.user_id.as_deref());
                if old_key != key && object_has_work(&inner, &old_key, &running, &queues) {
                    blocked.entry(key.clone()).or_default().insert(old_key);
                }
                let queue = queues.entry(key.clone()).or_default();
                if !running.contains(&key) && !blocked.contains_key(&key) && queue.is_empty() {
                    ready.push_back(key);
                }
                queue.push_back(job);
            }
            Some(CancelQueue { key, reply }) = cancel_rx.recv() => {
                // The worker retains the key while posting a committed result.
                // Only an active run makes the queued action stale.
                if inner.active.lock().expect("active run mutex poisoned").contains_key(&key) {
                    let _ = reply.send(Ok(false));
                    continue;
                }
                let head = queues.get(&key).and_then(|q| q.front()).map(|job| job.id);
                let result = inbox.cancel(&inner, &key, &mut queues, &mut parked);
                if head != queues.get(&key).and_then(|q| q.front()).map(|job| job.id) {
                    retry_at.remove(&key);
                    if let Some(probe) = probing.remove(&key) {
                        probe.abort();
                    }
                    ready.retain(|k| k != &key);
                    if !queues.contains_key(&key) {
                        blocked.remove(&key);
                    } else if !running.contains(&key) {
                        ready.push_back(key.clone());
                    }
                }
                if matches!(result, Ok(true)) {
                    settle_dependencies(&inner, &key, &running, &queues, &mut ready, &mut blocked);
                }
                let _ = reply.send(result);
            }
            Some(probe) = probes.join_next_with_id() => {
                if matches!(&probe, Err(error) if error.is_cancelled()) { continue; }
                let (id, (key, result, holds)) = probe.expect("prerequisite check");
                // An aborted probe may already have completed. Never apply its
                // result to a replacement job in the same conversation.
                if probing.get(&key).is_none_or(|probe| probe.id() != id) { continue; }
                probing.remove(&key);
                let queue = queues.get_mut(&key).expect("checking queue");
                if matches!(result, Ok(true)) {
                    // Another job may have taken the last slot during I/O.
                    // A later launch must read the forge again after that hold.
                    if running.len() < concurrency && !blocked.contains_key(&key)
                        && inner.pressure.recently_clear() && inner.pressure.holds() == holds
                    {
                        let job = queue.pop_front().expect("checked job");
                        running.insert(key.clone());
                        spawn_job(&inner, &mut inner.admissions.lock().unwrap(), job, key.clone(), &done_tx, retry_at.contains_key(&key));
                    }
                } else {
                    let job = queue.pop_front().expect("checked job");
                    if let Err(error) = result {
                        tracing::warn!(%error, job=%job.id, "cannot verify sequential request");
                    }
                    parked.entry(job.message.repository.to_lowercase()).or_default().push(job);
                }
                if queue.is_empty() {
                    queues.remove(&key);
                } else if !running.contains(&key) && !ready.contains(&key) {
                    ready.push_back(key);
                }
            }
            // Don't consume a close while its earlier read can still park
            // the corresponding request. Every event rechecks live state.
            Some(repo) = wake_rx.recv(), if probes.is_empty() => {
                for job in parked.remove(&repo).unwrap_or_default() {
                    let key = job.session_key();
                    let queue = queues.entry(key.clone()).or_default();
                    if queue.is_empty() && !running.contains(&key) && !blocked.contains_key(&key) {
                        ready.push_back(key);
                    }
                    queue.push_back(job);
                }
            }
            Some(Completion {key, retry}) = done_rx.recv() => {
                running.remove(&key);
                if let Some(job) = retry {
                    // Restore ownership before considering any old-PR dependents
                    // or later arrivals. Normal queue cancellation still applies.
                    inner.admissions.lock().unwrap().waiting.insert(job.id, key.clone());
                    let until = tokio::time::Instant::now() + Duration::from_secs(1);
                    if retry_at.insert(key.clone(), until).is_none() && !job.is_idle_reminder() {
                        let inner = inner.clone();
                        let job = job.clone();
                        tokio::spawn(async move {
                            inner.reply(&job.message, &format!(
                                "⚠ Could not record the start of job {}. No agent ran. The job is queued for automatic retry. Do not resend it.",
                                job.id), job.user_id.as_deref()).await;
                        });
                    }
                    queues.entry(key.clone()).or_default().push_front(*job);
                } else {
                    retry_at.remove(&key);
                }
                // A PR may have been linked while its old key was busy. Only
                // release linked work once every job under that old key has
                // settled, then fold the old history into the issue session.
                settle_dependencies(&inner, &key, &running, &queues, &mut ready, &mut blocked);
                // Jobs that arrived while this conversation ran still need
                // to be dispatched.
                if queues.get(&key).is_some_and(|queue| !queue.is_empty()) {
                    ready.push_back(key);
                }
            }
        }

        checking |= (running.len() < concurrency
            && ready.iter().any(|key| {
                !blocked.contains_key(key)
                    && retry_at
                        .get(key)
                        .is_none_or(|until| *until <= tokio::time::Instant::now())
            }))
            || queues
                .keys()
                .any(|key| running.contains(key) && !blocked.contains_key(key));
    }
}

const SESSION_EVICTION_INTERVAL: Duration = Duration::from_secs(300);
const WORKSPACE_EVICTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Evict every idle thread older than the configured retention window.
fn evict_stale_sessions(inner: &Arc<Inner>) -> Result<usize> {
    let retention = Duration::from_secs(inner.config.session.retention_secs);
    inner.sessions.evict_stale(retention)
}

fn evict_stale_workspaces(inner: &Inner) -> Result<()> {
    let trash = {
        let _cleanup = inner.workspace_cleanup.blocking_lock();
        let mut protected = HashSet::new();
        for job in inner.sessions.pending_jobs()? {
            // Protect both checkout layouts for persisted work that might
            // have been queued before the switch to account homes.
            for user in [None, job.user_id.as_deref()] {
                protected.insert(inner.workspaces.path_for_run(
                    &job.message,
                    None,
                    user,
                    job.navigator.as_deref().map(Navigation::workspace_round),
                ));
            }
            protected.extend(inner.job_workspace(&job));
        }
        let retention = Duration::from_secs(inner.config.workspace.retention_secs);
        inner.workspaces.retire_stale(retention, &protected)?
    };
    if let Some(trash) = trash {
        trash.purge()?;
    }
    Ok(())
}

fn start_tmp_cleanup(
    config: &Config,
    sweep: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
) {
    if config.executor.direct || config.executor.tmp_retention_secs == 0 {
        return;
    }
    let sweep = Arc::new(sweep);
    tokio::spawn(async move {
        loop {
            let cleanup = sweep.clone();
            match tokio::task::spawn_blocking(move || cleanup()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "shared /tmp cleanup failed"),
                Err(error) => tracing::warn!(%error, "shared /tmp cleanup task failed"),
            }
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        }
    });
}

async fn workspace_eviction_loop(inner: Arc<Inner>) {
    loop {
        let cleanup = inner.clone();
        match tokio::task::spawn_blocking(move || evict_stale_workspaces(&cleanup)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "failed to evict stale workspaces"),
            Err(error) => tracing::warn!(%error, "workspace cleanup task failed"),
        }
        tokio::time::sleep(WORKSPACE_EVICTION_INTERVAL).await;
    }
}

async fn session_eviction_loop(inner: Arc<Inner>) {
    loop {
        tokio::time::sleep(SESSION_EVICTION_INTERVAL).await;
        match evict_stale_sessions(&inner) {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "evicted stale thread status"),
            Err(error) => tracing::warn!(%error, "failed to evict stale thread status"),
        }
    }
}

/// Run one job and report the conversation back to the scheduler when done.
///
/// The job runs until it reaches its outcome or an operator terminates it.
/// Termination drops the job future, so the agent process and its cgroup are
/// stopped by their guards before the run is recorded as terminated. The run
/// stops being cancellable as soon as its outcome is committed (see
/// [`Inner::claim_outcome`]), so a completed run can never be overwritten.
fn spawn_job(
    inner: &Arc<Inner>,
    admissions: &mut Admissions,
    job: Job,
    key: String,
    done_tx: &mpsc::UnboundedSender<Completion>,
    retrying: bool,
) {
    let inner = inner.clone();
    let job_id = job.id;
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let (recheck_parent, recheck) = (job.message.forge == crate::location::ForgeKind::Forgejo
        && inner
            .user_for(job.user_id.as_deref())
            .is_ok_and(|user| user.role == UserRole::Orchestrator))
    .then(oneshot::channel)
    .unzip();
    inner
        .active
        .lock()
        .expect("active run mutex poisoned")
        .insert(
            key.clone(),
            ActiveRun {
                job_id,
                started_at: Utc::now(),
                cancel: cancel_tx,
                recheck_parent,
            },
        );
    // A failed start returns to the waiting set when the scheduler takes
    // ownership again. DoneGuard frees the worker even on a panic.
    admissions.waiting.remove(&job.id);
    admissions.executing.insert(key.clone());
    inner.busy_workers.fetch_add(1, Ordering::SeqCst);
    let done = DoneGuard {
        key: key.clone(),
        retry: None,
        tx: done_tx.clone(),
        busy_workers: inner.clone(),
    };
    tokio::spawn(async move {
        let mut done = done;
        let mut job = job;
        // A dropped sender means the outcome was committed (or the entry was
        // removed), not that the run was terminated: keep running the handler.
        let cancel = async {
            if (&mut cancel_rx).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        // Cancellation drops the handler and its RunningGuard before recording the
        // outcome. Keep the current attempt's readings alive across that drop.
        let mut reported_context = Default::default();
        let finished = tokio::select! {
            () = inner.handle(&mut job, &mut reported_context, retrying, &mut done.retry) => true,
            () = cancel => false,
        };
        // Settle under the lock that `terminate` uses. Removing our entry here
        // means any later termination finds nothing; a signal sent before this
        // point is observed by the `try_recv`, so it cannot be lost.
        let cancelled = {
            let mut active = inner.active.lock().expect("active run mutex poisoned");
            if active.get(&key).is_some_and(|run| run.job_id == job_id) {
                active.remove(&key);
            }
            !finished || cancel_rx.try_recv().is_ok()
        };
        if cancelled {
            done.retry = None;
            let report = *reported_context.lock().expect("context mutex poisoned");
            inner.terminated(&job, report).await;
        }
        inner.check_thread_tmp(key.clone());
        if let Some(mut recheck) = recheck
            && let Ok(parent) = recheck.try_recv()
        {
            let _guard = inner.reconciliation.lock().await;
            let dispatcher = Dispatcher {
                inner: inner.clone(),
            };
            if let Err(error) = dispatcher.resume_parent(parent, None).await {
                tracing::warn!(%error, key, "deferred parent reconciliation pending");
            }
        }
    });
}

struct Completion {
    key: String,
    retry: Option<Box<Job>>,
}

/// Releases a conversation back to the scheduler even if its job panics, so a
/// panicking run cannot permanently occupy a worker slot.
struct DoneGuard {
    key: String,
    retry: Option<Box<Job>>,
    tx: mpsc::UnboundedSender<Completion>,
    /// Frees this job's worker slot as soon as the job ends, without waiting
    /// for the scheduler to process `tx`.
    busy_workers: Arc<Inner>,
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.busy_workers.settle_idle(&self.key);
        self.busy_workers
            .busy_workers
            .fetch_sub(1, Ordering::SeqCst);
        let _ = self.tx.send(Completion {
            key: std::mem::take(&mut self.key),
            retry: self.retry.take(),
        });
    }
}

impl Inner {
    fn user_agent(&self, user_id: &str) -> Option<String> {
        self.user_agents
            .lock()
            .expect("user agents mutex poisoned")
            .get(user_id)
            .cloned()
    }

    fn agent_override(&self, user: &str, settings: Option<&UserAgentSettings>) -> Option<String> {
        settings
            .and_then(|s| s.agent.clone())
            .or_else(|| self.user_agent(user))
    }

    fn initial_agent(
        &self,
        repository: &str,
        user: &crate::identity::UserRuntime,
    ) -> Result<String> {
        let settings = self
            .sessions
            .try_repository_settings(repository, &user.id)?;
        Ok(self
            .agent_override(&user.id, settings.as_ref())
            .or_else(|| user.agent.clone())
            .unwrap_or_else(|| self.agents.default_name()))
    }

    /// New plans and live deliveries require the same leading command.
    /// Existing handoffs are checked separately during reconciliation.
    fn parse_recipient(
        &self,
        body: &str,
    ) -> Result<Option<(&crate::identity::UserRuntime, Mention, RequestOptions)>> {
        let matches = self.identities.matching_user_mentions(body);
        let (recipient, range) = match matches.as_slice() {
            [] => return Ok(None),
            [(user, range)] => (*user, range.clone()),
            many => {
                let logins: Vec<&str> = many.iter().map(|(user, _)| user.login.as_str()).collect();
                return Err(BotError::Unauthorized(format!(
                    "comment addresses multiple agent users: {}",
                    logins.join(", ")
                )));
            }
        };
        let mut options = RequestOptions::default();
        let Some(mention) = parse_options(
            body,
            range,
            recipient.role == UserRole::Navigator,
            &mut options,
        ) else {
            return Ok(None);
        };
        Ok(Some((recipient, mention, options)))
    }

    /// Match the caller for prompt routing. Authorization is checked separately
    /// at submission. Automatic events use a synthetic author.
    fn requester_role(&self, message: &ForgeMessage) -> Option<crate::config::UserRole> {
        if is_auto_trigger(message) {
            return None;
        }
        self.identities
            .by_login(&message.author)
            .map(|user| user.role)
    }

    async fn acknowledge(&self, job: &mut Job) {
        if !self.config.reply.ack {
            return;
        }
        let ack = if let Some(after) = job.after {
            format!(
                "🤖 Queued after issue #{after}. Waiting for verified prerequisites and a worker."
            )
        } else if let Some(origin) = auto_trigger_origin(&job.message) {
            format!("🤖 Waiting for host capacity and a worker — triggered by {origin}.")
        } else if job.waiting {
            WAITING_ACK.to_owned()
        } else {
            "🤖 Waiting for host capacity and a worker.".to_owned()
        };
        job.waiting = true;
        job.status_comment = self
            .reply_tracked(&job.message, &ack, job.user_id.as_deref())
            .await;
    }

    /// API client for `user_id`. Callers that must not fall back resolve the
    /// user first; `user_apis` is populated for every configured user.
    fn api_for(&self, user_id: Option<&str>) -> &Arc<dyn ForgeApi> {
        user_id
            .and_then(|id| self.user_apis.get(id))
            .unwrap_or(&self.api)
    }

    /// User a message is addressed to, or the default user for an automatic
    /// trigger without a mention.
    fn recipient_for(&self, message: &ForgeMessage) -> Arc<crate::identity::UserRuntime> {
        self.identities
            .recipient(&message.body)
            .ok()
            .cloned()
            .unwrap_or_else(|| self.identities.default_user().clone())
    }

    /// Resolve a persisted job's user, refusing to substitute another account
    /// when the configuration changed or the job predates per-user identity.
    fn user_for(&self, user_id: Option<&str>) -> Result<Arc<crate::identity::UserRuntime>> {
        let id = user_id.ok_or_else(|| {
            BotError::Config(
                "job has no user id; forge-bot no longer supports a single implicit account".into(),
            )
        })?;
        self.identities.get(id).cloned().ok_or_else(|| {
            BotError::Config(format!(
                "job references unknown user `{id}`; refusing to run it as another account"
            ))
        })
    }

    fn job_user(&self, job: &Job) -> Result<Arc<crate::identity::UserRuntime>> {
        let user = self.user_for(job.user_id.as_deref())?;
        if job.repeat && user.role != UserRole::Default {
            return Err(BotError::Config("Repeat task role changed".into()));
        }
        if job.navigator_follow_up && user.role != UserRole::Navigator {
            return Err(BotError::Config("Navigator discussion role changed".into()));
        }
        Ok(user)
    }

    fn job_workspace(&self, job: &Job) -> Option<PathBuf> {
        let user = self.identities.get(job.user_id.as_deref()?)?;
        Some(self.workspaces.path_for_run(
            &job.message,
            Some(&user.host_user),
            job.user_id.as_deref(),
            job.navigator.as_deref().map(Navigation::workspace_round),
        ))
    }

    /// Whether `key` already has a run in flight or a mention waiting in the
    /// queue. `submit` uses this to acknowledge a queued mention honestly
    /// instead of claiming the agent is already running.
    fn thread_is_busy(&self, key: &str) -> bool {
        self.sessions
            .busy(key, self.config.session.workers.max(1))
            .unwrap_or(true)
    }

    /// Resolve adapter-owned admin/configuration defaults for this job.
    fn run_settings(
        &self,
        job: &Job,
        user: &crate::identity::UserRuntime,
    ) -> Result<UserAgentSettings> {
        let agent = job
            .model_agent
            .clone()
            .or_else(|| user.agent.clone())
            .unwrap_or_else(|| self.agents.configured_default_name().to_owned());
        let configured = job.configured_model_agent.as_ref().unwrap_or(&agent);
        let overrides = match job.user_id.as_deref() {
            Some(id) => self.sessions.run_settings(&job.message.repository, id)?,
            None => UserAgentSettings::default(),
        };
        let overrides = if overrides.agent.as_ref() == Some(&agent) {
            overrides
        } else {
            UserAgentSettings::default()
        };
        Ok(UserAgentSettings {
            model: overrides.model.or_else(|| {
                (configured == &agent)
                    .then(|| user.agent_model.clone())
                    .flatten()
            }),
            agent: Some(agent),
            ..overrides
        })
    }

    /// Effective model, effort and fast mode for launching `name`.
    ///
    /// Explicit values belong to the requested adapter. Admin settings belong
    /// to `settings.agent`, and recovered history belongs to the conversation's
    /// adapter. Steering uses the same calculation so a follow-up joins the
    /// run only when its launch settings match.
    fn launch_settings(
        &self,
        job: &Job,
        settings: &UserAgentSettings,
        name: &str,
        offset: i8,
    ) -> (Option<String>, Option<String>, bool) {
        let owns_admin_settings = settings.agent.as_deref() == Some(name);
        let model = job.mention.model.clone().or_else(|| {
            owns_admin_settings
                .then(|| settings.model.clone())
                .flatten()
        });
        let effort = job
            .mention
            .effort
            .clone()
            .or_else(|| {
                owns_admin_settings
                    .then(|| settings.effort.clone())
                    .flatten()
            })
            .or_else(|| {
                (job.agent == name)
                    .then(|| job.recovered_effort.clone())
                    .flatten()
            });
        let effort = if offset != 0
            && self.agents.get(name).is_ok_and(|agent| {
                agent.supports_effort()
                    && agent.effort_offset_owner() == EffortOffsetOwner::Scheduler
            }) {
            effort.map(|level| crate::agent::shifted_effort(name, level, offset))
        } else {
            effort
        };
        (model, effort, owns_admin_settings && settings.fast_mode)
    }

    /// Try to deliver `job` into the run already in flight for its
    /// conversation.
    ///
    /// Returns `true` when the message was merged, so the caller must not
    /// queue the job. An adapter with no live process
    /// returns `None`, keeping the existing "queue the next turn" behaviour.
    async fn try_merge_follow_up(&self, job: &Job) -> bool {
        self.merge_follow_up(job).await.unwrap_or_else(|error| {
            tracing::warn!(%error, job=%job.id, "deferring live follow-up");
            false
        })
    }

    async fn merge_follow_up(&self, job: &Job) -> Result<bool> {
        if job.repeat
            || job.after.is_some()
            || job.navigator.is_some()
            || job.message.event == issues::UPDATE
            || job.is_assignment()
            || job.is_idle_reminder()
        {
            return Ok(false);
        }
        // Steering an existing turn cannot change its launch settings.
        if job.mention.model.is_some() || job.mention.effort.is_some() {
            return Ok(false);
        }
        let key = job.session_key();
        let running = self
            .running
            .lock()
            .expect("running agent mutex poisoned")
            .get(&key)
            .cloned();
        let Some(RunningAgent {
            job_id,
            name,
            requested_agent,
            agent,
            mut context,
        }) = running
        else {
            return Ok(false);
        };

        // A linked PR in another repository has the same conversation key as
        // its issue, but it needs its own checkout and repository environment.
        // Steering would silently run it in the issue's workspace, so queue it
        // as the next job instead.
        let workspace = self.workspaces.path_for_run(
            &job.message,
            context.host_user.as_deref(),
            job.user_id.as_deref(),
            None,
        );
        if context.dependency_action.is_some()
            || context.navigator.is_some()
            || context.repository != job.message.repository
            || context.workspace != workspace
        {
            return Ok(false);
        }

        if context.explicit_model
            || context.explicit_effort
            || context.ascension != job.mention.ascension.unwrap_or_default()
        {
            return Ok(false);
        }
        let Ok(user) = self.job_user(job) else {
            return Ok(false);
        };
        let settings = self.run_settings(job, &user)?;
        let (model, effort, fast_mode) =
            self.launch_settings(job, &settings, &name, context.effort_offset());
        // A live process cannot adopt another adapter or launch settings.
        // Queue this mention so the next run uses the saved admin choices.
        // An implicit follow-up may join the fallback chosen for the same
        // requested adapter. Explicit adapter choices must still match exactly.
        let same_adapter =
            name == job.agent || (job.mention.agent.is_none() && requested_agent == job.agent);
        if !same_adapter
            || context.model != model
            || context.effort != effort
            || context.fast_mode != fast_mode
        {
            return Ok(false);
        }

        let request = AgentRequest {
            location: job.message.location.clone(),
            message: job.mention.message_or_default().to_owned(),
        };
        // A linked PR and its issue share a session but have different reply routes.
        // Keep the conversation key intact and never reuse another PR's author.
        if !job.message.is_pull_request || context.issue_number != job.message.number {
            context.pull_request_author = None;
        }
        context.is_pull_request = job.message.is_pull_request;
        if context.is_reviewer {
            let first = self.sessions.is_first_pr_review(&key, job.id)?;
            context.first_pr_review = context.is_pull_request && first;
            context.issue_after_pr_review = context.is_issue() && !first;
        }
        context.issue_number = job.message.number;
        context.linked_issue.clone_from(&job.message.linked_issue);
        context.reply_target.clone_from(&job.message.reply_target);
        context.automatic_event = is_auto_trigger(&job.message);
        context.idle_reminder = false;
        context.requester = job.message.author.clone();
        context.requester_role = self.requester_role(&job.message);
        context.follow_up = true;
        let Some(receipt) = agent.follow_up(&request, &context).await? else {
            return Ok(false);
        };
        let prompt = build_follow_up_prompt(&request, &context);
        let tokens = estimate_preset_tokens(&context);
        let saved = self
            .persist_delivery(job, || {
                self.sessions.record_follow_up(
                    &key,
                    job_id,
                    prompt.clone(),
                    tokens,
                    job.id,
                    context.first_pr_review,
                )
            })
            .await;
        // The adapter has accepted this delivery even if we cannot
        // record its prompt. Never fall back to a second dispatch.
        self.admissions.lock().unwrap().waiting.remove(&job.id);
        if !saved {
            return Ok(true);
        }
        tracing::info!(
            job = %job.id,
            agent = %agent.name(),
            key,
            "merged follow-up into the running agent"
        );
        self.ack_merged(job, &receipt.notice).await;
        Ok(true)
    }

    /// Tell the thread that a follow-up was merged into a run already in
    /// flight, rewriting the tracked acknowledgement when the forge supports
    /// editing it.
    async fn ack_merged(&self, job: &Job, notice: &str) {
        if !self.config.reply.ack {
            return;
        }
        self.update_ack(job, &merged_notice(job, notice)).await;
    }

    async fn update_ack(&self, job: &Job, notice: &str) {
        match &job.status_comment {
            Some(id) => {
                let body = format!("forge-bot: {notice}");
                if let Err(error) = self
                    .api_for(job.user_id.as_deref())
                    .update_reply(&job.message, id, &body)
                    .await
                {
                    tracing::warn!(%error, "failed to update the job status");
                }
            }
            None => {
                self.reply(&job.message, notice, job.user_id.as_deref())
                    .await
            }
        }
    }

    async fn handle(
        self: &Arc<Self>,
        job: &mut Job,
        reported_context: &mut Arc<Mutex<ContextReport>>,
        retrying: bool,
        retry: &mut Option<Box<Job>>,
    ) {
        let key = job.session_key();
        let user_id = job.user_id.clone();

        // Resolve the persisted identity before doing any work. A job whose
        // user disappeared from the configuration must not silently run as
        // another account.
        let user = match self.job_user(job) {
            Ok(user) => user,
            Err(error) => {
                tracing::warn!(%error, job=%job.id, "cannot resolve queued identity");
                if self.claim_outcome(job) {
                    let reason = if job.navigator_follow_up {
                        "The original Navigator account is no longer available for this discussion."
                    } else {
                        "The configured bot account could not be resolved."
                    };
                    self.retire_before_start(job, reason).await;
                }
                return;
            }
        };

        if user.role == UserRole::Orchestrator
            && job.message.forge == crate::location::ForgeKind::Forgejo
        {
            // We are registered in active. Drain any reconciliation that
            // already passed its active check before allowing forge writes.
            drop(self.reconciliation.lock().await);
        }

        // An interrupted verifier must revalidate the same closure before
        // dispatch. Completed verifiers recover in a cleanup phase instead.
        let dependency_action = if job.message.event == issues::UPDATE
            && job.navigator.as_deref().is_none_or(Navigation::verifying)
        {
            let current = self.refresh_update(job).await;
            let Ok(Some(action)) = current else {
                if let Err(error) = current {
                    tracing::warn!(%error, job=%job.id, "cannot refresh dependency update");
                }
                if self.claim_outcome(job)
                    && let Err(error) = self.sessions.discard_job(job, Receipt::Release)
                {
                    tracing::warn!(%error,"could not remove obsolete update");
                }
                return;
            };
            Some(action)
        } else {
            None
        };
        // Keep the refreshed receipt and verification cursor available to
        // cancellation even if the handler hands ownership to Navigator.
        let job = job.clone();
        // Sequential handoffs complete this check in the retryable probe.
        // Idle validation checks the original assignment and the peer's
        // parent link together, distinguishing a failed read from a mismatch.
        if job.after.is_none() && !job.is_idle_reminder() && job.needs_assignment_check(&user) {
            match self.assignment_ready(&job, &user).await {
                Ok(true) => {}
                result => {
                    if self.claim_outcome(&job) {
                        if let Err(error) = result {
                            tracing::warn!(%error, job=%job.id, "assignment blocked");
                            self.reply(
                                &job.message,
                                "Cannot verify assignment or dependencies. Check permissions and parent links, assign the ready issue and dispatch again.",
                                user_id.as_deref(),
                            ).await;
                        }
                        if let Err(error) = self.sessions.discard_job(&job, Receipt::Keep) {
                            tracing::warn!(%error,"could not remove obsolete delivery");
                        }
                    }
                    return;
                }
            }
        }
        let original = if job.is_idle_reminder() {
            match self.idle_request(&job, &user).await {
                Ok(Some(request)) => Some(request),
                Err(error) => {
                    tracing::warn!(%error,job=%job.id,"deferring idle follow-up");
                    *retry = Some(Box::new(job));
                    return;
                }
                Ok(None) => {
                    if self.claim_outcome(&job)
                        && let Err(error) = self.sessions.discard_job(&job, Receipt::Keep)
                    {
                        tracing::warn!(%error,"could not retire obsolete reminder");
                    }
                    return;
                }
            }
        } else {
            None
        };
        let requester = original
            .as_ref()
            .filter(|_| user.role == UserRole::Reviewer && job.message.is_pull_request)
            .unwrap_or(&job.message);
        if let Some(nav) = &job.navigator
            && (user.role != UserRole::Navigator || !nav.active())
        {
            if self.claim_outcome(&job) {
                if user.role == UserRole::Navigator {
                    self.drive_navigation(job).await;
                } else {
                    self.retire_before_start(&job, "Navigator identity changed")
                        .await;
                }
            }
            return;
        }
        // The acknowledgement and every fallback notice share one status
        // comment. When `submit` tracked the acknowledgement we edit it in
        // place; otherwise the notices are buffered here and posted once when
        // the calling sequence settles (issue #77). The headline names the
        // agent that actually runs, rewritten as the sequence falls back
        // (issue #80).
        let mut notices: Vec<String> = Vec::new();
        let mut running_agent = job.agent.clone();

        // A queued job acknowledged itself as waiting; now that it is starting,
        // rewrite that same comment to name the agent that runs.
        if job.waiting
            && self.config.reply.ack
            && let Some(id) = &job.status_comment
        {
            self.sync_status(
                &job.message,
                id,
                &running_agent,
                &notices,
                user_id.as_deref(),
            )
            .await;
        }

        let reviewer = user.role == UserRole::Reviewer;
        let start = || {
            let settings = self.run_settings(&job, &user)?;
            let history = self.sessions.begin_dispatch(&job, reviewer)?;
            Ok((settings, history))
        };
        let started = if retrying {
            start()
        } else {
            Self::retry_run_write(&job, start).await
        };
        let (settings, history) = match started {
            Ok(started) => started,
            Err(error) => {
                tracing::warn!(%error, job=%job.id, "deferring failed run start");
                *retry = Some(Box::new(job));
                return;
            }
        };

        let super::store::DispatchHistory {
            follow_up,
            first_pr_review,
            repeat_id,
        } = history;
        // Ordinary follow-ups contain no delegation fields. Resolve all required
        // targets before checkout or dispatch, so a failed setup can be retried
        // with the full initial prompt.
        let is_orchestrator = user.role == UserRole::Orchestrator;
        let inline = job
            .message
            .reply_target
            .inline_target(job.message.is_pull_request, is_auto_trigger(&job.message))
            .is_some();
        let needs_targets = dependency_action.is_some() || (!follow_up && !inline);
        let orchestrator_targets = if is_orchestrator && needs_targets {
            match self.identities.orchestrator_targets(
                &user,
                job.message.forge == crate::location::ForgeKind::Forgejo
                    && !job.message.is_pull_request,
            ) {
                Ok(targets) => Some(targets),
                Err(error) => {
                    self.finish(
                        &key,
                        &job,
                        &job.agent,
                        &AgentOutcome::failure(error, Duration::ZERO),
                        Some(error),
                        None,
                    )
                    .await;
                    return;
                }
            }
        } else {
            None
        };

        // The addressed user's own token, with the default user inheriting the
        // global token. A non-default user never falls back to the global
        // token, so a `@reviewer` run replies as the reviewer.
        let global_token = self
            .config
            .forges
            .forgejo
            .as_ref()
            .and_then(|forgejo| forgejo.token.as_deref());
        let token = user.effective_token(global_token).map(str::to_owned);
        let credentials = self
            .config
            .credentials_for(job.message.forge, token.as_deref());
        let host_user = (!user.host_user.is_empty()).then(|| user.host_user.clone());
        let prepared = async {
            let executor = self
                .executor
                .for_thread(
                    &key,
                    &user.host_user,
                    &self.config.forges,
                    job.message.forge,
                )
                .await?;
            let workspace = self
                .workspaces
                .with_executor(executor.clone())
                .prepare_for_run(
                    &job.message,
                    &credentials,
                    host_user.as_deref(),
                    user_id.as_deref(),
                    job.navigator.as_deref().map(Navigation::workspace_round),
                )
                .await?;
            Ok::<_, BotError>((workspace, executor))
        }
        .await;
        let (workspace, executor) = match prepared {
            Ok(pair) => pair,
            Err(error) => {
                if job.status_comment.is_none() {
                    self.flush_status(
                        &job.message,
                        &running_agent,
                        &mut notices,
                        user_id.as_deref(),
                    )
                    .await;
                }
                self.finish(
                    &key,
                    &job,
                    &job.agent,
                    &permission_aware_failure(&job, &error),
                    Some(if error.is_permission_denied() {
                        "The forge denied access to the repository."
                    } else {
                        "The bot could not prepare the workspace."
                    }),
                    None,
                )
                .await;
                return;
            }
        };

        // Resolve eagerly so an unknown agent fails before we run anything.
        if let Err(error) = self.agents.get(&job.agent) {
            if job.status_comment.is_none() {
                self.flush_status(
                    &job.message,
                    &running_agent,
                    &mut notices,
                    user_id.as_deref(),
                )
                .await;
            }
            self.finish(
                &key,
                &job,
                &job.agent,
                &AgentOutcome::failure(error.to_string(), Default::default()),
                Some("The selected agent is not configured."),
                None,
            )
            .await;
            return;
        }

        let request = AgentRequest {
            location: job.message.location.clone(),
            message: job.mention.message_or_default().to_owned(),
        };
        let pull_request_author = if reviewer && job.message.is_pull_request {
            match self
                .api_for(user_id.as_deref())
                .pull_request_author(&job.message)
                .await
            {
                Ok(author) => author,
                Err(error) => {
                    tracing::warn!(%error, "could not resolve PR author for reviewer");
                    None
                }
            }
        } else {
            None
        };
        let mut context = AgentContext {
            follow_up,
            repeat_id,
            dependency_action,
            explicit_model: false,
            explicit_effort: false,
            ascension: job.mention.ascension.unwrap_or_default(),
            workspace,
            forge: Some(job.message.forge),
            repository: job.message.repository.clone(),
            requester: requester.author.clone(),
            automatic_event: is_auto_trigger(&job.message),
            idle_reminder: original.is_some(),
            issue_number: job.message.number,
            is_pull_request: job.message.is_pull_request,
            linked_issue: job.message.linked_issue.clone(),
            title: job.message.title.clone(),
            reply_target: job.message.reply_target.clone(),
            credentials,
            live_output: self.sessions.live_output(job.id),
            reported_model: Default::default(),
            reported_effort: Default::default(),
            reported_context: Arc::clone(reported_context),
            executor,
            host_user,
            user_id: user_id.clone(),
            model: None,
            effort: None,
            fast_mode: false,
            reviewer: self
                .identities
                .reviewer_for(&user.login)
                .map(|reviewer| reviewer.login.clone()),
            is_reviewer: reviewer,
            first_pr_review: job.message.is_pull_request && first_pr_review,
            issue_after_pr_review: reviewer && !job.message.is_pull_request && !first_pr_review,
            planner_target: (user.role == crate::config::UserRole::Planner)
                .then(|| self.identities.default_user().login.clone()),
            navigator_follow_up: job.navigator_follow_up,
            navigator: job
                .navigator
                .as_deref()
                .map(|nav| nav.context(self.identities.navigator_targets())),
            is_orchestrator,
            orchestrator_targets,
            requester_role: self.requester_role(requester),
            humans: self
                .identities
                .humans()
                .into_iter()
                .map(|human| human.login.clone())
                .collect(),
            pull_request_author,
        };

        // The requested agent first, then every other available agent. The
        // requested agent is tried even if it is cooling down, so a stale
        // capacity mark cannot silence the caller's choice; only automatic
        // fallbacks skip a known-unavailable agent. The list always contains at
        // least the requested agent, so it is never empty.
        let candidates = if job.mention.model.is_some() {
            // An explicit (including inherited) model is bound to the selected
            // adapter. Another adapter may interpret the same ID as a different
            // model/provider, so fallback cannot honor this requirement.
            vec![job.agent.clone()]
        } else {
            self.candidate_agents(&job.agent)
        };

        let mut failures = Vec::new();
        let mut last_outcome: Option<AgentOutcome> = None;
        let mut used_agent = candidates[0].clone();
        let mut unavailable_hits = 0usize;
        // Why the last candidate stopped, for a fallback or terminal reply.
        let mut previous_reason: Option<UnavailableReason> = None;

        for (index, name) in candidates.iter().enumerate() {
            if index > 0 {
                self.pressure.wait().await;
            }
            context.explicit_model = job.mention.model.is_some();
            context.explicit_effort = job.mention.effort.is_some();
            // Inline or inherited model requirements pin this invocation to its adapter.
            (context.model, context.effort, context.fast_mode) =
                self.launch_settings(&job, &settings, name, context.effort_offset());
            if self.config.reply.ack {
                notices.retain(|notice| !notice.starts_with("Model: "));
                notices.push(execution_settings_notice(None, None));
                if let Some(id) = &job.status_comment {
                    self.sync_status(&job.message, id, name, &notices, job.user_id.as_deref())
                        .await;
                }
            }
            used_agent = name.clone();
            running_agent = name.clone();
            *context.reported_model.lock().expect("model mutex poisoned") = None;
            *context
                .reported_effort
                .lock()
                .expect("effort mutex poisoned") = None;

            // The requested agent always leads the candidate list, so index 0
            // is exactly `job.agent` and needs no "instead" notice. Later
            // candidates are fallbacks: name every agent passed over with the
            // reason it left rotation (issues #77, #94).
            let stopped_reason = previous_reason.take();
            if self.config.reply.ack && index > 0 {
                let previous = &candidates[index - 1];
                let skipped = self.skipped_agents(previous, name);
                // `skipped` starts with `previous` when it was marked
                // unavailable. Combine it with the just-observed reason so the
                // notice names the agent that stopped and every other agent
                // passed over on the way to `name`, each with its own reason.
                let mut stopped = vec![(
                    previous.clone(),
                    stopped_reason.unwrap_or(UnavailableReason::Failed),
                )];
                stopped.extend(skipped.into_iter().filter(|(agent, _)| agent != previous));
                let notice = format!(
                    "⚠️ {}; switching to **{name}**.",
                    describe_unavailable(&stopped)
                );
                notices.push(notice);
                // When the acknowledgement is a tracked comment, edit it
                // instead of posting another one. `running_agent` is the
                // candidate about to run, so the headline names it.
                if let Some(id) = &job.status_comment {
                    self.sync_status(
                        &job.message,
                        id,
                        &running_agent,
                        &notices,
                        job.user_id.as_deref(),
                    )
                    .await;
                }
            }

            let agent = match self.agents.get(name) {
                Ok(agent) => agent,
                Err(error) => {
                    let outcome = AgentOutcome::failure(error.to_string(), Default::default());
                    failures.push(format!("**{name}**: {}", truncate(&outcome.summary, 1000)));
                    last_outcome = Some(outcome);
                    break;
                }
            };
            let confirmation = job
                .mention
                .effort
                .as_deref()
                .and_then(|level| agent.effort_confirmation(level));
            if let Some(level) = job.mention.effort.as_deref()
                && confirmation.is_none()
            {
                let outcome = AgentOutcome::failure(
                    format!(
                        "agent `{name}` does not support the explicitly requested effort `{level}`"
                    ),
                    Default::default(),
                );
                failures.push(format!("**{name}**: {}", truncate(&outcome.summary, 1000)));
                last_outcome = Some(outcome);
                break;
            }
            if context.effort.is_some() && !agent.supports_effort() {
                tracing::warn!(agent = %name, "agent does not support the configured effort; using its default");
            }

            // A start failure has no provider response to inspect.
            let fallback_cooldown = Duration::from_secs(self.config.capacity.cooldown_secs.max(1));

            // Honor newer pressure readings during checkout or status edits.
            if !self.pressure.recently_clear() {
                self.pressure.wait().await;
            }

            // Switch the cancellation report when the fallback takes over the run.
            if index > 0 {
                *reported_context = Default::default();
                context.reported_context = Arc::clone(reported_context);
            }
            // A rejected preflight still gets a run record and diagnostics,
            // but must not consume the initial prompt or first PR review.
            let mut running_guard = None;
            let dispatch = async {
                // Checkout, host pressure and adapter preflight can all outlast
                // the original request. Verify again just before sending input.
                if original.is_some() {
                    self.idle_request(&job, &user)
                        .await
                        .and_then(|request| {
                            request.ok_or_else(|| {
                                BotError::Unauthorized("obsolete idle reminder".into())
                            })
                        })
                        .map_err(|error| BotError::Dispatch(Box::new(error)))?;
                }
                let prompt = build_prompt(&request, &context);
                let tokens = estimate_preset_tokens(&context);
                Self::retry_run_write(&job, || {
                    self.sessions.record_dispatch(
                        &job,
                        name,
                        &prompt,
                        tokens,
                        context.first_pr_review,
                    )
                })
                .await
                .map_err(|error| BotError::Dispatch(Box::new(error)))?;

                // Only a committed candidate can accept live follow-ups.
                running_guard = Some(RunningGuard::enter(
                    &self.running,
                    key.clone(),
                    RunningAgent {
                        job_id: job.id,
                        name: name.clone(),
                        requested_agent: job.agent.clone(),
                        agent: agent.clone(),
                        context: context.clone(),
                    },
                ));
                Ok(())
            };

            // An RPC error can arrive after the adapter has resolved its model.
            // Keep that metadata on this candidate's failure; the next candidate
            // starts with reported_model cleared above.
            let agent_failure = |error: &BotError| {
                let mut outcome = permission_aware_failure(&job, error);
                outcome.capture_context(&context);
                outcome.model = context
                    .reported_model
                    .lock()
                    .expect("model mutex poisoned")
                    .clone();
                outcome.effort = context
                    .reported_effort
                    .lock()
                    .expect("effort mutex poisoned")
                    .clone();
                outcome
            };

            let mut run = agent.run_with_checkpoint(&request, &context, Box::pin(dispatch));
            let mut refresh = tokio::time::interval(Duration::from_millis(100));
            let mut last_settings = execution_settings_notice(None, None);
            let mut result = loop {
                let completed = tokio::select! {
                    result = &mut run => Some(result),
                    _ = refresh.tick() => None,
                };
                let model = context
                    .reported_model
                    .lock()
                    .expect("model mutex poisoned")
                    .clone();
                let effort = context
                    .reported_effort
                    .lock()
                    .expect("effort mutex poisoned")
                    .clone();
                let settings = execution_settings_notice(model.as_deref(), effort.as_deref());
                if self.config.reply.ack && settings != last_settings {
                    replace_settings_notice(&mut notices, settings.clone());
                    last_settings = settings;
                    if let Some(id) = &job.status_comment {
                        self.sync_status(&job.message, id, name, &notices, job.user_id.as_deref())
                            .await;
                    }
                }
                if let Some(result) = completed {
                    break result;
                }
            };
            drop(run); // Release the checkpoint's borrow of running_guard.
            if original.is_some()
                && let Err(BotError::Dispatch(error)) = &result
            {
                let obsolete = matches!(**error, BotError::Unauthorized(_));
                // Only retry an unsent prompt. An earlier fallback candidate
                // may already have committed a dispatch for this attempt.
                match Self::retry_run_write(&job, || self.sessions.abort_idle_start(&job, obsolete))
                    .await
                {
                    Ok(true) => {
                        if obsolete {
                            self.claim_outcome(&job);
                        } else {
                            tracing::warn!(%error,job=%job.id,"deferring idle dispatch");
                            *retry = Some(Box::new(job.clone()));
                        }
                        return;
                    }
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error,job=%job.id,"could not reset idle attempt"),
                }
            }
            // Preflight can return either an error or a failed outcome. Only
            // the committed checkpoint installs a guard and confirms the choice.
            if running_guard.is_none()
                && name == &job.agent
                && confirmation == Some(EffortConfirmation::Dispatch)
                && let Err(error) =
                    Self::retry_run_write(&job, || self.sessions.reject_pending_effort(&job)).await
            {
                // Do not start a fallback while new jobs can inherit a failed choice.
                result = Err(BotError::Dispatch(Box::new(error)));
            }
            let mut outcome = match result {
                Ok(outcome) => outcome,
                Err(
                    error @ (BotError::RequestedEffort { .. }
                    | BotError::Dispatch(_)
                    | BotError::BackendSession(_)),
                ) => {
                    let outcome = agent_failure(&error);
                    failures.push(format!("**{name}**: {}", truncate(&outcome.summary, 1000)));
                    last_outcome = Some(outcome);
                    break;
                }
                Err(error) if error.is_agent_unavailable() => {
                    // The adapter cannot start at all (missing binary, wrong
                    // command, ...). Skip it like a capacity hit so the next
                    // configured agent gets a chance.
                    self.agents.mark_unavailable_with_reason(
                        name,
                        fallback_cooldown,
                        UnavailableReason::StartFailed,
                    );
                    unavailable_hits += 1;
                    tracing::warn!(job = %job.id, agent = %name, %error, "agent cannot be started");
                    let outcome = agent_failure(&error);
                    failures.push(format!("**{name}**: {}", truncate(&outcome.summary, 1000)));
                    last_outcome = Some(outcome);
                    previous_reason = Some(UnavailableReason::StartFailed);
                    continue;
                }
                Err(error) => agent_failure(&error),
            };

            outcome.capture_context(&context);
            outcome.effort = outcome.effort.or_else(|| {
                context
                    .reported_effort
                    .lock()
                    .expect("effort mutex poisoned")
                    .clone()
            });

            // A successful run clears any earlier capacity/start-failure
            // cooldown, so the requested agent is not reported as unavailable
            // once it has recovered.
            if outcome.success {
                self.agents.mark_available(name);
            }

            if !outcome.success {
                tracing::warn!(job = %job.id, agent = %name, summary = %outcome.summary, "agent attempt failed");
                failures.push(format!("**{name}**: {}", truncate(&outcome.summary, 1000)));
            }

            let original_completed = outcome.original_turn == OriginalTurn::Completed;
            let can_retry = !original_completed && !outcome.replay_unsafe;
            let original_quota = match &outcome.original_turn {
                OriginalTurn::Quota(message) => Some(message.as_str()),
                _ => None,
            };
            let quota = original_quota.is_some()
                || outcome.follow_up_failure == Some(FollowUpFailure::Quota);
            // Fallback replaces the original outcome. Report a separate
            // follow-up problem before continuing to the next candidate.
            if !original_completed && let Some(failure) = outcome.follow_up_failure.take() {
                let detail = match failure {
                    FollowUpFailure::Quota => "hit a capacity limit on the follow-up",
                    FollowUpFailure::LateRejection => "rejected the follow-up",
                    FollowUpFailure::Failed => "failed to complete the follow-up",
                    FollowUpFailure::Uncertain => {
                        "lost contact while processing the follow-up. Delivery is uncertain"
                    }
                };
                let body = format!(
                    "⚠ Agent **{name}** {detail}. Any fallback will receive just the original task. Check the agent's work before resending the follow-up."
                );
                self.reply(&job.message, &body, job.user_id.as_deref())
                    .await;
            }
            let capacity_limited = quota
                || (!outcome.success
                    && is_capacity_limited(&outcome.summary, &self.config.capacity.markers));

            if capacity_limited {
                let overloaded =
                    !quota && crate::agent::capacity::is_model_overloaded(&outcome.summary);
                let reason = if overloaded {
                    UnavailableReason::ProviderOverloaded
                } else {
                    UnavailableReason::CapacityLimit
                };
                let fallback_cooldown = if overloaded {
                    Duration::from_secs(self.config.capacity.overload_cooldown_secs.max(1))
                } else {
                    fallback_cooldown
                };
                let cooldown = crate::agent::capacity::retry_after(
                    original_quota.unwrap_or(&outcome.summary),
                    chrono::Utc::now(),
                )
                .unwrap_or(fallback_cooldown);
                self.agents
                    .mark_unavailable_with_reason(name, cooldown, reason.clone());
                tracing::warn!(job = %job.id, agent = %name, summary = %outcome.summary, "agent hit a capacity limit");
                previous_reason = Some(reason);
                last_outcome = Some(outcome);
                // Keep the cooldown even when replay could duplicate work.
                if !can_retry {
                    break;
                }
                unavailable_hits += 1;
                continue;
            }

            if !outcome.success && can_retry && index + 1 < candidates.len() {
                // The agent never processed the message (non-zero exit, spawn
                // error, ...). Hand the job to the next candidate exactly like
                // a capacity hit, so a broken adapter cannot leave the thread
                // unanswered while a working agent is available.
                tracing::warn!(job = %job.id, agent = %name, "agent failed; trying the next candidate");
                last_outcome = Some(outcome);
                continue;
            }

            last_outcome = Some(outcome);
            break;
        }

        // Post the buffered acknowledgement and fallback notices together when
        // the forge could not track the comment for in-place edits.
        if job.status_comment.is_none() {
            self.flush_status(
                &job.message,
                &running_agent,
                &mut notices,
                job.user_id.as_deref(),
            )
            .await;
        }

        let Some(mut outcome) = last_outcome else {
            self.finish_no_agent(&key, &job, &failures, None).await;
            return;
        };

        // Every candidate we tried was unavailable (capacity or could not
        // start).
        // When fallback is enabled this means nothing is available right now,
        // so say so explicitly instead of blaming one agent. With fallback
        // disabled the caller asked us not to look further, so report the run
        // itself.
        if self.config.capacity.fallback
            && job.mention.model.is_none()
            && !outcome.replay_unsafe
            && unavailable_hits == candidates.len()
        {
            self.finish_no_agent(&key, &job, &failures, Some((&used_agent, outcome)))
                .await;
        } else {
            // Classify only the final attempt, before combining private diagnostics.
            let cause = if !outcome.success && previous_reason.is_none() {
                failure_cause(&outcome.summary)
            } else {
                None
            };
            if !outcome.success && failures.len() > 1 {
                outcome.summary = truncate(&failures.join("\n\n"), 5500);
            }
            self.finish(&key, &job, &used_agent, &outcome, cause, previous_reason)
                .await;
        }
    }

    /// Agents to try for a job, in order.
    ///
    /// The requested agent always leads, even when it is cooling down after an
    /// earlier capacity or start failure. The cooldown is a hint that an agent
    /// was out of rotation *when it was last called*, not a permanent verdict:
    /// the quota may have reset, so the caller's chosen (or the configured
    /// default) agent is tried again and a successful run clears the mark
    /// (issue #100). The cooldown still keeps an unavailable agent out of the
    /// automatic fallback list, so a known-bad agent is not retried as a
    /// fallback by every job.
    fn candidate_agents(&self, requested: &str) -> Vec<String> {
        let mut candidates = vec![requested.to_owned()];
        if self.config.capacity.fallback {
            for name in self.agents.available_names() {
                if name != requested {
                    candidates.push(name);
                }
            }
        }
        candidates
    }

    /// Agents passed over between two fallback steps, with the reason each
    /// one is unavailable.
    ///
    /// `from` is the previously tried agent and `to` is the next candidate
    /// that will run. The result follows the configured preference order and
    /// includes `from` when it is unavailable, so a switch notice can name
    /// every agent the fallback skipped instead of omitting one (for example
    /// `agy`) and leaving the operator to guess why.
    ///
    /// Naming every skipped agent with its reason keeps each notice accurate;
    /// the notices are collected and posted as a single status comment
    /// (issues #77, #94).
    fn skipped_agents(&self, from: &str, to: &str) -> Vec<(String, UnavailableReason)> {
        let order = self.agents.ordered_names();
        let mut skipped = Vec::new();
        if let Some(reason) = self.agents.unavailable_reason(from) {
            skipped.push((from.to_owned(), reason));
        }
        if let (Some(start), Some(end)) = (
            order.iter().position(|name| name == from),
            order.iter().position(|name| name == to),
        ) && end > start
        {
            for name in &order[start + 1..end] {
                if let Some(reason) = self.agents.unavailable_reason(name) {
                    skipped.push((name.clone(), reason));
                }
            }
        }
        skipped
    }

    /// Append the buffered notices to the tracked status comment in place,
    /// rewriting the headline to name the agent that actually runs.
    async fn sync_status(
        &self,
        message: &ForgeMessage,
        comment_id: &str,
        agent: &str,
        notices: &[String],
        user_id: Option<&str>,
    ) {
        let body = format!("forge-bot: {}", status_body(message, agent, notices));
        if let Err(error) = self
            .api_for(user_id)
            .update_reply(message, comment_id, &body)
            .await
        {
            tracing::warn!(
                location = %message.location,
                %error,
                "failed to update the status comment"
            );
        }
    }

    /// Post the buffered status of a calling sequence as a single comment.
    ///
    /// Used when the forge cannot track the acknowledgement for in-place
    /// edits: the acknowledgement and the per-step fallback notices collected
    /// in `notices` are joined so a fallback is one comment instead of one per
    /// step (issue #77). The buffer is cleared so later callers (for example
    /// the result reply) do not repeat it.
    async fn flush_status(
        &self,
        message: &ForgeMessage,
        agent: &str,
        notices: &mut Vec<String>,
        user_id: Option<&str>,
    ) {
        if !self.config.reply.ack && notices.is_empty() {
            return;
        }
        let body = status_body(message, agent, notices);
        notices.clear();
        self.reply(message, &body, user_id).await;
    }

    /// Commit this run to the outcome it is about to record. Returns `false`
    /// when an administrator already terminated the run; that termination is
    /// then the recorded outcome and the caller must not overwrite it.
    ///
    /// The check and the removal share the `active` lock with
    /// [`Dispatcher::terminate`], so exactly one of the two wins. Once this
    /// returns `true` the run can no longer be terminated, which keeps a
    /// completed run's result from being replaced while its reply is posted.
    fn claim_outcome(&self, job: &Job) -> bool {
        let key = job.session_key();
        let mut active = self.active.lock().expect("active run mutex poisoned");
        if active.get(&key).is_some_and(|run| run.job_id == job.id) {
            active.remove(&key);
            true
        } else {
            false
        }
    }

    async fn finish(
        self: &Arc<Self>,
        key: &str,
        job: &Job,
        agent: &str,
        outcome: &AgentOutcome,
        cause: Option<&'static str>,
        reason: Option<UnavailableReason>,
    ) {
        if !self.claim_outcome(job) {
            return;
        }
        if job.navigator.is_some() {
            self.finish_navigation(job, agent, outcome).await;
            return;
        }
        if !self.persist_outcome(key, job, agent, outcome).await {
            return;
        }

        if let Some(failure) = outcome.follow_up_failure {
            let notice = match failure {
                FollowUpFailure::LateRejection => "rejected a follow-up after the delivery notice",
                FollowUpFailure::Quota => "hit a capacity limit while processing a follow-up",
                FollowUpFailure::Failed if reason == Some(UnavailableReason::CapacityLimit) => {
                    "hit a capacity limit while processing a follow-up"
                }
                FollowUpFailure::Failed => "failed while processing a follow-up",
                FollowUpFailure::Uncertain => "lost contact during the follow-up",
            };
            let advice = if failure == FollowUpFailure::Uncertain {
                "Check the agent’s work before resending the follow-up."
            } else {
                "Please resend only the follow-up."
            };
            let body = format!(
                "⚠ Agent **{agent}** {notice}. The original task was not replayed. {advice}"
            );
            self.reply(&job.message, &body, job.user_id.as_deref())
                .await;
            if !outcome.success {
                return;
            }
        }

        // Forgejo agents publish results directly, including inline replies.
        if outcome.success
            && (!self.config.reply.result
                || job.message.forge == crate::location::ForgeKind::Forgejo)
        {
            return;
        }

        let status = if outcome.success {
            "✅ finished"
        } else {
            "❌ failed"
        };
        let summary = if outcome.success {
            truncate(&outcome.summary, 6000)
        } else if let Some(notice) = cyber_policy_notice(job, outcome) {
            format!("{notice}.")
        } else {
            let cause = match reason {
                Some(UnavailableReason::CapacityLimit) => "The agent reached a capacity limit.",
                Some(UnavailableReason::ProviderOverloaded) => {
                    "The selected model is at capacity or its provider is overloaded."
                }
                Some(UnavailableReason::StartFailed) => "The agent process could not start.",
                _ => cause.unwrap_or("The agent did not complete the request."),
            };
            let advice = if outcome.replay_unsafe {
                "Check the agent’s work before retrying. Some actions may have completed."
            } else {
                "Please try again later."
            };
            format!(
                "{cause} {advice} See run history or search the server logs for job `{}`.",
                job.id
            )
        };
        let body = if summary.trim().is_empty() {
            format!("🤖 Agent **{agent}** {status} in {:?}.", outcome.duration)
        } else {
            format!(
                "🤖 Agent **{agent}** {status} in {:?}.\n\n{}",
                outcome.duration, summary
            )
        };
        self.reply(&job.message, &body, job.user_id.as_deref())
            .await;
    }

    /// Report that no agent can take the job. This is a terminal, actionable
    /// error, so it is always posted even when result replies are disabled.
    /// The reply names the reason each configured agent is out of rotation
    /// when the registry knows it (issue #94).
    async fn finish_no_agent(
        self: &Arc<Self>,
        key: &str,
        job: &Job,
        failures: &[String],
        last: Option<(&str, AgentOutcome)>,
    ) {
        if !self.claim_outcome(job) {
            return;
        }
        let message = no_available_agent_message(&self.agents.unavailable_agents());
        let details = format!("{message}\n\n{}", failures.join("\n\n"));
        // Keep the final attempt's telemetry with the agent that reported it.
        let (agent, outcome) = match last {
            Some((agent, mut outcome)) => {
                outcome.success = false;
                outcome.summary = details;
                (agent, outcome)
            }
            None => (
                job.agent.as_str(),
                AgentOutcome::failure(details, Duration::ZERO),
            ),
        };
        if job.navigator.is_some() {
            self.finish_navigation(job, agent, &outcome).await;
            return;
        }
        if !self.persist_outcome(key, job, agent, &outcome).await {
            return;
        }
        self.reply(&job.message, &message, job.user_id.as_deref())
            .await;
    }

    // A rejection or cancellation before dispatch has no run to finish.
    async fn retire_before_start(&self, job: &Job, reason: &str) {
        if job.navigator.is_some() {
            if let Err(error) = self.stop_navigation(job, reason).await {
                self.warn_unsafe_cursor(job, error).await;
            }
            return;
        }
        if let Err(error) =
            Self::retry_run_write(job, || self.sessions.discard_job(job, Receipt::Keep)).await
        {
            tracing::error!(%error, job=%job.id, "failed to retire unstarted job");
            self.reply(
                &job.message,
                &format!(
                    "{reason} Could not retire pending job {}. Reconcile it before restarting.",
                    job.id
                ),
                job.user_id.as_deref(),
            )
            .await;
            return;
        }
        self.reply(&job.message, reason, job.user_id.as_deref())
            .await;
    }

    // Retry only the transaction, never the adapter call.
    async fn retry_run_write<T>(job: &Job, mut write: impl FnMut() -> Result<T>) -> Result<T> {
        for delay in [25, 100] {
            match write() {
                Ok(value) => return Ok(value),
                Err(error) => tracing::warn!(%error, job = %job.id, "retrying run transaction"),
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        write()
    }

    async fn persist_delivery(&self, job: &Job, write: impl FnMut() -> Result<()>) -> bool {
        let Err(error) = Self::retry_run_write(job, write).await else {
            return true;
        };
        tracing::error!(%error, job = %job.id, "run history requires manual reconciliation");
        // Keep the payload and receipt, but prevent automatic replay even
        // when the runs table remains unwritable. Navigator owns its cursor
        // separately and handles its own halt failures.
        let mut warning = format!(
            "⚠ Could not save the run history for job {}. Check the agent's work and reconcile the database before resending.",
            job.id
        );
        if let Err(error) = self.sessions.archive_delivery(job) {
            tracing::error!(%error, job = %job.id, "cannot prevent replay on restart");
            warning.push_str(" Job retirement also failed. Reconcile the pending job before restarting the gateway to prevent duplicate execution.");
        }
        self.reply(&job.message, &warning, job.user_id.as_deref())
            .await;
        false
    }

    async fn persist_outcome(
        &self,
        key: &str,
        job: &Job,
        agent: &str,
        outcome: &AgentOutcome,
    ) -> bool {
        if !self
            .persist_delivery(job, || self.sessions.finish(key, job.id, agent, outcome))
            .await
        {
            return false;
        }
        self.report_outcome(job, agent, outcome);
        true
    }

    fn report_outcome(&self, job: &Job, agent: &str, outcome: &AgentOutcome) {
        if !outcome.success {
            tracing::warn!(job = %job.id, agent, summary = %outcome.summary, "agent run failed");
        }
        if let Some(pet) = &self.pet {
            pet.enqueue_run(&job.message, agent, outcome);
        }
        if let Some(usage) = outcome.usage {
            match usage.hit_rate() {
                Some(hit) => tracing::info!(
                    job = %job.id,
                    agent,
                    prompt_tokens = usage.prompt_tokens,
                    cached_tokens = usage.cached_tokens,
                    hit_rate = hit,
                    "agent prompt cache"
                ),
                None => tracing::info!(
                    job = %job.id,
                    agent,
                    "agent prompt cache: no prompt tokens reported"
                ),
            }
        }
        if self.config.workspace.retention_secs > 0
            && let Some(workspace) = self.job_workspace(job)
        {
            self.workspaces.record_use(&workspace);
        }
    }

    /// Commit the cancellation before releasing the queue slot. Forge I/O
    /// must not hold up the scheduler or create a run for an unstarted job.
    fn cancel_waiting(self: &Arc<Self>, job: &Job, acknowledging: bool) -> Result<()> {
        self.remove_waiting(job, acknowledging, Receipt::Cancel)
    }

    fn remove_waiting(
        self: &Arc<Self>,
        job: &Job,
        acknowledging: bool,
        receipt: Receipt,
    ) -> Result<()> {
        if job.navigator.is_some() {
            self.cancel_queued_navigation(job.clone(), receipt)?;
        } else {
            let inner = self.clone();
            self.sessions.discard_job(job, receipt)?;
            if acknowledging {
                return Ok(());
            }
            let job = job.clone();
            tokio::spawn(async move {
                inner.update_ack(&job, QUEUE_TERMINATED).await;
            });
        }
        Ok(())
    }

    /// Record and announce a run stopped by [`Dispatcher::terminate`]. The
    /// agent process is already gone when this runs.
    async fn terminated(self: &Arc<Self>, job: &Job, report: ContextReport) {
        let key = job.session_key();
        if let Err(error) = self.sessions.db.write(|db| idle::cancel(db, job)) {
            tracing::error!(%error, %key, "could not retire idle reminders");
        }
        if self.sessions.live_output(job.id).is_none() {
            self.retire_before_start(job, "Cancelled by administrator before dispatch.")
                .await;
            return;
        }
        let agent = self.sessions.attempt_agent(job.id).unwrap_or_else(|error| {
            tracing::warn!(%error, job=%job.id, "cannot read terminated attempt");
            job.agent.clone()
        });
        let outcome = AgentOutcome {
            context_usage: report.usage,
            context_compressions: report.compressions,
            ..AgentOutcome::failure("terminated by an administrator", Default::default())
        };
        if job.navigator.is_some() {
            self.stop_navigation_with_outcome(job, "cancelled by administrator", &agent, &outcome)
                .await;
            return;
        }
        if !self.persist_outcome(&key, job, &agent, &outcome).await {
            return;
        }
        let body = format!("🛑 Run terminated by an administrator. Agent **{agent}** was stopped.");
        self.reply(&job.message, &body, job.user_id.as_deref())
            .await;
    }

    async fn reply(&self, message: &ForgeMessage, body: &str, user_id: Option<&str>) {
        let reply = format!("forge-bot: {body}");
        match self.api_for(user_id).reply(message, &reply).await {
            Ok(()) => {}
            Err(error) if error.is_permission_denied() => {
                tracing::warn!(
                    location = %message.location,
                    %error,
                    "cannot reply: the forge denied comment permission"
                );
            }
            Err(error) => {
                tracing::warn!(%error, location = %message.location, "failed to post comment")
            }
        }
    }

    /// Post `body` and return the new comment id when the forge can edit it.
    async fn reply_tracked(
        &self,
        message: &ForgeMessage,
        body: &str,
        user_id: Option<&str>,
    ) -> Option<String> {
        let reply = format!("forge-bot: {body}");
        match self.api_for(user_id).reply_tracked(message, &reply).await {
            Ok(id) => id,
            Err(error) if error.is_permission_denied() => {
                tracing::warn!(
                    location = %message.location,
                    %error,
                    "cannot reply: the forge denied comment permission"
                );
                None
            }
            Err(error) => {
                tracing::warn!(%error, location = %message.location, "failed to post comment");
                None
            }
        }
    }
}

/// Shared by ordinary replies and Navigator halt notices. The caller supplies
/// the final punctuation so Navigator can append the child issue link.
fn cyber_policy_notice(job: &Job, outcome: &AgentOutcome) -> Option<String> {
    if outcome.original_turn != OriginalTurn::CyberPolicy {
        return None;
    }
    let advice = if outcome.replay_unsafe {
        "Check the agent’s work before retrying. Some actions may have completed."
    } else {
        "Review the request before resubmitting it."
    };
    Some(format!(
        "Codex stopped this turn under its cybersecurity policy. {advice} See run history or search the server logs for job `{}`",
        job.id
    ))
}

/// Only publish known causes. A summary can contain provider payloads, command
/// output, credentials, or even the original prompt.
fn failure_cause(summary: &str) -> Option<&'static str> {
    let lower = summary.to_ascii_lowercase();
    let has = |markers: &[&str]| markers.iter().any(|marker| lower.contains(marker));
    Some(
        if lower.starts_with("claude completed but its session could not be saved") {
            "Claude completed the turn. Repair session storage before continuing or restarting the gateway."
        } else if lower.starts_with("cannot access backend session state") {
            "The gateway could not load or save the agent session. Check session storage."
        } else if has(&["stream disconnected", "responsestreamdisconnected"]) {
            "The response stream disconnected before the turn completed."
        } else if has(&[
            "responsestreamconnectionfailed",
            "network error",
            "connection refused",
            "connection reset",
        ]) {
            "The network connection failed."
        } else if has(&["timed out", "timeout"]) {
            "The agent timed out."
        } else if has(&[
            "contextwindowexceeded",
            "context_length_exceeded",
            "context window exceeded",
        ]) {
            "The request exceeded the model’s context window."
        } else if has(&["modelnotfound", "model_not_found", "model not found"]) {
            "The requested model was not found."
        } else if has(&["unauthorized", "authentication failed", "invalid_api_key"]) {
            "Authentication failed."
        } else if has(&["permission denied", "permission deny", "forbidden"]) {
            "Access was denied."
        } else if lower.contains("does not support the explicitly requested effort") {
            "The agent does not support the requested effort level."
        } else if lower.contains("could not apply explicitly requested effort") {
            "The agent could not confirm the requested effort level."
        } else if lower.contains("unexecuted tool call") {
            "The agent returned an unexecuted tool call."
        } else if has(&["invalid argument", "wrong argument", "unknown option"]) {
            "The agent received an invalid argument."
        } else if has(&[
            "exited before",
            "process is gone",
            "no longer accepting input",
        ]) {
            "The agent process exited before completing the request."
        } else if lower.contains("persistent protocol is unavailable") {
            "The agent could not initialize its session."
        } else if lower.contains("turn/start rejected") {
            "The agent rejected the turn before it started."
        } else if has(&["refused the request", "rejected prompt"]) {
            "The request was rejected."
        } else if has(&["retrylimitexceeded", "retry limit exceeded"]) {
            "The agent exhausted its retries."
        } else if has(&["internal server error", "servererror", "bad gateway"]) {
            "The provider reported a server error."
        } else if lower.starts_with("codex turn interrupted") {
            "The turn was interrupted."
        } else if lower.starts_with("codex turn failed") {
            "Codex reported an error while processing the turn."
        } else {
            return None;
        },
    )
}

/// Acknowledgement posted when a mention must wait for the run already in
/// flight for its conversation. The worker rewrites it to the running headline
/// once the job actually starts.
pub const WAITING_ACK: &str = "🤖 Waiting for the previous job to finish.";

/// Reply posted when every configured agent is currently unavailable and the
/// registry has no reasons recorded for them.
pub const NO_AVAILABLE_AGENT: &str = "No available agent. Every configured agent is currently unavailable; \
     please try again later.";

/// Build the terminal "no available agent" reply, naming the reason each
/// configured agent is out of rotation when it is known.
fn no_available_agent_message(unavailable: &[(String, UnavailableReason)]) -> String {
    if unavailable.is_empty() {
        return NO_AVAILABLE_AGENT.to_owned();
    }
    let rendered = unavailable
        .iter()
        .map(|(name, reason)| unavailable_agent(name, reason))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "No available agent. Every configured agent is currently unavailable: {rendered}. \
         Please try again later."
    )
}

/// Build the terminal reply for an unknown `--agent=` selection. It names the
/// registered agents so the caller can retry with a valid one, and suggests the
/// closest match when the name looks like a typo.
fn unknown_agent_message(name: &str, available: &[String]) -> String {
    let list = available.join(", ");
    let suggestion = closest_agent(name, available)
        .map(|candidate| format!(" Did you mean `{candidate}`?"))
        .unwrap_or_default();
    format!("🤖 Unknown agent `{name}`.{suggestion} Available agents: {list}.")
}

/// The registered agent closest to `name` by edit distance, when that distance
/// is small enough to be a typo rather than an unrelated name.
fn closest_agent<'a>(name: &str, available: &'a [String]) -> Option<&'a str> {
    let requested = name.to_lowercase();
    let threshold = match requested.chars().count() {
        0..=3 => 1,
        4..=6 => 2,
        _ => 3,
    };
    available
        .iter()
        .map(|candidate| {
            let distance = edit_distance(&requested, &candidate.to_lowercase());
            (candidate, distance)
        })
        .filter(|(_, distance)| *distance <= threshold)
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate.as_str())
}

/// Levenshtein edit distance between two strings, counted in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, a_char) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, b_char) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(a_char != b_char);
            let insertion = current[j] + 1;
            let deletion = previous[j + 1] + 1;
            current[j + 1] = substitution.min(insertion).min(deletion);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// Build a failure outcome, replacing forge permission errors with a clear
/// user-facing message.
fn permission_aware_failure(job: &Job, error: &BotError) -> AgentOutcome {
    if error.is_permission_denied() {
        tracing::warn!(
            job = %job.id,
            repo = %job.message.repository,
            %error,
            "forge denied permission"
        );
        AgentOutcome::failure(
            format!(
                "🔒 Permission Deny of {}: the bot is not allowed to access `{}`. \
                 Please ask a repository owner to grant the bot access, then mention it again.",
                job.message.forge, job.message.repository
            ),
            Default::default(),
        )
    } else {
        AgentOutcome::failure(error.to_string(), Default::default())
    }
}

fn replace_settings_notice(notices: &mut Vec<String>, settings: String) {
    notices.retain(|notice| !notice.starts_with("Model: "));
    notices.push(settings);
}

#[test]
fn fallback_settings_replace_previous_adapter_values() {
    let mut notices = vec![
        execution_settings_notice(Some("first"), Some("high")),
        "switching".into(),
    ];
    replace_settings_notice(&mut notices, execution_settings_notice(None, None));
    assert!(!notices.join(" ").contains("first"));
    replace_settings_notice(
        &mut notices,
        execution_settings_notice(Some("second"), Some("low")),
    );
    assert_eq!(
        notices,
        vec![
            "switching".to_string(),
            "Model: **second**; effort: **low**.".to_string()
        ]
    );
}

/// Adapter defaults remain unknown until the adapter reports them; never guess.
fn execution_settings_notice(model: Option<&str>, effort: Option<&str>) -> String {
    format!(
        "Model: **{}**; effort: **{}**.",
        model.unwrap_or("adapter default"),
        effort.unwrap_or("adapter default"),
    )
}

#[test]
fn execution_settings_notice_displays_choices_without_inventing_defaults() {
    assert_eq!(
        execution_settings_notice(Some("custom-model"), Some("high")),
        "Model: **custom-model**; effort: **high**."
    );
    assert_eq!(
        execution_settings_notice(None, None),
        "Model: **adapter default**; effort: **adapter default**."
    );
}

/// Render the shared status comment: the "on it" headline naming the agent
/// that runs, followed by every fallback notice collected so far.
fn status_body(message: &ForgeMessage, agent: &str, notices: &[String]) -> String {
    let mut parts = Vec::with_capacity(notices.len() + 1);
    parts.push(running_headline(message, agent));
    parts.extend(notices.iter().cloned());
    parts.join(" ")
}

/// The "on it" headline. A job started by a signed forge event instead of a
/// mention states what triggered it, so the thread is not left guessing why the
/// bot replied.
fn running_headline(message: &ForgeMessage, agent: &str) -> String {
    match auto_trigger_origin(message) {
        Some(origin) => {
            format!("🤖 On it — triggered by {origin}; running agent **{agent}**.")
        }
        None => format!("🤖 On it — running agent **{agent}**."),
    }
}

/// True when a signed forge event started this job instead of a human
/// mention.
fn is_auto_trigger(message: &ForgeMessage) -> bool {
    message.author == AUTO_TRIGGER_AUTHOR
}

/// Describe why a signed forge event started this job, or `None` when the job
/// came from a human mention.
fn auto_trigger_origin(message: &ForgeMessage) -> Option<&'static str> {
    if !is_auto_trigger(message) {
        return None;
    }
    Some(match message.event.as_str() {
        "action_run_failure" => "a failed CI run",
        "merge_conflict" => "a merge conflict",
        issues::UPDATE => "a dependency change",
        _ => "an automatic forge event",
    })
}

/// Name the follow-up that was merged into a live run so the thread can tell an
/// automatic trigger from a human reply.
fn merged_notice(job: &Job, notice: &str) -> String {
    match auto_trigger_origin(&job.message) {
        Some(origin) => format!("{notice} Triggered by {origin}."),
        None if !job.message.author.is_empty() => {
            let prefix = if job.message.forge == crate::location::ForgeKind::Forgejo {
                ""
            } else {
                "@"
            };
            format!("{notice} Follow-up from {prefix}{}.", job.message.author)
        }
        None => notice.to_owned(),
    }
}

/// Render one unavailable agent with its reason, e.g.
/// `**codex** (capacity limit)`.
fn unavailable_agent(name: &str, reason: &UnavailableReason) -> String {
    format!("**{name}** ({reason})")
}

/// Render a set of skipped agents and their reasons as a sentence fragment,
/// e.g. `Agents **codex** (capacity limit), **agy** (start failed) are
/// unavailable`.
fn describe_unavailable(agents: &[(String, UnavailableReason)]) -> String {
    let rendered = agents
        .iter()
        .map(|(name, reason)| unavailable_agent(name, reason))
        .collect::<Vec<_>>()
        .join(", ");
    match agents {
        [_] => format!("Agent {rendered} is unavailable"),
        _ => format!("Agents {rendered} are unavailable"),
    }
}

fn truncate(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        return input.to_owned();
    }
    let truncated: String = input.chars().take(max).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentRegistry;
    use crate::forge_api::{NoopForgeApi, RecordingForgeApi};
    use crate::location::ForgeKind;
    use url::Url;

    pub(super) fn test_config(dir: &std::path::Path) -> Config {
        let mut config = Config::default();
        config.session.dir = dir.to_path_buf();
        config.session.workers = 1;
        config.workspace.enabled = false;
        config.workspace.root = dir.join("workspaces");
        config.reply.ack = false;
        config.reply.result = false;
        // Every run belongs to a configured user now. Tests spawn fake CLIs
        // directly because the cgroup backend needs root.
        config.forges.forgejo = Some(crate::config::ForgejoConfig {
            bot_username: Some("agent".into()),
            ..Default::default()
        });
        let passwd = dir.join("passwd");
        std::fs::write(
            &passwd,
            format!(
                "agent:x:1000:1000::{}:/bin/bash\n",
                dir.join("home/agent").display()
            ),
        )
        .unwrap();
        config.executor.passwd_file = passwd;
        config.executor.direct = true;
        config.users.insert(
            "default".into(),
            crate::config::UserConfig {
                role: crate::config::UserRole::Default,
                host_user: "agent".into(),
                agent: None,
                agent_model: None,
                token: None,
            },
        );
        config
    }

    #[tokio::test]
    async fn reported_models_use_the_live_adapters_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.agent_sequence = vec!["custom".into()];
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let dispatcher = dispatcher_for(config, dir.path());
        let context = AgentContext::default();
        *context.reported_model.lock().unwrap() = Some("live-custom-model".into());
        dispatcher.inner.running.lock().unwrap().insert(
            "conversation".into(),
            RunningAgent {
                job_id: Uuid::new_v4(),
                name: "custom".into(),
                requested_agent: "custom".into(),
                agent: dispatcher.inner.agents.get("custom").unwrap(),
                context,
            },
        );
        assert_eq!(
            dispatcher.reported_models(),
            vec![("custom".into(), "live-custom-model".into())]
        );
    }

    #[tokio::test]
    async fn threads_show_live_effort_and_context() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = dispatcher_for(test_config(dir.path()), dir.path());
        let job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            id: Uuid::new_v4(),
            message: message("o/r"),
            mention: Mention {
                ascension: None,
                agent: None,
                model: None,
                effort: None,
                message: "go".into(),
            },
            agent: "codex".into(),
            model_agent: None,
            configured_model_agent: None,
            user_id: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        dispatcher.inner.sessions.begin(&job).unwrap();
        assert_eq!(
            dispatcher.threads().unwrap()[0].worker.as_deref(),
            Some("agent")
        );
        let mut scoped = job.clone();
        scoped.user_id = Some("default".into());
        dispatcher.inner.sessions.begin(&scoped).unwrap();
        let mut reviewer = job.clone();
        reviewer.user_id = Some("removed-reviewer".into());
        dispatcher.inner.sessions.begin(&reviewer).unwrap();
        let threads = dispatcher.threads().unwrap();
        assert_eq!(
            threads
                .iter()
                .find(|thread| thread.key == scoped.session_key())
                .unwrap()
                .worker
                .as_deref(),
            Some("agent")
        );
        assert_eq!(
            threads
                .iter()
                .find(|thread| thread.key == reviewer.session_key())
                .unwrap()
                .worker
                .as_deref(),
            Some("removed-reviewer")
        );
        let context = AgentContext::default();
        *context.reported_effort.lock().unwrap() = Some("high".into());
        let live = context.clone();
        dispatcher.inner.running.lock().unwrap().insert(
            job.session_key(),
            RunningAgent {
                job_id: job.id,
                name: "codex".into(),
                requested_agent: "codex".into(),
                agent: dispatcher.inner.agents.get("codex").unwrap(),
                context,
            },
        );
        for (used, percent) in [(3000, 75.0), (1005, 25.125)] {
            live.report_context(Some(used), Some(4000));
            let threads = dispatcher.threads().unwrap();
            let thread = threads
                .iter()
                .find(|thread| thread.key == job.session_key())
                .unwrap();
            assert_eq!(thread.effort.as_deref(), Some("high"));
            assert_eq!(thread.context_percent, Some(percent));
        }
    }

    fn untracked_pr() -> ForgeMessage {
        ForgeMessage {
            is_pull_request: true,
            location: Url::parse("http://forge.local/o/r/pulls/1").unwrap(),
            ..message("o/r")
        }
    }

    pub(super) fn message(repo: &str) -> ForgeMessage {
        static COMMENT_ID: std::sync::atomic::AtomicI64 =
            std::sync::atomic::AtomicI64::new(100_000);
        ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: Url::parse("http://forge.local/o/r/issues/1").unwrap(),
            body: "@agent --agent=custom go".into(),
            author: "alice".into(),
            repository: repo.into(),
            comment_id: Some(COMMENT_ID.fetch_add(1, Ordering::Relaxed)),
            review_id: None,
            number: Some(1),
            is_pull_request: false,
            linked_issue: None,
            event: "issue_comment".into(),
            title: None,
            reply_target: Default::default(),
        }
    }

    /// Build a dispatcher without touching the network. The scheduler loop is
    /// started but stays idle because no job is submitted.
    pub(super) fn dispatcher_for(config: Config, dir: &std::path::Path) -> Arc<Dispatcher> {
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir).unwrap());
        Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions,
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap()
    }

    pub(super) fn explicit_config(dir: &std::path::Path) -> Config {
        let mut config = test_config(dir);
        config.users.clear();
        config.forges.forgejo = Some(crate::config::ForgejoConfig {
            bot_username: Some("shylock-bot".into()),
            ..Default::default()
        });
        // The executor resolves every explicit host_user at startup, so give
        // the test a passwd fixture with the accounts it configures.
        let passwd = dir.join("passwd");
        std::fs::write(
            &passwd,
            format!(
                "agent:x:1000:1000::{}:/bin/bash\nreviewer:x:1001:1001::{}:/bin/bash\n",
                dir.join("home/agent").display(),
                dir.join("home/reviewer").display()
            ),
        )
        .unwrap();
        config.executor.passwd_file = passwd;
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let user = |role, host: &str, agent: Option<&str>| crate::config::UserConfig {
            role,
            host_user: host.into(),
            agent: agent.map(str::to_owned),
            agent_model: None,
            token: None,
        };
        config.users.insert(
            "shylock-bot".into(),
            user(crate::config::UserRole::Default, "agent", Some("custom")),
        );
        config.users.insert(
            "shylock-reviewer".into(),
            user(crate::config::UserRole::Reviewer, "reviewer", None),
        );
        config
    }

    #[tokio::test]
    async fn route_uses_the_default_user_login() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let dispatcher = dispatcher_for(config, dir.path());

        let msg = message("o/r");
        let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
        assert_eq!(mention.agent.as_deref(), Some("custom"));
        assert_eq!(agent, "custom");

        let mut ignored = message("o/r");
        ignored.body = "no mention".into();
        assert!(dispatcher.route(&ignored).unwrap().is_none());
    }

    #[tokio::test]
    async fn repository_agent_selection_is_scoped_and_mentions_take_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = dispatcher_for(explicit_config(dir.path()), dir.path());
        dispatcher.set_user_agent("shylock-bot", Some("claude".into()));
        dispatcher
            .set_repository_settings(
                "o/r",
                "shylock-bot",
                Some(UserAgentSettings {
                    agent: Some("codex".into()),
                    ..Default::default()
                }),
            )
            .unwrap();
        let mut msg = message("o/r");
        msg.body = "@shylock-bot go".into();
        assert_eq!(dispatcher.route(&msg).unwrap().unwrap().1, "codex");
        msg.repository = "o/other".into();
        assert_eq!(dispatcher.route(&msg).unwrap().unwrap().1, "claude");
        msg.repository = "o/r".into();
        msg.body = "@shylock-bot --agent=custom go".into();
        assert_eq!(dispatcher.route(&msg).unwrap().unwrap().1, "custom");
        msg.body = "@shylock-reviewer go".into();
        assert_eq!(
            dispatcher.route(&msg).unwrap().unwrap().1,
            dispatcher.default_agent_name()
        );
    }

    #[tokio::test]
    async fn route_selects_the_addressed_user() {
        let dir = tempfile::tempdir().unwrap();
        let config = explicit_config(dir.path());
        let dispatcher = dispatcher_for(config, dir.path());

        // The default user's configured adapter wins over the registry default.
        let mut to_default = message("o/r");
        to_default.body = "@shylock-bot do it".into();
        let (mention, agent) = dispatcher.route(&to_default).unwrap().unwrap();
        assert_eq!(mention.message, "do it");
        assert_eq!(agent, "custom");

        dispatcher.set_user_agent("shylock-bot", Some("claude".into()));
        assert_eq!(dispatcher.route(&to_default).unwrap().unwrap().1, "claude");
        assert_eq!(dispatcher.user_agent("shylock-reviewer"), None);

        // An explicit `--agent` still takes precedence.
        to_default.body = "@shylock-bot --agent=codex do it".into();
        let (_, agent) = dispatcher.route(&to_default).unwrap().unwrap();
        assert_eq!(agent, "codex");

        dispatcher.set_user_agent("shylock-bot", None);
        to_default.body = "@shylock-bot do it".into();
        assert_eq!(dispatcher.route(&to_default).unwrap().unwrap().1, "custom");

        // A reviewer with no adapter uses the registry default.
        let mut to_reviewer = message("o/r");
        to_reviewer.body = "@shylock-reviewer please review".into();
        let (mention, agent) = dispatcher.route(&to_reviewer).unwrap().unwrap();
        assert_eq!(mention.message, "please review");
        assert_eq!(agent, dispatcher.default_agent_name());

        // A body that addresses no configured user is ignored.
        let mut none = message("o/r");
        none.body = "@someone-else hi".into();
        assert!(dispatcher.route(&none).unwrap().is_none());

        // Addressing two users is rejected instead of routed arbitrarily.
        let mut both = message("o/r");
        both.body = "@shylock-bot and @shylock-reviewer".into();
        assert!(dispatcher.route(&both).is_err());
    }

    #[tokio::test]
    async fn host_user_follows_the_addressed_explicit_user() {
        let dir = tempfile::tempdir().unwrap();
        let config = explicit_config(dir.path());
        let dispatcher = dispatcher_for(config, dir.path());

        let mut to_default = message("o/r");
        to_default.body = "@shylock-bot do it".into();
        let user = dispatcher.inner.recipient_for(&to_default);
        assert_eq!(user.id, "shylock-bot");
        assert_eq!(user.host_user, "agent");

        let mut to_reviewer = message("o/r");
        to_reviewer.body = "@shylock-reviewer review".into();
        let user = dispatcher.inner.recipient_for(&to_reviewer);
        assert_eq!(user.id, "shylock-reviewer");
        assert_eq!(user.host_user, "reviewer");

        // An automatic trigger without a mention targets the default user.
        let mut auto = message("o/r");
        auto.body = "no mention here".into();
        assert_eq!(dispatcher.inner.recipient_for(&auto).id, "shylock-bot");

        // A persisted id resolves to the same user, and an unknown one is
        // rejected rather than substituted.
        assert_eq!(
            dispatcher
                .inner
                .user_for(Some("shylock-reviewer"))
                .unwrap()
                .id,
            "shylock-reviewer"
        );
        assert!(dispatcher.inner.user_for(Some("ghost")).is_err());
    }

    #[tokio::test]
    async fn shared_host_roles_route_to_independent_checkouts() {
        use crate::config::UserRole;
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        let mut planner = config.users["shylock-reviewer"].clone();
        planner.role = UserRole::Planner;
        config.users.insert("planner".into(), planner);
        let dispatcher = dispatcher_for(config, dir.path());
        let checkout = |login: &str, role| {
            let mut msg = message("o/r");
            msg.body = format!("@{login} do it");
            let user = dispatcher.inner.recipient_for(&msg);
            assert_eq!(user.role, role);
            assert_eq!(user.host_user, "reviewer");
            let path = dispatcher.inner.workspaces.path_for_run(
                &msg,
                Some(&user.host_user),
                Some(&user.id),
                None,
            );
            assert_eq!(path.parent().unwrap(), dir.path().join("home/reviewer"));
            path
        };
        let review = checkout("shylock-reviewer", UserRole::Reviewer);
        assert_ne!(review, checkout("planner", UserRole::Planner));
        assert_eq!(review, checkout("shylock-reviewer", UserRole::Reviewer));
    }

    #[tokio::test]
    async fn user_for_requires_a_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = dispatcher_for(test_config(dir.path()), dir.path());
        assert!(dispatcher.inner.user_for(None).is_err());
    }

    /// A signed forge event has no mention to select an adapter, so it must
    /// continue the conversation's own agent instead of snapping back to the
    /// registry default (issue #137).
    #[tokio::test]
    async fn auto_trigger_reuses_the_conversations_previous_agent() {
        let dir = tempfile::tempdir().unwrap();
        let config = explicit_config(dir.path());
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mut auto = message("o/r");
        auto.body = "Investigate the failed CI run".into();
        auto.author = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();

        // A thread with no history still uses the registry default.
        assert_eq!(
            dispatcher.auto_trigger_agent(&auto),
            dispatcher.default_agent_name()
        );

        // Seed the conversation with a run by a non-default adapter, as an
        // earlier human mention with `--agent=custom` would have.
        let user = dispatcher.inner.recipient_for(&auto);
        let job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: auto.clone(),
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: None,
                message: "resolve".into(),
            },
            agent: "custom".into(),
            user_id: Some(user.id.clone()),
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        sessions.begin(&job).unwrap();

        assert_eq!(dispatcher.auto_trigger_agent(&auto), "custom");

        // A remembered adapter that is no longer registered cannot strand the
        // trigger; the default is used instead.
        let mut removed = auto.clone();
        removed.number = Some(2);
        let user = dispatcher.inner.recipient_for(&removed);
        let job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: removed.clone(),
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: None,
                message: "resolve".into(),
            },
            agent: "ghost".into(),
            user_id: Some(user.id.clone()),
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        sessions.begin(&job).unwrap();
        assert_eq!(
            dispatcher.auto_trigger_agent(&removed),
            dispatcher.default_agent_name()
        );
    }

    #[tokio::test]
    async fn acknowledges_when_the_job_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("custom".into()),
                    message: "go".into(),
                },
                "custom",
            )
            .await
            .unwrap();
        wait_for_drain(&sessions).await;

        let comments = api.comments();
        assert_eq!(comments.len(), 1, "exactly one acknowledgement");
        assert!(comments[0].1.starts_with("forge-bot: 🤖 On it"));
        assert!(comments[0].1.contains("custom"));
    }

    #[tokio::test]
    async fn result_reply_has_bot_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.result = true;
        config.policy.allow_all = true;
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                ForgeMessage {
                    forge: ForgeKind::GitHub,
                    ..untracked_pr()
                },
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("custom".into()),
                    message: "go".into(),
                },
                "custom",
            )
            .await
            .unwrap();
        wait_for_drain(&sessions).await;

        for _ in 0..100 {
            if !api.comments().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let comments = api.comments();
        assert_eq!(comments.len(), 1);
        assert!(
            comments[0]
                .1
                .starts_with("forge-bot: 🤖 Agent **custom** ✅ finished")
        );
    }

    /// Forge API that records the reply target of every reply, so tests can
    /// assert that a mention is answered in its own thread.
    #[derive(Default)]
    struct ThreadAwareApi {
        replies: std::sync::Mutex<Vec<crate::forge::ReplyTarget>>,
    }

    #[async_trait::async_trait]
    impl ForgeApi for ThreadAwareApi {
        async fn post_comment(
            &self,
            _location: &url::Url,
            _body: &str,
        ) -> crate::error::Result<()> {
            unreachable!("thread-aware API must reply through `reply`")
        }

        async fn reply(&self, message: &ForgeMessage, _body: &str) -> crate::error::Result<()> {
            self.replies
                .lock()
                .unwrap()
                .push(message.reply_target.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn review_mention_acknowledgement_stays_in_thread() {
        use crate::forge::{ReplyTarget, ReviewCommentTarget};

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(ThreadAwareApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mut message = message("o/r");
        message.is_pull_request = true;
        message.number = Some(22);
        message.location = Url::parse("http://forge.local/o/r/pulls/22#issuecomment-1").unwrap();
        message.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
            review_id: 9,
            path: "src/lib.rs".into(),
            line: 4,
            extra_lines_count: 0,
        });

        dispatcher
            .submit(
                message,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("custom".into()),
                    message: "go".into(),
                },
                "custom",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let replies = api.replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 1, "exactly one acknowledgement");
        assert!(matches!(
            replies[0],
            ReplyTarget::ReviewComment(ReviewCommentTarget { review_id: 9, .. })
        ));
    }

    #[tokio::test]
    async fn submit_persists_and_runs_custom_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec!["-c".into(), r#"cat >/dev/null; echo verified"#.into()]),
                ..Default::default()
            },
        );
        config.policy.allow_all = true;
        let config = Arc::new(config);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        let id = dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("custom".into()),
                    message: "go".into(),
                },
                "custom",
            )
            .await
            .unwrap();
        assert!(!id.unwrap().is_nil());

        // Wait for the worker to finish.
        for _ in 0..100 {
            if sessions.pending_jobs().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(sessions.pending_jobs().unwrap().is_empty());
        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(true));
    }

    #[tokio::test]
    async fn unknown_agent_is_reported_in_the_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        let config = Arc::new(config);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        // A typo in the requested agent name is a caller error, so it must be
        // reported in the thread instead of being silently dropped.
        let error = dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("pi-rcp".into()),
                    message: "go".into(),
                },
                "pi-rcp",
            )
            .await
            .unwrap_err();
        assert!(matches!(error, BotError::UnknownAgent(ref name) if name == "pi-rcp"));

        let comments = api.comments();
        assert_eq!(comments.len(), 1, "the invalid call is reported once");
        let body = &comments[0].1;
        assert!(body.contains("Unknown agent `pi-rcp`"), "body: {body}");
        assert!(body.contains("Did you mean `pi-rpc`?"), "body: {body}");
        assert!(body.contains("Available agents:"), "body: {body}");
        assert!(body.contains("pi-rpc"), "body: {body}");
        assert!(sessions.pending_jobs().unwrap().is_empty());
        assert!(
            sessions
                .get(&SessionStore::key(&message("o/r"), Some("default")))
                .is_none()
        );
    }

    #[test]
    fn unknown_agent_message_suggests_a_typo_and_lists_agents() {
        let available: Vec<String> = ["codex", "agy", "pi-rpc", "claude"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();

        let with_suggestion = unknown_agent_message("pi-rcp", &available);
        assert!(with_suggestion.contains("Did you mean `pi-rpc`?"));
        assert!(with_suggestion.contains("Available agents: codex, agy, pi-rpc, claude."));

        let without_suggestion = unknown_agent_message("totally-unrelated", &available);
        assert!(!without_suggestion.contains("Did you mean"));
        assert!(without_suggestion.contains("Unknown agent `totally-unrelated`."));
    }

    #[test]
    fn permission_failure_is_user_facing() {
        let job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: message("o/r"),
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: None,
                message: "x".into(),
            },
            agent: "pi-rpc".into(),
            user_id: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        let outcome = permission_aware_failure(
            &job,
            &BotError::ForgePermissionDenied("forge returned 403".into()),
        );
        assert!(!outcome.success);
        assert!(outcome.summary.contains("Permission Deny"));
        assert!(outcome.summary.contains("o/r"));
    }

    #[tokio::test]
    async fn unauthorized_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(test_config(dir.path()));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions,
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        let err = dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "go".into(),
                },
                "codex",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BotError::Unauthorized(_)));
    }

    /// Forge API that records every comment, so tests can assert on replies.
    #[derive(Default)]
    struct RecordingApi {
        comments: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingApi {
        fn comments(&self) -> Vec<String> {
            self.comments.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl ForgeApi for RecordingApi {
        async fn post_comment(&self, _location: &url::Url, body: &str) -> crate::error::Result<()> {
            self.comments.lock().unwrap().push(body.to_owned());
            Ok(())
        }
    }

    /// Forge API that supports editing the tracked status comment, so tests
    /// can prove the acknowledgement is updated in place across fallbacks.
    #[derive(Default)]
    struct EditableApi {
        original_replies: Mutex<Vec<String>>,
        comments: std::sync::Mutex<Vec<String>>,
    }

    impl EditableApi {
        fn comments(&self) -> Vec<String> {
            self.comments.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl ForgeApi for EditableApi {
        async fn post_comment(&self, _location: &url::Url, body: &str) -> crate::error::Result<()> {
            self.comments.lock().unwrap().push(body.to_owned());
            Ok(())
        }

        async fn reply_tracked(
            &self,
            _message: &ForgeMessage,
            body: &str,
        ) -> crate::error::Result<Option<String>> {
            self.original_replies.lock().unwrap().push(body.to_owned());
            let mut comments = self.comments.lock().unwrap();
            comments.push(body.to_owned());
            Ok(Some((comments.len() - 1).to_string()))
        }

        async fn update_reply(
            &self,
            _message: &ForgeMessage,
            comment_id: &str,
            body: &str,
        ) -> crate::error::Result<()> {
            let index: usize = comment_id.parse().expect("comment id");
            let mut comments = self.comments.lock().unwrap();
            comments[index] = body.to_owned();
            Ok(())
        }
    }

    /// Test agent that blocks in `run` until released by a follow-up, recording
    /// every injected message so tests can prove mid-run delivery.
    struct SteeringAgent {
        runs: std::sync::atomic::AtomicUsize,
        release: tokio::sync::Notify,
        steers: std::sync::Mutex<Vec<String>>,
        prompts: std::sync::Mutex<Vec<String>>,
        release_after: usize,
        recipients: std::sync::Mutex<Vec<(bool, String)>>,
        contexts: std::sync::Mutex<Vec<(String, String)>>,
        ready: std::sync::atomic::AtomicBool,
        uncertain: bool,
    }

    impl SteeringAgent {
        fn new() -> Self {
            Self {
                runs: std::sync::atomic::AtomicUsize::new(0),
                release: tokio::sync::Notify::new(),
                steers: std::sync::Mutex::new(Vec::new()),
                prompts: std::sync::Mutex::new(Vec::new()),
                release_after: 1,
                recipients: std::sync::Mutex::new(Vec::new()),
                contexts: std::sync::Mutex::new(Vec::new()),
                ready: std::sync::atomic::AtomicBool::new(true),
                uncertain: false,
            }
        }

        fn runs(&self) -> usize {
            self.runs.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn steers(&self) -> Vec<String> {
            self.steers.lock().unwrap().clone()
        }

        fn contexts(&self) -> Vec<(String, String)> {
            self.contexts.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Agent for SteeringAgent {
        fn name(&self) -> &str {
            "steering"
        }

        async fn run(
            &self,
            _request: &AgentRequest,
            context: &AgentContext,
        ) -> Result<AgentOutcome> {
            self.recipients
                .lock()
                .unwrap()
                .push((context.automatic_event, context.requester.clone()));
            self.contexts.lock().unwrap().push((
                context.repository.clone(),
                context.workspace.to_string_lossy().into_owned(),
            ));
            context.record_compression();
            context.report_context(Some(32_000), Some(128_000));
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.release.notified().await;
            Ok(AgentOutcome::success("done", Duration::ZERO))
        }

        async fn follow_up(
            &self,
            request: &AgentRequest,
            context: &AgentContext,
        ) -> Result<Option<crate::agent::SteerReceipt>> {
            if !self.ready.load(Ordering::SeqCst) {
                return Ok(None);
            }
            self.recipients
                .lock()
                .unwrap()
                .push((context.automatic_event, context.requester.clone()));
            self.prompts
                .lock()
                .unwrap()
                .push(build_follow_up_prompt(request, context));
            let mut steers = self.steers.lock().unwrap();
            steers.push(request.message.clone());
            if steers.len() >= self.release_after {
                self.release.notify_one();
            }
            Ok(Some(if self.uncertain {
                crate::agent::SteerReceipt::uncertain()
            } else {
                crate::agent::SteerReceipt::merged()
            }))
        }
    }

    #[tokio::test]
    async fn follow_up_received_before_adapter_readiness_is_retried() {
        check_startup_follow_up(false, false).await;
    }

    #[tokio::test]
    async fn implicit_follow_up_joins_the_ready_fallback() {
        check_startup_follow_up(true, false).await;
    }

    #[tokio::test]
    async fn uncertain_retried_follow_up_is_not_replayed() {
        check_startup_follow_up(false, true).await;
    }

    async fn check_startup_follow_up(fallback: bool, uncertain: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = if fallback {
            capacity_config(dir.path())
        } else {
            test_config(dir.path())
        };
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agent_sequence = if fallback {
            vec!["capacity-agent".into(), "steering".into()]
        } else {
            vec!["steering".into()]
        };
        let requested = if fallback {
            "capacity-agent"
        } else {
            "steering"
        };
        let config = Arc::new(config);

        let steering = Arc::new(SteeringAgent {
            uncertain,
            ..SteeringAgent::new()
        });
        steering.ready.store(false, Ordering::SeqCst);
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        // Keep the fallback deterministic: only the test agent is available.
        for name in registry.names() {
            if name != "steering" && !(fallback && name == "capacity-agent") {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        // First mention starts the run, which blocks until steered.
        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "first".into(),
                },
                requested,
            )
            .await
            .unwrap();
        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "second".into(),
                },
                requested,
            )
            .await
            .unwrap();
        // The first run is held open but its protocol is not ready yet.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(steering.steers().is_empty());
        assert_eq!(steering.runs(), 1);
        let live = dispatcher.threads().unwrap();
        assert_eq!(live[0].context_percent, Some(25.0));
        assert_eq!(live[0].context_compressions, Some(1));
        assert_eq!(live[0].preset_context_percent, Some(0.11953125)); // 153 fixed tokens
        steering.ready.store(true, Ordering::SeqCst);
        if fallback {
            // Explicitly selecting the original adapter must not steer its fallback.
            let mut explicit = sessions
                .pending_jobs()
                .unwrap()
                .into_iter()
                .find(|job| job.mention.message == "second")
                .unwrap();
            explicit.mention.agent = Some(requested.into());
            assert!(!dispatcher.inner.try_merge_follow_up(&explicit).await);
            explicit.mention.agent = None;
            explicit.mention.model = Some("required-model".into());
            assert!(!dispatcher.inner.try_merge_follow_up(&explicit).await);
            explicit.mention.model = None;
            explicit.mention.effort = Some("high".into());
            assert!(!dispatcher.inner.try_merge_follow_up(&explicit).await);
        }
        tokio::time::timeout(Duration::from_secs(5), wait_for_drain(&sessions))
            .await
            .unwrap();
        assert_eq!(
            steering.runs(),
            1,
            "the queued follow-up must not launch a second run"
        );
        assert_eq!(steering.steers(), vec!["second".to_owned()]);
        let stored = SessionStore::open(dir.path())
            .unwrap()
            .list()
            .pop()
            .unwrap();
        assert_eq!(stored.runs.len(), 1);
        let run = &stored.runs[0];
        assert_eq!(run.follow_up_prompts.len(), 1);
        assert_eq!(run.preset_tokens, Some(5));
        let reopened = status::snapshot(vec![stored.clone()], vec![]);
        assert_eq!(reopened[0].preset_context_percent, Some(0.00390625));
        assert_eq!(reopened[0].context_compressions, Some(1));
        let prompts = [run.prompt.as_deref().unwrap(), &run.follow_up_prompts[0]];
        insta::assert_snapshot!(
            "startup_follow_up",
            prompts
                .join("\n")
                .replace(dir.path().to_str().unwrap(), "[root]")
        );
        assert_eq!(dispatcher.capacity().queued, 0);
    }

    #[tokio::test]
    async fn failed_run_updates_retry_only_storage_and_never_replay_deliveries() {
        use rusqlite::functions::FunctionFlags;

        for persistent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config(dir.path());
            config.policy.allow_all = true;
            config.reply.ack = true;
            config.agent_sequence = vec!["steering".into()];
            let config = Arc::new(config);
            let steering = Arc::new(SteeringAgent::new());
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("steering", steering.clone());
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingForgeApi::new());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(registry),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            let submit = |body: &str| {
                let mention = crate::mention::extract_mention(
                    &format!("@agent --agent=steering {body}"),
                    "@agent",
                )
                .unwrap();
                dispatcher.submit(message("o/r"), mention, "steering")
            };
            submit("first").await.unwrap();
            wait_for_counter(&steering.runs, 1).await;

            let run_id = sessions.list()[0].runs[0].job_id;
            assert!(sessions.live_output(run_id).is_some());

            // State outside the transaction survives RAISE(ABORT). Fail the
            // first attempt at each update regardless of which arrives first.
            let attempts = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
            let counters = attempts.clone();
            sessions
                .db
                .read(|db| {
                    db.create_scalar_function(
                        "fail_update",
                        1,
                        FunctionFlags::SQLITE_UTF8,
                        move |ctx| {
                            let index = usize::from(ctx.get::<bool>(0)?);
                            Ok(counters[index].fetch_add(1, Ordering::SeqCst) == 0 || persistent)
                        },
                    )?;
                    db.execute_batch(
                        "CREATE TEMP TRIGGER fail BEFORE UPDATE ON runs
                    WHEN fail_update(OLD.finished_at IS NULL AND NEW.finished_at IS NOT NULL)
                    BEGIN SELECT RAISE(ABORT, 'run update failure'); END",
                    )?;
                    Ok(())
                })
                .unwrap();
            submit("second").await.unwrap();
            wait_for_drain(&sessions).await;
            wait_for_capacity(&dispatcher, |c| c.busy == 0 && c.queued == 0).await;
            assert_eq!(steering.runs(), 1);
            assert_eq!(steering.steers(), ["second"]);
            assert!(sessions.live_output(run_id).is_none());
            for counter in attempts.iter() {
                assert_eq!(
                    counter.load(Ordering::SeqCst),
                    if persistent { 3 } else { 2 }
                );
            }

            let reopened = SessionStore::open(dir.path()).unwrap();
            assert!(reopened.recover_jobs(|_| false).unwrap().is_empty());
            let comments = api.comments();
            let warnings = comments
                .iter()
                .filter(|(_, body)| body.contains("reconcile the database"))
                .count();
            if persistent {
                assert_eq!(warnings, 2);
                assert!(
                    !comments
                        .iter()
                        .any(|(_, body)| body.contains("Merged into"))
                );
            } else {
                assert_eq!(warnings, 0);
                let history = reopened.list();
                assert_eq!(history[0].runs.len(), 1);
                assert_eq!(history[0].runs[0].success, Some(true));
                assert_eq!(history[0].runs[0].follow_up_prompts.len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn same_thread_follow_up_is_merged_into_the_running_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agent_sequence = vec!["steering".into()];
        let config = Arc::new(config);

        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        // Keep the fallback deterministic: only the test agent is available.
        for name in registry.names() {
            if name != "steering" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        // First mention starts the run, which blocks until steered.
        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("steering".into()),
                    message: "first".into(),
                },
                "steering",
            )
            .await
            .unwrap();
        for _ in 0..500 {
            if steering.runs() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(steering.runs(), 1);

        let mut settings_job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: Some("steering".into()),
            configured_model_agent: Some("steering".into()),
            id: Uuid::new_v4(),
            message: message("o/r"),
            mention: crate::mention::extract_mention("@agent --model=inline-model go", "@agent")
                .unwrap(),
            agent: "steering".into(),
            user_id: Some("default".into()),
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        assert!(!dispatcher.inner.try_merge_follow_up(&settings_job).await);
        settings_job.mention.model = None;
        settings_job.mention.effort = Some("high".into());
        assert!(!dispatcher.inner.try_merge_follow_up(&settings_job).await);
        assert!(steering.steers().is_empty());
        settings_job.mention.effort = None;
        settings_job.mention.ascension = Some(1);
        assert!(!dispatcher.inner.try_merge_follow_up(&settings_job).await);
        settings_job.mention.ascension = None;
        settings_job.navigator_follow_up = true;
        assert!(!dispatcher.inner.try_merge_follow_up(&settings_job).await);
        settings_job.navigator_follow_up = false;
        for repository in ["", "o/r"] {
            for (model, effort, fast_mode) in [
                (Some("new-admin-model"), None, false),
                (None, Some("high"), false),
                (None, None, true),
            ] {
                let settings = UserAgentSettings {
                    agent: Some("steering".into()),
                    model: model.map(str::to_owned),
                    effort: effort.map(str::to_owned),
                    fast_mode,
                };
                if repository.is_empty() {
                    dispatcher.set_user_settings("default", settings).unwrap();
                } else {
                    dispatcher
                        .set_repository_settings(repository, "default", Some(settings))
                        .unwrap();
                }
                assert!(
                    !dispatcher.inner.try_merge_follow_up(&settings_job).await,
                    "admin changes must start a new run rather than steer the old process"
                );
                if repository.is_empty() {
                    dispatcher
                        .set_user_settings("default", UserAgentSettings::default())
                        .unwrap();
                } else {
                    dispatcher
                        .set_repository_settings(repository, "default", None)
                        .unwrap();
                }
            }
        }
        settings_job.agent = "custom".into();
        assert!(
            !dispatcher.inner.try_merge_follow_up(&settings_job).await,
            "an adapter change must not steer the previous adapter"
        );
        settings_job.agent = "steering".into();
        assert!(steering.steers().is_empty());

        dispatcher
            .set_repository_settings(
                "other/repo",
                "default",
                Some(UserAgentSettings {
                    agent: Some("steering".into()),
                    model: Some("unrelated-model".into()),
                    fast_mode: true,
                    effort: Some("high".into()),
                }),
            )
            .unwrap();
        let mut follow_up = message("o/r");
        follow_up.author = "other-bot".into();
        // Second mention in the same thread is merged into that run.
        dispatcher
            .submit(
                follow_up,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("steering".into()),
                    message: "second".into(),
                },
                "steering",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        assert_eq!(
            steering.runs(),
            1,
            "the follow-up must not start a second run"
        );
        assert_eq!(steering.steers(), vec!["second".to_owned()]);
        assert_eq!(
            *steering.recipients.lock().unwrap(),
            vec![(false, "alice".into()), (false, "other-bot".into())]
        );
        let comments = api.comments();
        assert!(
            comments.iter().any(|(_, body)| body
                == "forge-bot: 📎 Merged into the current run. Follow-up from other-bot."),
            "the thread should show the merge notice and its author: {comments:?}"
        );
    }

    #[tokio::test]
    async fn recovered_effort_steers_a_running_non_default_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["steering".into()];
        // The settings owner stays Codex even though the conversation selects
        // the non-default steering adapter.
        config.users.get_mut("default").unwrap().agent = Some("codex".into());
        let config = Arc::new(config);

        let first_message = message("o/r");
        let key = SessionStore::key(&first_message, Some("default"));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        sessions
            .db
            .write(|db| {
                db.execute(
                    "INSERT INTO conversation_selections VALUES (?1,?2)",
                    [
                        key,
                        serde_json::json!({
                            "agent": "steering",
                            "recovered_effort": "high",
                            "effort_checked": true
                        })
                        .to_string(),
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        for name in registry.names() {
            if name != "steering" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(RecordingForgeApi::new()),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                first_message,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "first".into(),
                },
                "steering",
            )
            .await
            .unwrap();
        for _ in 0..500 {
            if steering.runs() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(steering.runs(), 1);
        let pending = sessions.pending_jobs().unwrap();
        assert_eq!(
            pending[0].model_agent.as_deref(),
            Some("codex"),
            "the first job's settings owner must remain Codex"
        );

        // Codex owns the admin settings, but steering owns the recovered effort.
        // A plain follow-up must compare against the same effective launch
        // settings and steer instead of queueing behind the running turn.
        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "second".into(),
                },
                "steering",
            )
            .await
            .unwrap();
        wait_for_drain(&sessions).await;
        assert_eq!(
            steering.runs(),
            1,
            "the follow-up must not start a second run"
        );
        assert_eq!(steering.steers(), vec!["second".to_owned()]);
    }

    #[tokio::test]
    async fn failed_auto_checkpoint_preserves_routing_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        config.users.get_mut("default").unwrap().agent = Some("codex".into());
        config.agent_sequence = vec!["custom".into()];
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let dispatcher = dispatcher_for(config.clone(), dir.path());
        let mut plain = message("o/r");
        plain.is_pull_request = true;
        plain.body = "@agent go".into();
        let mut event = plain.clone();
        event.author = AUTO_TRIGGER_AUTHOR.into();
        event.event = "action_run_failure".into();
        event.comment_id = None;
        let check = |dispatcher: &Dispatcher| {
            assert_eq!(dispatcher.route(&plain).unwrap().unwrap().1, "codex");
            assert!(
                dispatcher
                    .inner
                    .sessions
                    .conversation_selection(&plain, Some("default"))
                    .is_none()
            );
            assert!(dispatcher.inner.sessions.pending_jobs().unwrap().is_empty());
            assert!(dispatcher.sessions().is_empty());
            assert!(!dispatcher.auto().is_seen("ci:o/r:88:1").unwrap());
        };
        check(&dispatcher);
        let agent = dispatcher.auto_trigger_agent(&event);
        assert_eq!(agent, "custom");
        let blocked = dispatcher.database();
        blocked.block_inserts("auto_triggers");
        let mention = Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: None,
            message: "repair".into(),
        };
        assert!(
            dispatcher
                .submit_auto(event, mention, &agent, "trusted", "ci:o/r:88:1".into())
                .await
                .is_err()
        );
        check(&dispatcher);
        blocked.unblock_inserts();
        drop(dispatcher);
        check(&dispatcher_for(config, dir.path()));
    }

    /// An automatic trigger merged into a live run names its origin, so the
    /// thread can tell it apart from a human follow-up.
    #[tokio::test]
    async fn automatic_jobs_preserve_origin_for_fresh_and_merged_runs() {
        for event in ["merge_conflict", "action_run_failure"] {
            for fresh_auto in [false, true] {
                check_auto_recipients(event, fresh_auto).await;
            }
        }
    }

    async fn check_auto_recipients(event: &str, fresh_auto: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agent_sequence = vec!["steering".into()];
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        let config = Arc::new(config);

        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        for name in registry.names() {
            if name != "steering" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mut first = message("o/r");
        first.is_pull_request = true;
        first.location = Url::parse("http://forge.local/o/r/pulls/1#issuecomment-1").unwrap();
        if fresh_auto {
            first.author = AUTO_TRIGGER_AUTHOR.into();
            first.event = event.into();
            first.comment_id = None;
            first.location.set_fragment(None);
        }
        let mention = Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: Some("steering".into()),
            message: "first".into(),
        };
        let blocked = dispatcher.database();
        if fresh_auto {
            blocked.block_inserts("auto_triggers");
            assert!(
                dispatcher
                    .submit_auto(
                        first.clone(),
                        mention.clone(),
                        "steering",
                        "trusted",
                        "initial".into()
                    )
                    .await
                    .is_err()
            );
            assert!(sessions.pending_jobs().unwrap().is_empty());
            assert!(!dispatcher.auto().is_seen("initial").unwrap());
            blocked.unblock_inserts();
            dispatcher
                .submit_auto(first, mention, "steering", "trusted", "initial".into())
                .await
                .unwrap();
        } else {
            dispatcher.submit(first, mention, "steering").await.unwrap();
        }
        for _ in 0..500 {
            if steering.runs() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(steering.runs(), 1);

        // An automatic CI/conflict trigger arrives while the run is live and
        // is merged into it instead of starting a second run.
        let mut auto = message_at("o/r", 1);
        auto.author = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        auto.event = event.into();
        auto.is_pull_request = true;
        auto.location = Url::parse("http://forge.local/o/r/pulls/1").unwrap();
        auto.comment_id = None;
        auto.location.set_fragment(None);
        let resolve = Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: Some("steering".into()),
            message: "resolve".into(),
        };
        blocked.block_inserts("auto_triggers");
        assert!(
            dispatcher
                .submit_auto(
                    auto.clone(),
                    resolve.clone(),
                    "steering",
                    "trusted",
                    "event".into()
                )
                .await
                .is_err()
        );
        assert_eq!(sessions.pending_jobs().unwrap().len(), 1);
        assert!(!dispatcher.auto().is_seen("event").unwrap());
        blocked.unblock_inserts();
        dispatcher
            .submit_auto(auto, resolve, "steering", "trusted", "event".into())
            .await
            .unwrap();

        wait_for_drain(&sessions).await;
        let restarted =
            AutoTrigger::new(crate::database::Database::open(&config.session.dir).unwrap());
        assert!(restarted.is_seen("event").unwrap());
        assert_eq!(restarted.is_seen("initial").unwrap(), fresh_auto);

        assert_eq!(
            *steering.recipients.lock().unwrap(),
            vec![
                (
                    fresh_auto,
                    if fresh_auto {
                        AUTO_TRIGGER_AUTHOR.into()
                    } else {
                        "alice".into()
                    }
                ),
                (true, AUTO_TRIGGER_AUTHOR.into())
            ]
        );
        let comments = api.comments();
        assert!(
            comments.iter().any(|(_, body)| body
                == &format!(
                    "forge-bot: 📎 Merged into the current run. Triggered by {}.",
                    if event == "merge_conflict" {
                        "a merge conflict"
                    } else {
                        "a failed CI run"
                    }
                )),
            "the merged acknowledgement must name the automatic trigger: {comments:?}"
        );
    }

    /// The merged acknowledgement names every automatic origin (and the author
    /// for a human follow-up).
    #[test]
    fn merged_notice_names_the_trigger() {
        let auto_job = |event: &str| Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: ForgeMessage {
                forge: crate::location::ForgeKind::Forgejo,
                location: Url::parse("http://forge.local/o/r/pulls/1").unwrap(),
                body: String::new(),
                author: crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into(),
                repository: "o/r".into(),
                comment_id: None,
                review_id: None,
                number: Some(1),
                is_pull_request: true,
                linked_issue: None,
                event: event.into(),
                title: None,
                reply_target: Default::default(),
            },
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: None,
                message: "x".into(),
            },
            agent: "codex".into(),
            user_id: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        let notice = "📎 Merged into the current run.";
        assert_eq!(
            merged_notice(&auto_job("action_run_failure"), notice),
            "📎 Merged into the current run. Triggered by a failed CI run."
        );
        assert_eq!(
            merged_notice(&auto_job("merge_conflict"), notice),
            "📎 Merged into the current run. Triggered by a merge conflict."
        );
        assert_eq!(
            merged_notice(&auto_job("future_event"), notice),
            "📎 Merged into the current run. Triggered by an automatic forge event."
        );

        let mut human = auto_job("issue_comment");
        human.message.author = "shylock".into();
        assert_eq!(
            merged_notice(&human, notice),
            "📎 Merged into the current run. Follow-up from shylock."
        );
    }

    #[tokio::test]
    async fn non_steerable_agent_keeps_the_queueing_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agents.overrides.insert(
            "plain".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);
        let registry = crate::agent::fixtures::registry(&config);
        let plain = registry.get("plain").unwrap();
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions,
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        let job = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: message("o/r"),
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: Some("plain".into()),
                message: "second".into(),
            },
            agent: "plain".into(),
            user_id: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        let key = job.session_key();
        dispatcher.inner.running.lock().unwrap().insert(
            key,
            RunningAgent {
                job_id: Uuid::new_v4(),
                name: "plain".into(),
                requested_agent: "plain".into(),
                agent: plain,
                context: AgentContext {
                    repository: "o/r".into(),
                    issue_number: Some(1),
                    ..Default::default()
                },
            },
        );

        // The fixture adapter returns `None`, so the scheduler queues instead.
        assert!(!dispatcher.inner.try_merge_follow_up(&job).await);
    }

    pub(super) async fn wait_for_drain(sessions: &SessionStore) {
        for _ in 0..200 {
            if sessions.pending_jobs().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sessions.pending_jobs().unwrap().is_empty());
    }

    /// Registry with every built-in disabled, so fallback order is
    /// deterministic in tests.
    fn isolated_registry(config: &Config, keep: &[&str]) -> Arc<AgentRegistry> {
        let registry = crate::agent::fixtures::registry(config);
        for name in registry.names() {
            if !keep.contains(&name.as_str()) {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        Arc::new(registry)
    }

    fn capacity_config(dir: &std::path::Path) -> Config {
        let mut config = test_config(dir);
        config.policy.allow_all = true;
        // A shell that reports a quota error and exits non-zero.
        config.agents.overrides.insert(
            "capacity-agent".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec![
                    "-c".into(),
                    "echo 'You have hit your usage limit' >&2; exit 1".into(),
                ]),
                ..Default::default()
            },
        );
        // A shell that reports a provider overload and exits non-zero.
        config.agents.overrides.insert(
            "overloaded-agent".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec![
                    "-c".into(),
                    "echo 'overloaded_error: The server is currently overloaded' >&2; exit 1"
                        .into(),
                ]),
                ..Default::default()
            },
        );
        // A shell that fails for an ordinary, non-capacity reason. Its output
        // carries no capacity marker, so it must still be retried on the next
        // candidate just like a capacity hit.
        config.agents.overrides.insert(
            "broken-agent".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec![
                    "-c".into(),
                    "echo 'Error: --print took the wrong argument' >&2; exit 2".into(),
                ]),
                ..Default::default()
            },
        );
        // A shell that echoes its stdin, standing in for a healthy agent.
        config.agents.overrides.insert(
            "good-agent".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        // Sorts between `capacity-agent` and `good-agent`, so tests can assert
        // that an intermediate agent skipped for capacity is named.
        config.agents.overrides.insert(
            "flag-agent".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn model_overload_uses_short_cooldown_and_preserves_explicit_retry() {
        for (error, expected) in [
            (
                "Selected model is at capacity. Please try a different model.",
                60,
            ),
            (
                "Upstream error from Nvidia: Service temporarily overloaded",
                60,
            ),
            (
                "Upstream error from Nvidia: Service temporarily overloaded. Retry after 2 minutes",
                120,
            ),
            ("You have hit your usage limit", 18000),
            ("Selected model is at capacity. Retry after 2 minutes", 120),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = capacity_config(dir.path());
            config.reply.ack = true;
            config
                .agents
                .overrides
                .get_mut("capacity-agent")
                .unwrap()
                .args = Some(vec!["-c".into(), format!("echo '{error}' >&2; exit 1")]);
            let config = Arc::new(config);
            let registry = isolated_registry(&config, &["capacity-agent", "good-agent"]);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                registry.clone(),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    untracked_pr(),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("capacity-agent".into()),
                        message: "go".into(),
                    },
                    "capacity-agent",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            let reason = if error.contains("usage limit") {
                UnavailableReason::CapacityLimit
            } else {
                UnavailableReason::ProviderOverloaded
            };
            assert_eq!(
                registry.unavailable_reason("capacity-agent"),
                Some(reason.clone())
            );
            assert!(
                api.comments
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|body| body.contains(reason.label())),
                "fallback notice must explain the failure: {error}"
            );
            let remaining = registry.cooldown_remaining("capacity-agent").unwrap();
            assert!(
                remaining <= Duration::from_secs(expected),
                "{error}: {remaining:?}"
            );
            assert!(
                remaining > Duration::from_secs(expected - 10),
                "{error}: {remaining:?}"
            );
            let session = sessions
                .get(&SessionStore::key(&untracked_pr(), Some("default")))
                .unwrap();
            assert_eq!(session.runs[0].agent, "good-agent");
            assert_eq!(session.runs[0].success, Some(true));
        }
    }

    #[tokio::test]
    async fn falls_back_to_another_agent_when_capacity_limited() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(capacity_config(dir.path()));
        let registry = isolated_registry(&config, &["capacity-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(
            session.runs[0].success,
            Some(true),
            "summary: {:?}",
            session.runs[0].summary
        );
        assert_eq!(session.runs[0].agent, "good-agent");
        assert!(
            !registry.is_available("capacity-agent"),
            "capacity-limited agent should be skipped"
        );
    }

    /// A fake adapter whose failed response gives a retry interval.
    struct CooldownAgent {
        response: &'static str,
    }

    #[async_trait::async_trait]
    impl Agent for CooldownAgent {
        fn name(&self) -> &str {
            "cooldown-agent"
        }

        async fn run(
            &self,
            _request: &AgentRequest,
            _context: &AgentContext,
        ) -> Result<AgentOutcome> {
            Ok(AgentOutcome::failure(self.response, Duration::ZERO))
        }
    }

    /// A provider retry hint takes precedence over the configured fallback.
    #[tokio::test]
    async fn uses_the_agent_response_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["cooldown-agent".into(), "good-agent".into()];
        config.agents.overrides.insert(
            "good-agent".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        // Deliberately different from the response value so the test can
        // tell which one was applied.
        config.capacity.cooldown_secs = 3600;
        let config = Arc::new(config);

        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test(
            "cooldown-agent",
            Arc::new(CooldownAgent {
                response: "You have hit your usage limit. Try again in 30 seconds.",
            }),
        );
        // Keep the fallback deterministic: only these two agents are available.
        for name in registry.names() {
            if name != "cooldown-agent" && name != "good-agent" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let registry = Arc::new(registry);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("cooldown-agent".into()),
                    message: "go".into(),
                },
                "cooldown-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let remaining = registry
            .cooldown_remaining("cooldown-agent")
            .expect("the capacity-limited agent must be cooling down");
        assert!(
            remaining > Duration::from_secs(20) && remaining <= Duration::from_secs(30),
            "the response cooldown must be used, not the config value, got {remaining:?}"
        );
    }

    #[tokio::test]
    async fn falls_back_when_the_provider_is_overloaded() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(capacity_config(dir.path()));
        let registry = isolated_registry(&config, &["overloaded-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("overloaded-agent".into()),
                    message: "go".into(),
                },
                "overloaded-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(
            session.runs[0].success,
            Some(true),
            "summary: {:?}",
            session.runs[0].summary
        );
        assert_eq!(session.runs[0].agent, "good-agent");
        assert!(!registry.is_available("overloaded-agent"));
    }

    #[tokio::test]
    async fn falls_back_when_an_agent_cannot_be_started() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.agent_sequence = vec!["codex".into(), "agy".into(), "good-agent".into()];
        for name in ["codex", "agy"] {
            config.agents.overrides.insert(
                name.into(),
                crate::config::AgentConfig {
                    command: Some(dir.path().join(name).display().to_string()),
                    ..Default::default()
                },
            );
        }
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["codex", "agy", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("codex".into()),
                    message: "go".into(),
                },
                "codex",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(true));
        assert_eq!(session.runs[0].agent, "good-agent");
        for name in ["codex", "agy"] {
            assert_eq!(
                registry.unavailable_reason(name),
                Some(UnavailableReason::StartFailed)
            );
        }
    }

    #[tokio::test]
    async fn falls_back_when_an_agent_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["broken-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let (sampled, mut samples) = mpsc::unbounded_channel();
        let count = AtomicUsize::new(0);
        let dispatcher = Dispatcher::with_sampler(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
            move || {
                let n = count.fetch_add(1, Ordering::SeqCst);
                sampled.send(n).unwrap();
                cpu_load(n == 1)
            },
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("broken-agent".into()),
                    message: "go".into(),
                },
                "broken-agent",
            )
            .await
            .unwrap();

        assert_eq!(samples.recv().await, Some(0));
        assert_eq!(samples.recv().await, Some(1));
        assert_eq!(sessions.pending_jobs().unwrap().len(), 1);
        tokio::time::pause();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), samples.recv())
                .await
                .unwrap(),
            Some(2)
        );
        tokio::time::resume();
        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(
            session.runs[0].success,
            Some(true),
            "summary: {:?}",
            session.runs[0].summary
        );
        assert_eq!(session.runs[0].agent, "good-agent");
        // An ordinary failure is not a capacity hit, so the agent stays
        // available for later jobs.
        assert!(registry.is_available("broken-agent"));
        // The hand-off is announced instead of leaving the thread silent.
        let comments = api.comments();
        assert!(
            comments.iter().any(|c| {
                c.contains("broken-agent") && c.contains("failed") && c.contains("good-agent")
            }),
            "the failure hand-off should be announced: {comments:?}"
        );
    }

    #[tokio::test]
    async fn configured_user_model_does_not_leak_into_other_adapters() {
        for configured_agent in [Some("primary"), None] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config(dir.path());
            config.policy.allow_all = true;
            config.agent_sequence = vec!["primary".into(), "secondary".into()];
            let user = config.users.get_mut("default").unwrap();
            user.agent = configured_agent.map(str::to_owned);
            user.agent_model = Some("primary-provider-model".into());
            for (name, exit) in [("primary", 1), ("secondary", 0)] {
                config.agents.overrides.insert(
                    name.into(),
                    crate::config::AgentConfig {
                        command: Some("sh".into()),
                        args: Some(vec![
                            "-c".into(),
                            format!("printf '%s\\n' \"$*\" > \"$ARGS_LOG\"; exit {exit}"),
                            "probe".into(),
                        ]),
                        env: [(
                            "ARGS_LOG".into(),
                            dir.path().join(name).display().to_string(),
                        )]
                        .into(),
                        ..Default::default()
                    },
                );
            }
            let config = Arc::new(config);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                config.clone(),
                isolated_registry(&config, &["primary", "secondary"]),
                sessions.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    message("o/r"),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("primary".into()),
                        message: "go".into(),
                    },
                    "primary",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            assert!(
                std::fs::read_to_string(dir.path().join("primary"))
                    .unwrap()
                    .contains("--model primary-provider-model")
            );
            assert!(
                std::fs::read_to_string(dir.path().join("secondary"))
                    .unwrap()
                    .trim()
                    .is_empty(),
                "automatic fallback must use its own model defaults"
            );
            // An explicit adapter override must also keep the other provider's
            // model out of its command line.
            dispatcher
                .submit(
                    message("o/r"),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("secondary".into()),
                        message: "go".into(),
                    },
                    "secondary",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            assert!(
                std::fs::read_to_string(dir.path().join("secondary"))
                    .unwrap()
                    .trim()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn recovered_legacy_jobs_keep_settings_on_the_default_owner() {
        struct Probe {
            name: &'static str,
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }
        #[async_trait::async_trait]
        impl Agent for Probe {
            fn name(&self) -> &str {
                self.name
            }
            fn supports_effort(&self) -> bool {
                true
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                Ok(AgentOutcome::success("done", Duration::ZERO))
            }
        }
        for configured_agent in [None, Some("primary")] {
            for admin_override in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut config = test_config(dir.path());
                config.session.recover = true;
                config.agent_sequence = vec!["primary".into(), "secondary".into()];
                let user = config.users.get_mut("default").unwrap();
                user.agent = configured_agent.map(str::to_owned);
                user.agent_model = Some("primary-provider-model".into());
                for name in ["primary", "secondary"] {
                    config.agents.overrides.insert(
                        name.into(),
                        crate::config::AgentConfig {
                            command: Some("true".into()),
                            ..Default::default()
                        },
                    );
                }
                // Write old-format jobs and adapter-owned settings, then reopen the store so
                // Dispatcher::new exercises actual on-disk recovery.
                let store = SessionStore::open(dir.path()).unwrap();
                if admin_override {
                    store
                        .set_user_settings(
                            "default",
                            UserAgentSettings {
                                agent: Some("primary".into()),
                                fast_mode: false,
                                model: Some("admin-primary-model".into()),
                                effort: Some("high".into()),
                            },
                        )
                        .unwrap();
                }
                for (number, agent) in [(1, "secondary"), (2, "primary")] {
                    let pending = Job {
                        after: None,
                        navigator: None,
                        navigator_follow_up: false,
                        repeat: false,
                        auto_key: None,
                        recovered_effort: None,
                        id: Uuid::new_v4(),
                        message: message_at("o/r", number),
                        mention: Mention {
                            ascension: None,
                            model: None,
                            effort: None,
                            agent: Some(agent.into()),
                            message: "recovered".into(),
                        },
                        agent: agent.into(),
                        model_agent: None,
                        configured_model_agent: None,
                        user_id: Some("default".into()),
                        created_at: Utc::now(),
                        status_comment: None,
                        waiting: false,
                    };
                    let mut old_json = serde_json::to_value(&pending).unwrap();
                    old_json.as_object_mut().unwrap().remove("model_agent");
                    store.save_job(&pending).unwrap();
                    store
                        .db
                        .write(|db| {
                            Ok(db.execute(
                                "UPDATE jobs SET payload=?1 WHERE id=?2",
                                [old_json.to_string(), pending.id.to_string()],
                            )?)
                        })
                        .unwrap();
                }
                drop(store);
                let primary = Arc::new(Probe {
                    name: "primary",
                    seen: Mutex::new(Vec::new()),
                });
                let secondary = Arc::new(Probe {
                    name: "secondary",
                    seen: Mutex::new(Vec::new()),
                });
                let config = Arc::new(config);
                let mut registry = crate::agent::fixtures::registry(&config);
                registry.insert_for_test("primary", primary.clone());
                registry.insert_for_test("secondary", secondary.clone());
                // Legacy ownership must come from startup configuration, even
                // if the live default has changed by the time recovery runs.
                assert!(registry.set_ranking(vec!["secondary".into(), "primary".into()]));
                let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
                let _dispatcher = Dispatcher::new(
                    config.clone(),
                    Arc::new(registry),
                    sessions.clone(),
                    Arc::new(NoopForgeApi),
                    Policy::new(&config.policy),
                )
                .unwrap();
                wait_for_drain(&sessions).await;
                assert_eq!(
                    *secondary.seen.lock().unwrap(),
                    vec![(None, None)],
                    "explicit alternate must retain defaults: configured={configured_agent:?}, admin={admin_override}"
                );
                let expected = if admin_override {
                    (Some("admin-primary-model".into()), Some("high".into()))
                } else {
                    (Some("primary-provider-model".into()), None)
                };
                assert_eq!(*primary.seen.lock().unwrap(), vec![expected]);
            }
        }
    }

    #[tokio::test]
    async fn replayed_jobs_keep_their_snapshotted_recovered_effort() {
        struct Probe {
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }

        #[async_trait::async_trait]
        impl Agent for Probe {
            fn name(&self) -> &str {
                "recorder"
            }

            fn supports_effort(&self) -> bool {
                true
            }

            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                Ok(AgentOutcome::success("done", Duration::ZERO))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.session.recover = true;
        config.agent_sequence = vec!["recorder".into()];
        let config = Arc::new(config);

        // Leave a completed high-effort run behind, then write a selection in
        // the shape produced before effort inheritance had a source marker.
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let seed = Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: Some("recorder".into()),
            configured_model_agent: Some("recorder".into()),
            id: Uuid::new_v4(),
            message: message_at("o/r", 1),
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: Some("recorder".into()),
                message: "seed".into(),
            },
            agent: "recorder".into(),
            user_id: Some("default".into()),
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        };
        sessions.begin(&seed).unwrap();
        let mut outcome = AgentOutcome::success("done", Duration::ZERO);
        outcome.effort = Some("high".into());
        sessions
            .finish(&seed.session_key(), seed.id, "recorder", &outcome)
            .unwrap();
        let key = SessionStore::key(&seed.message, Some("default"));
        sessions
            .db
            .write(|db| {
                Ok(db.execute(
                    "INSERT INTO conversation_selections VALUES (?1,?2)",
                    [key, serde_json::json!({"agent":"recorder"}).to_string()],
                )?)
            })
            .unwrap();
        drop(sessions);

        // Shift recovered high down one, then explicit low up two. The
        // explicit mention clears the shared recovered value, but it must not
        // change the first job's persisted snapshot.
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let mut first = seed.clone();
        first.id = Uuid::new_v4();
        first.message = message_at("o/r", 1);
        first.mention = Mention {
            ascension: Some(-1),
            model: None,
            effort: None,
            agent: None,
            message: "first".into(),
        };
        first.created_at = Utc::now();
        first.waiting = false;
        first.status_comment = None;
        sessions
            .select_conversation(&mut first, |_, _| Ok(None))
            .unwrap();
        assert_eq!(first.recovered_effort.as_deref(), Some("high"));
        sessions.save_job(&first).unwrap();

        let mut second = first.clone();
        second.id = Uuid::new_v4();
        second.message = message_at("o/r", 1);
        second.mention = Mention {
            ascension: Some(2),
            model: None,
            effort: Some("low".into()),
            agent: None,
            message: "second".into(),
        };
        second.created_at = first.created_at + chrono::Duration::seconds(1);
        sessions
            .select_conversation(&mut second, |_, _| Ok(Some(EffortConfirmation::Admission)))
            .unwrap();
        assert_eq!(second.recovered_effort, None);
        sessions.save_job(&second).unwrap();
        drop(sessions);

        let recorder = Arc::new(Probe {
            seen: Mutex::new(Vec::new()),
        });
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("recorder", recorder.clone());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let _dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        wait_for_drain(&sessions).await;
        assert_eq!(
            *recorder.seen.lock().unwrap(),
            vec![(None, Some("medium".into())), (None, Some("high".into()))],
            "each replayed job must launch with its own accepted settings"
        );
    }

    #[tokio::test]
    async fn queued_ranking_changes_preserve_model_and_effort_binding() {
        struct Probe {
            name: &'static str,
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }
        #[async_trait::async_trait]
        impl Agent for Probe {
            fn name(&self) -> &str {
                self.name
            }
            fn supports_effort(&self) -> bool {
                true
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                if self.name == "primary" {
                    Ok(AgentOutcome::failure("failed", Duration::ZERO))
                } else {
                    Ok(AgentOutcome::success("done", Duration::ZERO))
                }
            }
        }
        for configured_agent in [None, Some("primary")] {
            for admin_override in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut config = test_config(dir.path());
                config.policy.allow_all = true;
                config.session.workers = 1;
                config.agent_sequence = vec!["primary".into(), "secondary".into()];
                let user = config.users.get_mut("default").unwrap();
                user.agent = configured_agent.map(str::to_owned);
                user.agent_model = Some("primary-provider-model".into());
                for name in ["primary", "secondary"] {
                    config.agents.overrides.insert(
                        name.into(),
                        crate::config::AgentConfig {
                            command: Some("true".into()),
                            ..Default::default()
                        },
                    );
                }
                let config = Arc::new(config);
                let blocker = Arc::new(BlockingFollowUpAgent::new());
                let primary = Arc::new(Probe {
                    name: "primary",
                    seen: Mutex::new(Vec::new()),
                });
                let secondary = Arc::new(Probe {
                    name: "secondary",
                    seen: Mutex::new(Vec::new()),
                });
                let mut registry = crate::agent::fixtures::registry(&config);
                registry.insert_for_test("blocking", blocker.clone());
                registry.insert_for_test("primary", primary.clone());
                registry.insert_for_test("secondary", secondary.clone());
                let registry = Arc::new(registry);
                let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
                let dispatcher = Dispatcher::new(
                    config.clone(),
                    registry.clone(),
                    sessions.clone(),
                    Arc::new(NoopForgeApi),
                    Policy::new(&config.policy),
                )
                .unwrap();
                if admin_override {
                    dispatcher
                        .set_user_settings(
                            "default",
                            UserAgentSettings {
                                agent: None,
                                fast_mode: false,
                                model: Some("admin-primary-model".into()),
                                effort: Some("high".into()),
                            },
                        )
                        .unwrap();
                }
                dispatcher
                    .submit(
                        message_at("o/r", 1),
                        Mention {
                            ascension: None,
                            model: None,
                            effort: None,
                            agent: Some("blocking".into()),
                            message: "block".into(),
                        },
                        "blocking",
                    )
                    .await
                    .unwrap();
                wait_for_counter(&blocker.runs, 1).await;
                dispatcher
                    .submit(
                        message_at("o/r", 2),
                        Mention {
                            ascension: None,
                            model: None,
                            effort: None,
                            agent: None,
                            message: "automatic".into(),
                        },
                        "primary",
                    )
                    .await
                    .unwrap();
                // Explicit secondary must also keep primary's settings out, even
                // if secondary becomes the default before this job starts.
                dispatcher
                    .submit(
                        message_at("o/r", 3),
                        Mention {
                            ascension: None,
                            model: None,
                            effort: None,
                            agent: Some("secondary".into()),
                            message: "explicit".into(),
                        },
                        "secondary",
                    )
                    .await
                    .unwrap();
                assert!(registry.set_ranking(vec![
                    "secondary".into(),
                    "primary".into(),
                    "blocking".into()
                ]));
                blocker.run_release.notify_one();
                wait_for_drain(&sessions).await;
                let expected = if admin_override {
                    (Some("admin-primary-model".into()), Some("high".into()))
                } else {
                    (Some("primary-provider-model".into()), None)
                };
                assert_eq!(*primary.seen.lock().unwrap(), vec![expected]);
                assert_eq!(
                    *secondary.seen.lock().unwrap(),
                    vec![(None, None), (None, None)]
                );
            }
        }
    }

    #[tokio::test]
    async fn explicit_model_failure_never_invokes_another_adapter() {
        struct Probe {
            name: &'static str,
            failure: &'static str,
            seen: Mutex<Vec<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl Agent for Probe {
            fn name(&self) -> &str {
                self.name
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.seen.lock().unwrap().push(context.model.clone());
                if self.failure == "startup" {
                    return Err(BotError::Agent {
                        name: self.name.into(),
                        reason: "failed to spawn missing binary".into(),
                    });
                }
                Ok(AgentOutcome::failure(self.failure, Duration::ZERO))
            }
        }
        for (failure, reason) in [
            ("modelNotFound: astra", "model was not found"),
            ("rate limit exceeded (429)", "capacity limit"),
            (
                "Selected model is at capacity. Please try a different model.",
                "provider is overloaded",
            ),
            ("startup", "process could not start"),
            ("agent timed out after 10s", "agent timed out"),
            (
                "codex turn failed: contextWindowExceeded\n@someone private-text",
                "context window",
            ),
            (
                "unrecognized error: @someone private-text",
                "did not complete the request",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = explicit_config(dir.path());
            config.policy.allow_all = true;
            config.capacity.fallback = true;
            config.agent_sequence = vec!["codex".into(), "pi-rpc".into()];
            let config = Arc::new(config);
            let primary = Arc::new(Probe {
                name: "codex",
                failure,
                seen: Mutex::new(Vec::new()),
            });
            let secondary = Arc::new(Probe {
                name: "pi-rpc",
                failure: "unexpected fallback",
                seen: Mutex::new(Vec::new()),
            });
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("codex", primary.clone());
            registry.insert_for_test("pi-rpc", secondary.clone());
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(registry),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            let mut message = message("o/r");
            message.body = "@shylock-bot --agent=codex --model=astra go".into();
            let (mention, agent) = dispatcher.route(&message).unwrap().unwrap();
            let key = SessionStore::key(&message, Some("shylock-bot"));
            dispatcher.submit(message, mention, &agent).await.unwrap();
            wait_for_drain(&sessions).await;
            assert_eq!(*primary.seen.lock().unwrap(), vec![Some("astra".into())]);
            assert!(secondary.seen.lock().unwrap().is_empty(), "{failure}");
            let comments = api.comments();
            let reply = comments
                .iter()
                .find(|body| body.contains("Agent **codex** ❌ failed"))
                .unwrap_or_else(|| panic!("missing terminal reply: {comments:?}"));
            assert!(reply.to_ascii_lowercase().contains(reason), "{reply}");
            assert!(!reply.contains(failure), "{reply}");
            assert!(
                !reply.contains("@someone") && !reply.contains("private-text"),
                "{reply}"
            );
            let session = sessions.get(&key).unwrap();
            let run = &session.runs[0];
            assert!(reply.contains(&run.job_id.to_string()), "{reply}");
            if failure != "startup" {
                assert_eq!(run.summary.as_deref(), Some(failure));
            }
        }
    }

    #[tokio::test]
    async fn explicit_issue_choice_follows_linked_pr_review_after_failure_and_restart() {
        struct ChoiceRecorder {
            name: &'static str,
            fail_once: std::sync::atomic::AtomicBool,
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }
        #[async_trait::async_trait]
        impl Agent for ChoiceRecorder {
            fn name(&self) -> &str {
                self.name
            }
            fn supports_effort(&self) -> bool {
                true
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                let mut outcome = if self.fail_once.swap(false, Ordering::SeqCst) {
                    AgentOutcome::failure("rate limit exceeded (429)", Duration::ZERO)
                } else {
                    AgentOutcome::success("done", Duration::ZERO)
                };
                outcome.model = Some("reported-provider-default".into());
                outcome.effort = Some("high".into());
                Ok(outcome)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["pi-rpc".into(), "codex".into()];
        config.users.get_mut("shylock-bot").unwrap().agent = Some("pi-rpc".into());
        let config = Arc::new(config);
        let codex = Arc::new(ChoiceRecorder {
            name: "codex",
            fail_once: true.into(),
            seen: Mutex::new(Vec::new()),
        });
        let pi = Arc::new(ChoiceRecorder {
            name: "pi-rpc",
            fail_once: false.into(),
            seen: Mutex::new(Vec::new()),
        });
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("codex", codex.clone());
        registry.insert_for_test("pi-rpc", pi.clone());
        let registry = Arc::new(registry);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        let mut issue = message_at("shylock/stock-analysis", 555);
        issue.body = "@shylock-bot --agent=codex --model=gpt-6-astra --effort=xhigh Do it.".into();
        let (mention, agent) = dispatcher.route(&issue).unwrap().unwrap();
        dispatcher
            .submit(issue.clone(), mention, &agent)
            .await
            .unwrap();
        wait_for_drain(&sessions).await;
        let selection = (Some("gpt-6-astra".into()), Some("xhigh".into()));
        assert_eq!(*codex.seen.lock().unwrap(), vec![selection.clone()]);
        assert!(
            pi.seen.lock().unwrap().is_empty(),
            "explicit model forbids fallback"
        );

        issue.body = "@shylock-bot Fix it".into();
        issue.comment_id = Some(55501);
        let (mention, agent) = dispatcher.route(&issue).unwrap().unwrap();
        dispatcher.submit(issue, mention, &agent).await.unwrap();
        wait_for_drain(&sessions).await;
        assert_eq!(*codex.seen.lock().unwrap(), vec![selection.clone(); 2]);

        // Reproduce #555 -> inline review #556, including its non-closing link.
        let payload = serde_json::to_vec(&serde_json::json!({
            "action": "created",
            "issue": {"number": 556, "pull_request": {}, "body": "Addresses #555."},
            "comment": {"id": 22441, "body": "@shylock-bot Don't submit these logs",
                "html_url": "http://forge.local/shylock/stock-analysis/pulls/556#issuecomment-22441",
                "user": {"login": "shylock"}},
            "repository": {"full_name": "shylock/stock-analysis"}
        })).unwrap();
        let mut pr = crate::forge::parse_comment_payload(
            ForgeKind::Forgejo,
            "http://forge.local",
            &payload,
            "issue_comment",
        )
        .unwrap()
        .remove(0);
        assert_eq!(pr.linked_issue.as_ref().unwrap().number, 555);
        let reopened = Arc::new(SessionStore::open(dir.path()).unwrap());
        let restarted = Dispatcher::new(
            config.clone(),
            registry,
            reopened.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        let (mention, agent) = restarted.route(&pr).unwrap().unwrap();
        assert_eq!(
            agent, "codex",
            "failure must not replace the explicit choice"
        );
        assert_eq!(mention.model, None, "the new mention has no explicit model");
        assert_eq!(
            mention.effort, None,
            "the new mention has no explicit effort"
        );
        restarted.submit(pr.clone(), mention, &agent).await.unwrap();
        wait_for_drain(&reopened).await;
        assert_eq!(*codex.seen.lock().unwrap(), vec![selection; 3]);
        assert!(pi.seen.lock().unwrap().is_empty());

        // Both another bot on this PR and this bot on another issue use defaults.
        let mut reviewer = pr.clone();
        reviewer.body = "@shylock-reviewer review".into();
        assert_eq!(restarted.route(&reviewer).unwrap().unwrap().1, "pi-rpc");
        let mut unrelated = message_at("shylock/stock-analysis", 557);
        unrelated.body = "@shylock-bot go".into();
        let (mention, agent) = restarted.route(&unrelated).unwrap().unwrap();
        assert_eq!(agent, "pi-rpc");
        restarted.submit(unrelated, mention, &agent).await.unwrap();
        wait_for_drain(&reopened).await;
        assert_eq!(pi.seen.lock().unwrap().last(), Some(&(None, None)));

        // Switching adapters clears the old adapter's model and effort.
        let mut switched = pr.clone();
        switched.comment_id = Some(55602);
        switched.body = "@shylock-bot --agent=pi-rpc continue".into();
        let (mention, agent) = restarted.route(&switched).unwrap().unwrap();
        restarted.submit(switched, mention, &agent).await.unwrap();
        wait_for_drain(&reopened).await;
        pr.comment_id = Some(55603);
        let (mention, agent) = restarted.route(&pr).unwrap().unwrap();
        assert_eq!(agent, "pi-rpc");
        restarted.submit(pr, mention, &agent).await.unwrap();
        wait_for_drain(&reopened).await;
        assert_eq!(pi.seen.lock().unwrap().last(), Some(&(None, None)));
    }

    #[tokio::test]
    async fn admin_settings_override_the_users_model_and_effort() {
        /// Records the model and effort each run was handed.
        struct Recorder {
            supports_effort: bool,
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }

        #[async_trait::async_trait]
        impl crate::agent::Agent for Recorder {
            fn name(&self) -> &str {
                "recorder"
            }

            fn supports_effort(&self) -> bool {
                self.supports_effort
            }

            async fn run(
                &self,
                _request: &crate::agent::AgentRequest,
                context: &AgentContext,
            ) -> Result<crate::agent::AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                let mut outcome = crate::agent::AgentOutcome::success("done", Duration::ZERO);
                outcome.effort = context.effort.clone();
                Ok(outcome)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["recorder".into()];
        let user = config.users.get_mut("default").unwrap();
        user.agent = Some("recorder".into());
        user.agent_model = Some("configured-model".into());
        let config = Arc::new(config);

        for (supports_effort, configured_agent) in [(true, Some("recorder")), (false, None)] {
            let mut config = (*config).clone();
            config.users.get_mut("default").unwrap().agent = configured_agent.map(str::to_owned);
            let config = Arc::new(config);
            let dir = tempfile::tempdir().unwrap();
            let recorder = Arc::new(Recorder {
                supports_effort,
                seen: Mutex::new(Vec::new()),
            });
            let alternate = Arc::new(Recorder {
                supports_effort,
                seen: Mutex::new(Vec::new()),
            });
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("recorder", recorder.clone());
            registry.insert_for_test("alternate", alternate.clone());
            let registry = Arc::new(registry);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                config.clone(),
                registry.clone(),
                sessions.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&config.policy),
            )
            .unwrap();
            let submit = |dispatcher: Arc<Dispatcher>, number| async move {
                dispatcher
                    .submit(
                        message_at("o/r", number),
                        Mention {
                            ascension: None,
                            model: None,
                            effort: None,
                            agent: None,
                            message: "go".into(),
                        },
                        "recorder",
                    )
                    .await
                    .unwrap();
            };

            // Without an override the configured model applies and no effort is set.
            submit(dispatcher.clone(), 1).await;
            wait_for_drain(&sessions).await;

            dispatcher
                .set_user_settings(
                    "default",
                    crate::session::UserAgentSettings {
                        agent: None,
                        model: Some("override-model".into()),
                        fast_mode: false,
                        effort: Some("high".into()),
                    },
                )
                .unwrap();
            submit(dispatcher.clone(), 1).await;
            wait_for_drain(&sessions).await;

            dispatcher
                .set_user_settings("default", UserAgentSettings::default())
                .unwrap();
            dispatcher.set_user_agent("default", Some("alternate".into()));
            // Existing conversations keep their initial adapter after defaults change.
            submit(dispatcher.clone(), 1).await;
            wait_for_drain(&sessions).await;
            assert!(alternate.seen.lock().unwrap().is_empty());
            assert_eq!(recorder.seen.lock().unwrap().len(), 3);
            // A fresh conversation exercises the alternate adapter's defaults.
            submit(dispatcher.clone(), 5).await;
            wait_for_drain(&sessions).await;
            assert_eq!(
                *alternate.seen.lock().unwrap(),
                vec![(None, None)],
                "configured provider model must not leak into the selected adapter"
            );
            dispatcher
                .set_user_settings(
                    "default",
                    UserAgentSettings {
                        agent: None,
                        model: Some("alternate-model".into()),
                        effort: Some("low".into()),
                        fast_mode: false,
                    },
                )
                .unwrap();
            submit(dispatcher.clone(), 5).await;
            wait_for_drain(&sessions).await;
            assert_eq!(
                alternate.seen.lock().unwrap()[1],
                (Some("alternate-model".into()), Some("low".into()))
            );
            dispatcher
                .submit(
                    message_at("o/r", 2),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("recorder".into()),
                        message: "explicit".into(),
                    },
                    "recorder",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;

            if supports_effort {
                dispatcher
                    .submit(
                        message_at("o/r", 3),
                        crate::mention::extract_mention(
                            "@agent --agent=alternate --model=inline-model --effort=xhigh go",
                            "@agent",
                        )
                        .unwrap(),
                        "alternate",
                    )
                    .await
                    .unwrap();
                wait_for_drain(&sessions).await;
                assert_eq!(
                    alternate.seen.lock().unwrap()[2],
                    (Some("inline-model".into()), Some("xhigh".into()))
                );
                submit(dispatcher.clone(), 3).await;
                wait_for_drain(&sessions).await;
                assert_eq!(
                    alternate.seen.lock().unwrap()[3],
                    (Some("inline-model".into()), Some("xhigh".into()))
                );
                // The unrelated original issue still uses its admin settings.
                submit(dispatcher.clone(), 5).await;
                wait_for_drain(&sessions).await;
                assert_eq!(
                    alternate.seen.lock().unwrap()[4],
                    (Some("alternate-model".into()), Some("low".into()))
                );
            }

            let seen = recorder.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                vec![
                    (Some("configured-model".into()), None),
                    (Some("override-model".into()), Some("high".into())),
                    (None, None),
                    (None, None),
                ],
                "supports_effort = {supports_effort}"
            );

            // Repository settings win only for this repository and user.
            dispatcher
                .set_repository_settings(
                    "o/r",
                    "default",
                    Some(UserAgentSettings {
                        agent: Some("alternate".into()),
                        model: Some("repository-model".into()),
                        fast_mode: false,
                        effort: Some("medium".into()),
                    }),
                )
                .unwrap();
            submit(dispatcher.clone(), 5).await;
            wait_for_drain(&sessions).await;
            assert_eq!(
                alternate.seen.lock().unwrap().last().unwrap(),
                &(Some("repository-model".into()), Some("medium".into()))
            );
            assert!(
                dispatcher
                    .repository_settings("o/other", "default")
                    .is_none()
            );
            let mut scoped_message = message_at("o/r", 4);
            scoped_message.body =
                "@agent --agent=recorder --model=explicit-model --effort=high go".into();
            dispatcher
                .submit(
                    scoped_message,
                    Mention {
                        ascension: None,
                        agent: Some("recorder".into()),
                        model: Some("explicit-model".into()),
                        effort: supports_effort.then(|| "high".into()),
                        message: "go".into(),
                    },
                    "recorder",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            assert_eq!(
                recorder.seen.lock().unwrap().last().unwrap(),
                &(
                    Some("explicit-model".into()),
                    supports_effort.then(|| "high".into())
                )
            );
            dispatcher
                .set_repository_settings("o/r", "default", None)
                .unwrap();

            // Persist a pending job accepted for the configured adapter before
            // the admin switches adapters and saves new provider settings.
            dispatcher.set_user_agent("default", None);
            dispatcher
                .set_user_settings("default", UserAgentSettings::default())
                .unwrap();
            let pending = Job {
                after: None,
                navigator: None,
                navigator_follow_up: false,
                repeat: false,
                auto_key: None,
                recovered_effort: None,
                id: Uuid::new_v4(),
                message: message("o/r"),
                mention: Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "pending".into(),
                },
                agent: "recorder".into(),
                model_agent: Some("recorder".into()),
                configured_model_agent: Some("recorder".into()),
                user_id: Some("default".into()),
                created_at: Utc::now(),
                status_comment: None,
                waiting: true,
            };
            sessions.save_job(&pending).unwrap();
            dispatcher.set_user_agent("default", Some("alternate".into()));
            dispatcher
                .set_user_settings(
                    "default",
                    UserAgentSettings {
                        agent: None,
                        model: Some("alternate-model".into()),
                        effort: Some("low".into()),
                        fast_mode: false,
                    },
                )
                .unwrap();
            let reopened = Arc::new(SessionStore::open(dir.path()).unwrap());
            assert_eq!(
                reopened.user_settings("default").agent.as_deref(),
                Some("alternate")
            );
            let mut recovered_config = (*config).clone();
            recovered_config.session.recover = true;
            let recovered_config = Arc::new(recovered_config);
            let restarted = Dispatcher::new(
                recovered_config.clone(),
                registry,
                reopened.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&recovered_config.policy),
            )
            .unwrap();
            wait_for_drain(&reopened).await;
            assert_eq!(
                recorder.seen.lock().unwrap().last().unwrap(),
                &(Some("configured-model".into()), None)
            );
            // Restart forgets the runtime adapter but retains its owned settings.
            assert_eq!(restarted.user_agent("default"), None);
            submit(restarted.clone(), 1).await;
            wait_for_drain(&reopened).await;
            assert_eq!(
                recorder.seen.lock().unwrap().last().unwrap(),
                &(Some("configured-model".into()), None)
            );
            restarted.set_user_agent("default", Some("alternate".into()));
            submit(restarted.clone(), 6).await;
            wait_for_drain(&reopened).await;
            assert_eq!(
                alternate.seen.lock().unwrap().last().unwrap(),
                &(Some("alternate-model".into()), Some("low".into()))
            );
            // Old records have no trustworthy adapter ownership. Never guess
            // their provider from the adapter selected after a restart.
            reopened
                .set_user_settings(
                    "default",
                    UserAgentSettings {
                        agent: None,
                        model: Some("unowned-model".into()),
                        fast_mode: false,
                        effort: Some("high".into()),
                    },
                )
                .unwrap();
            restarted.set_user_agent("default", None);
            submit(restarted, 7).await;
            wait_for_drain(&reopened).await;
            assert_eq!(
                recorder.seen.lock().unwrap().last().unwrap(),
                &(Some("configured-model".into()), None)
            );
        }
    }

    #[tokio::test]
    async fn upgraded_selection_does_not_pin_the_previous_admin_effort() {
        /// Records launch settings and reports the effective effort like a real
        /// adapter, so a recovered value cannot masquerade as an explicit one.
        struct Recorder {
            seen: Mutex<Vec<(Option<String>, Option<String>)>>,
        }

        #[async_trait::async_trait]
        impl crate::agent::Agent for Recorder {
            fn name(&self) -> &str {
                "recorder"
            }

            fn supports_effort(&self) -> bool {
                true
            }

            async fn run(
                &self,
                _request: &crate::agent::AgentRequest,
                context: &AgentContext,
            ) -> Result<crate::agent::AgentOutcome> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((context.model.clone(), context.effort.clone()));
                let mut outcome = crate::agent::AgentOutcome::success("done", Duration::ZERO);
                outcome.effort = context.effort.clone();
                Ok(outcome)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["recorder".into()];
        let user = config.users.get_mut("default").unwrap();
        user.agent = Some("recorder".into());
        user.agent_model = Some("configured-model".into());
        let config = Arc::new(config);
        let recorder = Arc::new(Recorder {
            seen: Mutex::new(Vec::new()),
        });
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("recorder", recorder.clone());
        let registry = Arc::new(registry);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        let submit = |dispatcher: Arc<Dispatcher>, message: crate::forge::ForgeMessage| async move {
            dispatcher
                .submit(
                    message,
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: None,
                        message: "go".into(),
                    },
                    "recorder",
                )
                .await
                .unwrap();
        };

        dispatcher
            .set_user_settings(
                "default",
                UserAgentSettings {
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let issue = message_at("o/r", 1);
        submit(dispatcher.clone(), issue.clone()).await;
        wait_for_drain(&sessions).await;
        assert_eq!(
            recorder.seen.lock().unwrap().last().unwrap(),
            &(Some("configured-model".into()), Some("high".into()))
        );

        // Simulate a selection from before effort inheritance.
        sessions
            .db
            .write(|db| {
                Ok(db.execute_batch(
                    "UPDATE conversation_selections
            SET payload=json_remove(payload,'$.effort','$.recovered_effort','$.effort_checked')",
                )?)
            })
            .unwrap();
        drop(dispatcher);
        drop(sessions);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let restarted_config = config.clone();
        let dispatcher = Dispatcher::new(
            config,
            registry,
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&restarted_config.policy),
        )
        .unwrap();
        dispatcher
            .set_user_settings(
                "default",
                UserAgentSettings {
                    effort: Some("low".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        submit(dispatcher, message_at("o/r", 1)).await;
        wait_for_drain(&sessions).await;
        assert_eq!(
            recorder.seen.lock().unwrap().last().unwrap(),
            &(Some("configured-model".into()), Some("low".into())),
            "a recovered history value must not override the new admin effort"
        );
    }

    #[tokio::test]
    async fn codex_fallback_respects_tool_execution_and_preserves_model() {
        struct FakeCodex(crate::agent::codex_app_server::CodexAppServerAgent);

        #[async_trait::async_trait]
        impl crate::agent::Agent for FakeCodex {
            fn name(&self) -> &str {
                "codex"
            }

            async fn run(
                &self,
                request: &AgentRequest,
                context: &AgentContext,
            ) -> Result<AgentOutcome> {
                self.0.run(request, context).await
            }
        }

        enum Failure {
            Start,
            Stream,
            Capacity,
            CyberPolicy,
        }
        for (failure, fallback, tool) in [
            (Failure::Start, false, false),
            (Failure::Start, true, false),
            (Failure::Stream, true, true),
            (Failure::Capacity, true, true),
            (Failure::CyberPolicy, false, false),
            (Failure::CyberPolicy, true, false),
            (Failure::CyberPolicy, true, true),
        ] {
            let capacity = matches!(failure, Failure::Capacity);
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config(dir.path());
            config.policy.allow_all = true;
            if !fallback {
                config.capacity = toml::from_str::<Config>("[capacity]\nfallback = false")
                    .unwrap()
                    .capacity;
            }
            if capacity {
                config.capacity.markers = vec!["stream disconnected".into()];
            }
            config.agent_sequence = vec!["codex".into(), "secondary".into()];
            config.agents.overrides.insert(
                "secondary".into(),
                crate::config::AgentConfig {
                    command: Some("sh".into()),
                    args: Some(vec!["-c".into(), "echo fallback-reply".into()]),
                    ..Default::default()
                },
            );
            let config = Arc::new(config);
            let mut registry = crate::agent::fixtures::registry(&config);
            let adapter_config = crate::config::AgentConfig {
                command: Some(
                    concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/fixtures/fake_codex_app_server.py"
                    )
                    .into(),
                ),
                env: match failure {
                    Failure::Start => [("FAKE_CODEX_FAIL_TURN".into(), "1".into())].into(),
                    Failure::Stream | Failure::Capacity => [
                        ("FAKE_CODEX_TRANSPORT_FAILURES".into(), "1".into()),
                        ("FAKE_CODEX_TOOL_STARTED".into(), "1".into()),
                    ].into(),
                    Failure::CyberPolicy => [
                        ("FAKE_CODEX_STATUS".into(), "failed".into()),
                        ("FAKE_CODEX_TOOL_STARTED".into(), u8::from(tool).to_string()),
                        ("FAKE_CODEX_ERROR".into(), serde_json::json!({
                            "codexErrorInfo": "cyberPolicy",
                            "message": "This content was flagged for possible cybersecurity risk. @someone private-text",
                        }).to_string()),
                    ].into(),
                },
                ..Default::default()
            };
            let adapter = crate::agent::codex_app_server::CodexAppServerAgent::new(
                &adapter_config,
                Arc::new(crate::agent::session::SessionStore::load(dir.path())),
            );
            registry.insert_for_test("codex", Arc::new(FakeCodex(adapter)));
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingForgeApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(registry),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    untracked_pr(),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("codex".into()),
                        message: "go".into(),
                    },
                    "codex",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;

            let reopened = SessionStore::open(dir.path()).unwrap();
            let session = reopened
                .get(&SessionStore::key(&untracked_pr(), Some("default")))
                .unwrap();
            let run = session.runs.last().unwrap();
            if capacity {
                assert!(
                    api.comments()
                        .iter()
                        .any(|(_, text)| text.contains("reached a capacity limit"))
                );
                assert_eq!(
                    dispatcher.inner.agents.unavailable_reason("codex"),
                    Some(UnavailableReason::CapacityLimit)
                );
            }
            if fallback && !tool {
                assert_eq!(run.agent, "secondary");
                assert_eq!(run.success, Some(true));
                assert!(run.summary.as_deref().unwrap().contains("fallback-reply"));
                assert_eq!(
                    run.model, None,
                    "Codex metadata must not leak to the fallback"
                );
            } else {
                assert_eq!(run.agent, "codex");
                assert_eq!(run.success, Some(false));
                assert!(run.summary.as_deref().unwrap().contains(match failure {
                    Failure::Start => "turn start failed",
                    Failure::Stream | Failure::Capacity => "stream disconnected",
                    Failure::CyberPolicy => "cyberPolicy",
                }));
                assert_eq!(run.model.as_deref(), Some("codex-default"));
                if !capacity {
                    let comments = api.comments();
                    let reply = &comments
                        .iter()
                        .find(|(_, text)| text.contains("Agent **codex** ❌ failed"))
                        .unwrap_or_else(|| panic!("missing terminal reply: {comments:?}"))
                        .1;
                    if matches!(failure, Failure::CyberPolicy) {
                        assert!(reply.contains("cybersecurity policy"), "{reply}");
                        assert_eq!(reply.contains("Check the agent’s work"), tool, "{reply}");
                        assert!(reply.contains(&run.job_id.to_string()), "{reply}");
                        assert!(!reply.contains("try again later"), "{reply}");
                        assert!(
                            !reply.contains("@someone") && !reply.contains("private-text"),
                            "{reply}"
                        );
                    } else if tool {
                        assert!(reply.contains("response stream disconnected"), "{reply}");
                        assert!(reply.contains("Check the agent’s work"), "{reply}");
                        assert!(!reply.contains("error decoding response body"), "{reply}");
                    } else {
                        assert!(reply.contains("rejected the turn"), "{reply}");
                        assert!(!reply.contains("turn start failed"), "{reply}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn pi_queues_a_steer_rejected_after_settlement_exactly_once() {
        check_terminal_steer("settlement").await;
    }

    #[tokio::test]
    async fn pi_drains_rejected_steers_on_prompt_errors() {
        for terminal in ["capacity", "retry_start", "retry_end", "prompt"] {
            check_terminal_steer(terminal).await;
        }
    }

    #[tokio::test]
    async fn pi_does_not_replay_an_unconfirmed_steer_on_disconnect() {
        check_terminal_steer("disconnect").await;
    }

    async fn check_terminal_steer(terminal: &str) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.capacity.fallback = false;
        config.pi_rpc.command =
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into();
        config.pi_rpc.timeout_secs = 5;
        let log = dir.path().join("prompts");
        config
            .pi_rpc
            .env
            .insert("FAKE_PI_WAIT_FOR_STEER".into(), "1".into());
        config
            .pi_rpc
            .env
            .insert("FAKE_PI_PROMPT_LOG".into(), log.display().to_string());
        if terminal != "settlement" {
            config
                .pi_rpc
                .env
                .insert("FAKE_PI_TERMINAL_ON_STEER".into(), terminal.into());
        }
        let dispatcher = dispatcher_for(config, dir.path());
        let sessions = &dispatcher.inner.sessions;
        let follow_up = format!("reject this steer after {terminal}");
        for text in ["go", &follow_up] {
            dispatcher
                .submit(
                    untracked_pr(),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("pi-rpc".into()),
                        message: text.into(),
                    },
                    "pi-rpc",
                )
                .await
                .unwrap();
            wait_for_log(&log, "received").await;
        }
        wait_for_drain(sessions).await;
        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        let expected = if terminal == "disconnect" { 1 } else { 2 };
        assert_eq!(session.runs.len(), expected, "{terminal}");
        assert_eq!(
            std::fs::read_to_string(log).unwrap().lines().count(),
            expected,
            "{terminal}"
        );
        assert_eq!(session.runs[0].success, Some(terminal == "settlement"));
        if expected == 2 {
            assert!(session.runs[0].follow_up_prompts.is_empty());
            let prompt = session.runs[1].prompt.as_deref().unwrap();
            insta::assert_snapshot!(
                format!("retried_steer_{terminal}"),
                prompt.replace(dir.path().to_str().unwrap(), "[root]")
            );
            assert_eq!(session.runs[1].success, Some(true));
        }
    }

    #[tokio::test]
    async fn pi_rpc_reports_a_text_tool_call_as_failure() {
        let tool_call = " ```tool_call\n{\"name\":\"bash\",\"arguments\":{\"command\":\"echo forge-reply\"}}\n```\n";
        for (final_text, failed) in [
            (tool_call.to_owned(), true),
            (
                format!("Here is a tool call example.\n\n{tool_call}"),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config(dir.path());
            config.policy.allow_all = true;
            config.capacity.fallback = false;
            config.pi_rpc.command =
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into();
            config.pi_rpc.timeout_secs = 5;
            let result_path = dir.path().join("pi-result");
            std::fs::write(&result_path, &final_text).unwrap();
            config
                .pi_rpc
                .env
                .insert("FAKE_PI_RESULT".into(), result_path.display().to_string());
            let config = Arc::new(config);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingForgeApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(crate::agent::fixtures::registry(&config)),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            let message = untracked_pr();
            dispatcher
                .submit(
                    message.clone(),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("pi-rpc".into()),
                        message: "go".into(),
                    },
                    "pi-rpc",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;

            let session = sessions
                .get(&SessionStore::key(&message, Some("default")))
                .unwrap();
            let run = &session.runs[0];
            assert_eq!(run.success, Some(!failed), "{run:?}");
            let comments = api.comments();
            if failed {
                assert!(
                    run.summary
                        .as_deref()
                        .unwrap()
                        .contains("unexecuted tool call")
                );
                let [(location, comment)] = comments.as_slice() else {
                    panic!("expected a single failure reply: {comments:?}");
                };
                assert_eq!(location, &message.location);
                assert!(comment.contains("Agent **pi-rpc** ❌ failed"), "{comment}");
                assert!(comment.contains("unexecuted tool call"), "{comment}");
                assert!(!comment.contains("echo forge-reply"), "{comment}");
            } else {
                assert_eq!(run.summary.as_deref(), Some(final_text.as_str()));
                assert!(comments.is_empty(), "{comments:?}");
            }
        }
    }

    #[tokio::test]
    async fn failure_is_reported_when_fallback_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.capacity.fallback = false;
        // Result replies stay disabled; a failure must be posted anyway.
        config.reply.result = false;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["broken-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("broken-agent".into()),
                    message: "go".into(),
                },
                "broken-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(false));

        let comments = api.comments();
        assert!(
            comments.iter().any(|c| {
                c.contains("broken-agent")
                    && c.contains("❌ failed")
                    && c.contains("invalid argument")
                    && c.contains("server logs")
                    && !c.contains("wrong argument")
            }),
            "a failed run must be reported even with result replies disabled: {comments:?}"
        );
    }

    #[tokio::test]
    async fn unsupported_effort_keeps_all_preceding_failures() {
        struct FailingAgent(&'static str);
        #[async_trait::async_trait]
        impl Agent for FailingAgent {
            fn name(&self) -> &str {
                self.0
            }
            fn supports_effort(&self) -> bool {
                true
            }
            async fn run(&self, _: &AgentRequest, _: &AgentContext) -> Result<AgentOutcome> {
                Ok(AgentOutcome::failure(
                    format!("{} provider failed", self.0),
                    Duration::ZERO,
                ))
            }
        }
        for count in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = capacity_config(dir.path());
            config.agent_sequence = vec!["first".into()];
            if count == 2 {
                config.agent_sequence.push("second".into());
            }
            config.agent_sequence.push("good-agent".into());
            for name in ["first", "second"] {
                config.agents.overrides.insert(
                    name.into(),
                    crate::config::AgentConfig {
                        command: Some("true".into()),
                        ..Default::default()
                    },
                );
            }
            let config = Arc::new(config);
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("first", Arc::new(FailingAgent("first")));
            if count == 2 {
                registry.insert_for_test("second", Arc::new(FailingAgent("second")));
            }
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(registry),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    message("o/r"),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: Some("high".into()),
                        agent: Some("first".into()),
                        message: "go".into(),
                    },
                    "first",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            let session = sessions
                .get(&SessionStore::key(&message("o/r"), Some("default")))
                .unwrap();
            let summary = session.runs[0].summary.as_deref().unwrap();
            assert_eq!(session.runs[0].success, Some(false));
            let mut expected = vec![
                "first provider failed",
                "does not support the explicitly requested effort",
            ];
            if count == 2 {
                expected.push("second provider failed");
            }
            for text in &expected {
                assert!(summary.contains(text), "{summary}");
            }
            assert!(
                api.comments().iter().any(|body| body.contains("❌ failed")
                    && !expected.iter().any(|text| body.contains(text))),
                "{:?}",
                api.comments()
            );
        }
    }

    fn add_orchestration_users(config: &mut Config) {
        for (login, role) in [
            ("lead", UserRole::Orchestrator),
            ("planner", UserRole::Planner),
        ] {
            let mut user = config.users["default"].clone();
            user.role = role;
            user.token = Some(format!("{login}-token"));
            config.users.insert(login.into(), user);
        }
    }

    #[cfg(unix)]
    async fn check_stream_dispatch(name: &str, mode: &str) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::os::unix::fs::symlink(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake_stream_agent.py"
            ),
            root.join(name),
        )
        .unwrap();
        let mut config = test_config(root);
        let orchestrator = mode.starts_with("hold_");
        if orchestrator {
            add_orchestration_users(&mut config);
        }
        config.policy.allow_all = true;
        config.reply.ack = true;
        config.capacity.fallback = true;
        config.capacity.cooldown_secs = 30;
        config.agent_sequence = vec![name.into(), "recorder".into()];
        let env = [
            (
                "PATH".into(),
                format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
            ),
            ("FAKE_MODE".into(), mode.into()),
            ("FAKE_DIR".into(), root.display().to_string()),
        ];
        config.agents.overrides.insert(
            name.into(),
            crate::config::AgentConfig {
                env: env.clone().into(),
                dangerously_skip_permissions: Some(false),
                timeout_secs: Some(if mode.ends_with("_timeout") { 1 } else { 3 }),
                ..Default::default()
            },
        );
        config.agents.overrides.insert(
            "recorder".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec!["-c".into(), r#"cat >> "$FAKE_DIR/fallback""#.into()]),
                env: env.into(),
                ..Default::default()
            },
        );
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &[name, "recorder"]);
        let sessions = Arc::new(SessionStore::open(root).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        for text in ["INITIAL", "REDIRECT"] {
            let mut message = if orchestrator {
                message("o/r")
            } else {
                untracked_pr()
            };
            if orchestrator {
                message.body = format!("@lead {text}");
            }
            dispatcher
                .submit(
                    message,
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some(name.into()),
                        message: text.into(),
                    },
                    name,
                )
                .await
                .unwrap();
        }
        if orchestrator {
            let key = SessionStore::key(&message("o/r"), Some("lead"));
            tokio::time::timeout(Duration::from_secs(5), async {
                while !sessions.get(&key).is_some_and(|s| !s.is_running())
                    || dispatcher.capacity().busy != 0
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let session = sessions.get(&key).unwrap();
            assert_eq!(session.runs.len(), 1);
            let run = &session.runs[0];
            assert_eq!(run.success, Some(true));
            let pending = sessions.pending_jobs().unwrap();
            let marker = r#"{"defer":"host_load"}"#;
            let expected = if mode == "hold_last" {
                format!("original answer{marker}")
            } else {
                format!("{marker}finished")
            };
            assert_eq!(run.summary.as_ref().unwrap(), &expected);
            assert!(
                pending.is_empty(),
                "agent output must never schedule load retries"
            );
            return;
        }
        wait_for_drain(&sessions).await;
        let comments = api.comments();
        if mode.starts_with("quota_") {
            let input = std::fs::read_to_string(root.join("fallback")).unwrap_or_default();
            assert_eq!(input.matches("INITIAL").count(), 1, "{mode}: {comments:?}");
            assert!(!input.contains("REDIRECT"), "{input}");
            assert_eq!(
                registry.unavailable_reason(name),
                Some(UnavailableReason::CapacityLimit)
            );
            let remaining = registry.cooldown_remaining(name).unwrap().as_secs();
            assert!((3590..=3600).contains(&remaining), "{mode}: {remaining}s");
            let expected = match mode {
                "quota_both" => "capacity limit",
                "quota_cancel" => "failed",
                _ => "uncertain",
            };
            assert!(
                comments
                    .iter()
                    .any(|s| s.contains("follow-up") && s.contains(expected)),
                "{mode}: {comments:?}"
            );
            assert!(
                !comments
                    .iter()
                    .any(|s| s.contains("original task was not replayed")
                        || s.contains("resend only the follow-up")
                        || s.contains("Merged into")),
                "{comments:?}"
            );
            let session = sessions
                .get(&SessionStore::key(&untracked_pr(), Some("default")))
                .unwrap();
            assert_eq!(session.runs.len(), 1);
            assert_eq!(session.runs[0].agent, "recorder");
            assert_eq!(session.runs[0].success, Some(true));
            return;
        }
        assert!(
            !root.join("fallback").exists(),
            "{name} {mode}: replayed {:?}, {comments:?}",
            std::fs::read_to_string(root.join("fallback"))
        );
        assert_eq!(
            std::fs::read_to_string(root.join("completed")).unwrap(),
            "INITIAL\n"
        );
        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        if mode == "busy" {
            assert_eq!(
                std::fs::read_to_string(root.join("offers")).unwrap(),
                "REDIRECT\n"
            );
            assert_eq!(session.runs.len(), 2);
            assert!(session.runs.iter().all(|run| run.success == Some(true)));
            assert!(root.join("queued-turn").exists());
            return;
        }
        assert_eq!(session.runs.len(), 1);
        assert_eq!(session.runs[0].success, Some(false));
        assert!(
            !comments.iter().any(|s| s.contains("Merged into")),
            "{comments:?}"
        );
        assert!(
            comments
                .iter()
                .any(|s| s.contains("original task") && s.contains("follow-up")),
            "{comments:?}"
        );
        if name == "claude" {
            let id = std::fs::read_to_string(root.join("session")).unwrap();
            assert!(
                rusqlite::Connection::open(root.join("forge-bot.db"))
                    .unwrap()
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_sessions WHERE value=?1)",
                        [id],
                        |r| r.get::<_, bool>(0)
                    )
                    .unwrap()
            );
        }
        if mode == "after_limit" {
            assert!(!registry.is_available(name));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_responses_do_not_control_host_load_retries() {
        for mode in ["hold_first", "hold_last"] {
            check_stream_dispatch("agy", mode).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_original_quota_both() {
        check_stream_dispatch("agy", "quota_both").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_original_quota_disconnect() {
        check_stream_dispatch("agy", "quota_disconnect").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_original_quota_cancel() {
        check_stream_dispatch("agy", "quota_cancel").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_original_quota_timeout() {
        check_stream_dispatch("agy", "quota_timeout").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_rejected_prompt_waits_for_next_turn() {
        check_stream_dispatch("agy", "busy").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_no_replay_after_agy_completion() {
        for mode in ["after_disconnect", "after_cancel", "after_timeout", "quota"] {
            check_stream_dispatch("agy", mode).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_dispatch_no_replay_after_claude_completion() {
        for mode in [
            "after_limit",
            "after_disconnect",
            "after_timeout",
            "after_error",
        ] {
            check_stream_dispatch("claude", mode).await;
        }
    }

    #[tokio::test]
    async fn follow_up_failures_are_reported_without_replaying_the_original_job() {
        struct CompletedAgent(FollowUpFailure);
        #[async_trait::async_trait]
        impl Agent for CompletedAgent {
            fn name(&self) -> &str {
                "agy"
            }

            async fn run(&self, _: &AgentRequest, _: &AgentContext) -> Result<AgentOutcome> {
                let mut outcome = match self.0 {
                    FollowUpFailure::LateRejection => {
                        AgentOutcome::success("original answer", Duration::ZERO)
                    }
                    FollowUpFailure::Failed | FollowUpFailure::Uncertain => unreachable!(),
                    FollowUpFailure::Quota => AgentOutcome::failure(
                        "original answer\n⚠ Individual quota reached",
                        Duration::ZERO,
                    ),
                };
                outcome.original_turn = OriginalTurn::Completed;
                outcome.follow_up_failure = Some(self.0);
                Ok(outcome)
            }
        }

        for failure in [FollowUpFailure::LateRejection, FollowUpFailure::Quota] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = capacity_config(dir.path());
            config.agent_sequence = vec!["agy".into(), "good-agent".into()];
            config.capacity.fallback = true;
            config.reply.result = false;
            config.reply.ack = false;
            let config = Arc::new(config);
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("agy", Arc::new(CompletedAgent(failure)));
            let registry = Arc::new(registry);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                registry.clone(),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    untracked_pr(),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("agy".into()),
                        message: "go".into(),
                    },
                    "agy",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            let session = sessions
                .get(&SessionStore::key(&untracked_pr(), Some("default")))
                .unwrap();
            assert_eq!(session.runs.len(), 1);
            assert_eq!(session.runs[0].agent, "agy");
            let quota = failure == FollowUpFailure::Quota;
            assert_eq!(session.runs[0].success, Some(!quota));
            assert_eq!(registry.is_available("agy"), !quota);
            let expected = if quota { "capacity limit" } else { "rejected" };
            let comments = api.comments();
            assert!(
                comments
                    .iter()
                    .any(|body| body.contains(expected)
                        && body.contains("resend only the follow-up")),
                "{comments:?}"
            );
        }
    }

    fn registry_with_limited_agent(config: &Config, keep: &[&str]) -> Arc<AgentRegistry> {
        struct Limited;
        #[async_trait::async_trait]
        impl Agent for Limited {
            fn name(&self) -> &str {
                "capacity-agent"
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                context.report_context(Some(3000), Some(4000));
                context.record_compression();
                Ok(AgentOutcome::failure(
                    "You have hit your usage limit",
                    Duration::ZERO,
                ))
            }
        }

        let mut registry = isolated_registry(config, keep);
        Arc::get_mut(&mut registry)
            .unwrap()
            .insert_for_test("capacity-agent", Arc::new(Limited));
        registry
    }

    #[tokio::test]
    async fn exhausted_fallbacks_preserve_each_failure() {
        for names in [
            vec!["capacity-agent", "broken-agent"],
            vec!["capacity-agent", "overloaded-agent"],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = capacity_config(dir.path());
            config.reply.result = false;
            let config = Arc::new(config);
            let registry = registry_with_limited_agent(&config, &names);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let api = Arc::new(RecordingApi::default());
            let dispatcher = Dispatcher::new(
                config.clone(),
                registry,
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            dispatcher
                .submit(
                    message("o/r"),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("capacity-agent".into()),
                        message: "go".into(),
                    },
                    "capacity-agent",
                )
                .await
                .unwrap();
            wait_for_drain(&sessions).await;
            let expected = if names[1] == "broken-agent" {
                "wrong argument"
            } else {
                "overloaded_error"
            };
            let comments = api.comments();
            if names[1] == "broken-agent" {
                let reply = comments
                    .iter()
                    .find(|body| body.contains("Agent **broken-agent** ❌ failed"))
                    .unwrap_or_else(|| panic!("missing terminal reply: {comments:?}"));
                assert!(reply.contains("invalid argument"), "{reply}");
                assert!(!reply.contains("capacity limit"), "{reply}");
            }
            assert!(
                comments
                    .iter()
                    .all(|body| !body.contains(expected) && !body.contains("usage limit")),
                "{comments:?}"
            );
            let session = sessions
                .get(&SessionStore::key(&message("o/r"), Some("default")))
                .unwrap();
            assert_eq!(session.runs[0].success, Some(false));
            assert_eq!(session.runs[0].agent, names[1]);
            assert_eq!(session.runs[0].context_usage, None);
            assert_eq!(session.runs[0].context_compressions, None);
            let summary = session.runs[0].summary.as_deref().unwrap();
            assert!(
                summary.contains("usage limit") && summary.contains(expected),
                "{summary}"
            );
        }
    }

    #[tokio::test]
    async fn reports_no_available_agent_when_capacity_is_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(capacity_config(dir.path()));
        let registry = registry_with_limited_agent(&config, &["capacity-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(false));
        assert_eq!(dispatcher.threads().unwrap()[0].context_percent, Some(75.0));
        assert!(
            session.runs[0]
                .summary
                .as_deref()
                .unwrap()
                .contains("No available agent")
        );
        assert!(
            api.comments()
                .iter()
                .any(|body| body.starts_with("forge-bot: No available agent")),
            "the bot must reply that no agent is available"
        );
        // Issue #94: the terminal reply must also explain why nothing ran.
        assert!(
            api.comments()
                .iter()
                .any(|body| body.contains("(capacity limit)")),
            "the no-agent reply must name the reason: {:?}",
            api.comments()
        );
    }

    #[test]
    fn no_available_agent_message_names_reasons_and_falls_back() {
        assert_eq!(no_available_agent_message(&[]), NO_AVAILABLE_AGENT);
        let message = no_available_agent_message(&[
            ("codex".into(), UnavailableReason::CapacityLimit),
            ("agy".into(), UnavailableReason::StartFailed),
        ]);
        assert!(message.starts_with("No available agent"), "{message}");
        assert!(message.contains("**codex** (capacity limit)"), "{message}");
        assert!(message.contains("**agy** (start failed)"), "{message}");
    }

    #[tokio::test]
    async fn capacity_failure_is_reported_when_fallback_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.capacity.fallback = false;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        // The capacity error itself is surfaced; `good-agent` was never asked.
        assert_eq!(session.runs[0].success, Some(false));
        assert_eq!(session.runs[0].agent, "capacity-agent");
        assert!(
            session.runs[0]
                .summary
                .as_deref()
                .unwrap()
                .contains("usage limit"),
            "summary: {:?}",
            session.runs[0].summary
        );
        assert!(!registry.is_available("capacity-agent"));
        assert!(registry.is_available("good-agent"));
    }

    /// Issue #100: an agent on cooldown must still be called when it is the
    /// requested (or default) agent, because the underlying quota may have
    /// reset. A successful probe clears the cooldown.
    #[tokio::test]
    async fn retries_the_requested_agent_even_when_cooling_down() {
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(capacity_config(dir.path()));
        let registry = isolated_registry(&config, &["good-agent"]);
        // A previous job already marked the requested agent unavailable.
        registry.mark_unavailable("good-agent", Duration::from_secs(3600));
        assert!(!registry.is_available("good-agent"));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("good-agent".into()),
                    message: "go".into(),
                },
                "good-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(true));
        assert_eq!(
            session.runs[0].agent, "good-agent",
            "the requested agent must be called even while cooling down"
        );
        assert!(
            registry.is_available("good-agent"),
            "a successful run must clear the cooldown"
        );
    }

    /// The ack is posted once by `submit` as soon as the mention is accepted;
    /// a later fallback must only add the "switching" notice, not repeat the
    /// "on it" acknowledgement.
    #[tokio::test]
    async fn ack_is_not_duplicated_when_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "good-agent"]);
        // A previous job already exhausted the requested agent.
        registry.mark_unavailable("capacity-agent", Duration::from_secs(3600));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].success, Some(true));
        assert_eq!(session.runs[0].agent, "good-agent");

        let comments = api.comments();
        assert!(comments.iter().all(|body| body.starts_with("forge-bot: ")));
        assert_eq!(
            comments.iter().filter(|c| c.contains("On it")).count(),
            1,
            "the prompt acknowledgement must not be duplicated: {comments:?}"
        );
        assert!(
            comments.iter().any(|c| {
                c.contains("capacity-agent") && c.contains("switching to **good-agent**")
            }),
            "the fallback should be announced: {comments:?}"
        );
    }

    /// Regression test for issue #78: when several fallback agents are at
    /// capacity, the notice must name every one it skips. `flag-agent` sorts
    /// between `capacity-agent` and `good-agent`, mirroring `agy` sitting
    /// between `codex` and `pi-rpc`, and must not be silently dropped.
    #[tokio::test]
    async fn capacity_notice_names_every_skipped_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "flag-agent", "good-agent"]);
        // The requested agent and the intermediate fallback are both out.
        registry.mark_unavailable("capacity-agent", Duration::from_secs(3600));
        registry.mark_unavailable("flag-agent", Duration::from_secs(3600));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].agent, "good-agent");

        let comments = api.comments();
        assert!(
            comments.iter().any(|c| {
                c.contains("capacity-agent")
                    && c.contains("flag-agent")
                    && c.contains("good-agent")
                    && c.contains("switching to **good-agent**")
            }),
            "the notice must name every skipped agent, including the middle one: {comments:?}"
        );
    }

    /// The same guarantee on a later fallback step: after the running agent
    /// hits capacity, a capacity-limited agent between it and the next healthy
    /// one is still named.
    #[tokio::test]
    async fn capacity_notice_names_skipped_agent_after_a_capacity_hit() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "flag-agent", "good-agent"]);
        registry.mark_unavailable("flag-agent", Duration::from_secs(3600));
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].agent, "good-agent");

        let comments = api.comments();
        assert!(
            comments.iter().any(|c| {
                c.contains("capacity-agent")
                    && c.contains("flag-agent")
                    && c.contains("switching to **good-agent**")
            }),
            "the switch notice must name the skipped agent: {comments:?}"
        );
    }

    /// Issue #94: the first fallback notice must state *why* each requested
    /// agent is unavailable, not only that it is.
    #[tokio::test]
    async fn notice_reports_the_reason_agents_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "flag-agent", "good-agent"]);
        // A previous job exhausted `capacity-agent` and could not start
        // `flag-agent`; this mirrors the real `codex` + `agy` fallback that
        // prompted issue #94.
        registry.mark_unavailable_with_reason(
            "capacity-agent",
            Duration::from_secs(3600),
            UnavailableReason::CapacityLimit,
        );
        registry.mark_unavailable_with_reason(
            "flag-agent",
            Duration::from_secs(3600),
            UnavailableReason::StartFailed,
        );
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let comments = api.comments();
        assert!(
            comments.iter().any(|c| {
                c.contains("capacity-agent")
                    && c.contains("(capacity limit)")
                    && c.contains("flag-agent")
                    && c.contains("(start failed)")
                    && c.contains("switching to **good-agent**")
            }),
            "the notice must explain why each agent is unavailable: {comments:?}"
        );
    }

    /// Issue #94: a run that cannot start is reported as "start failed", and a
    /// capacity-marked agent passed over on the way keeps its own reason.
    #[tokio::test]
    async fn switch_notice_reports_each_agents_reason() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        config.agents.overrides.insert(
            "missing-agent".into(),
            crate::config::AgentConfig {
                command: Some("definitely-not-a-real-binary-xyz".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);
        let registry =
            isolated_registry(&config, &["missing-agent", "capacity-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("missing-agent".into()),
                    message: "go".into(),
                },
                "missing-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&message("o/r"), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].agent, "good-agent");

        let status = api.comments().join("\n");
        assert!(status.contains("(start failed)"), "{status}");
        assert!(status.contains("(capacity limit)"), "{status}");
    }

    /// Regression test for issue #77: the acknowledgement and every fallback
    /// notice are merged into a single status comment instead of one comment
    /// per step.
    #[tokio::test]
    async fn fallback_notices_are_merged_into_one_comment() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry =
            isolated_registry(&config, &["capacity-agent", "broken-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&SessionStore::key(&untracked_pr(), Some("default")))
            .unwrap();
        assert_eq!(session.runs[0].agent, "good-agent");

        let comments = api.comments();
        assert_eq!(
            comments.len(),
            1,
            "the calling sequence must be one comment: {comments:?}"
        );
        let status = &comments[0];
        assert!(status.starts_with("forge-bot: 🤖 On it"), "{status}");
        assert!(status.contains("capacity-agent"), "{status}");
        assert!(status.contains("broken-agent"), "{status}");
        assert!(status.contains("switching to **good-agent**"), "{status}");
        // Issue #80: the headline must name the agent that actually runs, not
        // the requested agent that was skipped.
        assert!(
            status.contains("running agent **good-agent**"),
            "the headline must name the final agent: {status}"
        );
        assert!(
            !status.contains("running agent **capacity-agent**"),
            "the headline must not name the skipped agent: {status}"
        );
    }

    /// With a forge that supports editing, the acknowledgement is posted on
    /// accept and every fallback notice is appended to that same comment, so
    /// the thread still gets one status comment (issue #77).
    #[tokio::test]
    async fn tracked_status_comment_is_edited_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry =
            isolated_registry(&config, &["capacity-agent", "broken-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry.clone(),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                untracked_pr(),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let comments = api.comments();
        assert_eq!(
            comments.len(),
            1,
            "the tracked acknowledgement must be edited, not duplicated: {comments:?}"
        );
        let status = &comments[0];
        assert!(status.starts_with("forge-bot: 🤖 On it"), "{status}");
        assert!(status.contains("capacity-agent"), "{status}");
        assert!(status.contains("broken-agent"), "{status}");
        assert!(status.contains("switching to **good-agent**"), "{status}");
        // Issue #80: the tracked comment is edited as the sequence falls back,
        // so its headline also names the final agent.
        assert!(
            status.contains("running agent **good-agent**"),
            "the headline must name the final agent: {status}"
        );
        assert!(
            !status.contains("running agent **capacity-agent**"),
            "the headline must not name the skipped agent: {status}"
        );
    }

    /// Inline review comments use the same tracked flow as any other comment:
    /// the acknowledgement is posted on accept and fallback notices edit that
    /// same review comment in place.
    #[tokio::test]
    async fn inline_review_acknowledgement_is_edited_in_place() {
        use crate::forge::{ReplyTarget, ReviewCommentTarget};

        let dir = tempfile::tempdir().unwrap();
        let mut config = capacity_config(dir.path());
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["capacity-agent", "good-agent"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mut review = message("o/r");
        review.is_pull_request = true;
        review.location = Url::parse("http://forge.local/o/r/pulls/1#issuecomment-1").unwrap();
        review.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
            review_id: 9,
            path: "src/lib.rs".into(),
            line: 4,
            extra_lines_count: 0,
        });

        dispatcher
            .submit(
                review,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "go".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();

        wait_for_drain(&sessions).await;

        let comments = api.comments();
        assert_eq!(
            comments.len(),
            1,
            "the inline acknowledgement must be edited, not duplicated: {comments:?}"
        );
        assert!(comments[0].contains("On it"), "{comments:?}");
        assert!(
            comments[0].contains("switching to **good-agent**"),
            "the fallback notice must edit the same review comment: {comments:?}"
        );
    }

    /// The tracked acknowledgement is posted by `submit`, before the worker
    /// runs, so a busy or slow agent still does not leave the thread silent.
    #[tokio::test]
    async fn tracked_acknowledgement_is_posted_on_accept() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = true;
        config.policy.allow_all = true;
        config.agents.overrides.insert(
            "custom".into(),
            crate::config::AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions,
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("custom".into()),
                    message: "go".into(),
                },
                "custom",
            )
            .await
            .unwrap();

        // The worker may already have edited the comment by now.
        let comments = api.original_replies.lock().unwrap();
        assert_eq!(comments.len(), 1, "{comments:?}");
        assert!(
            comments[0].starts_with("forge-bot: 🤖 Waiting for host capacity"),
            "{}",
            comments[0]
        );
    }

    // --- conversation scheduling ------------------------------------------

    /// Message for a specific issue number, so tests can address distinct
    /// conversations.
    fn message_at(repo: &str, number: u64) -> ForgeMessage {
        let mut message = message(repo);
        message.number = Some(number);
        message.location =
            Url::parse(&format!("http://forge.local/{repo}/issues/{number}")).unwrap();
        message
    }

    /// Blocking shell agent: it logs `start:<token>` for the token found in the
    /// prompt, waits for `$AGENT_RELEASE/<token>`, then logs `end:<token>`. The
    /// token lets a test hold several runs open and observe their overlap.
    const GATE_AGENT: &str = r#"
prompt=$(cat)
token=$(printf '%s' "$prompt" | grep -o 'TOKEN_[A-Z]' | head -n1)
echo "start:$token" >> "$AGENT_LOG"
while [ ! -e "$AGENT_RELEASE/$token" ]; do sleep 0.02; done
echo "end:$token" >> "$AGENT_LOG"
echo finished
"#;

    fn gated_config(
        dir: &std::path::Path,
        workers: usize,
    ) -> (Config, std::path::PathBuf, std::path::PathBuf) {
        let mut config = test_config(dir);
        config.session.workers = workers;
        config.policy.allow_all = true;
        let log = dir.join("agent.log");
        let release = dir.join("release");
        std::fs::create_dir_all(&release).unwrap();
        config.agents.overrides.insert(
            "gate".into(),
            crate::config::AgentConfig {
                command: Some("sh".into()),
                args: Some(vec!["-c".into(), GATE_AGENT.trim().into()]),
                env: [
                    ("AGENT_LOG".to_string(), log.display().to_string()),
                    ("AGENT_RELEASE".to_string(), release.display().to_string()),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        (config, log, release)
    }

    async fn wait_for_log(log: &std::path::Path, needle: &str) {
        for _ in 0..500 {
            if std::fs::read_to_string(log)
                .map(|contents| contents.contains(needle))
                .unwrap_or(false)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "timed out waiting for {needle:?} in {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
    }

    fn started_count(log: &std::path::Path) -> usize {
        std::fs::read_to_string(log)
            .map(|contents| {
                contents
                    .lines()
                    .filter(|line| line.starts_with("start:"))
                    .count()
            })
            .unwrap_or(0)
    }

    async fn wait_for_started(log: &std::path::Path, expected: usize) {
        for _ in 0..500 {
            if started_count(log) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "timed out waiting for {expected} agents to start; log: {}",
            std::fs::read_to_string(log).unwrap_or_default()
        );
    }

    fn release_token(release: &std::path::Path, token: &str) {
        std::fs::write(release.join(token), b"").unwrap();
    }

    fn gated_dispatcher(
        dir: &std::path::Path,
        workers: usize,
    ) -> (
        Arc<Dispatcher>,
        Arc<SessionStore>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        gated_dispatcher_with_api(dir, workers, Arc::new(NoopForgeApi), false)
    }

    /// [`gated_dispatcher`] with a chosen forge API, and optionally with result
    /// comments enabled so a successful run posts its own reply.
    fn gated_dispatcher_with_api(
        dir: &std::path::Path,
        workers: usize,
        api: Arc<dyn ForgeApi>,
        result_replies: bool,
    ) -> (
        Arc<Dispatcher>,
        Arc<SessionStore>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let (mut config, log, release) = gated_config(dir, workers);
        config.reply.result = result_replies;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api,
            Policy::new(&config.policy),
        )
        .unwrap();
        (dispatcher, sessions, log, release)
    }

    async fn submit_token(dispatcher: &Dispatcher, repo: &str, number: u64, token: &str) {
        let mut message = message_at(repo, number);
        if dispatcher.inner.config.reply.result {
            // Exercise queue-owned success replies on a forge that uses them.
            message.forge = ForgeKind::GitHub;
        }
        dispatcher
            .submit(
                message,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("gate".into()),
                    message: token.into(),
                },
                "gate",
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn status_names_fallback_agent_while_it_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.agents.overrides.insert(
            "capacity-agent".into(),
            capacity_config(dir.path()).agents.overrides["capacity-agent"].clone(),
        );
        config.agent_sequence = vec!["capacity-agent".into(), "gate".into()];
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let registry = registry_with_limited_agent(&config, &["capacity-agent", "gate"]);
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        dispatcher
            .submit(
                message("o/r"),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("capacity-agent".into()),
                    message: "TOKEN_A".into(),
                },
                "capacity-agent",
            )
            .await
            .unwrap();
        wait_for_log(&log, "start:TOKEN_A").await;

        let snapshot = dispatcher.threads().unwrap();
        let persisted = sessions.list().pop().unwrap();
        // Release the process before asserting, including on test failure.
        release_token(&release, "TOKEN_A");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0].state,
            super::super::status::ThreadState::Running
        );
        assert_eq!(snapshot[0].agent, "gate");
        assert_eq!(snapshot[0].runs, 1);
        assert_eq!(snapshot[0].queued, 0);
        assert_eq!(persisted.agent, "gate");
        assert_eq!(persisted.runs[0].agent, "gate");
        assert_eq!(snapshot[0].context_percent, None);
        wait_for_drain(&sessions).await;
        assert_eq!(sessions.list()[0].runs[0].context_usage, None);
    }

    #[derive(Default)]
    struct SlowChildAck {
        notices: Mutex<Vec<String>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl ForgeApi for SlowChildAck {
        async fn post_comment(&self, _: &Url, body: &str) -> Result<()> {
            self.notices.lock().unwrap().push(body.into());
            Ok(())
        }

        async fn update_reply(&self, _: &ForgeMessage, id: &str, body: &str) -> Result<()> {
            assert_eq!(id, "delayed");
            self.notices.lock().unwrap().push(body.into());
            Ok(())
        }

        async fn reply_tracked(&self, message: &ForgeMessage, _: &str) -> Result<Option<String>> {
            if message.author == "lead" {
                self.started.notify_one();
                self.release.notified().await;
                return Ok(Some("delayed".into()));
            }
            Ok(None)
        }
    }

    async fn submit_child(dispatcher: &Dispatcher, number: u64, token: &str) {
        let mut message = message_at("o/r", number);
        message.author = "lead".into();
        message.body = format!("@agent --agent=gate {token}");
        let (mention, agent) = dispatcher.route(&message).unwrap().unwrap();
        dispatcher.submit(message, mention, &agent).await.unwrap();
    }

    #[tokio::test]
    async fn terminate_queued_discards_late_ack_and_buffered_mentions() {
        check_cancel_ack(2).await;
        check_cancel_ack(1).await;
    }

    async fn check_cancel_ack(capacity: usize) {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.reply.ack = true;
        config.session.queue_capacity = capacity;
        add_orchestration_users(&mut config);
        let config = Arc::new(config);
        let api = Arc::new(SlowChildAck::default());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            isolated_registry(&config, &["gate"]),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        let d = dispatcher.clone();
        let child = tokio::spawn(async move { submit_child(&d, 1, "TOKEN_A").await });
        api.started.notified().await;
        if capacity > 1 {
            submit_token(&dispatcher, "o/r", 1, "TOKEN_B").await;
        }
        let key = sessions.pending_jobs().unwrap()[0].session_key();
        assert!(dispatcher.terminate_queued(&key).await.unwrap());
        assert_eq!(dispatcher.capacity().queued, 0);
        assert!(sessions.pending_jobs().unwrap().is_empty());

        // A new request can start even before the cancelled acknowledgement returns.
        tokio::time::timeout(
            Duration::from_secs(3),
            submit_token(&dispatcher, "o/r", 1, "TOKEN_C"),
        )
        .await
        .expect("cancellation must release the input permit");
        wait_for_log(&log, "start:TOKEN_C").await;
        api.release.notify_one();
        child.await.unwrap();
        assert_eq!(
            api.notices
                .lock()
                .unwrap()
                .iter()
                .filter(|body| body.contains(QUEUE_TERMINATED))
                .count(),
            capacity
        );
        assert!(!dispatcher.terminate_queued(&key).await.unwrap());
        release_token(&release, "TOKEN_C");
        wait_for_drain(&sessions).await;
        assert_eq!(sessions.get(&key).unwrap().runs.len(), 1);
        assert_eq!(
            std::fs::read_to_string(log).unwrap(),
            "start:TOKEN_C\nend:TOKEN_C\n"
        );
    }

    #[tokio::test]
    async fn pressure_recovery_precedes_backlog() {
        check_pressure_order(false).await;
    }

    #[tokio::test]
    async fn pressure_preserves_order_during_slow_ack() {
        check_pressure_order(true).await;
    }

    async fn check_pressure_order(delay_ack: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.reply.ack = delay_ack;
        add_orchestration_users(&mut config);
        config.users.get_mut("lead").unwrap().agent = Some("gate".into());
        let config = Arc::new(config);
        let api = Arc::new(SlowChildAck::default());
        let (sampled, mut samples) = mpsc::unbounded_channel();
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(!delay_ack));
        let pressure = busy.clone();
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::with_sampler(
            config.clone(),
            isolated_registry(&config, &["gate"]),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
            move || {
                let hold = pressure.load(Ordering::SeqCst);
                sampled.send(hold).unwrap();
                cpu_load(hold)
            },
        )
        .unwrap();

        if delay_ack {
            let d = dispatcher.clone();
            let child = tokio::spawn(async move { submit_child(&d, 1, "TOKEN_A").await });
            api.started.notified().await;
            submit_token(&dispatcher, "o/r", 1, "TOKEN_B").await;
            submit_token(&dispatcher, "o/r", 9, "TOKEN_X").await;
            wait_for_started(&log, 1).await;
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "start:TOKEN_X\n");
            assert_eq!(dispatcher.capacity().queued, 2);
            for job in sessions
                .pending_jobs()
                .unwrap()
                .iter()
                .filter(|j| j.message.number == Some(1))
            {
                assert!(!dispatcher.inner.job_workspace(job).unwrap().exists());
            }
            assert_eq!(samples.recv().await, Some(false));
            busy.store(true, Ordering::SeqCst);
            api.release.notify_one();
            child.await.unwrap();
            release_token(&release, "TOKEN_X");
        } else {
            submit_child(&dispatcher, 1, "TOKEN_A").await;
            for (number, token) in [
                (2, "TOKEN_B"),
                (3, "TOKEN_C"),
                (4, "TOKEN_D"),
                (5, "TOKEN_E"),
            ] {
                submit_token(&dispatcher, "o/r", number, token).await;
            }
        }
        assert_eq!(samples.recv().await, Some(true));
        assert_eq!(dispatcher.capacity().busy, 0);
        assert_eq!(dispatcher.capacity().queued, if delay_ack { 2 } else { 5 });
        for token in ["TOKEN_A", "TOKEN_B", "TOKEN_C", "TOKEN_D", "TOKEN_E"] {
            release_token(&release, token);
        }
        busy.store(false, Ordering::SeqCst);
        tokio::time::pause();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), samples.recv())
                .await
                .unwrap(),
            Some(false)
        );
        tokio::time::resume();
        wait_for_drain(&sessions).await;
        let contents = std::fs::read_to_string(&log).unwrap();
        let starts: Vec<_> = contents
            .lines()
            .filter_map(|line| line.strip_prefix("start:TOKEN_"))
            .collect();
        if delay_ack {
            assert_eq!(starts, ["X", "A", "B"]);
        } else {
            assert_eq!(starts, ["A", "B", "C", "D", "E"]);
        }
    }

    fn cpu_load(hold: bool) -> crate::load::Readings {
        crate::load::Readings {
            cpu_busy: Some(if hold { 98. } else { 5. }),
            memory_available: Some(75.),
            io_some_avg10: Some(0.),
        }
    }

    #[tokio::test]
    async fn pressure_holds_every_origin_before_checkout_and_resumes_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 4);
        config.reply.ack = true;
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        add_orchestration_users(&mut config);
        config.users.get_mut("lead").unwrap().agent = Some("gate".into());
        let config = Arc::new(config);
        let api = Arc::new(EditableApi::default());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let (sampled, mut samples) = mpsc::unbounded_channel();
        let count = AtomicUsize::new(0);
        let dispatcher = Dispatcher::with_sampler(
            config.clone(),
            isolated_registry(&config, &["gate"]),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
            move || {
                let n = count.fetch_add(1, Ordering::SeqCst);
                sampled.send(n).unwrap();
                cpu_load(n < 2)
            },
        )
        .unwrap();
        submit_token(&dispatcher, "o/r", 1, "TOKEN_A").await;
        submit_child(&dispatcher, 2, "TOKEN_B").await;
        let mut lead = message_at("o/r", 3);
        lead.body = "@lead --agent=gate TOKEN_C".into();
        let (mention, agent) = dispatcher.route(&lead).unwrap().unwrap();
        dispatcher.submit(lead, mention, &agent).await.unwrap();
        let mut automatic = message_at("o/r", 4);
        automatic.author = AUTO_TRIGGER_AUTHOR.into();
        automatic.event = "action_run_failure".into();
        automatic.comment_id = None;
        dispatcher
            .submit_auto(
                automatic,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "TOKEN_D".into(),
                },
                "gate",
                "trusted",
                "ci".into(),
            )
            .await
            .unwrap();
        tokio::time::pause();
        for n in 0..2 {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(60), samples.recv())
                    .await
                    .unwrap(),
                Some(n)
            );
            assert_eq!(
                dispatcher.capacity(),
                Capacity {
                    workers: 4,
                    busy: 0,
                    queued: 4
                }
            );
            assert_eq!(started_count(&log), 0);
            let jobs = sessions.pending_jobs().unwrap();
            assert_eq!(jobs.len(), 4);
            for job in jobs {
                assert!(!dispatcher.inner.job_workspace(&job).unwrap().exists());
            }
            assert!(
                api.comments()
                    .iter()
                    .all(|msg| msg.contains("Waiting for host capacity"))
            );
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), samples.recv())
                .await
                .unwrap(),
            Some(2)
        );
        tokio::time::resume();
        wait_for_started(&log, 4).await;
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                workers: 4,
                busy: 4,
                queued: 0
            }
        );
        assert!(samples.try_recv().is_err());
        assert_eq!(api.comments().len(), 4);
        assert!(api.comments().iter().all(|msg| msg.contains("On it")));
        for token in ["TOKEN_A", "TOKEN_B", "TOKEN_C", "TOKEN_D"] {
            release_token(&release, token);
        }
        wait_for_drain(&sessions).await;
        assert_eq!(started_count(&log), 4);
    }

    #[tokio::test]
    async fn pressure_holds_steering_without_interrupting_the_live_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.agent_sequence = vec!["steering".into()];
        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let (sampled, mut samples) = mpsc::unbounded_channel();
        let count = AtomicUsize::new(0);
        let dispatcher = Dispatcher::with_sampler(
            Arc::new(config.clone()),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
            move || {
                let n = count.fetch_add(1, Ordering::SeqCst);
                sampled.send(n).unwrap();
                cpu_load(n == 1)
            },
        )
        .unwrap();
        for text in ["first", "second"] {
            dispatcher
                .submit(
                    message("o/r"),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: Some("steering".into()),
                        message: text.into(),
                    },
                    "steering",
                )
                .await
                .unwrap();
            wait_for_counter(&steering.runs, 1).await;
        }
        assert_eq!(samples.recv().await, Some(0));
        assert_eq!(samples.recv().await, Some(1));
        assert!(steering.steers().is_empty());
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                workers: 1,
                busy: 1,
                queued: 1
            }
        );
        tokio::time::pause();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), samples.recv())
                .await
                .unwrap(),
            Some(2)
        );
        tokio::time::resume();
        wait_for_drain(&sessions).await;
        assert_eq!(steering.steers(), ["second"]);
        assert_eq!(steering.runs(), 1);
    }

    /// Comments on different issues must not be serialized behind each other
    /// (issue #35).
    #[tokio::test]
    async fn different_conversations_run_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 2);

        submit_token(&dispatcher, "o/r", 11, "TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 22, "TOKEN_B").await;

        // Both runs must be in flight at the same time.
        wait_for_log(&log, "start:TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_B").await;
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(
            !contents.contains("end:TOKEN_A"),
            "A must still run: {contents}"
        );
        assert!(
            !contents.contains("end:TOKEN_B"),
            "B must still run: {contents}"
        );

        release_token(&release, "TOKEN_A");
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
    }

    /// `[session] workers` is the single cap shared by every adapter: a burst
    /// of mentions on distinct conversations can never run more agent
    /// processes than the configured number of workers (issue #45).
    #[tokio::test]
    async fn workers_bound_all_agents() {
        let dir = tempfile::tempdir().unwrap();
        // Two conversations may run at once; the third must wait for a slot.
        let (config, log, release) = gated_config(dir.path(), 2);
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        for (number, token) in [(11, "TOKEN_A"), (22, "TOKEN_B"), (33, "TOKEN_C")] {
            submit_token(&dispatcher, "o/r", number, token).await;
        }

        // Exactly two agents may be in flight; a third would exceed the cap.
        wait_for_started(&log, 2).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            started_count(&log),
            2,
            "a third agent must wait for a free slot: {}",
            std::fs::read_to_string(&log).unwrap()
        );

        // Freeing one slot lets the next queued agent start.
        let first = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("start:").map(str::to_owned))
            .expect("one agent started");
        release_token(&release, &first);
        wait_for_started(&log, 3).await;

        for token in ["TOKEN_A", "TOKEN_B", "TOKEN_C"] {
            release_token(&release, token);
        }
        wait_for_drain(&sessions).await;
    }

    /// Two mentions in the same conversation must not run at the same time.
    #[tokio::test]
    async fn same_conversation_runs_are_serialized() {
        let dir = tempfile::tempdir().unwrap();
        // Spare capacity: the conversation must still serialize itself.
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 2);

        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 7, "TOKEN_B").await;

        // Give the scheduler a chance to (incorrectly) start the follow-up.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(
            !contents.contains("start:TOKEN_B"),
            "the follow-up must wait for the current run: {contents}"
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "end:TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;

        let contents = std::fs::read_to_string(&log).unwrap();
        let first_start = contents.find("start:TOKEN_A").unwrap();
        let first_end = contents.find("end:TOKEN_A").unwrap();
        let second_start = contents.find("start:TOKEN_B").unwrap();
        assert!(
            first_start < first_end && first_end < second_start,
            "runs must be ordered and not overlap: {contents}"
        );
    }

    fn codex_config(dir: &std::path::Path, log: &std::path::Path) -> Config {
        let mut config = explicit_config(dir);
        config.policy.allow_all = true;
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        config.capacity.fallback = false;
        config.agents.overrides.insert(
            "codex".into(),
            crate::config::AgentConfig {
                command: Some(
                    concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/fixtures/fake_codex_app_server.py"
                    )
                    .into(),
                ),
                env: [
                    ("FAKE_CODEX_LOG".into(), log.display().to_string()),
                    (
                        "FAKE_CODEX_THREADS".into(),
                        dir.join("threads.json").display().to_string(),
                    ),
                ]
                .into(),
                ..Default::default()
            },
        );
        config
    }

    async fn submit_comment(dispatcher: &Dispatcher, message: ForgeMessage) -> Option<Uuid> {
        let (mention, agent) = dispatcher.route(&message).unwrap().unwrap();
        dispatcher.submit(message, mention, &agent).await.unwrap()
    }

    #[tokio::test]
    async fn repeat_starts_a_new_codex_thread_and_linked_follow_ups_resume_it_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex.jsonl");
        let config = codex_config(dir.path(), &log);
        for (n, text) in [
            (3, "--agent=codex --model=pinned start"),
            (3, "--repeat run again"),
            (4, "check the PR"),
            (3, "--repeat --effort=high run once more"),
            (3, "explain --repeat"),
            (5, "--agent=codex --repeat first call"),
        ] {
            let dispatcher = dispatcher_for(config.clone(), dir.path());
            let mut msg = message_at("o/r", n);
            msg.body = format!("@shylock-bot {text}");
            if n == 4 {
                msg.is_pull_request = true;
                msg.location.set_path("/o/r/pulls/4");
                msg.linked_issue = crate::forge::forgejo_issue_ref("Closes #3");
            }
            let id = submit_comment(&dispatcher, msg.clone()).await.unwrap();
            wait_for_drain(&dispatcher.inner.sessions).await;
            let key = SessionStore::key(&msg, Some("shylock-bot"));
            let history = dispatcher.inner.sessions.get(&key).unwrap();
            let run = history.runs.last().unwrap();
            assert_eq!(run.job_id, id);
            assert_eq!(run.success, Some(true), "{:?}", run.summary);
            if n != 5 {
                assert_eq!(run.model.as_deref(), Some("pinned"));
            }
            let prompt = run.prompt.as_deref().unwrap();
            if run.repeat {
                assert!(prompt.contains("Keep this issue open"), "{prompt}");
                assert!(prompt.contains("ordinary link"));
                assert!(prompt.contains("@shylock-reviewer"));
                assert!(!prompt.contains("Closes #") && !prompt.contains("--repeat"));
            } else if history.runs.len() == 1 {
                assert!(prompt.contains("Closes #3"));
            } else {
                assert!(prompt.starts_with("Follow-up comment"));
                assert!(prompt.contains(text));
            }
        }
        let threads: Vec<_> = std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|call| call["method"] == "turn/start")
            .map(|call| call["params"]["threadId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            threads,
            [
                "thread-1", "thread-2", "thread-2", "thread-3", "thread-3", "thread-4"
            ]
        );
    }

    #[tokio::test]
    async fn repeat_rejects_busy_issues_once_without_steering_or_changing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.policy.allow_all = true;
        let config = Arc::new(config);
        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        let mut first = message("o/r");
        first.body = "@shylock-bot --agent=steering --repeat start".into();
        submit_comment(&dispatcher, first.clone()).await.unwrap();
        wait_for_counter(&steering.runs, 1).await;
        assert!(submit_comment(&dispatcher, first).await.is_none());
        assert!(api.comments().is_empty());
        let mut busy = message("o/r");
        busy.body = "@shylock-bot --repeat --model=unwanted retry".into();
        assert!(submit_comment(&dispatcher, busy.clone()).await.is_none());
        assert_eq!(api.comments().len(), 1);
        assert!(api.comments()[0].1.contains("already running"));
        assert!(
            sessions
                .conversation_selection(&busy, Some("shylock-bot"))
                .unwrap()
                .model
                .is_none()
        );
        assert!(steering.steers().is_empty());
        // A full worker pool does not mean another issue is running.
        let mut other = message_at("o/r", 2);
        other.body = "@shylock-bot --repeat independent".into();
        submit_comment(&dispatcher, other).await.unwrap();
        steering.release.notify_one();
        wait_for_drain(&sessions).await;
        assert!(submit_comment(&dispatcher, busy).await.is_none());
        assert_eq!(api.comments().len(), 1);
        assert_eq!(steering.runs(), 1);

        let mut review = message_at("other/repo", 7);
        review.is_pull_request = true;
        review.location.set_path("/other/repo/pulls/7");
        review.linked_issue = crate::forge::forgejo_issue_ref("Closes o/r#1");
        review.body = "@shylock-reviewer --agent=steering review".into();
        submit_comment(&dispatcher, review).await.unwrap();
        wait_for_counter(&steering.runs, 2).await;
        let mut repeat = message("o/r");
        repeat.body = "@shylock-bot --repeat run again".into();
        assert!(submit_comment(&dispatcher, repeat).await.is_none());
        assert!(api.comments()[1].1.contains("already running"));
        steering.release.notify_one();
        wait_for_drain(&sessions).await;
    }

    #[tokio::test]
    async fn repeat_requires_a_bare_flag_on_a_default_agent_issue_comment() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.policy.allow_all = true;
        let dispatcher = dispatcher_for(config, dir.path());
        for (target, option, pr, description) in [
            ("shylock-reviewer", "--repeat", false, false),
            ("shylock-bot", "--repeat", true, false),
            ("shylock-bot", "--repeat", false, true),
            ("shylock-bot", "--repeat=true", false, false),
            ("shylock-bot", "--repeat --repeat", false, false),
        ] {
            let mut invalid = message("o/r");
            invalid.body = format!("@{target} {option} try");
            invalid.is_pull_request = pr;
            if description {
                invalid.comment_id = None;
                invalid.event = "issues".into();
            }
            assert!(submit_comment(&dispatcher, invalid).await.is_none());
        }
        assert!(dispatcher.inner.sessions.pending_jobs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn linked_pr_runs_send_and_record_follow_ups_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("codex.jsonl");
        let config = codex_config(dir.path(), &log);
        let mention = |text: &str| Mention {
            agent: Some("codex".into()),
            message: text.into(),
            model: None,
            effort: None,
            ascension: None,
        };
        let dispatcher = dispatcher_for(config.clone(), dir.path());
        let mut issue = message_at("o/r", 3);
        issue.body = "@shylock-bot implement".into();
        dispatcher
            .submit(issue, mention("implement"), "codex")
            .await
            .unwrap();
        wait_for_drain(&dispatcher.inner.sessions).await;
        drop(dispatcher);

        let dispatcher = dispatcher_for(config, dir.path());
        let mut pr = message_at("o/r", 4);
        pr.is_pull_request = true;
        pr.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        pr.location = Url::parse("http://forge.local/o/r/pulls/4#issuecomment-9").unwrap();
        pr.author = "shylock-reviewer".into();
        pr.body = "@shylock-bot fix the test".into();
        dispatcher
            .submit(pr.clone(), mention("fix the test"), "codex")
            .await
            .unwrap();
        wait_for_drain(&dispatcher.inner.sessions).await;

        pr.location.set_fragment(None);
        pr.author = AUTO_TRIGGER_AUTHOR.into();
        pr.event = "action_run_failure".into();
        pr.body.clear();
        pr.comment_id = None;
        dispatcher
            .submit_auto(
                pr,
                mention("repair CI"),
                "codex",
                "trusted",
                "failure".into(),
            )
            .await
            .unwrap();
        wait_for_drain(&dispatcher.inner.sessions).await;

        let inputs: Vec<_> = std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|request| request["method"] == "turn/start")
            .map(|request| {
                request["params"]["input"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        let stored = SessionStore::open(dir.path()).unwrap().list();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].runs.len(), 3);
        assert_eq!(inputs.len(), 3);
        for (run, input) in stored[0].runs.iter().zip(&inputs) {
            assert_eq!(run.success, Some(true));
            assert_eq!(run.prompt.as_ref(), Some(input));
            assert!(run.follow_up_prompts.is_empty());
        }
        insta::assert_snapshot!(
            "linked_pr_after_restart",
            inputs
                .join("\n")
                .replace(dir.path().to_str().unwrap(), "[root]")
        );
    }

    #[tokio::test]
    async fn linked_issue_pr_jobs_share_queue_and_status_with_spare_workers() {
        for cross_repo in [false, true] {
            for pr_first in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 2);
                let issue = message_at("o/r", 3);
                let mut pr = message_at(if cross_repo { "other/repo" } else { "o/r" }, 4);
                pr.is_pull_request = true;
                pr.location = url::Url::parse(&format!(
                    "http://forge.local/{}/pulls/4#issuecomment-9",
                    pr.repository
                ))
                .unwrap();
                pr.linked_issue = crate::forge::forgejo_issue_ref(if cross_repo {
                    "Closes o/r#3"
                } else {
                    "Closes #3"
                });
                let (first, second) = if pr_first { (pr, issue) } else { (issue, pr) };
                for (message, token) in [(first, "TOKEN_A"), (second.clone(), "TOKEN_B")] {
                    dispatcher
                        .submit(
                            message,
                            Mention {
                                ascension: None,
                                agent: Some("gate".into()),
                                model: None,
                                effort: None,
                                message: token.into(),
                            },
                            "gate",
                        )
                        .await
                        .unwrap();
                    if token == "TOKEN_A" {
                        wait_for_log(&log, "start:TOKEN_A").await;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(
                    !std::fs::read_to_string(&log)
                        .unwrap()
                        .contains("start:TOKEN_B")
                );
                let threads = dispatcher.threads().unwrap();
                assert_eq!(threads.len(), 1);
                assert_eq!(threads[0].number, Some(3));
                assert_eq!(threads[0].thread_type, "issue");
                assert_eq!(threads[0].queued, 1);
                assert_eq!(threads[0].location, "http://forge.local/o/r/issues/3");
                let pending = sessions.pending_jobs().unwrap();
                let follow_up = pending
                    .iter()
                    .find(|job| job.mention.message == "TOKEN_B")
                    .unwrap();
                assert_eq!(follow_up.message.location, second.location);
                assert_eq!(follow_up.message.is_pull_request, second.is_pull_request);
                release_token(&release, "TOKEN_A");
                wait_for_log(&log, "start:TOKEN_B").await;
                release_token(&release, "TOKEN_B");
                wait_for_drain(&sessions).await;
                let threads = dispatcher.threads().unwrap();
                assert_eq!(threads.len(), 1);
                assert_eq!(threads[0].runs, 2);
                let stored = SessionStore::open(dir.path()).unwrap().list();
                assert_eq!(stored.len(), 1);
                let runs = &stored[0].runs;
                assert_eq!(runs.len(), 2);
                let prompts = runs
                    .iter()
                    .map(|run| run.prompt.as_deref().unwrap())
                    .collect::<Vec<_>>()
                    .join("\n");
                let repo = if cross_repo {
                    "cross_repo"
                } else {
                    "same_repo"
                };
                let first = if pr_first { "pr" } else { "issue" };
                insta::assert_snapshot!(
                    format!("linked_{repo}_{first}_first"),
                    prompts.replace(dir.path().to_str().unwrap(), "[root]")
                );
                assert!(runs[0].follow_up_prompts.is_empty());
            }
        }
    }

    fn live_dispatcher(
        mut config: Config,
        release_after: usize,
    ) -> (Arc<Dispatcher>, Arc<SteeringAgent>) {
        config.policy.allow_all = true;
        let config = Arc::new(config);
        let steering = Arc::new(SteeringAgent {
            release_after,
            ..SteeringAgent::new()
        });
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        let sessions = Arc::new(SessionStore::open(&config.session.dir).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions,
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        (dispatcher, steering)
    }

    #[tokio::test]
    async fn live_human_follow_ups_use_the_incoming_review_thread() {
        use crate::forge::{ReplyTarget, ReviewCommentTarget};

        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.users.insert(
            "alice".into(),
            crate::config::UserConfig {
                role: crate::config::UserRole::Human,
                host_user: String::new(),
                agent: None,
                agent_model: None,
                token: None,
            },
        );
        let (dispatcher, steering) = live_dispatcher(config, 2);
        for review_id in [Some(7), Some(9), None] {
            let mut msg = message("o/r");
            msg.is_pull_request = true;
            msg.location = "http://forge.local/o/r/pulls/1".parse().unwrap();
            msg.body = "@shylock-bot --agent=steering fix".into();
            if let Some(review_id) = review_id {
                msg.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
                    review_id,
                    path: "src/lib.rs".into(),
                    line: -42,
                    extra_lines_count: 0,
                });
            }
            let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
            dispatcher.submit(msg, mention, &agent).await.unwrap();
            wait_for_counter(&steering.runs, 1).await;
        }
        wait_for_drain(&dispatcher.inner.sessions).await;
        let prompts = steering.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].contains("review id 9, file `src/lib.rs`, line -42"));
        assert!(!prompts[1].contains("review id"));
        assert!(prompts.iter().all(|prompt| prompt.contains("@alice")));
    }

    #[tokio::test]
    async fn live_review_waits_for_settings_and_history_reads_without_stopping_scheduler() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, steering) = live_dispatcher(explicit_config(dir.path()), 1);
        let sessions = &dispatcher.inner.sessions;
        steering.ready.store(false, Ordering::SeqCst);
        let submit = |number, text: &str| {
            let mut msg = message_at("o/r", number);
            msg.body = format!("@shylock-reviewer --agent=steering {text}");
            msg.is_pull_request = true;
            msg.location = format!("http://forge.local/o/r/pulls/{number}")
                .parse()
                .unwrap();
            let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
            let dispatcher = &dispatcher;
            async move { dispatcher.submit(msg, mention, &agent).await.unwrap() }
        };
        submit(4, "first").await;
        wait_for_counter(&steering.runs, 1).await;
        submit(4, "second").await;
        let sql = |statement: &str| {
            sessions
                .db
                .read(|db| Ok(db.execute_batch(statement)?))
                .unwrap()
        };
        for table in ["repository_agent_settings", "agent_settings", "runs"] {
            sql(&format!("ALTER TABLE {table} RENAME TO offline"));
            steering.ready.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(steering.steers().is_empty(), "{table}");
            assert!(!dispatcher.terminate_queued("unrelated").await.unwrap());
            steering.ready.store(false, Ordering::SeqCst);
            sql(&format!("ALTER TABLE offline RENAME TO {table}"));
        }
        steering.ready.store(true, Ordering::SeqCst);
        wait_for_drain(sessions).await;
        assert_eq!(steering.steers(), ["second"]);
        steering.release.notify_one();
        submit(9, "unrelated").await;
        wait_for_drain(sessions).await;
        assert_eq!(steering.runs(), 2);
        assert_eq!(sessions.list().len(), 2);
    }

    #[tokio::test]
    async fn follow_up_during_fallback_inherits_only_dispatched_effort() {
        struct Primary {
            dispatch_before_failure: bool,
        }

        #[async_trait::async_trait]
        impl Agent for Primary {
            fn name(&self) -> &str {
                "primary"
            }
            fn supports_effort(&self) -> bool {
                true
            }
            fn effort_confirmation(&self, _: &str) -> Option<EffortConfirmation> {
                Some(EffortConfirmation::Dispatch)
            }
            async fn run_with_checkpoint<'a>(
                &self,
                request: &AgentRequest,
                context: &AgentContext,
                dispatch: crate::agent::Dispatch<'a>,
            ) -> Result<AgentOutcome> {
                if request.message == "fail" && !self.dispatch_before_failure {
                    return Ok(AgentOutcome::failure("setup failed", Duration::ZERO));
                }
                dispatch.await?;
                self.run(request, context).await
            }
            async fn run(&self, request: &AgentRequest, _: &AgentContext) -> Result<AgentOutcome> {
                if request.message == "fail" {
                    return Ok(AgentOutcome::failure("task failed", Duration::ZERO));
                }
                Ok(AgentOutcome::success("done", Duration::ZERO))
            }
        }

        #[derive(Default)]
        struct Fallback {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait::async_trait]
        impl Agent for Fallback {
            fn name(&self) -> &str {
                "fallback"
            }
            fn supports_effort(&self) -> bool {
                true
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                assert_eq!(context.effort.as_deref(), Some("high"));
                self.started.notify_one();
                self.release.notified().await;
                Ok(AgentOutcome::success("done", Duration::ZERO))
            }
        }

        for (dispatch_before_failure, expected) in [(false, "low"), (true, "high")] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = test_config(dir.path());
            config.policy.allow_all = true;
            config.capacity.fallback = true;
            config.agent_sequence = vec!["primary".into(), "fallback".into()];
            let config = Arc::new(config);
            let primary = Arc::new(Primary {
                dispatch_before_failure,
            });
            let fallback = Arc::new(Fallback::default());
            let agents: [Arc<dyn Agent>; 2] = [primary, fallback.clone()];
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(AgentRegistry::with_agents(&config, agents)),
                sessions.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&config.policy),
            )
            .unwrap();
            let submit = async |body: &str| {
                let mut msg = message("o/r");
                msg.body = format!("@agent {body}");
                let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
                dispatcher
                    .submit(msg, mention, &agent)
                    .await
                    .unwrap()
                    .unwrap()
            };
            submit("--effort=low start").await;
            wait_for_drain(&sessions).await;
            submit("--effort=high fail").await;
            tokio::time::timeout(Duration::from_secs(5), fallback.started.notified())
                .await
                .expect("fallback did not start");
            let id = submit("continue").await;
            let follow_up = sessions
                .pending_jobs()
                .unwrap()
                .into_iter()
                .find(|job| job.id == id)
                .unwrap();
            assert_eq!(follow_up.mention.effort.as_deref(), Some(expected));
            fallback.release.notify_one();
            wait_for_drain(&sessions).await;
        }
    }

    #[tokio::test]
    async fn dispatch_retries_prompt_and_effort_confirmation_before_sending_a_review() {
        use rusqlite::functions::FunctionFlags;

        #[derive(Default)]
        struct PreflightReviewer(Mutex<Vec<(bool, bool, Option<String>)>>);

        #[async_trait::async_trait]
        impl Agent for PreflightReviewer {
            fn name(&self) -> &str {
                "preflight"
            }
            fn supports_effort(&self) -> bool {
                true
            }
            fn effort_offset_owner(&self) -> EffortOffsetOwner {
                EffortOffsetOwner::Adapter
            }
            fn effort_confirmation(&self, _: &str) -> Option<EffortConfirmation> {
                Some(EffortConfirmation::Dispatch)
            }
            async fn run_with_checkpoint<'a>(
                &self,
                request: &AgentRequest,
                context: &AgentContext,
                dispatch: crate::agent::Dispatch<'a>,
            ) -> Result<AgentOutcome> {
                let baseline = context.effort.clone().unwrap();
                let target =
                    crate::agent::shifted_effort(self.name(), baseline, context.effort_offset());
                *context.reported_effort.lock().unwrap() = Some(target);
                dispatch.await?;
                self.run(request, context).await
            }
            async fn run(&self, _: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome> {
                self.0.lock().unwrap().push((
                    context.follow_up,
                    context.first_pr_review,
                    context.effort.clone(),
                ));
                Ok(AgentOutcome::success("done", Duration::ZERO))
            }
        }

        let prompt = "UPDATE ON runs WHEN OLD.payload ->> 'prompt' IS NULL AND NEW.payload ->> 'prompt' IS NOT NULL";
        let confirmation =
            "INSERT ON conversation_selections WHEN NEW.payload ->> 'effort' = 'high'";
        for (target, persistent) in [(prompt, false), (confirmation, false), (confirmation, true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = explicit_config(dir.path());
            config.policy.allow_all = true;
            config.agent_sequence = vec!["preflight".into()];
            let config = Arc::new(config);
            let reviewer = Arc::new(PreflightReviewer::default());
            let mut registry = crate::agent::fixtures::registry(&config);
            registry.insert_for_test("preflight", reviewer.clone());
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                config.clone(),
                Arc::new(registry),
                sessions.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&config.policy),
            )
            .unwrap();

            let attempts = Arc::new(AtomicUsize::new(0));
            let count = attempts.clone();
            sessions
                .db
                .read(|db| {
                    db.create_scalar_function(
                        "fail_dispatch",
                        0,
                        FunctionFlags::SQLITE_UTF8,
                        move |_| Ok(count.fetch_add(1, Ordering::SeqCst) == 0 || persistent),
                    )?;
                    db.execute_batch(&format!(
                        "CREATE TEMP TRIGGER fail BEFORE {target} AND fail_dispatch()
                     BEGIN SELECT RAISE(ABORT, 'dispatch unavailable'); END"
                    ))?;
                    Ok(())
                })
                .unwrap();
            for request in [
                "--agent=preflight --effort=high --ascension=+1 assess",
                "check again",
            ] {
                let mut msg = message_at("o/r", 4);
                msg.is_pull_request = true;
                msg.location = "http://forge.local/o/r/pulls/4".parse().unwrap();
                msg.body = format!("@shylock-reviewer {request}");
                let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
                assert!(
                    dispatcher
                        .submit(msg.clone(), mention, &agent)
                        .await
                        .unwrap()
                        .is_some()
                );
                wait_for_drain(&sessions).await;
                let selection = sessions
                    .conversation_selection(&msg, Some("shylock-reviewer"))
                    .unwrap();
                if persistent {
                    // A rejected confirmation must roll back the prompt and
                    // review marker too, without sending anything to the reviewer.
                    assert_eq!(attempts.load(Ordering::SeqCst), 3);
                    assert!(reviewer.0.lock().unwrap().is_empty());
                    assert!(selection.effort.is_none());
                    let history = sessions.list();
                    let run = &history[0].runs[0];
                    assert_eq!(run.success, Some(false));
                    assert!(run.prompt.is_none() && run.pr_review_job.is_none());
                    break;
                }
                assert_eq!(selection.effort.as_deref(), Some("high"));
            }
            if persistent {
                continue;
            }
            assert!(attempts.load(Ordering::SeqCst) >= 2);
            assert_eq!(
                *reviewer.0.lock().unwrap(),
                [
                    (false, true, Some("high".into())),
                    (true, false, Some("high".into())),
                ]
            );
            let history = sessions.list();
            let runs = &history[0].runs;
            assert_eq!(runs.len(), 2);
            assert!(
                runs.iter()
                    .all(|run| run.effort.as_deref() == Some("xhigh"))
            );
            assert!(
                runs.iter()
                    .all(|run| run.prompt.is_some() && run.success == Some(true))
            );
            assert_eq!(runs[0].pr_review_job, Some(runs[0].job_id));
            assert_eq!(runs[1].pr_review_job, None);
        }
    }

    #[tokio::test]
    async fn live_reviewer_follows_the_incoming_issue_or_linked_pr() {
        for pr_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (dispatcher, steering) = live_dispatcher(explicit_config(dir.path()), 4);
            let sessions = dispatcher.inner.sessions.clone();
            for (is_pr, author) in [
                (pr_first, "alice"),
                (false, "alice"),
                (true, "shylock-bot"),
                (true, "alice"),
                (false, "alice"),
            ] {
                let mut msg = message_at("o/r", if is_pr { 4 } else { 3 });
                msg.body = "@shylock-reviewer --agent=steering assess".into();
                msg.author = author.into();
                if is_pr {
                    msg.is_pull_request = true;
                    msg.location = "http://forge.local/o/r/pulls/4".parse().unwrap();
                    msg.linked_issue = Some(crate::forge::IssueRef {
                        repository: None,
                        number: 3,
                    });
                }
                let (mention, agent) = dispatcher.route(&msg).unwrap().unwrap();
                dispatcher.submit(msg, mention, &agent).await.unwrap();
                wait_for_counter(&steering.runs, 1).await;
            }
            wait_for_drain(&sessions).await;
            let sessions = sessions.list();
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].runs.len(), 1);
            let run = &sessions[0].runs[0];
            assert_eq!(run.follow_up_prompts.len(), 4);
            assert_eq!(run.follow_up_prompts, *steering.prompts.lock().unwrap());
            let first = if pr_first { "pr" } else { "issue" };
            insta::assert_snapshot!(
                format!("live_review_{first}_first"),
                run.follow_up_prompts.join("\n")
            );
        }
    }

    #[tokio::test]
    async fn cross_repository_linked_follow_up_must_queue_for_its_own_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.session.workers = 2;
        config.agent_sequence = vec!["steering".into()];
        let config = Arc::new(config);

        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        for name in registry.names() {
            if name != "steering" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        dispatcher
            .submit(
                message_at("o/r", 1),
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("steering".into()),
                    message: "first".into(),
                },
                "steering",
            )
            .await
            .unwrap();
        wait_for_counter(&steering.runs, 1).await;

        // The PR lives in another repository but shares the issue's canonical
        // conversation key. It must not inherit the issue's workspace.
        let mut pr = message_at("other/repo", 4);
        pr.is_pull_request = true;
        pr.location = Url::parse("http://forge.local/other/repo/pulls/4#issuecomment-9").unwrap();
        pr.linked_issue = Some(crate::forge::IssueRef {
            repository: Some("o/r".into()),
            number: 1,
        });
        dispatcher
            .submit(
                pr,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("steering".into()),
                    message: "second".into(),
                },
                "steering",
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            steering.steers().is_empty(),
            "the cross-repository PR must not be steered into the issue run"
        );
        assert_eq!(steering.runs(), 1);
        assert!(
            sessions
                .pending_jobs()
                .unwrap()
                .iter()
                .any(|job| job.mention.message == "second"),
            "the rejected merge must stay queued instead of being deleted"
        );

        steering.release.notify_one();
        wait_for_counter(&steering.runs, 2).await;
        let contexts = steering.contexts();
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].0, "o/r");
        assert_eq!(contexts[1].0, "other/repo");
        assert!(
            contexts[1]
                .1
                .ends_with(&crate::workspace::workspace_dir_name(&ForgeMessage {
                    number: Some(4),
                    ..message("other/repo")
                })),
            "the PR needs its own checkout, got {}",
            contexts[1].1
        );
        steering.release.notify_one();
        wait_for_drain(&sessions).await;
    }

    #[tokio::test]
    async fn failed_start_retries_before_later_and_linked_work_without_holding_worker() {
        for linked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let api = Arc::new(RecordingForgeApi::new());
            let (dispatcher, sessions, log, release) =
                gated_dispatcher_with_api(dir.path(), 1, api.clone(), false);
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = attempts.clone();
            sessions
                .db
                .read(|db| {
                    db.create_scalar_function(
                        "fail_start",
                        0,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                        move |_| Ok(count.fetch_add(1, Ordering::SeqCst) < 3),
                    )?;
                    db.execute_batch(
                        "CREATE TEMP TRIGGER fail BEFORE INSERT ON runs
                    WHEN NEW.finished_at IS NULL AND NEW.payload ->> 'message' = 'TOKEN_A' AND fail_start()
                    BEGIN SELECT RAISE(ABORT, 'start unavailable'); END",
                    )?;
                    Ok(())
                })
                .unwrap();
            let mut msg = message_at("o/r", 7);
            if linked {
                msg.is_pull_request = true;
                msg.location = Url::parse("http://forge.local/o/r/pulls/7").unwrap();
            }
            let mention = |token: &str| {
                crate::mention::extract_mention(&format!("@agent --agent=gate {token}"), "@agent")
                    .unwrap()
            };
            dispatcher
                .submit(msg.clone(), mention("TOKEN_A"), "gate")
                .await
                .unwrap();
            wait_for_counter(&attempts, 1).await;
            msg.comment_id = Some(43);
            if linked {
                msg.linked_issue = Some(crate::forge::IssueRef {
                    repository: None,
                    number: 3,
                });
            }
            dispatcher
                .submit(msg.clone(), mention("TOKEN_B"), "gate")
                .await
                .unwrap();
            submit_token(&dispatcher, "o/r", 8, "TOKEN_C").await;
            wait_for_log(&log, "start:TOKEN_C").await;
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
            assert_eq!(dispatcher.capacity().queued, 2);
            for token in ["TOKEN_C", "TOKEN_A", "TOKEN_B"] {
                wait_for_log(&log, &format!("start:{token}")).await;
                release_token(&release, token);
            }
            wait_for_drain(&sessions).await;
            assert_eq!(started_count(&log), 3);
            assert_eq!(attempts.load(Ordering::SeqCst), 4);
            let session = sessions
                .get(&SessionStore::key(&msg, Some("default")))
                .unwrap();
            assert_eq!(session.runs.len(), 2);
            assert_eq!(session.runs[0].message.as_deref(), Some("TOKEN_A"));
            assert_eq!(session.runs[1].message.as_deref(), Some("TOKEN_B"));
            assert_eq!(session.initial_job_id(), Some(session.runs[0].job_id));
            assert_eq!(
                api.comments()
                    .iter()
                    .filter(|(_, body)| body.contains("automatic retry"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn failed_dispatch_insert_preserves_pending_work_and_interrupted_attempts() {
        for replay in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let api = Arc::new(RecordingForgeApi::new());
            let (dispatcher, sessions, log, _) =
                gated_dispatcher_with_api(dir.path(), 1, api.clone(), false);
            sessions.db.block_inserts("runs");
            submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
            wait_for_capacity(&dispatcher, |c| {
                c.busy == 0 && c.queued == 1 && !api.comments().is_empty()
            })
            .await;
            assert_eq!(started_count(&log), 0);
            assert!(
                api.comments()
                    .iter()
                    .any(|(_, body)| body.contains("No agent ran"))
            );
            assert!(sessions.list().is_empty());
            let job = sessions.pending_jobs().unwrap().pop().unwrap();
            assert!(
                dispatcher
                    .terminate_queued(&job.session_key())
                    .await
                    .unwrap()
            );
            sessions.db.unblock_inserts();
            assert!(sessions.pending_jobs().unwrap().is_empty());
            let dir = tempfile::tempdir().unwrap();
            let sessions = SessionStore::open(dir.path()).unwrap();
            sessions.save_job(&job).unwrap();
            if replay {
                sessions.begin(&job).unwrap();
            }
            drop(dispatcher);
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = attempts.clone();
            sessions
                .db
                .read(|db| {
                    db.create_scalar_function(
                        "fail_once",
                        0,
                        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                        move |_| Ok(count.fetch_add(1, Ordering::SeqCst) == 0),
                    )?;
                    db.execute_batch(
                        "CREATE TEMP TRIGGER fail BEFORE INSERT ON runs WHEN fail_once()
                    BEGIN SELECT RAISE(ABORT, 'start unavailable'); END",
                    )?;
                    Ok(())
                })
                .unwrap();
            let (config, log, release) = gated_config(dir.path(), 1);
            release_token(&release, "TOKEN_A");
            let config = Arc::new(config);
            let _dispatcher = Dispatcher::new(
                config.clone(),
                isolated_registry(&config, &["gate"]),
                sessions.clone(),
                api,
                Policy::new(&config.policy),
            )
            .unwrap();
            wait_for_drain(&sessions).await;
            assert_eq!(attempts.load(Ordering::SeqCst), 2);
            assert_eq!(started_count(&log), 1);
            let session = sessions.get(&job.session_key()).unwrap();
            assert_eq!(session.runs.len(), if replay { 2 } else { 1 });
            if replay {
                assert!(
                    session.runs[0]
                        .summary
                        .as_deref()
                        .unwrap()
                        .contains("interrupted")
                );
            }
            assert_eq!(session.runs.last().unwrap().success, Some(true));
        }
    }

    #[tokio::test]
    async fn linked_work_resumes_after_archive_or_activity_read_failure_without_restart() {
        for read_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 1);
            let mut pr = message_at("o/r", 4);
            pr.is_pull_request = true;
            pr.location = Url::parse("http://forge.local/o/r/pulls/4").unwrap();
            let key = SessionStore::key(&pr, Some("default"));
            let mention = |token: &str| {
                crate::mention::extract_mention(&format!("@agent --agent=gate {token}"), "@agent")
                    .unwrap()
            };
            dispatcher
                .submit(pr.clone(), mention("TOKEN_A"), "gate")
                .await
                .unwrap();
            wait_for_log(&log, "start:TOKEN_A").await;
            pr.comment_id = Some(43);
            pr.linked_issue = Some(crate::forge::IssueRef {
                repository: None,
                number: 3,
            });
            dispatcher
                .submit(pr.clone(), mention("TOKEN_B"), "gate")
                .await
                .unwrap();
            let sql = |statement: &str| {
                sessions
                    .db
                    .read(|db| Ok(db.execute_batch(statement)?))
                    .unwrap()
            };
            if read_failure {
                sql("CREATE TEMP VIEW active_runs AS SELECT * FROM missing_activity");
                assert!(sessions.has_active_run(&key).is_err());
            } else {
                sql("CREATE TEMP TRIGGER fail BEFORE UPDATE ON runs WHEN NEW.finished_at IS NOT NULL
                    BEGIN SELECT RAISE(ABORT, 'cannot update result'); END");
            }
            release_token(&release, "TOKEN_A");
            if read_failure {
                wait_for_capacity(&dispatcher, |c| c.busy == 0 && c.queued == 1).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                assert_eq!(started_count(&log), 1);
                sql("DROP VIEW temp.active_runs");
                submit_token(&dispatcher, "o/r", 8, "TOKEN_C").await;
                release_token(&release, "TOKEN_C");
            } else {
                wait_for_log(&log, "start:TOKEN_B").await;
                sql("DROP TRIGGER fail");
            }
            wait_for_log(&log, "start:TOKEN_B").await;
            release_token(&release, "TOKEN_B");
            wait_for_drain(&sessions).await;
            if read_failure {
                wait_for_log(&log, "start:TOKEN_C").await;
            }
            let linked = sessions
                .get(&SessionStore::key(&pr, Some("default")))
                .unwrap();
            assert_eq!(linked.runs.len(), 2);
            assert!(linked.runs[0].finished_at.is_some());
            assert_eq!(linked.runs[0].success, Some(read_failure));
            assert_eq!(linked.runs[1].success, Some(true));
            assert!(!sessions.has_active_run(&key).unwrap());
        }
    }

    #[tokio::test]
    async fn link_added_during_run_must_serialize_old_pr_work() {
        check_link_added_during_run(UserRole::Default).await;
    }

    #[tokio::test]
    async fn link_added_during_navigator_discussion_keeps_plain_reply_on_goal() {
        check_link_added_during_run(UserRole::Navigator).await;
    }

    #[tokio::test]
    async fn repeat_rejects_a_reviewer_running_on_a_newly_linked_pr() {
        check_link_added_during_run(UserRole::Reviewer).await;
    }

    async fn check_link_added_during_run(role: UserRole) {
        let navigator = role == UserRole::Navigator;
        let (user, trigger) = match role {
            UserRole::Navigator => ("nav", "@nav"),
            UserRole::Reviewer => ("reviewer", "@reviewer"),
            _ => ("default", "@agent"),
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 2);
        config.agent_sequence = vec!["gate".into()];
        let mut account = config.users["default"].clone();
        account.role = role;
        config.users.insert(user.into(), account);
        let config = Arc::new(config);
        let api = Arc::new(RecordingForgeApi::new());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            isolated_registry(&config, &["gate"]),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mut pr = message_at("o/r", 4);
        pr.is_pull_request = true;
        pr.location = Url::parse("http://forge.local/o/r/pulls/4").unwrap();
        let submit = async |mut message: ForgeMessage, id: i64, text: &str| {
            message.comment_id = Some(id);
            message
                .location
                .set_fragment(Some(&format!("issuecomment-{id}")));
            message.body = format!("{trigger} {text}");
            let (mention, agent) = dispatcher.route(&message).unwrap().unwrap();
            dispatcher
                .submit(message, mention, &agent)
                .await
                .unwrap()
                .unwrap()
        };
        let first = if navigator {
            "--follow-up TOKEN_A"
        } else {
            "TOKEN_A"
        };
        submit(pr.clone(), 41, first).await;
        wait_for_log(&log, "start:TOKEN_A").await;

        // This mention still sees the unlinked PR, so it queues behind A under
        // the old PR key.
        submit(pr.clone(), 42, "TOKEN_B").await;

        // The link is added while A runs. This mention already uses the issue
        // key, but must still wait for both A and the queued B.
        let mut linked = pr;
        linked.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        let reply = submit(linked.clone(), 43, "TOKEN_C").await;
        if navigator {
            let queued = sessions.pending_jobs().unwrap();
            let job = queued.iter().find(|job| job.id == reply).unwrap();
            assert!(job.navigator_follow_up && job.navigator.is_none());
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(
            !contents.contains("start:TOKEN_B"),
            "the same PR must serialize: {contents}"
        );
        assert!(
            !contents.contains("start:TOKEN_C"),
            "the linked job must wait for all old PR work: {contents}"
        );

        let mut repeat = message_at("o/r", 3);
        repeat.body = "@agent --repeat --model=unwanted TOKEN_REPEAT".into();
        let before = sessions.conversation_selection(&repeat, Some("default"));
        let check_busy = async |request: ForgeMessage| {
            let queued = dispatcher.capacity().queued;
            assert!(submit_comment(&dispatcher, request.clone()).await.is_none());
            assert!(submit_comment(&dispatcher, request.clone()).await.is_none());
            assert_eq!(dispatcher.capacity().queued, queued);
            assert!(
                !sessions
                    .pending_jobs()
                    .unwrap()
                    .iter()
                    .any(|job| job.repeat)
            );
            assert_eq!(
                sessions.conversation_selection(&request, Some("default")),
                before
            );
        };
        check_busy(repeat.clone()).await;
        assert_eq!(api.comments().len(), 1);
        assert!(api.comments()[0].1.contains("already running"));

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("start:TOKEN_C"),
            "the linked job must also wait for queued old PR work"
        );

        // B also started under the original PR key.
        repeat.comment_id = Some(46);
        check_busy(repeat).await;
        assert_eq!(api.comments().len(), 2);

        release_token(&release, "TOKEN_B");
        wait_for_log(&log, "start:TOKEN_C").await;
        assert!(
            dispatcher
                .inner
                .admissions
                .lock()
                .unwrap()
                .pr_links
                .is_empty()
        );
        release_token(&release, "TOKEN_C");
        wait_for_drain(&sessions).await;

        let stored = sessions.list();
        assert_eq!(stored.len(), 1, "old PR history must fold into the issue");
        assert_eq!(stored[0].key, SessionStore::key(&linked, Some(user)));
        assert_eq!(stored[0].runs.len(), 3);
        if role == UserRole::Reviewer {
            assert!(
                stored[0].runs[2]
                    .prompt
                    .as_deref()
                    .unwrap()
                    .contains("TOKEN_C")
            );
        } else {
            assert_eq!(
                stored[0].runs[2].prompt.as_deref(),
                Some(
                    "Follow-up comment from http://forge.local/o/r/pulls/4#issuecomment-43:\nTOKEN_C\n"
                )
            );
        }
        assert!(api.issues().is_empty());
        if navigator {
            release_token(&release, "TOKEN_D");
            submit(linked, 44, "--min_round=1 TOKEN_D").await;
            wait_for_log(&log, "start:TOKEN_D").await;
            wait_for_drain(&sessions).await;
            assert_eq!(api.issues().len(), 1);
        }
    }

    #[tokio::test]
    async fn link_added_while_issue_runs_must_wait_for_old_pr_work() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 2);

        let mut pr = message_at("o/r", 4);
        pr.is_pull_request = true;
        pr.location = Url::parse("http://forge.local/o/r/pulls/4#issuecomment-4").unwrap();
        let mention = |token: &str| Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: Some("gate".into()),
            message: token.into(),
        };

        // The old PR run and the linked issue run are both active when the PR
        // gains its link. The linked job queues behind the issue, but must not
        // start on that queue alone.
        dispatcher
            .submit(pr.clone(), mention("TOKEN_A"), "gate")
            .await
            .unwrap();
        wait_for_log(&log, "start:TOKEN_A").await;
        dispatcher
            .submit(message_at("o/r", 3), mention("TOKEN_X"), "gate")
            .await
            .unwrap();
        wait_for_log(&log, "start:TOKEN_X").await;

        let mut linked = pr;
        linked.comment_id = Some(43);
        linked.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        dispatcher
            .submit(linked.clone(), mention("TOKEN_C"), "gate")
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("start:TOKEN_C"),
            "the linked job must not start while both runs are active"
        );

        // Finishing the issue run must not release the linked job while the
        // old PR work is still in flight.
        release_token(&release, "TOKEN_X");
        wait_for_log(&log, "end:TOKEN_X").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !std::fs::read_to_string(&log)
                .unwrap()
                .contains("start:TOKEN_C"),
            "the linked job must wait for the old PR run, not just the issue run"
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_C").await;
        release_token(&release, "TOKEN_C");
        wait_for_drain(&sessions).await;

        let stored = sessions.list();
        assert_eq!(stored.len(), 1, "old PR history must fold into the issue");
        assert_eq!(stored[0].key, SessionStore::key(&linked, Some("default")));
        assert_eq!(stored[0].runs.len(), 3);
    }

    #[tokio::test]
    async fn blocked_link_must_not_steer_into_a_running_issue() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.policy.allow_all = true;
        config.session.workers = 2;
        config.agent_sequence = vec!["steering".into()];
        let config = Arc::new(config);

        let steering = Arc::new(SteeringAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("steering", steering.clone());
        for name in registry.names() {
            if name != "steering" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();
        let mention = |text: &str| Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: Some("steering".into()),
            message: text.into(),
        };

        let mut pr = message_at("o/r", 4);
        pr.is_pull_request = true;
        pr.location = Url::parse("http://forge.local/o/r/pulls/4#issuecomment-4").unwrap();
        dispatcher
            .submit(pr.clone(), mention("old PR"), "steering")
            .await
            .unwrap();
        wait_for_counter(&steering.runs, 1).await;
        dispatcher
            .submit(message_at("o/r", 3), mention("issue"), "steering")
            .await
            .unwrap();
        wait_for_counter(&steering.runs, 2).await;

        let mut linked = pr;
        linked.comment_id = Some(43);
        linked.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        dispatcher
            .submit(linked, mention("linked"), "steering")
            .await
            .unwrap();

        // The steerable issue run must not consume the linked job while its
        // old PR work is still active. This covers both immediate and retried
        // follow-up delivery.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            steering.steers().is_empty(),
            "the linked job must not steer into the running issue"
        );
        assert_eq!(steering.runs(), 2);
        assert!(
            sessions
                .pending_jobs()
                .unwrap()
                .iter()
                .any(|job| job.mention.message == "linked")
        );

        // Release every run; the linked job may start or merge only after the
        // old PR work settles.
        for _ in 0..100 {
            steering.release.notify_waiters();
            if sessions.pending_jobs().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sessions.pending_jobs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn termination_persists_context_for_the_current_attempt_only() {
        for requested in ["steering", "capacity-agent"] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = capacity_config(dir.path());
            config.agent_sequence = vec!["capacity-agent".into(), "steering".into()];
            let config = Arc::new(config);
            let mut registry =
                registry_with_limited_agent(&config, &["capacity-agent", "steering"]);
            let steering = Arc::new(SteeringAgent::new());
            Arc::get_mut(&mut registry)
                .unwrap()
                .insert_for_test("steering", steering.clone());
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                config.clone(),
                registry,
                sessions.clone(),
                Arc::new(NoopForgeApi),
                Policy::new(&config.policy),
            )
            .unwrap();

            let mention = crate::mention::extract_mention("@agent go", "@agent").unwrap();
            dispatcher
                .submit(message("o/r"), mention, requested)
                .await
                .unwrap();
            wait_for_counter(&steering.runs, 1).await;
            // When steering is the fallback, the previous agent already recorded
            // one compression at 75% usage. Neither reading should carry over.
            let live = dispatcher.threads().unwrap().pop().unwrap();
            assert_eq!(live.agent, "steering");
            assert_eq!(live.context_compressions, Some(1));
            assert_eq!(live.context_percent, Some(25.0));
            assert!(dispatcher.terminate(&live.key));
            wait_for_drain(&sessions).await;

            let stopped = dispatcher.threads().unwrap().pop().unwrap();
            assert_eq!(stopped.last_success, Some(false));
            assert_eq!(stopped.context_compressions, Some(1));
            assert_eq!(stopped.context_percent, Some(25.0));
            let reopened = SessionStore::open(dir.path()).unwrap();
            let session = reopened.get(&live.key).unwrap();
            let run = session.runs.last().unwrap();
            assert_eq!(run.agent, "steering");
            assert_eq!(run.context_compressions, Some(1));
            assert_eq!(run.context_usage.unwrap().percent(), Some(25.0));
        }
    }

    #[tokio::test]
    async fn terminate_queued_skips_cancelled_jobs_when_a_worker_frees_up() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 1);
        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 8, "TOKEN_B").await;
        submit_token(&dispatcher, "o/r", 7, "TOKEN_C").await;
        let active = sessions.list()[0].key.clone();
        let queued = dispatcher
            .threads()
            .unwrap()
            .into_iter()
            .find(|t| t.number == Some(8))
            .unwrap();
        assert!(!dispatcher.terminate_queued(&active).await.unwrap());
        assert!(dispatcher.terminate_queued(&queued.key).await.unwrap());
        assert_eq!(dispatcher.capacity().queued, 1);
        assert!(dispatcher.terminate(&active));
        wait_for_log(&log, "start:TOKEN_C").await;
        release_token(&release, "TOKEN_C");
        wait_for_drain(&sessions).await;
        assert!(!std::fs::read_to_string(log).unwrap().contains("TOKEN_B"));
        assert!(sessions.get(&queued.key).is_none());
        assert_eq!(dispatcher.capacity().queued, 0);
    }

    /// Terminating a thread stops its run, records it as failed, and frees the
    /// worker slot so the next queued mention starts. Idle threads report
    /// nothing to terminate.
    #[tokio::test]
    async fn terminate_stops_the_running_thread_and_frees_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 1);
        assert!(
            !dispatcher.terminate("o/r:issue:7"),
            "nothing is running yet"
        );

        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        let key = sessions
            .list()
            .into_iter()
            .find(|session| session.is_running())
            .expect("the first thread is running")
            .key;
        submit_token(&dispatcher, "o/r", 8, "TOKEN_B").await;
        wait_for_log(&log, "start:TOKEN_A").await;

        assert!(dispatcher.terminate(&key));
        assert!(
            !dispatcher.terminate(&key),
            "a run can only be stopped once"
        );

        // The queued thread takes the freed worker without any release.
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;

        let session = sessions
            .get(&key)
            .expect("terminated thread keeps its history");
        assert!(!session.is_running());
        let run = session.runs.last().unwrap();
        assert_eq!(run.success, Some(false));
        assert_eq!(
            run.summary.as_deref(),
            Some("terminated by an administrator")
        );
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(!contents.contains("end:TOKEN_A"), "{contents}");
    }

    /// The admin page's capacity figures track the worker slots in use and the
    /// jobs waiting for one, and return to empty once the queue drains.
    #[tokio::test]
    async fn capacity_reports_busy_slots_and_queued_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 1);
        let idle = dispatcher.capacity();
        assert_eq!(
            (idle.workers, idle.busy, idle.queued, idle.free()),
            (1, 0, 0, 1)
        );

        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 8, "TOKEN_B").await;
        wait_for_capacity(&dispatcher, |c| c.queued == 1).await;
        let busy = dispatcher.capacity();
        assert_eq!((busy.busy, busy.queued, busy.free()), (1, 1, 0));

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
        wait_for_capacity(&dispatcher, |c| c.busy == 0).await;
        let drained = dispatcher.capacity();
        assert_eq!((drained.busy, drained.queued, drained.free()), (0, 0, 1));
    }

    /// Steerable agent whose first run blocks until the test releases it, and
    /// whose follow-up delivery blocks until the test allows it. Later runs
    /// return at once.
    struct BlockingFollowUpAgent {
        runs: std::sync::atomic::AtomicUsize,
        follow_ups_started: std::sync::atomic::AtomicUsize,
        run_release: tokio::sync::Notify,
        follow_up_gate: tokio::sync::Notify,
    }

    impl BlockingFollowUpAgent {
        fn new() -> Self {
            Self {
                runs: std::sync::atomic::AtomicUsize::new(0),
                follow_ups_started: std::sync::atomic::AtomicUsize::new(0),
                run_release: tokio::sync::Notify::new(),
                follow_up_gate: tokio::sync::Notify::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Agent for BlockingFollowUpAgent {
        fn name(&self) -> &str {
            "blocking"
        }

        async fn run(
            &self,
            _request: &AgentRequest,
            _context: &AgentContext,
        ) -> Result<AgentOutcome> {
            if self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                self.run_release.notified().await;
            }
            Ok(AgentOutcome::success("done", Duration::ZERO))
        }

        async fn follow_up(
            &self,
            _request: &AgentRequest,
            _context: &AgentContext,
        ) -> Result<Option<crate::agent::SteerReceipt>> {
            self.follow_ups_started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.follow_up_gate.notified().await;
            Ok(Some(crate::agent::SteerReceipt::merged()))
        }
    }

    /// Jobs accepted while the scheduler is blocked delivering a follow-up sit
    /// in the input channel. They must still count as queued, and the merged
    /// follow-up must leave the count exactly once.
    #[tokio::test]
    async fn capacity_counts_jobs_buffered_behind_a_blocked_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.reply.ack = false;
        config.policy.allow_all = true;
        config.session.workers = 1;
        config.agent_sequence = vec!["blocking".into()];
        let config = Arc::new(config);

        let agent = Arc::new(BlockingFollowUpAgent::new());
        let mut registry = crate::agent::fixtures::registry(&config);
        registry.insert_for_test("blocking", agent.clone());
        for name in registry.names() {
            if name != "blocking" {
                registry.mark_unavailable(&name, Duration::from_secs(3600));
            }
        }
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(registry),
            sessions.clone(),
            Arc::new(RecordingForgeApi::new()),
            Policy::new(&config.policy),
        )
        .unwrap();

        let mention = |text: &str| Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: Some("blocking".into()),
            message: text.into(),
        };
        // Occupy the only worker.
        dispatcher
            .submit(message_at("o/r", 1), mention("first"), "blocking")
            .await
            .unwrap();
        wait_for_counter(&agent.runs, 1).await;

        // A same-thread follow-up whose delivery never completes until allowed.
        dispatcher
            .submit(message_at("o/r", 1), mention("follow"), "blocking")
            .await
            .unwrap();
        wait_for_counter(&agent.follow_ups_started, 1).await;

        // Two more conversations accepted while the scheduler is stuck.
        dispatcher
            .submit(message_at("o/r", 2), mention("two"), "blocking")
            .await
            .unwrap();
        dispatcher
            .submit(message_at("o/r", 3), mention("three"), "blocking")
            .await
            .unwrap();
        wait_for_capacity(&dispatcher, |c| c.queued == 3).await;
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                workers: 1,
                busy: 1,
                queued: 3,
            },
            "the follow-up and both buffered jobs are waiting"
        );

        // Delivering the follow-up removes it from the count, once.
        agent.follow_up_gate.notify_one();
        wait_for_capacity(&dispatcher, |c| c.queued == 2).await;
        let merged = dispatcher.capacity();
        assert_eq!((merged.busy, merged.queued), (1, 2));

        // Finishing the first run starts the next conversation, then the last.
        agent.run_release.notify_one();
        wait_for_drain(&sessions).await;
        wait_for_capacity(&dispatcher, |c| c.busy == 0 && c.queued == 0).await;
        assert_eq!(agent.runs.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            agent
                .follow_ups_started
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    /// Recovered jobs are waiting until they start, then leave the count once
    /// each.
    #[tokio::test]
    async fn recovered_jobs_count_as_queued_until_they_start() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.session.queue_capacity = 1;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());

        for (number, token) in [(1, "TOKEN_A"), (2, "TOKEN_B"), (3, "TOKEN_C")] {
            let job = Job {
                after: None,
                navigator: None,
                navigator_follow_up: false,
                repeat: false,
                auto_key: Some(format!("ci:o/r:88:{number}")),
                recovered_effort: None,
                model_agent: None,
                configured_model_agent: None,
                id: Uuid::new_v4(),
                message: message_at("o/r", number),
                mention: Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("gate".into()),
                    message: token.into(),
                },
                agent: "gate".into(),
                user_id: Some("default".into()),
                created_at: Utc::now(),
                status_comment: None,
                waiting: false,
            };
            sessions.save_job(&job).unwrap();
        }

        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        wait_for_log(&log, "start:TOKEN_A").await;
        // A crash after saving the job but before checkpointing dedupe state
        // must not allow a second delivery to start the same work.
        assert!(dispatcher.auto().is_seen("ci:o/r:88:1").unwrap());
        assert!(
            AutoTrigger::new(crate::database::Database::open(&config.session.dir).unwrap())
                .is_seen("ci:o/r:88:1")
                .unwrap()
        );
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                workers: 1,
                busy: 1,
                queued: 2,
            }
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        assert_eq!(
            dispatcher.capacity(),
            Capacity {
                workers: 1,
                busy: 1,
                queued: 1,
            }
        );

        release_token(&release, "TOKEN_B");
        wait_for_log(&log, "start:TOKEN_C").await;
        release_token(&release, "TOKEN_C");
        wait_for_drain(&sessions).await;
        let contents = std::fs::read_to_string(&log).unwrap();
        for token in ["TOKEN_A", "TOKEN_B", "TOKEN_C"] {
            assert_eq!(contents.matches(&format!("start:{token}")).count(), 1);
        }
        wait_for_capacity(&dispatcher, |c| c.busy == 0).await;
        assert_eq!(dispatcher.capacity().queued, 0);
    }

    async fn wait_for_counter(counter: &std::sync::atomic::AtomicUsize, expected: usize) {
        for _ in 0..500 {
            if counter.load(std::sync::atomic::Ordering::SeqCst) == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("counter never reached {expected}");
    }

    pub(super) async fn wait_for_capacity(
        dispatcher: &Dispatcher,
        done: impl Fn(&Capacity) -> bool,
    ) {
        for _ in 0..500 {
            if done(&dispatcher.capacity()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "capacity never reached the expected state: {:?}",
            dispatcher.capacity()
        );
    }

    /// Forge API whose successful result comment blocks until the test releases
    /// it, so a run can be terminated while its outcome is already committed.
    #[derive(Default)]
    struct BlockingResultApi {
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
        replies: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ForgeApi for BlockingResultApi {
        async fn post_comment(&self, _location: &url::Url, body: &str) -> crate::error::Result<()> {
            self.replies.lock().unwrap().push(body.to_owned());
            Ok(())
        }

        async fn reply(&self, _message: &ForgeMessage, body: &str) -> crate::error::Result<()> {
            if body.contains("✅ finished") {
                self.reached.notify_one();
                self.release.notified().await;
            }
            self.replies.lock().unwrap().push(body.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn unrelated_work_survives_unavailable_history_at_worker_completion() {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(BlockingResultApi::default());
        let (dispatcher, sessions, log, release) =
            gated_dispatcher_with_api(dir.path(), 1, api.clone(), true);
        release_token(&release, "TOKEN_A");
        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        tokio::time::timeout(Duration::from_secs(5), api.reached.notified())
            .await
            .unwrap();
        // The result is committed, but the worker has not notified the scheduler.
        let sql = |statement: &str| {
            sessions
                .db
                .read(|db| Ok(db.execute_batch(statement)?))
                .unwrap()
        };
        sql("ALTER TABLE sessions RENAME TO offline");
        api.release.notify_one();
        wait_for_capacity(&dispatcher, |c| c.busy == 0).await;
        // Synchronize with the scheduler while history is still unavailable.
        assert!(!dispatcher.terminate_queued("unrelated").await.unwrap());
        sql("ALTER TABLE offline RENAME TO sessions");
        submit_token(&dispatcher, "o/r", 8, "TOKEN_B").await;
        wait_for_log(&log, "start:TOKEN_B").await;
        api.release.notify_one();
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
        assert_eq!(sessions.list().len(), 2);
    }

    /// Once a successful run has committed its outcome, a terminate request
    /// made while its result comment is still being posted must be rejected,
    /// and the completed outcome must survive.
    #[tokio::test]
    async fn termination_cannot_overwrite_a_committed_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(BlockingResultApi::default());
        let (dispatcher, sessions, log, release) =
            gated_dispatcher_with_api(dir.path(), 1, api.clone(), true);

        // The gate agent completes at once: its release file already exists.
        release_token(&release, "TOKEN_A");
        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        tokio::time::timeout(Duration::from_secs(10), api.reached.notified())
            .await
            .expect("the successful result comment was never posted");

        let key = sessions
            .list()
            .into_iter()
            .next()
            .expect("the thread has a session")
            .key;
        assert!(
            !dispatcher.terminate(&key),
            "a run with a committed outcome must not be terminable"
        );

        submit_token(&dispatcher, "o/r", 7, "TOKEN_B").await;
        assert!(dispatcher.admin_threads().unwrap().iter().any(|t| {
            t.key == key && t.state == crate::session::ThreadState::Queued && t.queued == 1
        }));
        assert!(dispatcher.terminate_queued(&key).await.unwrap());
        assert_eq!(dispatcher.capacity().queued, 0);

        api.release.notify_one();
        wait_for_drain(&sessions).await;
        wait_for_capacity(&dispatcher, |c| c.busy == 0 && c.queued == 0).await;

        let session = sessions.get(&key).expect("the thread keeps its history");
        assert_eq!(session.runs.len(), 1);
        assert!(!std::fs::read_to_string(&log).unwrap().contains("TOKEN_B"));
        let run = session.runs.last().unwrap();
        assert_eq!(run.success, Some(true), "{run:?}");
        assert_ne!(
            run.summary.as_deref(),
            Some("terminated by an administrator")
        );
        let replies = api.replies.lock().unwrap();
        assert!(replies.iter().any(|body| body.contains("✅ finished")));
        assert!(
            !replies
                .iter()
                .any(|body| body.contains("Run terminated by an administrator")),
            "{replies:?}"
        );
    }

    /// Termination racing the run's own completion must record exactly one
    /// terminal outcome. Whichever side wins, the run gets one outcome, one
    /// reply matching it, and its pending job is removed. A completion that
    /// slipped between a removed registration and its signal used to leave the
    /// run unfinished with the job still pending.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn termination_racing_completion_records_exactly_one_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(RecordingApi::default());
        let (dispatcher, sessions, _log, release) =
            gated_dispatcher_with_api(dir.path(), 1, api.clone(), true);

        for number in 1..=60u64 {
            let token = format!("TOKEN_{number}");
            // The agent completes immediately; termination races that finish.
            release_token(&release, &token);
            let suffix = format!(":o/r:issue:{number}");
            let key_for = |sessions: &SessionStore| {
                sessions
                    .list()
                    .into_iter()
                    .map(|session| session.key)
                    .find(|key| key.ends_with(&suffix))
            };
            submit_token(&dispatcher, "o/r", number, &token).await;

            let spinner = {
                let dispatcher = dispatcher.clone();
                let sessions = sessions.clone();
                let suffix = suffix.clone();
                tokio::spawn(async move {
                    loop {
                        let found = sessions
                            .list()
                            .into_iter()
                            .map(|session| session.key)
                            .find(|key| key.ends_with(&suffix));
                        if let Some(key) = found {
                            if dispatcher.terminate(&key) {
                                return true;
                            }
                            let settled = sessions
                                .get(&key)
                                .and_then(|session| {
                                    session.runs.last().map(|run| run.finished_at.is_some())
                                })
                                .unwrap_or(false);
                            if settled {
                                return false;
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                })
            };
            let terminated = tokio::time::timeout(Duration::from_secs(20), spinner)
                .await
                .expect("termination loop stalled")
                .unwrap();
            wait_for_drain(&sessions).await;

            let key = key_for(&sessions).expect("the thread keeps its history");
            let session = sessions.get(&key).expect("the thread keeps its history");
            let run = session.runs.last().unwrap();
            assert!(
                run.finished_at.is_some(),
                "run {number} never settled: {run:?}"
            );
            if terminated {
                assert_eq!(run.success, Some(false), "run {number}: {run:?}");
                assert_eq!(
                    run.summary.as_deref(),
                    Some("terminated by an administrator")
                );
            } else {
                assert_eq!(run.success, Some(true), "run {number}: {run:?}");
            }

            // Exactly one terminal reply for this run, matching its outcome.
            let mut terminal = Vec::new();
            for _ in 0..200 {
                terminal = api
                    .comments()
                    .into_iter()
                    .filter(|body| {
                        body.contains("✅ finished")
                            || body.contains("terminated by an administrator")
                    })
                    .collect::<Vec<_>>();
                if terminal.len() > (number as usize) - 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let latest = terminal.last().cloned().unwrap_or_default();
            assert_eq!(
                latest.contains("terminated by an administrator"),
                terminated,
                "run {number} reply does not match its outcome: {latest}"
            );
            assert_eq!(
                terminal.len(),
                number as usize,
                "run {number} did not produce exactly one terminal reply: {terminal:?}"
            );
        }
    }

    /// A mention that arrives while its conversation is busy must not claim the
    /// agent is already running: it is acknowledged as waiting, and the same
    /// comment is rewritten once the job actually starts.
    #[tokio::test]
    async fn queued_follow_up_is_acknowledged_as_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 2);
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 7, "TOKEN_B").await;

        // The follow-up is queued, so it says so instead of "running agent".
        let waiting = api
            .comments()
            .into_iter()
            .find(|comment| comment.contains("Waiting"))
            .expect("the queued mention must be acknowledged as waiting");
        assert_eq!(
            waiting,
            "forge-bot: 🤖 Waiting for the previous job to finish."
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;

        // Once it starts, the waiting acknowledgement becomes the running
        // headline.
        let comments = api.comments();
        assert!(
            comments
                .iter()
                .any(|comment| comment.contains("running agent **gate**")),
            "the waiting acknowledgement must be rewritten once it runs: {comments:?}"
        );
        assert!(
            !comments.iter().any(|comment| comment.contains("Waiting")),
            "no stale waiting acknowledgement may remain: {comments:?}"
        );

        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
    }

    /// The same honesty when the conversation is idle but every worker is
    /// busy: the mention waits for a free worker, not for a run on its own
    /// thread.
    #[tokio::test]
    async fn queued_mention_waits_for_a_free_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.reply.ack = true;
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        submit_token(&dispatcher, "o/r", 1, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        submit_token(&dispatcher, "o/r", 2, "TOKEN_B").await;

        // The queued job for issue 2 keeps a third mention waiting even before
        // any run exists for that conversation.
        assert!(
            dispatcher
                .inner
                .thread_is_busy(&SessionStore::key(&message_at("o/r", 2), Some("default"))),
            "a pending job must mark its conversation busy"
        );

        let waiting = api
            .comments()
            .into_iter()
            .find(|comment| comment.contains("Waiting"))
            .expect("a mention with no free worker must be acknowledged as waiting");
        assert_eq!(
            waiting,
            "forge-bot: 🤖 Waiting for the previous job to finish."
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        assert!(
            api.comments()
                .iter()
                .any(|comment| comment.contains("running agent **gate**")),
            "the waiting acknowledgement must be rewritten once it runs"
        );

        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
    }

    #[tokio::test]
    async fn default_peer_permission_does_not_authorize_ci_at_queue_admission() {
        let dir = tempfile::tempdir().unwrap();
        let dispatcher = dispatcher_for(test_config(dir.path()), dir.path());
        let mut pr = untracked_pr();
        pr.author = AUTO_TRIGGER_AUTHOR.into();
        pr.event = "action_run_failure".into();
        pr.comment_id = None;
        let mention = crate::mention::extract_mention("@agent repair CI", "@agent").unwrap();
        let result = dispatcher
            .submit_auto(pr, mention, "codex", "agent", "ci:o/r:88:1".into())
            .await;
        assert!(matches!(result, Err(BotError::Unauthorized(_))));
        assert!(!dispatcher.auto().is_seen("ci:o/r:88:1").unwrap());
    }

    /// A signed forge event states what triggered the run instead of implying
    /// a user mentioned the bot.
    #[tokio::test]
    async fn auto_trigger_ack_names_its_origin() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.reply.ack = true;
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        // The queue boundary must reject denied authors and repository scope
        // even if a caller bypasses the webhook's automatic-trigger handler.
        for (repo, author) in [
            ("o/r", "untrusted"),
            ("o/other", "trusted"),
            ("o/other", "agent"),
        ] {
            let result = dispatcher
                .submit_auto(
                    message_at(repo, 9),
                    Mention {
                        ascension: None,
                        model: None,
                        effort: None,
                        agent: None,
                        message: "denied".into(),
                    },
                    "gate",
                    author,
                    "event".into(),
                )
                .await;
            assert!(matches!(result, Err(BotError::Unauthorized(_))));
        }
        assert!(sessions.pending_jobs().unwrap().is_empty());
        assert!(api.comments().is_empty());

        let mut message = message_at("o/r", 9);
        message.author = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        message.event = "action_run_failure".into();
        message.comment_id = None;
        dispatcher
            .submit_auto(
                message,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "TOKEN_A".into(),
                },
                "gate",
                "trusted",
                "event".into(),
            )
            .await
            .unwrap();

        let ack = api
            .original_replies
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("the automatic trigger must be acknowledged");
        assert_eq!(
            ack,
            "forge-bot: 🤖 Waiting for host capacity and a worker — triggered by a failed CI run."
        );

        wait_for_log(&log, "start:TOKEN_A").await;
        release_token(&release, "TOKEN_A");
        wait_for_drain(&sessions).await;
    }

    /// An automatic trigger is acknowledged at reception, even while the
    /// conversation is busy, naming what triggered it.
    #[tokio::test]
    async fn auto_trigger_is_acknowledged_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, log, release) = gated_config(dir.path(), 1);
        config.reply.ack = true;
        config.policy.allowed_repos = vec!["o/r".into()];
        config.policy.allowed_users = vec!["trusted".into()];
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let api = Arc::new(EditableApi::default());
        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();

        // Occupy the conversation with a human mention first.
        submit_token(&dispatcher, "o/r", 9, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;

        let mut message = message_at("o/r", 9);
        message.author = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        message.event = "merge_conflict".into();
        message.comment_id = None;
        dispatcher
            .submit_auto(
                message,
                Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "TOKEN_B".into(),
                },
                "gate",
                "trusted",
                "event".into(),
            )
            .await
            .unwrap();

        let comments = api.comments();
        assert!(
            comments.iter().any(|comment| comment
                == "forge-bot: 🤖 Waiting for host capacity and a worker — triggered by a merge conflict."),
            "the automatic trigger must be acknowledged with its origin: {comments:?}"
        );
        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
    }

    /// The origin wording only applies to signed forge events; a human mention
    /// keeps the plain headline.
    #[test]
    fn auto_trigger_origin_maps_events() {
        let mut message = message_at("o/r", 1);
        message.author = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        message.event = "action_run_failure".into();
        assert!(is_auto_trigger(&message));
        assert_eq!(auto_trigger_origin(&message), Some("a failed CI run"));
        assert_eq!(
            running_headline(&message, "codex"),
            "🤖 On it — triggered by a failed CI run; running agent **codex**."
        );

        message.event = "merge_conflict".into();
        assert_eq!(auto_trigger_origin(&message), Some("a merge conflict"));

        message.event = "future_event".into();
        assert_eq!(
            auto_trigger_origin(&message),
            Some("an automatic forge event")
        );

        let human = message_at("o/r", 2);
        assert!(!is_auto_trigger(&human));
        assert_eq!(auto_trigger_origin(&human), None);
        assert_eq!(
            running_headline(&human, "codex"),
            "🤖 On it — running agent **codex**."
        );
    }

    /// Jobs recovered from disk after a restart must respect the same
    /// per-conversation serialization as live mentions: a crashed process that
    /// left two unfinished jobs for one thread must not run them at once
    /// (issue #36).
    #[tokio::test]
    async fn recovered_jobs_for_one_conversation_run_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (config, log, release) = gated_config(dir.path(), 2);
        let config = Arc::new(config);
        let registry = isolated_registry(&config, &["gate"]);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());

        // Leave two unfinished jobs for the same conversation behind, as a
        // restart with a job still in flight would.
        for (index, token) in ["TOKEN_A", "TOKEN_B"].into_iter().enumerate() {
            let mut job = Job {
                after: None,
                navigator: None,
                navigator_follow_up: false,
                repeat: false,
                auto_key: None,
                recovered_effort: None,
                model_agent: None,
                configured_model_agent: None,
                id: Uuid::new_v4(),
                message: message_at("o/r", 7),
                mention: Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: Some("gate".into()),
                    message: token.into(),
                },
                agent: "gate".into(),
                user_id: Some("default".into()),
                created_at: Utc::now() + chrono::Duration::seconds(index as i64),
                status_comment: None,
                waiting: false,
            };
            job.message.comment_id = Some(index as i64);
            sessions.save_job(&job).unwrap();
        }

        let dispatcher = Dispatcher::new(
            config.clone(),
            registry,
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        wait_for_log(&log, "start:TOKEN_A").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(
            !contents.contains("start:TOKEN_B"),
            "a recovered follow-up must wait for the recovered run: {contents}"
        );

        release_token(&release, "TOKEN_A");
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
        drop(dispatcher);
    }

    /// A follow-up queued behind a busy conversation must not starve a mention
    /// on another conversation when a worker frees up.
    #[tokio::test]
    async fn a_queued_follow_up_does_not_starve_another_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, sessions, log, release) = gated_dispatcher(dir.path(), 1);

        submit_token(&dispatcher, "o/r", 7, "TOKEN_A").await;
        wait_for_log(&log, "start:TOKEN_A").await;
        // Follow-up on A's conversation, then a mention on a different issue.
        submit_token(&dispatcher, "o/r", 7, "TOKEN_B").await;
        submit_token(&dispatcher, "o/r", 8, "TOKEN_C").await;

        release_token(&release, "TOKEN_A");
        // The unrelated conversation runs next; the follow-up waits its turn.
        wait_for_log(&log, "start:TOKEN_C").await;
        let contents = std::fs::read_to_string(&log).unwrap();
        assert!(
            !contents.contains("start:TOKEN_B"),
            "the follow-up must not jump ahead of the other conversation: {contents}"
        );

        release_token(&release, "TOKEN_C");
        wait_for_log(&log, "start:TOKEN_B").await;
        release_token(&release, "TOKEN_B");
        wait_for_drain(&sessions).await;
    }

    /// A stale thread left on disk must not survive the next start, or a bot
    /// that never runs long enough to evict in the background would keep
    /// growing its status forever (issue #119).
    #[tokio::test]
    async fn dispatcher_evicts_stale_thread_status_on_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.session.retention_secs = 60;
        let config = Arc::new(config);

        let key = "forgejo:o/r:issue:1";
        let old = Utc::now() - chrono::Duration::hours(2);
        let store = SessionStore::open(dir.path()).unwrap();
        store.db.write(|db| {
            db.execute(
                "INSERT INTO sessions VALUES (?1,'o/r','http://forge.local/o/r/issues/1','codex',?2,?2)",
                [key, &old.to_rfc3339()],
            )?;
            Ok(())
        }).unwrap();
        drop(store);

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        assert!(sessions.get(key).is_some(), "the store loads it first");

        let _dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        assert!(
            sessions.get(key).is_none(),
            "an idle thread past the retention window is evicted at start"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tmp_cleanup_starts_immediately_and_retries_daily_without_jobs() {
        let mut config = Config::default();
        config.workspace.retention_secs = 0;
        config.executor.tmp_retention_secs = 0;
        let (tx, rx) = mpsc::unbounded_channel();
        start_tmp_cleanup(&config, move || {
            tx.send(()).unwrap();
            Ok(())
        });
        assert!(rx.is_closed());

        config.executor.tmp_retention_secs = 60;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let first = AtomicUsize::new(0);
        let start = tokio::time::Instant::now();
        start_tmp_cleanup(&config, move || {
            tx.send(()).unwrap();
            if first.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(std::io::Error::other("unreadable fixture"));
            }
            Ok(())
        });
        rx.recv().await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        rx.recv().await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(86400));
    }

    #[tokio::test]
    async fn dispatcher_cleans_idle_checkouts_on_start_and_keeps_pending_work() {
        use std::fs::{self, File};
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        config.session.recover = false;
        config.session.retention_secs = 0;
        config.workspace.retention_secs = 60;
        let config = Arc::new(config);

        let root = &config.workspace.root;
        // The host account's home uses a different path from both of the
        // legacy layouts for the logical user ID "default".
        let account_home = root.join("worker");
        fs::create_dir_all(&account_home).unwrap();
        fs::create_dir(dir.path().join("home")).unwrap();
        std::os::unix::fs::symlink(&account_home, dir.path().join("home/agent")).unwrap();
        let checkout = crate::workspace::workspace_dir_name(&message("o/r"));
        let kept = [
            root.join(&checkout),
            root.join("default").join(&checkout),
            account_home.join(&checkout),
        ];
        let stale = root.join("o__r-2");
        let old = SystemTime::now() - Duration::from_secs(600);
        for path in kept.iter().chain(std::iter::once(&stale)) {
            let git = path.join(".git");
            fs::create_dir_all(&git).unwrap();
            fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            File::open(&git).unwrap().set_modified(old).unwrap();
            File::open(path).unwrap().set_modified(old).unwrap();
        }

        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let pull_request = ForgeMessage {
            location: Url::parse("http://forge.local/o/r/pulls/3").unwrap(),
            number: Some(3),
            is_pull_request: true,
            linked_issue: Some(crate::forge::IssueRef {
                repository: None,
                number: 1,
            }),
            ..message("o/r")
        };
        sessions
            .save_job(&Job {
                after: None,
                id: Uuid::new_v4(),
                message: pull_request,
                mention: Mention {
                    ascension: None,
                    model: None,
                    effort: None,
                    agent: None,
                    message: "Continue".into(),
                },
                agent: "codex".into(),
                user_id: Some("default".into()),
                created_at: Utc::now(),
                status_comment: None,
                waiting: true,
                navigator: None,
                navigator_follow_up: false,
                repeat: false,
                auto_key: None,
                recovered_effort: None,
                configured_model_agent: None,
                model_agent: None,
            })
            .unwrap();
        let _dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            Arc::new(NoopForgeApi),
            Policy::new(&config.policy),
        )
        .unwrap();

        let trash = root.join(".forge-bot-trash");
        tokio::time::timeout(Duration::from_secs(5), async {
            while stale.exists() || !fs::read_dir(&trash).is_ok_and(|mut dir| dir.next().is_none())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(kept.iter().all(|path| path.is_dir()));
        assert_eq!(sessions.pending_jobs().unwrap().len(), 1);
    }
}
