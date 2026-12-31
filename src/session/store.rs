//! On-disk session and job persistence.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use uuid::Uuid;

use crate::agent::{AgentOutcome, ContextUsage, LiveOutput, TokenUsage};
use crate::database::Database;
use crate::error::Result;
use crate::forge::ForgeMessage;
use crate::session::{Job, queue::idle};

mod migration;
pub(crate) use migration::import_legacy;

/// Provenance of the latest issue mention in a run. A linked PR shares the
/// session and can replace its reminder receipt, but never the issue request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueMention {
    #[serde(with = "chrono::serde::ts_nanoseconds")]
    pub at: DateTime<Utc>,
    pub direct: bool,
}

impl IssueMention {
    fn from_job(job: &Job) -> Option<Self> {
        let message = &job.message;
        if message.is_pull_request || job.navigator.is_some() || job.is_idle_reminder() {
            return None;
        }
        let direct = match job.auto_key.as_deref() {
            Some(key) if key.starts_with("delivery:") => true,
            Some(key) if key.starts_with("handoff:") => false,
            // Only Forgejo persists delivery receipts. Other adapters submit
            // mentions without a key and automatic events with a key.
            None if message.forge != crate::location::ForgeKind::Forgejo => true,
            _ => return None,
        };
        Some(Self {
            at: job.created_at,
            direct,
        })
    }
}

/// One execution of an agent inside a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub job_id: Uuid,
    pub agent: String,
    /// The instruction from the triggering mention. Older records omit it.
    #[serde(default)]
    pub message: Option<String>,
    /// Fully rendered input for the run, absent before dispatch and in older sessions.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Additional inputs merged into this run, in delivery order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_up_prompts: Vec<String>,
    /// Estimated fixed tokens in the latest prompt sent, including live follow-ups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_mention: Option<IssueMention>,
    /// Job that supplied the PR workflow in this run, including a live follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_review_job: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub success: Option<bool>,
    pub summary: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Effective reasoning effort, absent in older records.
    #[serde(default)]
    pub effort: Option<String>,
    /// Provider prompt-cache accounting, when the adapter reported it.
    #[serde(default)]
    pub cache: Option<TokenUsage>,
    #[serde(default)]
    pub context_usage: Option<ContextUsage>,
    /// Completed compressions in this attempt, absent for older runs and unsupported agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_compressions: Option<u64>,
}

impl RunRecord {
    /// Close a run that can no longer be executing. Used when a restart finds a
    /// run still marked in flight: the process that owned it is gone, so it can
    /// never finish on its own.
    fn interrupt(&mut self, at: DateTime<Utc>) {
        self.finished_at = Some(at);
        self.success = Some(false);
        if self.summary.is_none() {
            self.summary = Some(INTERRUPTED_SUMMARY.to_owned());
        }
    }
}

/// Summary stored on a run that a restart interrupted before it finished.
const INTERRUPTED_SUMMARY: &str = "Run interrupted before it finished (the bot restarted).";

/// A conversation with the bot about one forge object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub key: String,
    pub repository: String,
    pub location: String,
    pub agent: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub runs: Vec<RunRecord>,
}

impl Session {
    /// Only the first job to reach dispatch gets the initial prompt, including
    /// when that job is replayed. Earlier setup failures have no saved prompt.
    pub(super) fn initial_job_id(&self) -> Option<Uuid> {
        self.runs
            .iter()
            .find(|run| run.prompt.is_some())
            .map(|first| first.job_id)
    }

    #[cfg(test)]
    pub(super) fn is_follow_up(&self, job_id: Uuid) -> bool {
        self.initial_job_id().is_some_and(|first| first != job_id)
    }

    /// Whether the newest run is still in flight.
    ///
    /// A session runs at most one job at a time, so only the last record can be
    /// unfinished. Checking the newest run (rather than any run) keeps the
    /// status page honest even if older records were left open by an earlier
    /// process.
    pub fn is_running(&self) -> bool {
        self.runs
            .last()
            .is_some_and(|run| run.finished_at.is_none())
    }
}

/// Operator overrides for one configured agent user, set from `/admin`. A
/// `None` field falls back to the user's configuration (`agent_model`) or to
/// the agent's own default (effort).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAgentSettings {
    /// Adapter owning these overrides. Older records without ownership are
    /// ignored by runs until an operator saves settings with an owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Model ID that replaces the user's `agent_model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort level for the user's configured agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Request a faster service tier without changing the model or effort.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast_mode: bool,
}

/// The model owner in older records is not an instruction to select an agent.
#[derive(Clone, Serialize, Deserialize)]
struct StoredUserSettings {
    #[serde(flatten)]
    settings: UserAgentSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistent_agent: Option<String>,
}

impl UserAgentSettings {
    /// Whether no override is set.
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none() && !self.fast_mode
    }
}

/// Adapter and explicit model/effort choices shared by an issue and its linked PRs.
/// Reported settings and capacity fallbacks never change these preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSelection {
    pub agent: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Effort recovered from an older run record whose source is unknown.
    /// It is kept separate from `effort`: an admin setting overrides it, while
    /// a known explicit choice does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_effort: Option<String>,
    /// Whether the effort for this conversation has already been resolved.
    /// Older selections predate effort inheritance, so a missing effort is
    /// seeded once from the last run in the same conversation.
    #[serde(default)]
    pub effort_checked: bool,
    /// Snapshot the newest choice at admission, but keep the last confirmed
    /// baseline until the live Pi model has checked each queued request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_pi_efforts: Vec<PendingPiEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingPiEffort {
    job_id: Uuid,
    level: String,
}

pub struct SessionStore {
    pub(crate) db: Database,
    live_output: Mutex<HashMap<Uuid, LiveOutput>>,
}

pub(super) struct StatusSnapshot {
    pub sessions: Vec<Session>,
    pub counts: HashMap<String, usize>,
    pub pending: Vec<Job>,
    /// Latest dispatched issue request per canonical conversation.
    pub mentions: HashMap<String, (String, IssueMention)>,
    pub detail: Option<Session>,
}

fn issue_mentions(db: &Connection) -> Result<HashMap<String, (String, IssueMention)>> {
    // Newer requests win across users, even if an older run ends later.
    let mut mentions = HashMap::new();
    let mut stmt = db.prepare(
        "SELECT session_key, payload ->> '$.issue_mention.direct',
                payload ->> '$.issue_mention.at' AS admitted
         FROM runs WHERE payload ->> 'prompt' IS NOT NULL
                     AND payload ->> '$.issue_mention.at' IS NOT NULL
         ORDER BY admitted",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let mention = IssueMention {
            direct: row.get(1)?,
            at: DateTime::from_timestamp_nanos(row.get(2)?),
        };
        mentions.insert(
            super::status::conversation_key(&key).to_ascii_lowercase(),
            (key, mention),
        );
    }
    Ok(mentions)
}

/// Retain the legacy marker until the scheduler takes ownership of the job.
#[derive(Deserialize)]
pub(super) struct RecoveredJob {
    #[serde(flatten)]
    pub job: Job,
    pub load_recheck: Option<serde::de::IgnoredAny>,
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

fn insert_session(db: &Connection, session: &Session) -> Result<()> {
    db.execute(
        "INSERT INTO sessions(key,repository,location,agent,created_at,updated_at)
        VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            session.key,
            session.repository,
            session.location,
            session.agent,
            timestamp(session.created_at),
            timestamp(session.updated_at)
        ],
    )?;
    for run in &session.runs {
        insert_run(db, &session.key, run)?;
    }
    Ok(())
}

fn insert_run(db: &Connection, key: &str, run: &RunRecord) -> Result<()> {
    if db.execute(
        "INSERT INTO runs(session_key,payload) VALUES (?1,?2)",
        [key, &serde_json::to_string(run)?],
    )? != 1
    {
        return Err(anyhow::anyhow!("missing run insert for job {}", run.job_id).into());
    }
    Ok(())
}

// One statement gives a consistent snapshot even with a concurrent writer.
fn history(db: &Connection, key: Option<&str>) -> Result<Vec<Session>> {
    read_sessions(db, key, "")
}

fn read_sessions(db: &Connection, key: Option<&str>, join_filter: &str) -> Result<Vec<Session>> {
    let select = "SELECT s.key,s.repository,s.location,s.agent,s.created_at,s.updated_at,r.payload,t.retired_at
        FROM sessions s LEFT JOIN runs r ON s.key=r.session_key";
    let filter = if key.is_some() { " WHERE s.key=?1" } else { "" };
    let mut stmt = db.prepare(&format!(
        "{select}{join_filter} LEFT JOIN retired_runs t ON t.run_id=r.id{filter} ORDER BY s.key,r.id"
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(key))?;
    let mut sessions = Vec::<Session>::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        if sessions.last().is_none_or(|s| s.key != key) {
            sessions.push(Session {
                key,
                repository: row.get(1)?,
                location: row.get(2)?,
                agent: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
                runs: vec![],
            });
        }
        if let Some(raw) = row.get::<_, Option<String>>(6)? {
            let mut run: RunRecord = serde_json::from_str(&raw)?;
            if let Some(at) = row.get(7)? {
                run.finished_at = Some(at);
                run.success = Some(false);
                run.summary = Some(
                    "Run result could not be saved. Reconcile the agent's work before retrying."
                        .into(),
                );
            }
            sessions.last_mut().unwrap().runs.push(run);
        }
    }
    Ok(sessions)
}

