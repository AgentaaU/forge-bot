//! On-disk session and job persistence.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent::{AgentOutcome, ContextUsage, LiveOutput, TokenUsage};
use crate::error::Result;
use crate::forge::ForgeMessage;
use crate::session::Job;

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

/// File (under the store directory) holding the operator's per-user agent
/// overrides set from `/admin`.
const USER_SETTINGS_FILE: &str = "agent-settings.json";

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

const CONVERSATION_SELECTIONS_FILE: &str = "conversation-selections.json";

/// Keep offsets in the same atomic snapshot as the per-user selections.
/// Flattening preserves the existing on-disk keys and reads older snapshots.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Selections {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ascensions: BTreeMap<String, i8>,
    #[serde(flatten)]
    users: BTreeMap<String, ConversationSelection>,
}

/// Persists sessions and pending jobs under a directory.
pub struct SessionStore {
    dir: PathBuf,
    sessions: Mutex<HashMap<String, Session>>,
    live_output: Mutex<HashMap<Uuid, LiveOutput>>,
    user_settings: Mutex<BTreeMap<String, StoredUserSettings>>,
    repository_settings: Mutex<BTreeMap<String, UserAgentSettings>>,
    conversation_selections: Mutex<Selections>,
}

/// Read the saved overrides. A missing file means none; an unreadable one is
/// logged and ignored so a bad file cannot stop the bot from starting.
fn load_user_settings<T: serde::de::DeserializeOwned>(path: &Path) -> BTreeMap<String, T> {
    match std::fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|error| {
            tracing::warn!(file = %path.display(), %error, "ignoring unreadable agent settings");
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(),
    }
}

/// Retain the legacy marker until the scheduler takes ownership of the job.
#[derive(Deserialize)]
pub(super) struct RecoveredJob {
    #[serde(flatten)]
    pub job: Job,
    pub load_recheck: Option<serde::de::IgnoredAny>,
}

enum JobRead {
    BestEffort,
    Complete,
}

impl SessionStore {
    /// Open (creating if needed) a store and load persisted sessions.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(dir.join("sessions"))?;
        std::fs::create_dir_all(dir.join("jobs"))?;