fn update_run(
    db: &Connection,
    key: &str,
    job_id: Uuid,
    mutate: impl FnOnce(&mut RunRecord) -> Result<()>,
) -> Result<()> {
    let (id, raw): (i64, String) = db.query_row(
        "SELECT id,payload FROM runs WHERE job_id=?1 AND session_key=?2
         ORDER BY id DESC LIMIT 1",
        params![job_id.to_string(), key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut run: RunRecord = serde_json::from_str(&raw)?;
    if run.summary.as_deref() == Some(INTERRUPTED_SUMMARY) {
        return Err(anyhow::anyhow!("cannot update interrupted attempt for job {job_id}").into());
    }
    mutate(&mut run)?;
    if db.execute(
        "UPDATE runs SET payload=?1 WHERE id=?2",
        params![serde_json::to_string(&run)?, id],
    )? != 1
    {
        return Err(anyhow::anyhow!("missing run update for job {job_id}").into());
    }
    Ok(())
}

fn terminal_attempt(db: &Connection, id: Uuid) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT t.run_id IS NOT NULL OR
                    (r.finished_at IS NOT NULL AND (r.payload ->> 'summary') IS NOT ?2)
             FROM runs r LEFT JOIN retired_runs t ON t.run_id=r.id
             WHERE r.job_id=?1 ORDER BY r.id DESC LIMIT 1",
            params![id.to_string(), INTERRUPTED_SUMMARY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn interrupt(db: &Connection, key: Option<&str>) -> Result<()> {
    let now = Utc::now();
    let mut stmt =
        db.prepare("SELECT id,payload FROM active_runs WHERE (?1 IS NULL OR session_key=?1)")?;
    let stale = stmt
        .query_map([key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, raw) in stale {
        let mut run: RunRecord = serde_json::from_str(&raw)?;
        run.interrupt(now);
        db.execute(
            "UPDATE runs SET payload=?1 WHERE id=?2",
            params![serde_json::to_string(&run)?, id],
        )?;
    }
    Ok(())
}

fn selection(db: &Connection, key: &str) -> Result<Option<ConversationSelection>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload FROM conversation_selections WHERE key=?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let mut choice: ConversationSelection = serde_json::from_str(&raw)?;
    // An archived job is also a durable rejection of its unconfirmed Pi
    // choice. Honor that decision even if the selection table was unwritable
    // during archival. The next selection write drops the stale entries.
    if !choice.pending_pi_efforts.is_empty() {
        let mut stmt = db.prepare(
            "SELECT j.id FROM json_each(?1, '$.pending_pi_efforts') p
             JOIN jobs j ON j.id = p.value ->> 'job_id' WHERE j.state IN ('done','halt')",
        )?;
        let rejected = stmt
            .query_map([raw], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        choice
            .pending_pi_efforts
            .retain(|p| !rejected.contains(&p.job_id.to_string()));
    }
    Ok(Some(choice))
}

fn save_selection(db: &Connection, key: &str, choice: &ConversationSelection) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO conversation_selections VALUES (?1,?2)",
        [key, &serde_json::to_string(choice)?],
    )?;
    Ok(())
}

fn ascension(db: &Connection, key: &str) -> Result<Option<i8>> {
    Ok(db
        .query_row("SELECT offset FROM ascensions WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

fn write_dispatch(
    db: &Connection,
    key: &str,
    job_id: Uuid,
    agent: &str,
    prompt: String,
    preset_tokens: u64,
    first_pr_review: bool,
) -> Result<()> {
    update_run(db, key, job_id, |run| {
        if run.finished_at.is_some() {
            return Err(anyhow::anyhow!("cannot dispatch a finished run").into());
        }
        run.prompt = Some(prompt);
        run.preset_tokens = Some(preset_tokens);
        if first_pr_review {
            run.pr_review_job = Some(job_id);
        }
        run.agent = agent.to_owned();
        Ok(())
    })?;
    touch(db, key, agent)
}

fn follows_prompt(db: &Connection, key: &str, job_id: Uuid) -> Result<bool> {
    let first: Option<String> = db
        .query_row(
            "SELECT job_id FROM runs WHERE session_key=?1
             AND payload ->> 'prompt' IS NOT NULL ORDER BY id LIMIT 1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(first.is_some_and(|id| id != job_id.to_string()))
}

fn first_pr_review(db: &Connection, key: &str, job_id: Uuid) -> Result<bool> {
    let first: Option<String> = db
        .query_row(
            "SELECT payload ->> 'pr_review_job' FROM runs
                WHERE session_key=?1 AND payload ->> 'pr_review_job' IS NOT NULL
                ORDER BY id LIMIT 1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(first.is_none_or(|id| id == job_id.to_string()))
}

fn repository_entry(
    db: &Connection,
    repository: &str,
    user: &str,
) -> Result<Option<UserAgentSettings>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload FROM repository_agent_settings
                 WHERE repository=?1 AND user=?2",
            [repository, user],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?)
}

fn user_entry(db: &Connection, id: &str) -> Result<Option<StoredUserSettings>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload FROM agent_settings WHERE user=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.map(|v| serde_json::from_str(&v)).transpose()?)
}

impl SessionStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let db = Database::open(dir.as_ref())?;
        db.write(|tx| {
            interrupt(tx, None)?;
            // Older verification attempts persisted only the dependency
            // update. A state-only halt has no child issue left to clean up.
            tx.execute(
                "UPDATE jobs SET state='done'
                        WHERE state='halt' AND payload ->> 'navigator' IS NULL
                          AND payload ->> 'auto_key' GLOB 'navigator:*'",
                [],
            )?;
            for record in pending(tx)? {
                let job = record.job;
                // A halt and its state-only fallback can both fail while
                // the terminal run record still commits. Recover the child
                // for cleanup only, without replaying the adapter call.
                let plain_verification = job.navigator.is_none()
                    && job
                        .auto_key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("navigator:"));
                if (plain_verification || job.navigator.as_ref().is_some_and(|nav| nav.active()))
                    && terminal_attempt(tx, job.id)?
                {
                    if let Some(nav) = &job.navigator {
                        quarantine_navigation(tx, nav.id)?;
                    } else {
                        tx.execute(
                            "UPDATE jobs SET state='done' WHERE id=?1",
                            [job.id.to_string()],
                        )?;
                    }
                    Self::settle_effort(tx, &job, false)?;
                }
                Self::reconcile(tx, &job.message, job.user_id.as_deref())?;
            }
            Ok(())
        })?;
        Ok(Self {
            db,
            live_output: Mutex::default(),
        })
    }

    /// Stable key for the conversation a message belongs to.
    ///
    /// `user_id` namespaces the key so two accounts never share a session or
    /// job queue. `None` is only reachable from tests.
    pub fn key(message: &ForgeMessage, user_id: Option<&str>) -> String {
        Self::object_key(&message.conversation_message(), user_id)
    }

    // The old, object-specific key is retained only to locate saved PR history
    // and to serialize work that started before a PR link was known.
    pub(crate) fn object_key(message: &ForgeMessage, user_id: Option<&str>) -> String {
        let base = format!(
            "{}:{}:{}:{}",
            message.forge,
            message.repository,
            if message.is_pull_request {
                "pr"
            } else {
                "issue"
            },
            message.number.unwrap_or_default()
        );
        match user_id {
            Some(user) => format!("user:{user}:{base}"),
            None => base,
        }
    }

    fn selection_key(message: &ForgeMessage, user_id: Option<&str>) -> String {
        Self::key(message, user_id)
    }

    /// A PR link may be discovered long after its first run. Move both
    /// histories in one transaction, deduplicating pre-upgrade copies.
    pub fn reconcile_linked_session(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
    ) -> Result<()> {
        if message.linked_issue.is_none() {
            return Ok(());
        }
        self.db.write(|tx| Self::reconcile(tx, message, user_id))
    }

    fn reconcile(db: &Connection, message: &ForgeMessage, user_id: Option<&str>) -> Result<()> {
        let old_key = Self::object_key(message, user_id);
        let key = Self::key(message, user_id);
        if old_key == key {
            return Ok(());
        }

        let Some(old) = history(db, Some(&old_key))?.pop() else {
            return Ok(());
        };
        // A PR newly linked while executing must finish under its original key.
        // The next event can migrate it after that run settles.
        if old.is_running() {
            return Ok(());
        }
        let mut merged = history(db, Some(&key))?.pop().unwrap_or_else(|| {
            let mut session = old.clone();
            session.key = key.clone();
            session.runs.clear();
            session
        });
        let canonical = message.conversation_message();
        merged.repository = canonical.repository;
        merged.location = canonical.location.to_string();
        merged.created_at = merged.created_at.min(old.created_at);
        if old.updated_at > merged.updated_at && !merged.is_running() {
            merged.agent = old.agent.clone();
        }
        merged.updated_at = merged.updated_at.max(old.updated_at);
        // Replays share a job ID but each attempt has its own start time.
        let attempt = |run: &RunRecord| (run.job_id, run.started_at);
        let mut attempts: HashSet<_> = merged.runs.iter().map(attempt).collect();
        merged.runs.extend(
            old.runs
                .iter()
                .filter(|run| attempts.insert(attempt(run)))
                // Import history, but the PR's separate agent conversation
                // cannot supply review instructions to the issue thread.
                .map(|run| RunRecord {
                    pr_review_job: None,
                    ..run.clone()
                }),
        );
        merged
            .runs
            .sort_by_key(|run| (run.finished_at.is_none(), run.started_at));

        db.execute(
            "DELETE FROM sessions WHERE key IN (?1,?2)",
            [&key, &old_key],
        )?;
        insert_session(db, &merged)
    }

    pub(super) fn workflow_ascension(&self, message: &ForgeMessage) -> Result<Option<i8>> {
        self.db.read(|db| ascension(db, &Self::key(message, None)))
    }

    pub(super) fn inherit_ascension(&self, job: &Job) -> Result<()> {
        if let Some(offset) = job.mention.ascension {
            self.db.write(|db| {
                db.execute(
                    "INSERT OR REPLACE INTO ascensions VALUES (?1,?2)",
                    params![Self::key(&job.message, None), offset],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(super) fn finish_pi_effort(&self, job: &Job, confirmed: bool) -> Result<()> {
        self.db.write(|db| Self::settle_effort(db, job, confirmed))
    }

    fn settle_effort(db: &Connection, job: &Job, confirmed: bool) -> Result<()> {
        // Navigator admits a parent sequence, then runs each research step
        // under a new job ID on a separate child issue.
        let (message, id) = job
            .navigator
            .as_ref()
            .map_or((&job.message, job.id), |nav| (&nav.parent, nav.id));
        let key = Self::selection_key(message, job.user_id.as_deref());

        let Some(mut selection) = selection(db, &key)? else {
            return Ok(());
        };
        let Some(index) = selection
            .pending_pi_efforts
            .iter()
            .position(|p| p.job_id == id)
        else {
            return Ok(());
        };
        // Navigator children can finish out of order. Confirmation supersedes
        // only earlier choices; rejection retires just this request.
        let pending = selection.pending_pi_efforts.remove(index);
        if confirmed {
            selection.pending_pi_efforts.drain(..index);
            selection.effort = Some(pending.level);
            selection.recovered_effort = None;
        }

        save_selection(db, &key, &selection)
    }

    pub fn conversation_selection(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
    ) -> Option<ConversationSelection> {
        self.try_conversation_selection(message, user_id)
            .expect("read conversation selection")
    }

    pub(super) fn try_conversation_selection(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
    ) -> Result<Option<ConversationSelection>> {
        self.db
            .read(|db| selection(db, &Self::selection_key(message, user_id)))
    }

    /// Apply the last explicit choice and save any new one before enqueueing.
    /// The job receives a snapshot, so queued/recovered work cannot accidentally
    /// pick up a later mention's settings.
    pub fn select_conversation(
        &self,
        job: &mut Job,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        self.db
            .write(|db| Self::resolve_selection(db, job, agent_supports_effort))
    }

    pub(crate) fn accept_job(
        &self,
        job: &mut Job,
        superseded: Option<Uuid>,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        self.db.write(|db| {
            idle::accept(db, job)?;
            Self::resolve_selection(db, job, agent_supports_effort)?;
            if let Some(id) = superseded {
                delete_job(db, id)?;
            }
            save_job(db, job)?;
            if let Some(key) = &job.auto_key {
                crate::auto_trigger::remember(db, key)?;
            }
            Ok(())
        })
    }

    fn resolve_selection(
        db: &Connection,
        job: &mut Job,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        let key = Self::selection_key(&job.message, job.user_id.as_deref());
        let prior = selection(db, &key)?;
        let previous = prior.as_ref();
        let workflow = Self::key(&job.message, None);
        let offset = ascension(db, &workflow)?;
        // Preserve an explicit reset in the conversation settings so replay
        // cannot resurrect a previous offset from forge history.
        let selected_offset = job.mention.ascension.or(offset);
        job.mention.ascension = selected_offset.filter(|n| *n != 0);
        let explicit_agent = job.mention.agent.as_deref().filter(|name| !name.is_empty());
        let agent = explicit_agent
            .map(str::to_owned)
            .or_else(|| previous.map(|selection| selection.agent.clone()))
            .unwrap_or_else(|| job.agent.clone());
        let supports_effort = agent_supports_effort(&agent)?;
        let previous_for_agent = previous.filter(|selection| selection.agent == agent);
        let switched_agent = previous.is_some_and(|selection| selection.agent != agent);
        // Only selections written before effort inheritance was introduced
        // recover their effort from run history. A new conversation starts
        // resolved so it cannot turn a run's admin/default effort into a saved
        // preference.
        let legacy_selection =
            previous_for_agent.is_some_and(|selection| !selection.effort_checked);
        // An unsupported explicit request still fails for this job, but it
        // cannot replace the saved effort used by subsequent mentions.
        let mut effort = previous_for_agent.and_then(|selection| selection.effort.clone());
        let mut pending_pi_efforts = previous_for_agent
            .map(|s| s.pending_pi_efforts.clone())
            .unwrap_or_default();
        if let Some(level) = &job.mention.effort
            && supports_effort
            && crate::agent::accepts_mention_effort(&agent, level)
        {
            if agent == "pi-rpc" {
                pending_pi_efforts.push(PendingPiEffort {
                    job_id: job.id,
                    level: level.clone(),
                });
            } else {
                effort = Some(level.clone());
            }
        }
        // A recovered value has unknown provenance: use it only as a fallback
        // behind an admin setting, never as an explicit preference. Consume the
        // migration even when the matching history has no effort.
        let recovered_effort = if switched_agent || effort.is_some() {
            None
        } else if legacy_selection
            && previous_for_agent.is_some_and(|s| s.recovered_effort.is_none())
        {
            db.query_row(
                "SELECT payload ->> 'effort' FROM runs
                 WHERE session_key=?1 AND payload ->> 'agent'=?2 ORDER BY id DESC LIMIT 1",
                [&key, &agent],
                |r| r.get(0),
            )
            .optional()?
            .flatten()
        } else {
            previous_for_agent.and_then(|s| s.recovered_effort.clone())
        };
        let selection = ConversationSelection {
            agent,
            model: job
                .mention
                .model
                .clone()
                .or_else(|| previous_for_agent.and_then(|selection| selection.model.clone())),
            effort,
            recovered_effort,
            effort_checked: true,
            pending_pi_efforts,
        };
        job.agent = selection.agent.clone();
        job.mention.model = selection.model.clone();
        job.mention.effort = job
            .mention
            .effort
            .take()
            .or_else(|| selection.pending_pi_efforts.last().map(|p| p.level.clone()))
            .or_else(|| selection.effort.clone());
        job.recovered_effort = selection.recovered_effort.clone();

        if previous != Some(&selection) {
            save_selection(db, &key, &selection)?;
        }
        if selected_offset != offset
            && let Some(n) = selected_offset
        {
            db.execute(
                "INSERT OR REPLACE INTO ascensions VALUES (?1,?2)",
                params![workflow, n],
            )?;
        }
        Ok(())
    }

    /// Start a new attempt without rewriting prior records.
    pub fn begin(&self, job: &Job) -> Result<Session> {
        self.start(job, |db, key| Ok(history(db, Some(key))?.pop().unwrap()))
    }

    pub(super) fn follows_prompt(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
        job_id: Uuid,
    ) -> Result<bool> {
        let key = Self::key(message, user_id);
        let old_key = Self::object_key(message, user_id);
        // Reconciliation leaves a running PR under its original key until
        // dispatch can merge it. Admission already needs its prompt history.
        self.db.read(|db| {
            Ok((old_key != key && follows_prompt(db, &old_key, job_id)?)
                || follows_prompt(db, &key, job_id)?)
        })
    }

    /// Read prompt history after reconciling linked issues, in the start transaction.
    pub(super) fn begin_dispatch(&self, job: &Job, reviewer: bool) -> Result<(bool, bool)> {
        self.start(job, |db, key| {
            Ok((
                follows_prompt(db, key, job.id)?,
                reviewer && first_pr_review(db, key, job.id)?,
            ))
        })
    }

    fn start<T>(&self, job: &Job, read: impl FnOnce(&Connection, &str) -> Result<T>) -> Result<T> {
        let key = job.session_key();
        let result = self.db.write(|db| {
            Self::reconcile(db, &job.message, job.user_id.as_deref())?;
            let canonical = job.message.conversation_message();
            let now = Utc::now();
            db.execute(
                "INSERT INTO sessions VALUES (?1,?2,?3,?4,?5,?5)
                ON CONFLICT(key) DO UPDATE SET location=excluded.location,
                    agent=excluded.agent, updated_at=excluded.updated_at",
                params![
                    key,
                    canonical.repository,
                    canonical.location.as_str(),
                    job.agent,
                    timestamp(now)
                ],
            )?;
            interrupt(db, Some(&key))?;
            // Dependency admissions are plain jobs until the live closure
            // is verified. Publish the attached cursor with the attempt so
            // even a state-only halt has everything needed for cleanup.
            if job.navigator.as_ref().is_some_and(|nav| nav.verifying()) {
                save_job(db, job)?;
            }
            insert_run(
                db,
                &key,
                &RunRecord {
                    job_id: job.id,
                    agent: job.agent.clone(),
                    message: Some(job.mention.message.clone()),
                    prompt: None,
                    follow_up_prompts: Vec::new(),
                    preset_tokens: None,
                    issue_mention: IssueMention::from_job(job),
                    pr_review_job: None,
                    started_at: now,
                    finished_at: None,
                    success: None,
                    summary: None,
                    model: None,
                    effort: None,
                    cache: None,
                    context_usage: None,
                    context_compressions: None,
                },
            )?;
            read(db, &key)
        })?;
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .insert(job.id, LiveOutput::default());
        Ok(result)
    }

    pub(super) fn is_first_pr_review(&self, key: &str, job_id: Uuid) -> Result<bool> {
        self.db.read(|db| first_pr_review(db, key, job_id))
    }

    /// Snapshot the adapter and its rendered input together, including on fallback.
    pub fn set_running_agent(
        &self,
        key: &str,
        job_id: Uuid,
        agent: &str,
        prompt: String,
        preset_tokens: u64,
        first_pr_review: bool,
    ) -> Result<()> {
        self.db.write(|db| {
            write_dispatch(
                db,
                key,
                job_id,
                agent,
                prompt,
                preset_tokens,
                first_pr_review,
            )
        })
    }

    /// Commit the rendered input and any preflight-confirmed Pi choice together.
    pub(super) fn record_dispatch(
        &self,
        job: &Job,
        agent: &str,
        prompt: &str,
        preset_tokens: u64,
        first_pr_review: bool,
    ) -> Result<()> {
        let key = job.session_key();
        self.db.write(|db| {
            write_dispatch(
                db,
                &key,
                job.id,
                agent,
                prompt.to_owned(),
                preset_tokens,
                first_pr_review,
            )?;
            idle::dispatched(db, job)?;
            if agent == "pi-rpc" && job.agent == "pi-rpc" && job.mention.effort.is_some() {
                Self::settle_effort(db, job, true)?;
            }
            Ok(())
        })
    }

    /// Commit the merged prompt and retire its queue entry before forge I/O.
    pub(super) fn record_follow_up(
        &self,
        key: &str,
        job_id: Uuid,
        prompt: String,
        preset_tokens: u64,
        merged: Uuid,
        first_pr_review: bool,
    ) -> Result<()> {
        self.db.write(|db| {
            let mention = if let Some(raw) = db
                .query_row(
                    "SELECT payload FROM jobs WHERE id=?1 AND state='pending'",
                    [merged.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                let job = serde_json::from_str(&raw)?;
                idle::dispatched(db, &job)?;
                IssueMention::from_job(&job)
            } else {
                None
            };
            update_run(db, key, job_id, |run| {
                if mention.is_some() {
                    run.issue_mention = mention;
                }
                run.follow_up_prompts.push(prompt);
                run.preset_tokens = Some(preset_tokens);
                if first_pr_review {
                    run.pr_review_job = Some(merged);
                }
                Ok(())
            })?;
            delete_job(db, merged)
        })
    }

    /// Record the outcome of a run. `agent` is the adapter that actually ran,
    /// which may differ from the requested one when the dispatcher fell back
    /// after a capacity error.
    pub fn finish(
        &self,
        key: &str,
        job_id: Uuid,
        agent: &str,
        outcome: &AgentOutcome,
    ) -> Result<()> {
        self.finish_with_cursor(key, job_id, agent, outcome, None)
    }

    pub(super) fn finish_with_cursor(
        &self,
        key: &str,
        job_id: Uuid,
        agent: &str,
        outcome: &AgentOutcome,
        next: Option<&Job>,
    ) -> Result<()> {
        // The adapter has stopped producing output even if history needs
        // a retry or manual reconciliation.
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .remove(&job_id);
        self.db.write(|db| {
            update_run(db, key, job_id, |run| {
                if run.finished_at.is_some() {
                    return Err(anyhow::anyhow!("attempt for job {job_id} already finished").into());
                }
                run.agent = agent.to_owned();
                run.finished_at = Some(Utc::now());
                run.success = Some(outcome.success);
                run.summary = Some(outcome.summary.clone());
                run.model = outcome.model.clone();
                run.effort = outcome.effort.clone();
                run.cache = outcome.usage;
                run.context_usage = outcome.context_usage;
                run.context_compressions = outcome.context_compressions;
                Ok(())
            })?;
            touch(db, key, agent)?;
            if let Some(next) = next {
                save_job(db, next)?;
            } else {
                let retired: Option<String> = db
                    .query_row(
                        "DELETE FROM jobs
                         WHERE id=?1 AND state='pending' AND payload ->> 'navigator' IS NULL
                         RETURNING payload",
                        [job_id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(raw) = retired {
                    let job: Job = serde_json::from_str(&raw)?;
                    if job.agent == "pi-rpc" {
                        Self::settle_effort(db, &job, false)?;
                    }
                }
            }
            Ok(())
        })
    }

    pub fn get(&self, key: &str) -> Option<Session> {
        self.db
            .read(|db| history(db, Some(key)))
            .expect("read session")
            .pop()
    }

    pub fn live_output(&self, job_id: Uuid) -> Option<LiveOutput> {
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .get(&job_id)
            .cloned()
    }

    pub fn list(&self) -> Vec<Session> {
        self.db.read(|db| history(db, None)).expect("read sessions")
    }

    /// Only the current and most recently finished attempts are displayed.
    /// Read these, the full counts and pending jobs in the same snapshot.
    pub(super) fn status_snapshot(
        &self,
        include_mentions: bool,
        detail_key: Option<&str>,
    ) -> Result<StatusSnapshot> {
        self.db.read(|db| {
            let tx = db.unchecked_transaction()?;
            let sessions = read_sessions(
                &tx,
                None,
                " AND r.id IN (SELECT id FROM runs WHERE session_key=s.key
                              ORDER BY id DESC LIMIT 2)",
            )?;
            let counts = tx
                .prepare("SELECT session_key,count(*) FROM runs GROUP BY session_key")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let pending = pending(&tx)?.into_iter().map(|r| r.job).collect();
            let mentions = if include_mentions {
                issue_mentions(&tx)?
            } else {
                HashMap::new()
            };
            // A detail row and its complete history must describe the same
            // attempts, even when another delivery arrives during the GET.
            let detail = match detail_key {
                Some(key) => history(&tx, Some(key))?.pop(),
                None => None,
            };
            tx.commit()?;
            Ok(StatusSnapshot {
                detail,
                sessions,
                counts,
                pending,
                mentions,
            })
        })
    }

    pub(super) fn attempt_agent(&self, id: Uuid) -> Result<String> {
        self.db.read(|db| {
            Ok(db.query_row(
                "SELECT payload ->> 'agent' FROM runs WHERE job_id=?1 ORDER BY id DESC LIMIT 1",
                [id.to_string()],
                |r| r.get(0),
            )?)
        })
    }

    pub(super) fn has_active_run(&self, key: &str) -> Result<bool> {
        self.db.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM active_runs WHERE session_key=?1)",
                [key],
                |r| r.get(0),
            )?)
        })
    }

    pub(super) fn busy(&self, key: &str, workers: usize) -> Result<bool> {
        self.db.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM active_runs WHERE session_key=?1)
             OR EXISTS(SELECT 1 FROM jobs WHERE session_key=?1 AND state IN ('pending','halt'))
             OR (SELECT count(*) FROM active_runs) >= ?2",
                params![key, workers],
                |row| row.get(0),
            )?)
        })
    }

    pub(super) fn reported_models(&self) -> Result<Vec<(String, String)>> {
        self.db.read(|db| {
            let mut stmt =
                db.prepare("SELECT payload ->> 'agent',model FROM runs WHERE model IS NOT NULL")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(super) fn forgejo_repositories(&self) -> Result<Vec<String>> {
        self.db.read(|db| {
            let mut stmt = db.prepare(
                "SELECT DISTINCT repository FROM sessions WHERE instr(key,':forgejo:')>0",
            )?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn evict_stale(&self, retention: Duration) -> Result<usize> {
        if retention.is_zero() {
            return Ok(0);
        }
        let Some(cutoff) = chrono::Duration::from_std(retention)
            .ok()
            .and_then(|age| Utc::now().checked_sub_signed(age))
        else {
            return Ok(0);
        };
        self.db.write(|db| {
            Ok(db.execute(
                "DELETE FROM sessions WHERE updated_at<=?1
            AND NOT EXISTS (SELECT 1 FROM active_runs WHERE session_key=sessions.key)
            AND NOT EXISTS (SELECT 1 FROM jobs WHERE session_key=sessions.key
                            AND state IN ('pending','halt'))",
                [timestamp(cutoff)],
            )?)
        })
    }

    pub(super) fn persistent_agents(&self) -> Result<HashMap<String, String>> {
        self.db.read(|db| {
            let mut stmt = db.prepare(
                "SELECT user,payload ->> 'persistent_agent' FROM agent_settings
                 WHERE payload ->> 'persistent_agent' IS NOT NULL",
            )?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn user_settings(&self, user_id: &str) -> UserAgentSettings {
        self.db
            .read(|db| user_entry(db, user_id))
            .expect("read user settings")
            .map(|row| row.settings)
            .unwrap_or_default()
    }

    /// Replace the overrides for `user_id` and persist them. Keep the saved adapter choice.
    pub fn set_user_settings(&self, user_id: &str, settings: UserAgentSettings) -> Result<()> {
        self.save_user_settings(user_id, settings, None)
    }

    /// Omit the adapter update for ordinary saves. An explicit empty choice
    /// clears the saved adapter without pinning the current configured default.
    pub(super) fn save_user_settings(
        &self,
        user_id: &str,
        settings: UserAgentSettings,
        persistent_agent: Option<&str>,
    ) -> Result<()> {
        self.db.write(|db| {
            let persistent_agent = match persistent_agent {
                Some("") => None,
                Some(agent) => Some(agent.to_owned()),
                None => user_entry(db, user_id)?.and_then(|entry| entry.persistent_agent),
            };
            if settings.is_empty() && persistent_agent.is_none() {
                db.execute("DELETE FROM agent_settings WHERE user=?1", [user_id])?;
            } else {
                let entry = StoredUserSettings {
                    settings,
                    persistent_agent,
                };
                db.execute(
                    "INSERT OR REPLACE INTO agent_settings VALUES (?1,?2)",
                    [user_id, &serde_json::to_string(&entry)?],
                )?;
            }
            Ok(())
        })
    }

    pub fn repository_settings(&self, repository: &str, user: &str) -> Option<UserAgentSettings> {
        self.try_repository_settings(repository, user)
            .expect("read repository settings")
    }

    pub(super) fn try_repository_settings(
        &self,
        repository: &str,
        user: &str,
    ) -> Result<Option<UserAgentSettings>> {
        self.db.read(|db| repository_entry(db, repository, user))
    }

    pub(super) fn run_settings(&self, repository: &str, user: &str) -> Result<UserAgentSettings> {
        self.db.read(|db| {
            if let Some(settings) = repository_entry(db, repository, user)? {
                return Ok(settings);
            }
            Ok(user_entry(db, user)?
                .map(|row| row.settings)
                .unwrap_or_default())
        })
    }

    pub fn set_repository_settings(
        &self,
        repository: &str,
        user: &str,
        settings: Option<UserAgentSettings>,
    ) -> Result<()> {
        self.db.write(|db| {
            if let Some(settings) = settings {
                db.execute(
                    "INSERT OR REPLACE INTO repository_agent_settings VALUES (?1,?2,?3)",
                    [repository, user, &serde_json::to_string(&settings)?],
                )?;
            } else {
                db.execute(
                    "DELETE FROM repository_agent_settings WHERE repository=?1 AND user=?2",
                    [repository, user],
                )?;
            }
            Ok(())
        })
    }

    pub fn clear_repository_settings(&self, repository: &str) -> Result<()> {
        self.db.write(|db| {
            db.execute(
                "DELETE FROM repository_agent_settings WHERE repository=?1",
                [repository],
            )?;
            Ok(())
        })
    }

    /// Undo only the provisional run created before setup. Keep the admitted
    /// job for retry unless the reminder is now known to be obsolete.
    pub(super) fn abort_idle_start(&self, job: &Job, obsolete: bool) -> Result<bool> {
        let removed = self.db.write(|db| {
            if db.execute(
                "DELETE FROM runs WHERE id=(SELECT id FROM runs WHERE job_id=?1
                 ORDER BY id DESC LIMIT 1) AND finished_at IS NULL
                 AND payload ->> 'prompt' IS NULL AND id NOT IN (SELECT run_id FROM retired_runs)",
                [job.id.to_string()],
            )? == 0
            {
                return Ok(false);
            }
            if obsolete {
                Self::settle_effort(db, job, false)?;
                delete_job(db, job.id)?;
            }
            Ok(true)
        })?;
        if removed {
            self.live_output
                .lock()
                .expect("live output map poisoned")
                .remove(&job.id);
        }
        Ok(removed)
    }

    /// The receipt, pending preference and queue entry have one lifetime.
    pub(super) fn discard_job(&self, job: &Job, receipt: Receipt) -> Result<()> {
        self.db.write(|db| {
            receipt.apply(db, job)?;
            Self::settle_effort(db, job, false)?;
            delete_job(db, job.id)
        })
    }

    pub(super) fn stop_navigation(&self, job: &Job, receipt: Receipt) -> Result<()> {
        let id = job.navigator.as_ref().unwrap().id;
        let checkpoint = |quarantine: bool| {
            self.db.write(|db| {
                receipt.apply(db, job)?;
                Self::settle_effort(db, job, false)?;
                if quarantine {
                    quarantine_navigation(db, id)
                } else {
                    save_job(db, job)
                }
            })
        };
        if let Err(error) = checkpoint(false) {
            tracing::warn!(%error,%id,"quarantining stale Navigator cursor");
            checkpoint(true)?;
            // The halt flag prevents replay even if the detailed payload
            // still cannot be written.
            if let Err(error) = self.save_job(job) {
                tracing::error!(%error,%id,"could not save Navigator halt reason");
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn quarantine_navigation(&self, id: Uuid) -> Result<()> {
        self.db.write(|db| quarantine_navigation(db, id))
    }

    pub(crate) fn navigation_exists(&self, id: Uuid) -> Result<bool> {
        self.db.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?1)",
                [id.to_string()],
                |r| r.get(0),
            )?)
        })
    }

    pub(crate) fn reject_navigation(&self, id: Uuid) -> Result<bool> {
        self.db.write(|db| {
            Ok(db.execute(
                "INSERT OR IGNORE INTO jobs(id,state) VALUES (?1,'done')",
                [id.to_string()],
            )? != 0)
        })
    }

    pub(super) fn archive_delivery(&self, job: &Job) -> Result<()> {
        let archive = |settle| {
            self.db.write(|db| {
                if settle {
                    Self::settle_effort(db, job, false)?;
                }
                // A Navigator cursor may still own cleanup, so only retire
                // its attempt here. The halt path owns the cursor state.
                if job.navigator.is_none() {
                    db.execute(
                        "UPDATE jobs SET state='done' WHERE id=?1",
                        [job.id.to_string()],
                    )?;
                }
                // Merged deliveries have no attempt of their own.
                db.execute(
                    "INSERT INTO retired_runs SELECT id, ?2 FROM runs
                 WHERE job_id=?1 AND finished_at IS NULL ORDER BY id DESC LIMIT 1",
                    params![job.id.to_string(), timestamp(Utc::now())],
                )?;
                Ok(())
            })
        };
        if job.agent == "pi-rpc" && job.mention.effort.is_some() {
            match archive(true) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(%error, job=%job.id, "using job retirement to reject pending Pi effort")
                }
            }
        }
        archive(false)
    }

    pub(crate) fn archive_navigation(&self, id: Uuid) -> Result<()> {
        self.archive_job(id, None)
    }

    pub(super) fn archive_job(&self, id: Uuid, release: Option<&str>) -> Result<()> {
        self.db.write(|db| {
            if let Some(key) = release {
                forget(db, key)?;
            }
            // Publish the end of the Navigator wait and start the parent's
            // quiet interval atomically, even after a restart on a later step.
            db.execute(
                "UPDATE idle_receipts SET activity=max(activity,?1),checked=0 WHERE cycle=?2",
                params![Utc::now().timestamp_millis(), id.to_string()],
            )?;
            db.execute("UPDATE jobs SET state='done' WHERE id=?1", [id.to_string()])?;
            Ok(())
        })
    }

    pub(super) fn refresh_job(&self, job: &Job, old: Option<&str>) -> Result<()> {
        self.db.write(|db| {
            save_job(db, job)?;
            if let Some(old) = old {
                forget(db, old)?;
            }
            if let Some(key) = &job.auto_key {
                crate::auto_trigger::remember(db, key)?;
            }
            Ok(())
        })
    }

    pub fn save_job(&self, job: &Job) -> Result<()> {
        self.db.write(|db| save_job(db, job))
    }

    pub fn remove_job(&self, id: Uuid) -> Result<()> {
        self.db.write(|db| delete_job(db, id))
    }

    pub fn pending_jobs(&self) -> Result<Vec<Job>> {
        self.db
            .read(|db| Ok(pending(db)?.into_iter().map(|r| r.job).collect()))
    }

    pub(super) fn complete_pending_jobs(&self) -> Result<Vec<Job>> {
        self.pending_jobs()
    }

    pub(super) fn recover_jobs(
        &self,
        is_orchestrator: impl Fn(&Job) -> bool,
    ) -> Result<Vec<RecoveredJob>> {
        self.db.write(|db| {
            let pending = pending(db)?;
            let mut occupied: HashSet<_> = pending
                .iter()
                .filter(|record| record.load_recheck.is_none())
                .map(|record| record.job.session_key())
                .collect();
            let mut jobs = Vec::new();
            for record in pending {
                let job = &record.job;
                if record.load_recheck.is_some()
                    && (!is_orchestrator(job) || !occupied.insert(job.session_key()))
                {
                    delete_job(db, job.id)?;
                } else {
                    jobs.push(record);
                }
            }
            Ok(jobs)
        })
    }
}

pub(super) enum Receipt {
    Keep,
    Cancel,
    Release,
}

impl Receipt {
    fn apply(&self, db: &Connection, job: &Job) -> Result<()> {
        match self {
            Self::Keep => {}
            Self::Cancel => {
                idle::cancel(db, job)?;
                if let Some(key) = job.delivery_to_cancel() {
                    forget(db, key)?;
                    crate::auto_trigger::remember(db, &super::queue::cancelled_receipt(key))?;
                }
            }
            Self::Release => {
                if let Some(key) = &job.auto_key {
                    forget(db, key)?;
                }
            }
        }
        Ok(())
    }
}

fn forget(db: &Connection, key: &str) -> Result<()> {
    db.execute("DELETE FROM auto_triggers WHERE key=?1", [key])?;
    Ok(())
}

fn quarantine_navigation(db: &Connection, id: Uuid) -> Result<()> {
    if db.execute(
        "UPDATE jobs SET state='halt' WHERE id=?1 AND state='pending'",
        [id.to_string()],
    )? == 0
    {
        return Err(anyhow::anyhow!("missing active Navigator cursor {id}").into());
    }
    Ok(())
}

fn touch(db: &Connection, key: &str, agent: &str) -> Result<()> {
    db.execute(
        "UPDATE sessions SET updated_at=?1,agent=?2 WHERE key=?3",
        [&timestamp(Utc::now()), agent, key],
    )?;
    Ok(())
}

fn delete_job(db: &Connection, id: Uuid) -> Result<()> {
    db.execute(
        "DELETE FROM jobs WHERE id=?1 AND state='pending'",
        [id.to_string()],
    )?;
    Ok(())
}

fn save_job(db: &Connection, job: &Job) -> Result<()> {
    let id = job.navigator.as_ref().map_or(job.id, |nav| nav.id);
    let changed = db.execute(
        "INSERT INTO jobs(id,session_key,created_at,state,payload) VALUES (?1,?2,?3,'pending',?4)
        ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,
            session_key=excluded.session_key, created_at=excluded.created_at
        WHERE jobs.state IN ('pending','halt')",
        params![
            id.to_string(),
            job.session_key(),
            timestamp(job.created_at),
            serde_json::to_string(job)?
        ],
    )?;
    if changed == 0 {
        return Err(anyhow::anyhow!("inactive Navigator sequence {id}").into());
    }
    Ok(())
}

fn pending(db: &Connection) -> Result<Vec<RecoveredJob>> {
    let mut stmt = db.prepare(
        "SELECT state,payload FROM jobs WHERE state IN ('pending','halt')
         ORDER BY created_at,rowid",
    )?;
    let mut rows = stmt.query([])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        let mut record: RecoveredJob = serde_json::from_str(&row.get::<_, String>(1)?)?;
        if row.get::<_, String>(0)? == "halt" {
            record
                .job
                .navigator
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("halt without navigation"))?
                .recover_halt();
        }
        if record
            .job
            .navigator
            .as_ref()
            .is_some_and(|nav| nav.halting())
        {
            record.job.after = None;
        }
        jobs.push(record);
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::ForgeKind;
    use crate::mention::Mention;
    use std::time::Duration;
    use url::Url;

    fn job() -> Job {
        Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: Uuid::new_v4(),
            message: ForgeMessage {
                forge: ForgeKind::Forgejo,
                location: Url::parse("http://forge.local/a/b/issues/2").unwrap(),
                body: "@agent x".into(),
                author: "u".into(),
                repository: "a/b".into(),
                comment_id: Some(1),
                review_id: None,
                number: Some(2),
                is_pull_request: false,
                linked_issue: None,
                event: "issue_comment".into(),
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
        }
    }

    #[test]
    fn legacy_plain_verification_halt_preserves_its_receipt_without_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        std::fs::create_dir(&jobs).unwrap();
        let mut verification = job();
        verification.message.event = "issue_dependencies".into();
        let key = "navigator:a/b:2:nav:104:closure";
        verification.auto_key = Some(key.into());
        let path = jobs.join(format!("{}.halt", verification.id));
        let raw = serde_json::to_vec(&verification).unwrap();
        std::fs::write(&path, &raw).unwrap();
        for _ in 0..2 {
            let store = SessionStore::open(dir.path()).unwrap();
            assert!(store.pending_jobs().unwrap().is_empty());
            assert!(
                crate::auto_trigger::AutoTrigger::new(store.db.clone())
                    .is_seen(key)
                    .unwrap()
            );
            assert_eq!(std::fs::read(&path).unwrap(), raw);
        }
    }

    #[test]
    fn migrates_live_review_only_when_the_receiving_run_was_interrupted() {
        for interrupted in [true, false] {
            let source = tempfile::tempdir().unwrap();
            let old = SessionStore::open(source.path()).unwrap();
            let original = job();
            let mut review = job();
            review.auto_key = Some("delivery:review".into());
            let key = original.session_key();
            let mut session = old.begin(&original).unwrap();
            session.runs[0].pr_review_job = Some(review.id);
            if interrupted {
                session.runs[0].interrupt(Utc::now());
            } else {
                session.runs[0].finished_at = Some(Utc::now());
                session.runs[0].summary = Some("completed".into());
            }
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join("sessions")).unwrap();
            std::fs::create_dir(root.join("jobs")).unwrap();
            std::fs::write(
                root.join("sessions/run.json"),
                serde_json::to_vec(&session).unwrap(),
            )
            .unwrap();
            std::fs::write(
                root.join(format!("jobs/{}.json", review.id)),
                serde_json::to_vec(&review).unwrap(),
            )
            .unwrap();
            let migrated = SessionStore::open(root).unwrap();
            assert_eq!(
                migrated.get(&key).unwrap().runs[0].pr_review_job,
                Some(review.id)
            );
            let pending = migrated.pending_jobs().unwrap();
            if interrupted {
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0].id, review.id);
            } else {
                assert!(pending.is_empty());
                assert!(
                    crate::auto_trigger::AutoTrigger::new(migrated.db.clone())
                        .is_seen("delivery:review")
                        .unwrap()
                );
            }
        }
    }

    #[test]
    fn migration_retires_only_the_failed_pi_choice_from_the_committed_snapshot() {
        let source = tempfile::tempdir().unwrap();
        let old = SessionStore::open(source.path()).unwrap();
        let mut failed = job();
        failed.agent = "pi-rpc".into();
        let mut queued = failed.clone();
        queued.id = Uuid::new_v4();
        let key = failed.session_key();
        old.begin(&failed).unwrap();
        old.finish(
            &key,
            failed.id,
            "pi-rpc",
            &AgentOutcome::failure("setup", Duration::ZERO),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sessions")).unwrap();
        std::fs::create_dir(root.join("jobs")).unwrap();
        std::fs::write(
            root.join("sessions/run.json"),
            serde_json::to_vec(&old.get(&key).unwrap()).unwrap(),
        )
        .unwrap();
        for entry in [&failed, &queued] {
            std::fs::write(
                root.join(format!("jobs/{}.json", entry.id)),
                serde_json::to_vec(entry).unwrap(),
            )
            .unwrap();
        }
        let snapshot = serde_json::json!({(key): {
            "agent": "pi-rpc", "effort": "low", "effort_checked": true,
            "pending_pi_efforts": [
                {"job_id":queued.id, "level":"medium"},
                {"job_id":failed.id, "level":"high"}
            ]
        }});
        std::fs::write(
            root.join(format!("jobs/{}.selection", failed.id)),
            snapshot.to_string(),
        )
        .unwrap();
        let migrated = SessionStore::open(root).unwrap();
        assert_eq!(migrated.pending_jobs().unwrap()[0].id, queued.id);
        let inherited = || {
            let mut follow = job();
            migrated
                .select_conversation(&mut follow, |_| Ok(true))
                .unwrap();
            follow.mention.effort
        };
        assert_eq!(inherited().as_deref(), Some("medium"));
        migrated.finish_pi_effort(&queued, false).unwrap();
        assert_eq!(inherited().as_deref(), Some("low"));
    }

    #[test]
    fn migrates_interrupted_attempts_but_never_replays_finished_jobs_or_receipts() {
        let source = tempfile::tempdir().unwrap();
        let old = SessionStore::open(source.path()).unwrap();
        let mut done = job();
        done.auto_key = Some("delivery:finished".into());
        let active = job();
        old.begin(&done).unwrap();
        old.finish(
            &done.session_key(),
            done.id,
            "codex",
            &AgentOutcome::success("ok", Duration::ZERO),
        )
        .unwrap();
        let session = old.begin(&active).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let jobs = root.join("jobs");
        std::fs::create_dir(&jobs).unwrap();
        std::fs::create_dir(root.join("sessions")).unwrap();
        let history = root.join("sessions/old.json");
        let raw = serde_json::to_vec(&session).unwrap();
        std::fs::write(&history, &raw).unwrap();
        for entry in [&done, &active] {
            std::fs::write(
                jobs.join(format!("{}.json", entry.id)),
                serde_json::to_vec(entry).unwrap(),
            )
            .unwrap();
        }
        let archived = Uuid::new_v4();
        let waiting = Uuid::new_v4();
        std::fs::write(jobs.join(format!("{archived}.done")), "").unwrap();
        std::fs::write(jobs.join(format!("{waiting}.waiting")), "legacy").unwrap();
        std::fs::write(jobs.join("unpublished.selection"), "partial").unwrap();
        std::fs::write(
            root.join("poller.json"),
            r#"{"a/b":{"last_id":45,"last_time":null,"seen_review_comments":{"42":"v1"}}}"#,
        )
        .unwrap();
        std::fs::write(root.join("auto-triggers.json"), r#"["delivery:prior"]"#).unwrap();
        std::fs::write(
            root.join("repository-agent-settings.json"),
            r#"{"[\"a/b\",\"worker\"]":{"agent":"codex","model":"saved"}}"#,
        )
        .unwrap();

        let store = SessionStore::open(root).unwrap();
        let pending = store.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, active.id);
        for id in [archived, waiting] {
            assert!(store.navigation_exists(id).unwrap());
            assert!(!store.reject_navigation(id).unwrap());
        }
        let auto = crate::auto_trigger::AutoTrigger::new(store.db.clone());
        assert!(!auto.remember("delivery:prior").unwrap());
        assert!(!auto.remember("delivery:finished").unwrap());
        let conn = Connection::open(root.join("forge-bot.db")).unwrap();
        let seen: String = conn
            .query_row(
                "SELECT payload FROM poller_cursors WHERE repository='a/b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let cursor: serde_json::Value = serde_json::from_str(&seen).unwrap();
        assert_eq!(cursor["last_id"], 45);
        assert_eq!(cursor["seen_review_comments"]["42"], "v1");
        assert_eq!(
            store
                .repository_settings("a/b", "worker")
                .unwrap()
                .model
                .as_deref(),
            Some("saved")
        );
        let runs = store.get(&session.key).unwrap().runs;
        assert_eq!(runs[0].success, Some(true));
        assert_eq!(runs[1].summary.as_deref(), Some(INTERRUPTED_SUMMARY));
        store.begin_dispatch(&active, false).unwrap();
        store
            .finish(
                &session.key,
                active.id,
                "codex",
                &AgentOutcome::success("resumed", Duration::ZERO),
            )
            .unwrap();
        drop(store);
        let reopened = SessionStore::open(root).unwrap();
        assert!(reopened.pending_jobs().unwrap().is_empty());
        assert_eq!(reopened.get(&session.key).unwrap().runs.len(), 3);
        assert_eq!(std::fs::read(history).unwrap(), raw);
        assert!(jobs.join(format!("{}.json", active.id)).exists());
        assert_eq!(reopened.evict_stale(Duration::from_nanos(1)).unwrap(), 1);
        assert!(SessionStore::open(root).unwrap().list().is_empty());
    }

    #[test]
    fn retired_attempt_is_idle_for_status_retention_and_scheduling() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let work = job();
        store.save_job(&work).unwrap();
        store.begin_dispatch(&work, false).unwrap();
        store.archive_delivery(&work).unwrap();
        let status = store.status_snapshot(false, None).unwrap();
        assert!(status.pending.is_empty());
        assert!(!status.sessions[0].is_running());
        assert_eq!(status.sessions[0].runs[0].success, Some(false));
        assert!(!store.busy(&work.session_key(), 1).unwrap());
        assert_eq!(store.evict_stale(Duration::from_nanos(1)).unwrap(), 1);
        assert!(store.list().is_empty());
    }

    #[test]
    fn version_one_upgrade_preserves_history_and_skips_legacy_import() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("forge-bot.db")).unwrap();
        db.execute_batch(include_str!("../schema/001.sql")).unwrap();
        db.pragma_update(None, "user_version", 1).unwrap();
        db.execute("INSERT INTO auto_triggers(key) VALUES ('receipt')", [])
            .unwrap();
        drop(db);
        std::fs::write(dir.path().join("auto-triggers.json"), "invalid").unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(!store.has_active_run("new").unwrap());
        assert!(
            crate::auto_trigger::AutoTrigger::new(store.db)
                .is_seen("receipt")
                .unwrap()
        );
    }

    #[test]
    fn finish_requires_an_attempt_and_cannot_overwrite_a_previous_interruption() {
        let dir = tempfile::tempdir().unwrap();
        let work = job();
        let key = work.session_key();
        let outcome = AgentOutcome::success("done", Duration::ZERO);
        let store = SessionStore::open(dir.path()).unwrap();
        store.save_job(&work).unwrap();
        assert!(store.finish(&key, work.id, "codex", &outcome).is_err());
        assert_eq!(store.pending_jobs().unwrap().len(), 1);
        store.begin_dispatch(&work, false).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(store.finish(&key, work.id, "codex", &outcome).is_err());
        assert_eq!(
            store.get(&key).unwrap().runs[0].summary.as_deref(),
            Some(INTERRUPTED_SUMMARY)
        );
        assert_eq!(store.pending_jobs().unwrap().len(), 1);
    }

    #[test]
    fn fresh_store_uses_only_versioned_wal_and_rejects_future_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut work = job();
        work.auto_key = Some("delivery:fresh".into());
        store.accept_job(&mut work, None, |_| Ok(true)).unwrap();
        store.begin_dispatch(&work, false).unwrap();
        store
            .finish(
                &work.session_key(),
                work.id,
                "codex",
                &AgentOutcome::success("ok", Duration::ZERO),
            )
            .unwrap();
        let conn = Connection::open(dir.path().join("forge-bot.db")).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0))
                .unwrap(),
            4
        );
        for file in std::fs::read_dir(dir.path()).unwrap() {
            assert!(
                file.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("forge-bot.db")
            );
        }
        conn.pragma_update(None, "user_version", 999).unwrap();
        assert!(SessionStore::open(dir.path()).is_err());
    }

    #[test]
    fn interrupted_selection_publish_recovers_once_without_reverting_newer_choices() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        std::fs::create_dir(&jobs).unwrap();
        let mut older = job();
        older.mention.ascension = Some(-2);
        older.mention.model = Some("older".into());
        let mut current = job();
        current.mention.ascension = Some(1);
        current.mention.model = Some("current".into());
        let key = current.session_key();
        for job in [&older, &current] {
            std::fs::write(
                jobs.join(format!("{}.json", job.id)),
                serde_json::to_vec(job).unwrap(),
            )
            .unwrap();
        }
        let snapshot = |job: &Job| {
            serde_json::json!({
                (key.clone()): {"agent":"codex","model":job.mention.model},
                "ascensions": {(key.clone()):job.mention.ascension}
            })
            .to_string()
        };
        let staged = jobs.join(format!("{}.selection", current.id));
        std::fs::write(&staged, snapshot(&current)).unwrap();
        std::fs::write(
            dir.path().join("conversation-selections.json"),
            snapshot(&older),
        )
        .unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(staged).unwrap(), snapshot(&current));
        let mut plain = job();
        store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
        assert_eq!(plain.mention.model.as_deref(), Some("current"));
        assert_eq!(plain.mention.ascension, Some(1));
        let mut latest = job();
        latest.mention.ascension = Some(0);
        latest.mention.model = Some("latest".into());
        store.accept_job(&mut latest, None, |_| Ok(true)).unwrap();
        store.remove_job(latest.id).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut plain = job();
        store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
        assert_eq!(plain.mention.model.as_deref(), Some("latest"));
        assert_eq!(plain.mention.ascension, None);
        assert_eq!(store.workflow_ascension(&plain.message).unwrap(), Some(0));
        let mut offsets: Vec<_> = store
            .pending_jobs()
            .unwrap()
            .iter()
            .map(|job| job.mention.ascension)
            .collect();
        offsets.sort();
        assert_eq!(offsets, [Some(-2), Some(1)]);
    }

    #[test]
    fn failed_checkpoint_restores_existing_conversation_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut first = job();
        first.mention.model = Some("original".into());
        first.mention.ascension = Some(1);
        first.mention.effort = Some("high".into());
        store.select_conversation(&mut first, |_| Ok(true)).unwrap();
        let expected = store.conversation_selection(&first.message, None).unwrap();
        let mut rejected = job();
        rejected.mention.ascension = Some(-2);
        rejected.auto_key = Some("ci:a/b:88:2".into());
        rejected.mention.agent = Some("custom".into());
        store.db.block_inserts("auto_triggers");
        let result = store.accept_job(&mut rejected, None, |_| Ok(true));
        assert!(result.is_err());
        let reopened = SessionStore::open(dir.path()).unwrap();
        for store in [&store, &reopened] {
            assert_eq!(
                store.conversation_selection(&first.message, None).as_ref(),
                Some(&expected)
            );
            let mut follow_up = job();
            store
                .select_conversation(&mut follow_up, |_| Ok(true))
                .unwrap();
            assert_eq!(follow_up.mention.ascension, Some(1));
            assert!(store.pending_jobs().unwrap().is_empty());
        }
    }

    #[test]
    fn failed_job_write_preserves_the_previous_selection() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut first = job();
        first.mention.model = Some("original".into());
        store.select_conversation(&mut first, |_| Ok(true)).unwrap();
        store.db.block_inserts("jobs");
        let mut rejected = job();
        rejected.mention.model = Some("rejected".into());
        assert!(store.accept_job(&mut rejected, None, |_| Ok(true)).is_err());
        let reopened = SessionStore::open(dir.path()).unwrap();
        for store in [&store, &reopened] {
            let mut next = job();
            store.select_conversation(&mut next, |_| Ok(true)).unwrap();
            assert_eq!(next.mention.model.as_deref(), Some("original"));
            assert!(store.pending_jobs().unwrap().is_empty());
        }
    }

    #[test]
    fn qualified_link_uses_the_issue_repository_spelling() {
        let mut issue = job();
        issue.message.repository = "Org/My-Repo".into();
        let mut pr = issue.clone();
        pr.message.is_pull_request = true;
        pr.message.number = Some(3);
        for body in ["FIXES Org/My-Repo#2", "fixes org/my-repo#2"] {
            pr.message.linked_issue = crate::forge::linked_issue_ref(body);
            assert_eq!(issue.session_key(), pr.session_key());
            assert_eq!(
                issue.message.conversation_key(),
                pr.message.conversation_key()
            );
        }
    }

    #[test]
    fn initial_agent_is_reused_when_defaults_change() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut initial = job();
        store
            .select_conversation(&mut initial, |_| Ok(true))
            .unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut later = job();
        later.agent = "claude".into();
        store.select_conversation(&mut later, |_| Ok(true)).unwrap();
        assert_eq!(later.agent, initial.agent);
        assert_eq!(later.mention.model, None);
        assert_eq!(later.mention.effort, None);
    }

    #[test]
    fn conversation_choices_survive_restart_and_linked_prs_without_leaking() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut original = job();
        original.user_id = Some("bot".into());
        original.mention.agent = Some("codex".into());
        original.mention.model = Some("gpt-6-astra".into());
        original.mention.effort = Some("high".into());
        store
            .select_conversation(&mut original, |_| Ok(true))
            .unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut follow_up = job();
        follow_up.user_id = Some("bot".into());
        follow_up.agent = "pi-rpc".into();
        follow_up.message.is_pull_request = true;
        follow_up.message.number = Some(3);
        follow_up.message.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 2,
        });
        let fresh = follow_up.clone();
        store
            .select_conversation(&mut follow_up, |_| Ok(true))
            .unwrap();
        assert_eq!(follow_up.agent, "codex");
        assert_eq!(follow_up.mention.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(follow_up.mention.effort.as_deref(), Some("high"));
        // Recovery retains the accepted snapshot even after another selection.
        store.save_job(&follow_up).unwrap();
        let mut changed = fresh.clone();
        changed.mention.agent = Some("claude".into());
        store
            .select_conversation(&mut changed, |_| Ok(true))
            .unwrap();
        assert_eq!(changed.mention.model, None);
        assert_eq!(changed.mention.effort, None);
        let recovered = store.pending_jobs().unwrap();
        assert_eq!(recovered[0].agent, "codex");
        assert_eq!(recovered[0].mention.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(recovered[0].mention.effort.as_deref(), Some("high"));
        let mut issue = job();
        issue.user_id = Some("bot".into());
        store.select_conversation(&mut issue, |_| Ok(true)).unwrap();
        assert_eq!(issue.agent, "claude", "PR updates the shared issue choice");

        for variant in 0..5 {
            let mut other = fresh.clone();
            match variant {
                0 => other.user_id = Some("reviewer".into()),
                1 => other.message.repository = "other/repo".into(),
                2 => other.message.forge = ForgeKind::GitHub,
                3 => other.message.linked_issue = None,
                _ => other.message.linked_issue.as_mut().unwrap().number = 9,
            }
            store.select_conversation(&mut other, |_| Ok(true)).unwrap();
            assert_eq!(other.agent, "pi-rpc", "variant {variant}");
            assert_eq!(other.mention.model, None);
            assert_eq!(other.mention.effort, None);
        }
        let mut cross_repo = fresh;
        cross_repo.message.repository = "other/repo".into();
        cross_repo.message.linked_issue.as_mut().unwrap().repository = Some("a/b".into());
        store
            .select_conversation(&mut cross_repo, |_| Ok(true))
            .unwrap();
        assert_eq!(cross_repo.agent, "claude");
    }

    #[test]
    fn conversation_choice_updates_are_explicit_and_transactional() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut original = job();
        original.mention.model = Some("model-one".into());
        original.mention.effort = Some("xhigh".into());
        store
            .select_conversation(&mut original, |_| Ok(true))
            .unwrap();
        let mut same = job();
        same.mention.agent = Some("codex".into());
        store.select_conversation(&mut same, |_| Ok(true)).unwrap();
        assert_eq!(same.mention.model.as_deref(), Some("model-one"));
        assert_eq!(same.mention.effort.as_deref(), Some("xhigh"));
        let mut change_model = job();
        change_model.agent = "pi-rpc".into();
        change_model.mention.model = Some("model-two".into());
        store
            .select_conversation(&mut change_model, |_| Ok(true))
            .unwrap();
        assert_eq!(change_model.agent, "codex");
        assert_eq!(change_model.mention.model.as_deref(), Some("model-two"));
        assert_eq!(change_model.mention.effort.as_deref(), Some("xhigh"));

        let mut change_effort = job();
        change_effort.mention.effort = Some("medium".into());
        store
            .select_conversation(&mut change_effort, |_| Ok(true))
            .unwrap();
        assert_eq!(change_effort.mention.model.as_deref(), Some("model-two"));

        let mut invalid = job();
        invalid.mention.agent = Some("typo".into());
        assert!(
            store
                .select_conversation(&mut invalid, |name| Err(
                    crate::error::BotError::UnknownAgent(name.into())
                ))
                .is_err()
        );
        // Failed disk writes must leave the remembered preference untouched.
        store.db.block_inserts("conversation_selections");
        let mut failed_update = job();
        failed_update.mention.effort = Some("low".into());
        assert!(
            store
                .select_conversation(&mut failed_update, |_| Ok(true))
                .is_err()
        );
        store.db.unblock_inserts();
        let reopened = SessionStore::open(dir.path()).unwrap();
        for store in [&store, &reopened] {
            let mut plain = job();
            plain.agent = "pi-rpc".into();
            store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
            assert_eq!(plain.agent, "codex");
            assert_eq!(plain.mention.model.as_deref(), Some("model-two"));
            assert_eq!(plain.mention.effort.as_deref(), Some("medium"));
        }
    }

    #[test]
    fn legacy_selection_recovers_effort_from_the_latest_run_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut original = job();
        original.mention.model = Some("gpt-6-astra".into());
        store.begin(&original).unwrap();
        let mut outcome = AgentOutcome::success("done", Duration::ZERO);
        outcome.effort = Some("xhigh".into());
        store
            .finish(&original.session_key(), original.id, "codex", &outcome)
            .unwrap();
        // Old selections saved before effort inheritance have no effort and no
        // `effort_checked` marker.
        let key = SessionStore::selection_key(&original.message, None);
        let selections = BTreeMap::from([(
            key,
            ConversationSelection {
                agent: "codex".into(),
                model: Some("gpt-6-astra".into()),
                effort: None,
                recovered_effort: None,
                effort_checked: false,
                pending_pi_efforts: vec![],
            },
        )]);
        for (key, choice) in selections {
            store
                .db
                .write(|db| save_selection(db, &key, &choice))
                .unwrap();
        }
        drop(store);

        let store = SessionStore::open(dir.path()).unwrap();
        let mut follow_up = job();
        follow_up.agent = "pi-rpc".into();
        store
            .select_conversation(&mut follow_up, |_| Ok(true))
            .unwrap();
        assert_eq!(follow_up.agent, "codex");
        assert_eq!(follow_up.mention.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(follow_up.mention.effort, None);
        assert_eq!(
            store
                .conversation_selection(&follow_up.message, None)
                .unwrap()
                .recovered_effort
                .as_deref(),
            Some("xhigh")
        );

        // The recovered effort is persisted with the conversation.
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut later = job();
        later.agent = "claude".into();
        store.select_conversation(&mut later, |_| Ok(true)).unwrap();
        assert_eq!(
            store
                .conversation_selection(&later.message, None)
                .unwrap()
                .recovered_effort
                .as_deref(),
            Some("xhigh")
        );
    }

    #[test]
    fn new_selection_does_not_recover_effort_from_a_later_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut original = job();
        original.mention.agent = Some("codex".into());
        original.mention.model = Some("gpt-6-astra".into());
        store
            .select_conversation(&mut original, |_| Ok(true))
            .unwrap();
        assert_eq!(original.mention.effort, None);

        store.begin(&original).unwrap();
        let mut outcome = AgentOutcome::success("done", Duration::ZERO);
        outcome.effort = Some("xhigh".into());
        store
            .finish(&original.session_key(), original.id, "codex", &outcome)
            .unwrap();

        let mut follow_up = job();
        store
            .select_conversation(&mut follow_up, |_| Ok(true))
            .unwrap();
        assert_eq!(follow_up.mention.effort, None);
        assert_eq!(
            store
                .conversation_selection(&follow_up.message, None)
                .unwrap()
                .recovered_effort,
            None
        );
    }

    #[test]
    fn legacy_effort_is_not_recovered_from_another_agent_or_after_it_was_checked() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let original = job();
        store.begin(&original).unwrap();
        let mut outcome = AgentOutcome::success("done", Duration::ZERO);
        outcome.effort = Some("xhigh".into());
        store
            .finish(&original.session_key(), original.id, "codex", &outcome)
            .unwrap();

        let key = SessionStore::selection_key(&original.message, None);
        // Seed an unchecked Pi selection alongside the matching Codex run. The
        // migration must not borrow Codex's effort for the Pi conversation.
        let selections = BTreeMap::from([(
            key.clone(),
            ConversationSelection {
                agent: "pi-rpc".into(),
                model: None,
                effort: None,
                recovered_effort: None,
                effort_checked: false,
                pending_pi_efforts: vec![],
            },
        )]);
        for (key, choice) in selections {
            store
                .db
                .write(|db| save_selection(db, &key, &choice))
                .unwrap();
        }
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut other_agent = job();
        other_agent.agent = "pi-rpc".into();
        store
            .select_conversation(&mut other_agent, |_| Ok(true))
            .unwrap();
        assert_eq!(other_agent.agent, "pi-rpc");
        assert_eq!(other_agent.mention.effort, None);
        assert_eq!(
            store
                .conversation_selection(&other_agent.message, None)
                .unwrap()
                .recovered_effort,
            None
        );

        // Once resolved, a missing effort stays missing so a later admin
        // default is not frozen behind historical run history.
        let selections = BTreeMap::from([(
            key,
            ConversationSelection {
                agent: "codex".into(),
                model: None,
                effort: None,
                recovered_effort: None,
                effort_checked: true,
                pending_pi_efforts: vec![],
            },
        )]);
        for (key, choice) in selections {
            store
                .db
                .write(|db| save_selection(db, &key, &choice))
                .unwrap();
        }
        // Reopen so the checked Codex fixture is actually read instead of the
        // in-memory Pi selection written above.
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut checked = job();
        checked.agent = "pi-rpc".into();
        store
            .select_conversation(&mut checked, |_| Ok(true))
            .unwrap();
        assert_eq!(checked.agent, "codex");
        assert_eq!(checked.mention.effort, None);
        assert_eq!(
            store
                .conversation_selection(&checked.message, None)
                .unwrap()
                .recovered_effort,
            None
        );
    }

    #[test]
    fn archived_pi_setup_failure_cannot_supply_a_future_effort() {
        for keep_pending in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionStore::open(dir.path()).unwrap();
            let admit = |level: &str| {
                let mut work = job();
                work.agent = "pi-rpc".into();
                work.mention.effort = Some(level.into());
                store.accept_job(&mut work, None, |_| Ok(true)).unwrap();
                work
            };
            let confirmed = admit("low");
            store.finish_pi_effort(&confirmed, true).unwrap();
            store.remove_job(confirmed.id).unwrap();
            let other = keep_pending.then(|| admit("medium"));
            let rejected = admit("high");
            store.begin_dispatch(&rejected, false).unwrap();
            store.db.block_inserts("conversation_selections");
            let failure = AgentOutcome::failure("setup failed", Duration::ZERO);
            assert!(
                store
                    .finish(&rejected.session_key(), rejected.id, "pi-rpc", &failure)
                    .is_err()
            );
            store.archive_delivery(&rejected).unwrap();
            let inherited = |store: &SessionStore| {
                let mut plain = job();
                store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
                plain.mention.effort
            };
            let expected = Some(if keep_pending { "medium" } else { "low" });
            assert_eq!(inherited(&store).as_deref(), expected);
            store.db.unblock_inserts();
            drop(store);
            let reopened = SessionStore::open(dir.path()).unwrap();
            assert_eq!(
                reopened
                    .pending_jobs()
                    .unwrap()
                    .iter()
                    .map(|j| j.id)
                    .collect::<Vec<_>>(),
                other.iter().map(|j| j.id).collect::<Vec<_>>()
            );
            assert_eq!(inherited(&reopened).as_deref(), expected);
            if let Some(other) = other {
                reopened.finish_pi_effort(&other, false).unwrap();
                assert_eq!(inherited(&reopened).as_deref(), Some("low"));
            }
        }
    }

    #[test]
    fn queued_pi_efforts_preserve_admission_order_and_the_last_confirmed_choice() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let select = |store: &SessionStore, level: Option<&str>| {
            let mut request = job();
            request.agent = "pi-rpc".into();
            request.mention.effort = level.map(str::to_owned);
            store
                .select_conversation(&mut request, |_| Ok(true))
                .unwrap();
            request
        };
        let first = select(&store, Some("max"));
        let second = select(&store, Some("persistent"));
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        store.finish_pi_effort(&first, true).unwrap();
        let queued = select(&store, None);
        store.finish_pi_effort(&second, false).unwrap();
        assert_eq!(queued.mention.effort.as_deref(), Some("persistent"));
        assert_eq!(select(&store, None).mention.effort.as_deref(), Some("max"));

        // Navigator reports on separate child issues may settle out of order.
        let older = select(&store, Some("high"));
        let cancelled = select(&store, Some("persistent"));
        let newer = select(&store, Some("medium"));
        store.finish_pi_effort(&cancelled, false).unwrap();
        assert_eq!(
            select(&store, None).mention.effort.as_deref(),
            Some("medium")
        );
        store.finish_pi_effort(&newer, true).unwrap();
        store.finish_pi_effort(&older, true).unwrap();
        assert_eq!(
            select(&store, None).mention.effort.as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn extended_efforts_are_inherited_for_codex_but_not_claude() {
        for agent in ["codex", "claude"] {
            let dir = tempfile::tempdir().unwrap();
            let store = SessionStore::open(dir.path()).unwrap();
            for level in ["max", "ultra", "persistent"] {
                let mut explicit = job();
                let body =
                    format!("@agent --agent={agent} --model=gpt-6.3-astra --effort={level} do it");
                explicit.mention = crate::mention::extract_mention(&body, "@agent").unwrap();
                assert_eq!(explicit.mention.message, "do it");
                store
                    .select_conversation(&mut explicit, |_| Ok(true))
                    .unwrap();
                assert_eq!(explicit.mention.effort.as_deref(), Some(level));

                let mut follow_up = job();
                store
                    .select_conversation(&mut follow_up, |_| Ok(true))
                    .unwrap();
                assert_eq!(follow_up.agent, agent);
                assert_eq!(
                    follow_up.mention.effort.as_deref(),
                    (agent == "codex").then_some(level)
                );
            }
        }
    }

    #[test]
    fn unsupported_effort_is_kept_only_for_the_request_that_selected_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut explicit = job();
        explicit.mention.effort = Some("high".into());
        store
            .select_conversation(&mut explicit, |_| Ok(false))
            .unwrap();
        assert_eq!(explicit.mention.effort.as_deref(), Some("high"));
        let mut plain = job();
        store
            .select_conversation(&mut plain, |_| Ok(false))
            .unwrap();
        assert_eq!(plain.mention.effort, None);
    }

    #[test]
    fn concurrent_workers_preserve_waits_and_completed_jobs_do_not_replay() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut wait = job();
        wait.after = Some(1);
        store.save_job(&wait).unwrap();
        let workers: Vec<_> = (0..8)
            .map(|_| SessionStore::open(dir.path()).unwrap())
            .collect();
        std::thread::scope(|scope| {
            for (i, worker) in workers.into_iter().enumerate() {
                scope.spawn(move || {
                    let mut work = job();
                    work.message.number = Some(100 + i as u64);
                    worker.save_job(&work).unwrap();
                    worker.begin(&work).unwrap();
                    assert!(
                        worker
                            .complete_pending_jobs()
                            .unwrap()
                            .iter()
                            .any(|j| j.after == Some(1))
                    );
                    worker
                        .finish(
                            &work.session_key(),
                            work.id,
                            "codex",
                            &AgentOutcome::success("done", Duration::ZERO),
                        )
                        .unwrap();
                });
            }
        });
        let store = SessionStore::open(dir.path()).unwrap();
        assert_eq!(store.list().len(), 8);
        let pending = store.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, wait.id);
        assert_eq!(pending[0].after, Some(1));
    }

    #[test]
    fn pending_jobs_preserve_settings_adapter_and_accept_older_records() {
        let mut pending = job();
        pending.model_agent = Some("primary".into());
        pending.after = Some(17);
        let mut value = serde_json::to_value(&pending).unwrap();
        let restored: Job = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(restored.model_agent.as_deref(), Some("primary"));
        assert_eq!(restored.after, Some(17));
        value.as_object_mut().unwrap().remove("after");
        value.as_object_mut().unwrap().remove("model_agent");
        value["mention"]
            .as_object_mut()
            .unwrap()
            .remove("ascension");
        let legacy: Job = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.mention.ascension, None);
        assert_eq!(legacy.after, None);
        assert_eq!(legacy.model_agent, None);
        assert!(legacy.navigator.is_none());
    }

    #[test]
    fn linked_keys_keep_unlinked_prs_and_other_users_separate() {
        let issue = job();
        let mut pr = issue.clone();
        pr.message.is_pull_request = true;
        assert_ne!(issue.session_key(), pr.session_key());
        pr.message.number = Some(4);
        pr.message.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 2,
        });
        assert_eq!(issue.session_key(), pr.session_key());
        assert_eq!(
            SessionStore::key(&issue.message, Some("worker")),
            SessionStore::key(&pr.message, Some("worker"))
        );
        assert_ne!(
            SessionStore::key(&issue.message, Some("worker")),
            SessionStore::key(&pr.message, Some("reviewer"))
        );
        pr.message.forge = ForgeKind::GitLab;
        assert_ne!(issue.session_key(), pr.session_key());
        assert_eq!(
            pr.message.conversation_message().location.as_str(),
            "http://forge.local/a/b/-/issues/2"
        );
    }

    #[test]
    fn linked_pr_history_migrates_without_duplicates_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let issue = job();
        let mut pr = job();
        pr.message.is_pull_request = true;
        pr.message.number = Some(4);
        pr.message.location = Url::parse("http://forge.local/a/b/pulls/4#issuecomment-9").unwrap();
        store.begin(&issue).unwrap();
        let issue_review = Uuid::new_v4();
        store
            .record_follow_up(
                &issue.session_key(),
                issue.id,
                "linked review".into(),
                3,
                issue_review,
                true,
            )
            .unwrap();
        store.begin(&pr).unwrap();
        store
            .set_running_agent(
                &pr.session_key(),
                pr.id,
                "codex",
                "unlinked review".into(),
                4,
                true,
            )
            .unwrap();
        // A replay of the same job is a distinct attempt.
        store.begin(&pr).unwrap();
        // Reopening closes both active runs, as on upgrade from separate keys.
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let old = store.get(&pr.session_key()).unwrap();
        pr.message.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 2,
        });
        assert_eq!(pr.session_key(), issue.session_key());
        store.reconcile_linked_session(&pr.message, None).unwrap();
        let merged = store.get(&issue.session_key()).unwrap();
        assert_eq!(merged.runs.len(), 3);
        assert_eq!(merged.location, "http://forge.local/a/b/issues/2");
        assert_eq!(store.list().len(), 1);
        // Simulate a crash after the merged file was saved, before deletion.
        store.db.write(|db| insert_session(db, &old)).unwrap();
        store.save_job(&pr).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        assert_eq!(store.list().len(), 1);
        let runs = store.get(&issue.session_key()).unwrap().runs;
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].pr_review_job, Some(issue_review));
        assert_eq!(runs[1].pr_review_job, None);
        assert_eq!(runs[1].prompt, old.runs[0].prompt);
        assert_eq!(runs[2].job_id, pr.id);
        assert_eq!(runs[2].started_at, old.runs[1].started_at);
        assert!(
            !store
                .is_first_pr_review(&issue.session_key(), pr.id)
                .unwrap()
        );
        assert_eq!(
            store.pending_jobs().unwrap()[0].message.location,
            pr.message.location
        );
        assert_ne!(
            SessionStore::key(&pr.message, Some("other")),
            pr.session_key()
        );
        pr.message.linked_issue.as_mut().unwrap().repository = Some("other/repo".into());
        assert_eq!(pr.session_key(), "forgejo:other/repo:issue:2");
    }

    #[test]
    fn keys_are_namespaced_per_user() {
        let message = job().message;
        let legacy = SessionStore::key(&message, None);
        let user = SessionStore::key(&message, Some("reviewer"));
        assert!(!legacy.starts_with("user:"));
        assert!(user.starts_with("user:reviewer:"));
        assert_ne!(legacy, user);
        // A different user is a different namespace again.
        assert_ne!(user, SessionStore::key(&message, Some("other")));
    }

    #[test]
    fn first_live_pr_review_keeps_its_own_job_id_on_replay() {
        let dir = tempfile::tempdir().unwrap();
        let issue = job();
        let key = issue.session_key();
        let review = Uuid::new_v4();
        let store = SessionStore::open(dir.path()).unwrap();
        store.begin(&issue).unwrap();
        store
            .set_running_agent(
                &key,
                issue.id,
                "codex",
                "Assess the PR diff".into(),
                5,
                false,
            )
            .unwrap();
        assert!(store.is_first_pr_review(&key, review).unwrap());
        store
            .record_follow_up(&key, issue.id, "first review".into(), 3, review, true)
            .unwrap();
        store
            .record_follow_up(
                &key,
                issue.id,
                "more feedback".into(),
                4,
                Uuid::new_v4(),
                false,
            )
            .unwrap();
        drop(store);

        let store = SessionStore::open(dir.path()).unwrap();
        assert!(store.is_first_pr_review(&key, review).unwrap());
        assert!(!store.is_first_pr_review(&key, Uuid::new_v4()).unwrap());
    }

    #[test]
    fn first_dispatched_job_keeps_the_initial_prompt_on_replay() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let worker_job = || Job {
            user_id: Some("worker".into()),
            ..job()
        };
        let setup_failure = worker_job();
        store.begin(&setup_failure).unwrap();

        let first = worker_job();
        let key = first.session_key();
        assert!(!store.begin(&first).unwrap().is_follow_up(first.id));
        store
            .set_running_agent(&key, first.id, "codex", "initial".into(), 2, false)
            .unwrap();
        drop(store);

        let store = SessionStore::open(dir.path()).unwrap();
        assert!(!store.begin(&first).unwrap().is_follow_up(first.id));
        let next = worker_job();
        assert!(store.begin(&next).unwrap().is_follow_up(next.id));
        store
            .set_running_agent(&key, next.id, "codex", "follow-up".into(), 3, false)
            .unwrap();
        assert!(store.begin(&next).unwrap().is_follow_up(next.id));

        let mut reviewer = worker_job();
        reviewer.user_id = Some("reviewer".into());
        assert!(!store.begin(&reviewer).unwrap().is_follow_up(reviewer.id));
        let mut unrelated = worker_job();
        unrelated.message.number = Some(3);
        assert!(!store.begin(&unrelated).unwrap().is_follow_up(unrelated.id));
    }

    #[test]
    fn records_run_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();

        let session = store.begin(&job).unwrap();
        assert_eq!(session.runs.len(), 1);
        assert_eq!(session.runs[0].success, None);

        let mut outcome = AgentOutcome::success("done", Duration::from_millis(5));
        outcome.model = Some("test/example".into());
        outcome.context_usage = Some(ContextUsage {
            used: 1005,
            capacity: 4000,
        });
        outcome.effort = Some("high".into());
        outcome.usage = Some(TokenUsage {
            prompt_tokens: 1_000,
            cached_tokens: 750,
        });
        store.finish(&key, job.id, "pi", &outcome).unwrap();

        let stored = store.get(&key).unwrap();
        assert_eq!(stored.runs[0].success, Some(true));
        assert_eq!(stored.runs[0].agent, "pi");
        assert_eq!(stored.runs[0].summary.as_deref(), Some("done"));
        assert_eq!(stored.runs[0].model.as_deref(), Some("test/example"));
        assert_eq!(stored.runs[0].effort, outcome.effort);
        assert_eq!(stored.runs[0].cache, outcome.usage);
        let reopened = SessionStore::open(dir.path()).unwrap();
        assert_eq!(reopened.get(&key).unwrap().runs[0].model, outcome.model);
        assert_eq!(reopened.get(&key).unwrap().runs[0].effort, outcome.effort);
        assert_eq!(reopened.get(&key).unwrap().runs[0].cache, outcome.usage);
        let mut legacy = serde_json::to_value(&stored.runs[0]).unwrap();
        assert_eq!(
            reopened.get(&key).unwrap().runs[0].context_usage,
            outcome.context_usage
        );
        legacy.as_object_mut().unwrap().remove("context_usage");
        legacy.as_object_mut().unwrap().remove("effort");
        legacy.as_object_mut().unwrap().remove("prompt");
        let legacy = serde_json::from_value::<RunRecord>(legacy).unwrap();
        assert_eq!(legacy.prompt, None);
        assert_eq!(legacy.preset_tokens, None);
        assert_eq!(legacy.pr_review_job, None);
        assert!(legacy.follow_up_prompts.is_empty());
        assert_eq!(legacy.effort, None);
        assert_eq!(legacy.context_usage, None);
        assert_eq!(legacy.context_compressions, None);
    }

    #[test]
    fn reopening_interrupts_a_run_left_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let key = {
            let store = SessionStore::open(dir.path()).unwrap();
            let job = job();
            store.begin(&job).unwrap();
            job.session_key()
        };

        // A restart reopens the store. The run could not have survived it, so
        // the status page must no longer report it as running (issue #110).
        let store = SessionStore::open(dir.path()).unwrap();
        let session = store.get(&key).unwrap();
        assert!(!session.is_running());
        let run = &session.runs[0];
        assert!(run.finished_at.is_some());
        assert_eq!(run.success, Some(false));
        assert!(run.summary.as_deref().unwrap().contains("interrupted"));
    }

    #[test]
    fn finish_closes_the_newest_record_for_a_replayed_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();

        // A job replayed before the first record finished must not leave the
        // second record open when `finish` runs.
        store.begin(&job).unwrap();
        store.begin(&job).unwrap();
        let outcome = AgentOutcome::success("done", Duration::from_millis(5));
        store.finish(&key, job.id, "pi", &outcome).unwrap();

        let session = store.get(&key).unwrap();
        assert_eq!(session.runs.len(), 2);
        assert!(!session.is_running());
        assert!(session.runs.iter().all(|run| run.finished_at.is_some()));
        assert_eq!(session.runs[1].success, Some(true));
        assert_eq!(session.runs[1].agent, "pi");
    }

    #[test]
    fn reloads_sessions_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SessionStore::open(dir.path()).unwrap();
            store.begin(&job()).unwrap();
        }
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(
            store
                .get(&SessionStore::key(&job().message, None))
                .is_some()
        );
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn migrates_legacy_history_without_overwriting_a_colliding_repository() {
        let dir = tempfile::tempdir().unwrap();
        let mut original = job();
        original.message.repository = "org/core.api".into();
        let mut other = job();
        other.message.repository = "org/core_api".into();
        let source = tempfile::tempdir().unwrap();
        let session = SessionStore::open(source.path())
            .unwrap()
            .begin(&original)
            .unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let legacy = sessions.join("forgejo_org_core_api_issue_2.json");
        std::fs::write(&legacy, serde_json::to_vec(&session).unwrap()).unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(legacy.exists());
        store.begin(&other).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        for job in [original, other] {
            assert_eq!(
                store.get(&job.session_key()).unwrap().runs[0].job_id,
                job.id
            );
        }
    }

    #[test]
    fn persists_and_removes_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        store.save_job(&job).unwrap();
        let pending = store.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        store.remove_job(job.id).unwrap();
        assert!(store.pending_jobs().unwrap().is_empty());
    }

    #[test]
    fn persists_the_user_id_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut scoped = job();
        scoped.user_id = Some("reviewer".into());
        store.save_job(&scoped).unwrap();
        let pending = store.pending_jobs().unwrap();
        assert_eq!(pending[0].user_id.as_deref(), Some("reviewer"));
        assert!(pending[0].session_key().starts_with("user:reviewer:"));

        // A legacy job round-trips as the legacy target.
        let legacy = job();
        store.save_job(&legacy).unwrap();
        let pending = store.pending_jobs().unwrap();
        assert!(
            pending
                .iter()
                .any(|job| job.id == legacy.id && job.user_id.is_none())
        );
    }

    /// Age a stored session so the eviction test does not have to wait.
    fn age_session(store: &SessionStore, key: &str, age: chrono::Duration) {
        store
            .db
            .write(|db| {
                Ok(db.execute(
                    "UPDATE sessions SET updated_at=?1 WHERE key=?2",
                    [&timestamp(Utc::now() - age), key],
                )?)
            })
            .unwrap();
    }

    #[test]
    fn evicts_idle_sessions_past_retention() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();
        store.begin(&job).unwrap();
        let outcome = AgentOutcome::success("done", Duration::from_millis(5));
        store.finish(&key, job.id, "pi", &outcome).unwrap();
        age_session(&store, &key, chrono::Duration::days(8));

        let removed = store
            .evict_stale(Duration::from_secs(7 * 24 * 60 * 60))
            .unwrap();
        assert_eq!(removed, 1);
        assert!(store.get(&key).is_none());
        let reopened = SessionStore::open(dir.path()).unwrap();
        assert!(reopened.get(&key).is_none());
        assert_eq!(
            reopened
                .db
                .read(
                    |db| Ok(db.query_row("SELECT count(*) FROM runs", [], |row| row
                        .get::<_, usize>(0))?)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn keeps_a_session_with_a_pending_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();
        store.begin(&job).unwrap();
        let outcome = AgentOutcome::success("done", Duration::from_millis(5));
        store.finish(&key, job.id, "pi", &outcome).unwrap();
        store.save_job(&job).unwrap();
        age_session(&store, &key, chrono::Duration::days(30));

        // A queued mention is about to continue the conversation, so its
        // history must survive even though it is idle right now.
        assert_eq!(store.evict_stale(Duration::from_secs(60)).unwrap(), 0);
        assert!(store.get(&key).is_some());
    }

    #[test]
    fn keeps_a_session_with_a_run_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();
        // `begin` leaves the run unfinished: the agent is still working.
        store.begin(&job).unwrap();
        age_session(&store, &key, chrono::Duration::days(30));

        assert_eq!(store.evict_stale(Duration::from_secs(60)).unwrap(), 0);
        assert!(store.get(&key).is_some());
    }

    #[test]
    fn zero_retention_disables_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let job = job();
        let key = job.session_key();
        store.begin(&job).unwrap();
        let outcome = AgentOutcome::success("done", Duration::from_millis(5));
        store.finish(&key, job.id, "pi", &outcome).unwrap();
        age_session(&store, &key, chrono::Duration::days(365));

        assert_eq!(store.evict_stale(Duration::ZERO).unwrap(), 0);
        assert!(store.get(&key).is_some());
    }
}

#[cfg(test)]
mod user_settings_tests {
    use super::*;

    fn settings(model: &str, effort: &str) -> UserAgentSettings {
        UserAgentSettings {
            model: Some(model.into()),
            effort: Some(effort.into()),
            ..Default::default()
        }
    }

    #[test]
    fn settings_persist_across_reopen_and_empty_settings_clear_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(store.user_settings("default").is_empty());

        store
            .set_user_settings("default", settings("gpt-fast", "high"))
            .unwrap();
        store
            .set_user_settings("reviewer", UserAgentSettings::default())
            .unwrap();
        drop(store);

        let reopened = SessionStore::open(dir.path()).unwrap();
        assert_eq!(
            reopened.user_settings("default"),
            settings("gpt-fast", "high")
        );
        // Empty settings were never stored, so the user keeps its configuration.
        assert!(reopened.user_settings("reviewer").is_empty());

        reopened
            .set_user_settings("default", UserAgentSettings::default())
            .unwrap();
        let reopened = SessionStore::open(dir.path()).unwrap();
        assert!(reopened.user_settings("default").is_empty());
    }

    #[test]
    fn invalid_legacy_state_rolls_back_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::write(
            path.join("agent-sessions.json"),
            r#"{"codex\u001fkey":"old"}"#,
        )
        .unwrap();
        let settings = path.join("agent-settings.json");
        std::fs::write(&settings, "not json").unwrap();
        let err = SessionStore::open(path).err().unwrap();
        assert!(
            format!("{err:#}").contains("agent-settings.json"),
            "{err:#}"
        );
        let conn = Connection::open(path.join("forge-bot.db")).unwrap();
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, usize>(0))
                .unwrap(),
            0
        );
        assert!(!conn.table_exists(None, "agent_sessions").unwrap());
        std::fs::write(&settings, r#"{"default":{"model":"legacy"}}"#).unwrap();
        let store = SessionStore::open(path).unwrap();
        assert_eq!(
            store.user_settings("default").model.as_deref(),
            Some("legacy")
        );
        assert_eq!(
            crate::agent::session::SessionStore::load(path)
                .get("codex", "key")
                .as_deref(),
            Some("old")
        );
        store
            .set_user_settings("default", UserAgentSettings::default())
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings).unwrap(),
            r#"{"default":{"model":"legacy"}}"#
        );
        assert!(
            SessionStore::open(path)
                .unwrap()
                .user_settings("default")
                .is_empty()
        );
    }

    #[test]
    fn failed_save_restores_the_previous_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        store
            .set_user_settings("default", settings("old", "low"))
            .unwrap();

        store.db.block_inserts("agent_settings");
        assert!(
            store
                .set_user_settings("default", settings("new", "high"))
                .is_err()
        );
        assert!(
            store
                .set_user_settings("fresh", settings("new", "high"))
                .is_err()
        );
        assert_eq!(store.user_settings("default"), settings("old", "low"));
        assert!(store.user_settings("fresh").is_empty());

        store.db.unblock_inserts();
        store
            .set_user_settings("default", settings("new", "high"))
            .unwrap();
        assert_eq!(store.user_settings("default"), settings("new", "high"));
    }
}