        let mut sessions = HashMap::new();
        for entry in std::fs::read_dir(dir.join("sessions"))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read_to_string(&path)
                .map_err(crate::error::BotError::from)
                .and_then(|raw| serde_json::from_str::<Session>(&raw).map_err(Into::into))
            {
                Ok(session) => {
                    let canonical = path.with_file_name(format!("{}.json", file_key(&session.key)));
                    if path != canonical {
                        std::fs::rename(&path, canonical)?;
                    }
                    sessions.insert(session.key.clone(), session);
                }
                Err(error) => {
                    tracing::warn!(file = %path.display(), %error, "skipping unreadable session");
                }
            }
        }

        let user_settings = load_user_settings(&dir.join(USER_SETTINGS_FILE));
        let repository_settings = load_user_settings(&dir.join("repository-agent-settings.json"));
        let selection_path = dir.join(CONVERSATION_SELECTIONS_FILE);
        // A selection write is serialized until rename consumes its staged
        // file. Only an interrupted transaction has both files on restart.
        // Ordinary queued jobs may have older choices and must never restore them.
        for entry in std::fs::read_dir(dir.join("jobs"))? {
            let staged = entry?.path();
            if staged.extension().and_then(|ext| ext.to_str()) != Some("selection") {
                continue;
            }
            if staged.with_extension("json").try_exists()? {
                std::fs::rename(staged, &selection_path)?;
            } else {
                std::fs::remove_file(staged)?;
            }
        }
        let conversation_selections = match std::fs::read(&selection_path) {
            Ok(raw) => serde_json::from_slice(&raw)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Selections::default(),
            Err(error) => return Err(error.into()),
        };
        let store = Self {
            dir,
            sessions: Mutex::new(sessions),
            live_output: Mutex::new(HashMap::new()),
            user_settings: Mutex::new(user_settings),
            repository_settings: Mutex::new(repository_settings),
            conversation_selections: Mutex::new(conversation_selections),
        };
        // A run can only be executing in the process that started it, so any
        // run persisted without an end time when the store opens is stale.
        // Close it now so the status page does not report a phantom running
        // thread after a restart (issue #110).
        store.interrupt_stale_runs();
        for job in store.pending_jobs()? {
            store.reconcile_linked_session(&job.message, job.user_id.as_deref())?;
        }
        Ok(store)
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

    /// Fold old PR run history into its issue when an event supplies the link.
    /// Old session files do not contain that link, so migration is lazy. Write
    /// the merged history before deleting the old file and deduplicate job IDs
    /// so a restart between those writes is safe.
    pub fn reconcile_linked_session(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
    ) -> Result<()> {
        let old_key = Self::object_key(message, user_id);
        let key = Self::key(message, user_id);
        if old_key == key {
            return Ok(());
        }
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        let Some(old) = sessions.get(&old_key) else {
            return Ok(());
        };
        // A PR newly linked while executing must finish under its original key.
        // The next event can migrate it after that run settles.
        if old.is_running() {
            return Ok(());
        }
        let mut merged = sessions.get(&key).cloned().unwrap_or_else(|| {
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
        let mut ids: HashSet<_> = merged.runs.iter().map(|run| run.job_id).collect();
        merged.runs.extend(
            old.runs
                .iter()
                .filter(|run| ids.insert(run.job_id))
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
        self.persist_locked(&merged)?;
        sessions.insert(key, merged);
        std::fs::remove_file(
            self.dir
                .join("sessions")
                .join(format!("{}.json", file_key(&old_key))),
        )?;
        sessions.remove(&old_key);
        Ok(())
    }

    pub(super) fn workflow_ascension(&self, message: &ForgeMessage) -> Option<i8> {
        self.conversation_selections
            .lock()
            .expect("selection mutex poisoned")
            .ascensions
            .get(&Self::key(message, None))
            .copied()
    }

    /// Navigator creates fresh conversations without a worker mention.
    pub(super) fn inherit_ascension(&self, job: &Job) -> Result<()> {
        let Some(offset) = job.mention.ascension else {
            return Ok(());
        };
        let mut selections = self
            .conversation_selections
            .lock()
            .expect("selection mutex poisoned");
        let mut next = selections.clone();
        next.ascensions
            .insert(Self::key(&job.message, None), offset);
        self.save_selections(&mut selections, next)
    }

    pub(super) fn finish_pi_effort(&self, job: &Job, confirmed: bool) -> Result<()> {
        // Navigator admits a parent sequence, then runs each research step
        // under a new job ID on a separate child issue.
        let (message, id) = job
            .navigator
            .as_ref()
            .map_or((&job.message, job.id), |nav| (&nav.parent, nav.id));
        let key = Self::selection_key(message, job.user_id.as_deref());
        let mut selections = self
            .conversation_selections
            .lock()
            .expect("selection mutex poisoned");
        let Some(index) = selections.users.get(&key).and_then(|selection| {
            selection
                .pending_pi_efforts
                .iter()
                .position(|p| p.job_id == id)
        }) else {
            return Ok(());
        };
        let mut next = selections.clone();
        let selection = next.users.get_mut(&key).unwrap();
        // Navigator children can finish out of order. Confirmation supersedes
        // only earlier choices; rejection retires just this request.
        let pending = selection.pending_pi_efforts.remove(index);
        if confirmed {
            selection.pending_pi_efforts.drain(..index);
            selection.effort = Some(pending.level);
            selection.recovered_effort = None;
        }
        self.save_selections(&mut selections, next)
    }

    fn save_selections(&self, selections: &mut Selections, next: Selections) -> Result<()> {
        let path = self.dir.join(CONVERSATION_SELECTIONS_FILE);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
        std::fs::rename(tmp, path)?;
        *selections = next;
        Ok(())
    }

    pub fn conversation_selection(
        &self,
        message: &ForgeMessage,
        user_id: Option<&str>,
    ) -> Option<ConversationSelection> {
        self.conversation_selections
            .lock()
            .expect("selection mutex poisoned")
            .users
            .get(&Self::selection_key(message, user_id))
            .cloned()
    }

    /// Effort recorded by the newest run of `agent` in this conversation.
    ///
    /// Used only to migrate a conversation whose saved selection predates
    /// effort inheritance. Runs from another adapter are ignored so switching
    /// adapters still clears the old adapter's effort.
    fn last_run_effort(&self, key: &str, agent: &str) -> Option<String> {
        self.sessions
            .lock()
            .expect("session mutex poisoned")
            .get(key)?
            .runs
            .iter()
            .rev()
            .find(|run| run.agent == agent)?
            .effort
            .clone()
    }

    /// Apply the last explicit choice and save any new one before enqueueing.
    /// The job receives a snapshot, so queued/recovered work cannot accidentally
    /// pick up a later mention's settings.
    pub fn select_conversation(
        &self,
        job: &mut Job,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        self.resolve_selection(job, agent_supports_effort, false, |_| Ok(()))
    }

    pub(crate) fn accept_job(
        &self,
        job: &mut Job,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
        checkpoint: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        self.resolve_selection(job, agent_supports_effort, true, checkpoint)
    }

    fn resolve_selection(
        &self,
        job: &mut Job,
        agent_supports_effort: impl FnOnce(&str) -> Result<bool>,
        persist_job: bool,
        checkpoint: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let key = Self::selection_key(&job.message, job.user_id.as_deref());
        let mut selections = self
            .conversation_selections
            .lock()
            .expect("selection mutex poisoned");
        let previous = selections.users.get(&key);
        let workflow = Self::key(&job.message, None);
        let offset = selections.ascensions.get(&workflow).copied();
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
        } else {
            previous_for_agent
                .and_then(|selection| selection.recovered_effort.clone())
                .or_else(|| {
                    legacy_selection
                        .then(|| self.last_run_effort(&key, &agent))
                        .flatten()
                })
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

        let path = self.dir.join(CONVERSATION_SELECTIONS_FILE);
        let staged = self.dir.join("jobs").join(format!("{}.selection", job.id));
        let auto_key = job.auto_key.as_deref().filter(|_| persist_job);
        let mut rollback = None;
        let next = if previous != Some(&selection) || offset != selected_offset {
            // Prepare the previous snapshot before admission. A failed event
            // checkpoint may mean there is no space left to write one.
            if auto_key.is_some() && path.try_exists()? {
                let mut backup = tempfile::NamedTempFile::new_in(&self.dir)?;
                serde_json::to_writer_pretty(backup.as_file_mut(), &*selections)?;
                rollback = Some(backup);
            }
            let mut next = selections.clone();
            next.users.insert(key, selection);
            if let Some(n) = selected_offset {
                next.ascensions.insert(workflow, n);
            } else {
                next.ascensions.remove(&workflow);
            }
            let tmp = if persist_job {
                staged.clone()
            } else {
                path.with_extension("json.tmp")
            };
            std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
            if persist_job && let Err(error) = self.save_job(job) {
                let _ = std::fs::remove_file(tmp);
                return Err(error);
            }
            if let Err(error) = std::fs::rename(tmp, &path) {
                if persist_job {
                    self.remove_job(job.id)?;
                }
                return Err(error.into());
            }
            Some(next)
        } else {
            if persist_job {
                self.save_job(job)?;
            }
            None
        };

        // Hold the selection lock through admission so no later mention can
        // observe a rejected choice. Restore the disk snapshot on failure.
        if let Some(key) = auto_key
            && let Err(error) = checkpoint(key)
        {
            if next.is_some() {
                // Re-arm crash recovery before restoring the old selection.
                // Until job removal, a restart must still recover both files.
                if let Some(backup) = rollback {
                    std::fs::hard_link(&path, &staged)?;
                    backup.persist(&path).map_err(|error| error.error)?;
                } else {
                    std::fs::rename(&path, &staged)?;
                }
            }
            self.remove_job(job.id)?;
            if next.is_some() {
                let _ = std::fs::remove_file(staged);
            }
            return Err(error);
        }
        if let Some(next) = next {
            *selections = next;
        }
        Ok(())
    }

    /// Start (or continue) a session for a job.
    pub fn begin(&self, job: &Job) -> Result<Session> {
        self.reconcile_linked_session(&job.message, job.user_id.as_deref())?;
        let canonical = job.message.conversation_message();
        let key = job.session_key();
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");

        let session = sessions.entry(key.clone()).or_insert_with(|| Session {
            key: key.clone(),
            repository: canonical.repository.clone(),
            location: canonical.location.to_string(),
            agent: job.agent.clone(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            runs: Vec::new(),
        });

        let now = Utc::now();
        session.agent = job.agent.clone();
        session.location = canonical.location.to_string();
        session.updated_at = now;

        // A session runs at most one job at a time, so any run still marked
        // unfinished here cannot belong to a live process: the store was just
        // reopened, or a replayed job reached `begin` a second time. Close it
        // so `finish` cannot close this older record and leave the new run
        // unfinished forever (issue #110).
        for run in &mut session.runs {
            if run.finished_at.is_none() {
                run.interrupt(now);
            }
        }

        session.runs.push(RunRecord {
            job_id: job.id,
            agent: job.agent.clone(),
            message: Some(job.mention.message.clone()),
            prompt: None,
            follow_up_prompts: Vec::new(),
            preset_tokens: None,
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
        });

        self.persist_locked(session)?;
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .insert(job.id, LiveOutput::default());
        Ok(session.clone())
    }

    /// A linked issue may have used the initial prompt for assessment alone.
    /// As with the initial prompt, replay the guidance for the same job.
    pub(super) fn is_first_pr_review(&self, key: &str, job_id: Uuid) -> bool {
        self.sessions
            .lock()
            .expect("session mutex poisoned")
            .get(key)
            .and_then(|session| session.runs.iter().find_map(|run| run.pr_review_job))
            .is_none_or(|first| first == job_id)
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
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        let Some(session) = sessions.get_mut(key) else {
            return Ok(());
        };
        let Some(run) = session
            .runs
            .iter_mut()
            .rev()
            .find(|run| run.job_id == job_id && run.finished_at.is_none())
        else {
            return Ok(());
        };
        run.prompt = Some(prompt);
        run.preset_tokens = Some(preset_tokens);
        if first_pr_review {
            run.pr_review_job = Some(job_id);
        }
        run.agent = agent.to_owned();
        session.agent = agent.to_owned();
        session.updated_at = Utc::now();
        self.persist_locked(session)
    }

    /// The run may have finished while the adapter acknowledged the follow-up.
    pub(super) fn record_follow_up(
        &self,
        key: &str,
        job_id: Uuid,
        prompt: String,
        preset_tokens: u64,
        pr_review_job: Option<Uuid>,
    ) -> Result<()> {
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        let Some(session) = sessions.get_mut(key) else {
            return Ok(());
        };
        if let Some(run) = session
            .runs
            .iter_mut()
            .rev()
            .find(|run| run.job_id == job_id)
        {
            run.follow_up_prompts.push(prompt);
            run.preset_tokens = Some(preset_tokens);
            if let Some(id) = pr_review_job {
                run.pr_review_job = Some(id);
            }
            self.persist_locked(session)?;
        }
        Ok(())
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
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        let Some(session) = sessions.get_mut(key) else {
            return Ok(());
        };
        if let Some(run) = session.runs.iter_mut().rev().find(|r| r.job_id == job_id) {
            run.agent = agent.to_owned();
            run.finished_at = Some(Utc::now());
            run.success = Some(outcome.success);
            run.summary = Some(outcome.summary.clone());
            run.model = outcome.model.clone();
            run.effort = outcome.effort.clone();
            run.cache = outcome.usage;
            run.context_usage = outcome.context_usage;
            run.context_compressions = outcome.context_compressions;
        }
        session.agent = agent.to_owned();
        session.updated_at = Utc::now();
        self.persist_locked(session)?;
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .remove(&job_id);
        Ok(())
    }

    /// Fetch a stored session.
    pub fn get(&self, key: &str) -> Option<Session> {
        self.sessions
            .lock()
            .expect("session mutex poisoned")
            .get(key)
            .cloned()
    }

    pub fn live_output(&self, job_id: Uuid) -> Option<LiveOutput> {
        self.live_output
            .lock()
            .expect("live output map poisoned")
            .get(&job_id)
            .cloned()
    }

    /// All stored sessions, in no particular order. Used by the status page.
    pub fn list(&self) -> Vec<Session> {
        self.sessions
            .lock()
            .expect("session mutex poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// Evict idle sessions whose last activity is older than `retention`.
    ///
    /// The status page is rebuilt from the persisted sessions, so dropping the
    /// stale ones bounds both the memory the store holds and the size of the
    /// page. A session with a run in flight or a pending job is kept: a
    /// follow-up that is about to continue the conversation must not lose the
    /// history it resumes. Evicted sessions are removed from memory and disk so
    /// a restart does not load them again.
    ///
    /// A zero `retention` disables eviction. Returns how many sessions were
    /// evicted.
    pub fn evict_stale(&self, retention: Duration) -> Result<usize> {
        if retention.is_zero() {
            return Ok(0);
        }
        // A running job's own file is still pending until it finishes, so this
        // also protects the run in flight even if its session record was lost.
        let protected: HashSet<String> = self
            .pending_jobs()?
            .into_iter()
            .map(|job| job.session_key())
            .collect();

        let now = Utc::now();
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        let stale: Vec<String> = sessions
            .values()
            .filter(|session| {
                !session.is_running()
                    && !protected.contains(&session.key)
                    && now
                        .signed_duration_since(session.updated_at)
                        .to_std()
                        .is_ok_and(|age| age >= retention)
            })
            .map(|session| session.key.clone())
            .collect();

        for key in &stale {
            sessions.remove(key);
            let path = self
                .dir
                .join("sessions")
                .join(format!("{}.json", file_key(key)));
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(key = %key, %error, "failed to remove evicted session");
            }
        }
        Ok(stale.len())
    }

    /// Close every run left in flight by a previous process.
    ///
    /// The store is opened once when the bot starts. Any run persisted without
    /// an end time belonged to a process that is gone, so it can never
    /// complete; leaving it open would make the status page report a phantom
    /// running thread forever (issue #110).
    fn interrupt_stale_runs(&self) {
        let now = Utc::now();
        let mut sessions = self.sessions.lock().expect("session mutex poisoned");
        for session in sessions.values_mut() {
            let mut interrupted = false;
            for run in &mut session.runs {
                if run.finished_at.is_none() {
                    run.interrupt(now);
                    interrupted = true;
                }
            }
            if interrupted && let Err(error) = self.persist_locked(session) {
                tracing::warn!(key = %session.key, %error, "failed to persist interrupted run");
            }
        }
    }

    fn persist_locked(&self, session: &Session) -> Result<()> {
        let path = self
            .dir
            .join("sessions")
            .join(format!("{}.json", file_key(&session.key)));
        let raw = serde_json::to_vec_pretty(session)?;
        // Write to a temporary file then rename so readers never see a partial
        // document.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, raw)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub(super) fn persistent_agents(&self) -> HashMap<String, String> {
        self.user_settings
            .lock()
            .expect("user settings mutex poisoned")
            .iter()
            .filter_map(|(id, entry)| Some((id.clone(), entry.persistent_agent.clone()?)))
            .collect()
    }

    /// The operator's overrides for `user_id`; empty when none were set.
    pub fn user_settings(&self, user_id: &str) -> UserAgentSettings {
        self.user_settings
            .lock()
            .expect("user settings mutex poisoned")
            .get(user_id)
            .map(|entry| entry.settings.clone())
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
        let mut all = self
            .user_settings
            .lock()
            .expect("user settings mutex poisoned");
        let previous = all.get(user_id).cloned();
        let persistent_agent = match persistent_agent {
            Some("") => None,
            Some(agent) => Some(agent.to_owned()),
            None => previous
                .as_ref()
                .and_then(|entry| entry.persistent_agent.clone()),
        };
        if settings.is_empty() && persistent_agent.is_none() {
            all.remove(user_id);
        } else {
            all.insert(
                user_id.to_owned(),
                StoredUserSettings {
                    settings,
                    persistent_agent,
                },
            );
        }
        if let Err(error) = self.persist_user_settings(&all) {
            // Keep memory and disk in agreement: a failed write must not leave
            // an override that a restart would silently lose.
            match previous {
                Some(previous) => all.insert(user_id.to_owned(), previous),
                None => all.remove(user_id),
            };
            return Err(error);
        }
        Ok(())
    }

    fn persist_user_settings(&self, all: &BTreeMap<String, StoredUserSettings>) -> Result<()> {
        let path = self.dir.join(USER_SETTINGS_FILE);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Repository overrides are isolated by repository and configured user.
    pub fn repository_settings(&self, repository: &str, user: &str) -> Option<UserAgentSettings> {
        let key = serde_json::to_string(&(repository, user)).expect("string tuple");
        self.repository_settings
            .lock()
            .expect("repository settings mutex poisoned")
            .get(&key)
            .cloned()
    }

    pub fn set_repository_settings(
        &self,
        repository: &str,
        user: &str,
        settings: Option<UserAgentSettings>,
    ) -> Result<()> {
        let key = serde_json::to_string(&(repository, user)).expect("string tuple");
        self.update_repository_settings(|next| {
            if let Some(settings) = settings {
                next.insert(key, settings);
            } else {
                next.remove(&key);
            }
        })
    }

    pub fn clear_repository_settings(&self, repository: &str) -> Result<()> {
        self.update_repository_settings(|next| {
            next.retain(|key, _| {
                !matches!(serde_json::from_str::<(String, String)>(key), Ok((repo, _)) if repo == repository)
            });
        })
    }

    fn update_repository_settings(
        &self,
        update: impl FnOnce(&mut BTreeMap<String, UserAgentSettings>),
    ) -> Result<()> {
        let mut all = self
            .repository_settings
            .lock()
            .expect("repository settings mutex poisoned");
        let mut next = all.clone();
        update(&mut next);
        let path = self.dir.join("repository-agent-settings.json");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&next)?)?;
        std::fs::rename(&tmp, &path)?;
        *all = next;
        Ok(())
    }

    // If a halt cannot replace the active cursor, moving it out of the
    // runnable namespace needs no new file. Never read it as ordinary work.
    pub(crate) fn quarantine_navigation(&self, id: Uuid) -> Result<()> {
        let path = self.dir.join("jobs").join(format!("{id}.json"));
        std::fs::rename(&path, path.with_extension("halt"))?;
        Ok(())
    }

    fn navigation_path(&self, id: Uuid) -> Result<PathBuf> {
        let path = self.dir.join("jobs").join(format!("{id}.halt"));
        if path.try_exists()? {
            Ok(path)
        } else {
            Ok(path.with_extension("json"))
        }
    }

    /// Includes completed sequences and rejected deliveries across restarts.
    pub(crate) fn navigation_exists(&self, id: Uuid) -> Result<bool> {
        let path = self.dir.join("jobs").join(format!("{id}.json"));
        Ok(path.try_exists()?
            || path.with_extension("halt").try_exists()?
            || path.with_extension("waiting").try_exists()?
            || path.with_extension("done").try_exists()?)
    }

    pub(crate) fn reject_navigation(&self, id: Uuid) -> Result<bool> {
        let path = self.dir.join("jobs").join(format!("{id}.done"));
        match std::fs::File::create_new(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn archive_navigation(&self, id: Uuid) -> Result<()> {
        let path = self.navigation_path(id)?;
        std::fs::rename(&path, path.with_extension("done"))?;
        Ok(())
    }

    // Replace the sequence cursor atomically. Individual agent runs still
    // have distinct IDs, but only one step can ever be pending on disk.
    pub fn save_job(&self, job: &Job) -> Result<()> {
        let path = match &job.navigator {
            Some(nav) => self.navigation_path(nav.id)?,
            None => self.dir.join("jobs").join(format!("{}.json", job.id)),
        };
        let tmp = path.with_added_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(job)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    /// Remove a completed job.
    pub fn remove_job(&self, id: Uuid) -> Result<()> {
        let path = self.dir.join("jobs").join(format!("{id}.json"));
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Load jobs that were pending when the process stopped.
    pub fn pending_jobs(&self) -> Result<Vec<Job>> {
        self.load_pending_jobs(JobRead::BestEffort)
    }

    /// Scheduling decisions must not infer that an unreadable job has started.
    pub(super) fn complete_pending_jobs(&self) -> Result<Vec<Job>> {
        self.load_pending_jobs(JobRead::Complete)
    }

    fn load_pending_jobs(&self, mode: JobRead) -> Result<Vec<Job>> {
        let mut jobs: Vec<Job> = self
            .read_pending_jobs(mode)?
            .into_iter()
            .map(|(_, record)| record.job)
            .collect();
        jobs.sort_by_key(|j| j.created_at);
        Ok(jobs)
    }

    /// Discard superseded Orchestrator timers
    /// before admitting the remaining jobs in their original order.
    pub(super) fn recover_jobs(
        &self,
        is_orchestrator: impl Fn(&Job) -> bool,
    ) -> Result<Vec<RecoveredJob>> {
        let mut pending = self.read_pending_jobs(JobRead::BestEffort)?;
        pending.sort_by_key(|(_, record)| record.job.created_at);
        // A real update wins even if its file is read after the old checkpoint.
        let mut occupied: HashSet<_> = pending
            .iter()
            .filter(|(_, record)| record.load_recheck.is_none())
            .map(|(_, record)| record.job.session_key())
            .collect();
        let mut jobs = Vec::new();
        for (path, record) in pending {
            let job = &record.job;
            if record.load_recheck.is_some()
                && (!is_orchestrator(job) || !occupied.insert(job.session_key()))
            {
                std::fs::remove_file(path)?;
                continue;
            }
            // Older deferred turns used the previous job's filename. Normalize
            // before admission so completion removes the recovered record.
            if job.navigator.is_none() {
                let canonical = path.with_file_name(format!("{}.json", job.id));
                if path != canonical && !canonical.try_exists()? {
                    std::fs::rename(path, canonical)?;
                }
            }
            jobs.push(record);
        }
        Ok(jobs)
    }

    fn read_pending_jobs(&self, mode: JobRead) -> Result<Vec<(PathBuf, RecoveredJob)>> {
        self.scan_pending_jobs(mode, |path| std::fs::read_to_string(path))
    }

    fn scan_pending_jobs(
        &self,
        mode: JobRead,
        mut read: impl FnMut(&Path) -> std::io::Result<String>,
    ) -> Result<Vec<(PathBuf, RecoveredJob)>> {
        use std::io::ErrorKind::NotFound;

        let dir = self.dir.join("jobs");
        let mut entries = std::fs::read_dir(&dir)?;
        let mut jobs = Vec::new();
        while let Some(entry) = entries.next() {
            let entry = entry?;
            let path = entry.path();
            let quarantine = match path.extension().and_then(|e| e.to_str()) {
                Some("json") => false,
                Some("halt") => true,
                _ => continue,
            };
            match read(&path)
                .map_err(crate::error::BotError::from)
                .and_then(|raw| serde_json::from_str::<RecoveredJob>(&raw).map_err(Into::into))
            {
                Ok(mut record) => {
                    if quarantine {
                        let Some(nav) = record.job.navigator.as_mut() else {
                            continue;
                        };
                        nav.recover_halt();
                    }
                    // Old halt checkpoints, including quarantined creations,
                    // may still carry a wait that only applied to research.
                    if record
                        .job
                        .navigator
                        .as_ref()
                        .is_some_and(|nav| nav.halting())
                    {
                        record.job.after = None;
                    }
                    jobs.push((path, record));
                }
                // A worker may remove or archive its job between listing and
                // opening it. Restart the entire scan, but only if the entry
                // really disappeared (a dangling symlink is still an error).
                Err(crate::error::BotError::Io(error))
                    if matches!(mode, JobRead::Complete)
                        && error.kind() == NotFound
                        && path.symlink_metadata().is_err_and(|e| e.kind() == NotFound) =>
                {
                    jobs.clear();
                    entries = std::fs::read_dir(&dir)?;
                }
                Err(error) => {
                    tracing::warn!(file = %path.display(), %error, "unreadable job");
                    if matches!(mode, JobRead::Complete) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(jobs)
    }
}

/// Turn a session key into something safe for a filename.
fn file_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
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
    fn interrupted_selection_publish_recovers_once_without_reverting_newer_choices() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let path = dir.path().join(CONVERSATION_SELECTIONS_FILE);
        let mut older = job();
        older.mention.ascension = Some(-2);
        older.mention.model = Some("older".into());
        store
            .accept_job(&mut older, |_| Ok(true), |_| Ok(()))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut current = job();
        current.mention.ascension = Some(1);
        current.mention.model = Some("current".into());
        store
            .accept_job(&mut current, |_| Ok(true), |_| Ok(()))
            .unwrap();
        // Recreate the instant after job publication but before selection rename.
        let staged = dir
            .path()
            .join("jobs")
            .join(format!("{}.selection", current.id));
        std::fs::rename(&path, &staged).unwrap();
        std::fs::write(&path, before).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(!staged.exists());
        let mut plain = job();
        store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
        assert_eq!(plain.mention.model.as_deref(), Some("current"));
        assert_eq!(plain.mention.ascension, Some(1));
        let mut latest = job();
        latest.mention.ascension = Some(0);
        latest.mention.model = Some("latest".into());
        store
            .accept_job(&mut latest, |_| Ok(true), |_| Ok(()))
            .unwrap();
        store.remove_job(latest.id).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        let mut plain = job();
        store.select_conversation(&mut plain, |_| Ok(true)).unwrap();
        assert_eq!(plain.mention.model.as_deref(), Some("latest"));
        assert_eq!(plain.mention.ascension, None);
        assert_eq!(store.workflow_ascension(&plain.message), Some(0));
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
        let result = store.accept_job(
            &mut rejected,
            |_| Ok(true),
            |_| Err(std::io::Error::other("checkpoint failed").into()),
        );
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
        std::fs::remove_dir(dir.path().join("jobs")).unwrap();
        let mut rejected = job();
        rejected.mention.model = Some("rejected".into());
        assert!(
            store
                .accept_job(&mut rejected, |_| Ok(true), |_| Ok(()))
                .is_err()
        );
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
        let tmp = dir
            .path()
            .join(CONVERSATION_SELECTIONS_FILE)
            .with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let mut failed_update = job();
        failed_update.mention.effort = Some("low".into());
        assert!(
            store
                .select_conversation(&mut failed_update, |_| Ok(true))
                .is_err()
        );
        std::fs::remove_dir(tmp).unwrap();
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
        std::fs::write(
            dir.path().join(CONVERSATION_SELECTIONS_FILE),
            serde_json::to_vec_pretty(&selections).unwrap(),
        )
        .unwrap();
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
        std::fs::write(
            dir.path().join(CONVERSATION_SELECTIONS_FILE),
            serde_json::to_vec_pretty(&selections).unwrap(),
        )
        .unwrap();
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
        std::fs::write(
            dir.path().join(CONVERSATION_SELECTIONS_FILE),
            serde_json::to_vec_pretty(&selections).unwrap(),
        )
        .unwrap();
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
    fn complete_scan_restarts_when_unrelated_jobs_finish_between_listing_and_reading() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut wait = job();
        wait.after = Some(1);
        let first = job();
        let second = job();
        for pending in [&wait, &first, &second] {
            store.save_job(pending).unwrap();
        }
        let wait_path = dir.path().join("jobs").join(format!("{}.json", wait.id));
        let mut unrelated = 0;
        let pending = store
            .scan_pending_jobs(JobRead::Complete, |path| {
                if path != wait_path {
                    unrelated += 1;
                    // One job was already read; the other is about to be opened.
                    if unrelated == 2 {
                        store.remove_job(first.id).unwrap();
                        store.remove_job(second.id).unwrap();
                    }
                }
                std::fs::read_to_string(path)
            })
            .unwrap();
        assert_eq!(unrelated, 2);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.job.id, wait.id);
        assert_eq!(pending[0].1.job.after, Some(1));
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
                Some(issue_review),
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
        // Reopening closes both old runs, as on upgrade from separate keys.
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
        assert_eq!(merged.runs.len(), 2);
        assert_eq!(merged.location, "http://forge.local/a/b/issues/2");
        assert_eq!(store.list().len(), 1);
        // Simulate a crash after the merged file was saved, before deletion.
        store.persist_locked(&old).unwrap();
        store.save_job(&pr).unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        assert_eq!(store.list().len(), 1);
        let runs = store.get(&issue.session_key()).unwrap().runs;
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].pr_review_job, Some(issue_review));
        assert_eq!(runs[1].pr_review_job, None);
        assert_eq!(runs[1].prompt, old.runs[0].prompt);
        assert!(!store.is_first_pr_review(&issue.session_key(), pr.id));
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
        assert!(store.is_first_pr_review(&key, review));
        store
            .record_follow_up(&key, issue.id, "first review".into(), 3, Some(review))
            .unwrap();
        store
            .record_follow_up(&key, issue.id, "more feedback".into(), 4, None)
            .unwrap();
        drop(store);

        let store = SessionStore::open(dir.path()).unwrap();
        assert!(store.is_first_pr_review(&key, review));
        assert!(!store.is_first_pr_review(&key, Uuid::new_v4()));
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
        let store = SessionStore::open(dir.path()).unwrap();
        let session = store.begin(&original).unwrap();
        let sessions = dir.path().join("sessions");
        let legacy = sessions.join("forgejo_org_core_api_issue_2.json");
        std::fs::rename(
            sessions.join(format!("{}.json", file_key(&session.key))),
            &legacy,
        )
        .unwrap();
        drop(store);
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(!legacy.exists());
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
        let mut sessions = store.sessions.lock().unwrap();
        sessions.get_mut(key).unwrap().updated_at = Utc::now() - age;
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
        let path = dir
            .path()
            .join("sessions")
            .join(format!("{}.json", file_key(&key)));
        assert!(
            !path.exists(),
            "an evicted session must leave no file behind"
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
    fn unreadable_settings_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(USER_SETTINGS_FILE), "not json").unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        assert!(store.user_settings("default").is_empty());
    }

    #[test]
    fn failed_save_restores_the_previous_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        store
            .set_user_settings("default", settings("old", "low"))
            .unwrap();

        // A directory where the temporary file belongs makes the write fail.
        let tmp = dir.path().join("agent-settings.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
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

        std::fs::remove_dir(&tmp).unwrap();
        store
            .set_user_settings("default", settings("new", "high"))
            .unwrap();
        assert_eq!(store.user_settings("default"), settings("new", "high"));
    }
}
