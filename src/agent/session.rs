//! Conversation-scoped backend sessions.
//!
//! To preserve context across process restarts, this store remembers one
//! backend session id per `(agent, conversation)` pair, so the next comment in
//! the same thread can resume the same conversation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rusqlite::OptionalExtension;
use uuid::Uuid;

use crate::database::Database;
use crate::error::{BotError, Result};

/// Diagnostics and test agents can use a memory-only store. Open the
/// configured database on first use so `forge-bot check` never migrates state.
#[derive(Debug, Default)]
pub struct SessionStore {
    directory: Option<PathBuf>,
    db: OnceLock<Database>,
    // In persistent mode keep only IDs whose writes exhausted the retries.
    // A subsequent turn must flush its ID before it can start.
    ids: Mutex<HashMap<String, String>>,
}

impl SessionStore {
    pub fn load(state_dir: &Path) -> Self {
        Self {
            directory: Some(state_dir.to_owned()),
            ..Default::default()
        }
    }

    pub(super) fn database(&self) -> Result<Option<&Database>> {
        let Some(dir) = &self.directory else {
            return Ok(None);
        };
        if let Some(db) = self.db.get() {
            return Ok(Some(db));
        }
        // Publish only a successful open. A later request can retry after repair.
        let db = Database::open(dir)?;
        Ok(Some(self.db.get_or_init(|| db)))
    }

    fn slot(agent: &str, key: &str) -> String {
        format!("{agent}\u{1f}{key}")
    }

    /// Inspect a mapping for diagnostics. Adapters must use try_get so an
    /// unavailable mapping can never be confused with a new conversation.
    pub fn get(&self, agent: &str, key: &str) -> Option<String> {
        self.try_get(agent, key).unwrap_or_else(|error| {
            tracing::error!(%error, "cannot inspect backend session");
            None
        })
    }

    pub fn try_get(&self, agent: &str, key: &str) -> Result<Option<String>> {
        self.lookup(&Self::slot(agent, key))
            .map_err(|error| BotError::BackendSession(Box::new(error)))
    }

    fn lookup(&self, slot: &str) -> Result<Option<String>> {
        let pending = self
            .ids
            .lock()
            .expect("session store poisoned")
            .get(slot)
            .cloned();
        let Some(db) = self.database()? else {
            return Ok(pending);
        };
        if let Some(id) = pending {
            self.update(slot, Some(&id))?;
            return Ok(Some(id));
        }
        db.read(|db| {
            Ok(db
                .query_row(
                    "SELECT value FROM agent_sessions WHERE slot=?1",
                    [slot],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    pub fn set(&self, agent: &str, key: &str, session: &str) {
        if let Err(error) = self.try_set(agent, key, session) {
            tracing::error!(%error, "failed to persist backend session");
        }
    }

    pub fn try_set(&self, agent: &str, key: &str, session: &str) -> Result<()> {
        self.update(&Self::slot(agent, key), Some(session))
            .map_err(|error| BotError::BackendSession(Box::new(error)))
    }

    fn update(&self, slot: &str, value: Option<&str>) -> Result<()> {
        let result = match self.database() {
            Ok(Some(db)) => Self::persist(db, slot, value),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        let mut ids = self.ids.lock().expect("session store poisoned");
        if let Some(value) = value
            && (self.directory.is_none() || result.is_err())
        {
            ids.insert(slot.to_owned(), value.to_owned());
        } else {
            ids.remove(slot);
        }
        result
    }

    fn persist(db: &Database, slot: &str, value: Option<&str>) -> Result<()> {
        let write = || {
            db.write(|db| {
                if let Some(value) = value {
                    if db.execute(
                        "INSERT OR REPLACE INTO agent_sessions VALUES (?1,?2)",
                        [slot, value],
                    )? != 1
                    {
                        return Err(
                            anyhow::anyhow!("backend session mapping was not written").into()
                        );
                    }
                } else {
                    db.execute("DELETE FROM agent_sessions WHERE slot=?1", [slot])?;
                }
                Ok(())
            })
        };
        // Retry the same ID, never the adapter operation that produced it.
        for _ in 0..2 {
            match write() {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(%error, "retrying backend session transaction"),
            }
        }
        write()
    }

    /// Pi can persist a temporary thinking level in the session itself.
    /// Keep the original alongside the session mappings until restoration,
    /// including across cancellation or a gateway restart.
    pub(super) fn pi_baseline(&self, session: &str) -> Result<Option<String>> {
        self.try_get("pi-rpc-baseline", session)
    }

    pub(super) fn set_pi_baseline(&self, session: &str, baseline: Option<&str>) -> Result<()> {
        self.update(&Self::slot("pi-rpc-baseline", session), baseline)
            .map_err(|error| BotError::BackendSession(Box::new(error)))
    }

    /// A stable UUID for a conversation, for CLIs that want to be handed their
    /// own id and create the session when it does not exist yet (`claude`).
    pub fn deterministic_id(&self, agent: &str, key: &str) -> String {
        Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("forge-bot:{agent}:{key}").as_bytes(),
        )
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_backend_open_can_be_retried_after_repair() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::write(&state, "").unwrap();
        let sessions = SessionStore::load(&state);
        assert!(sessions.try_get("pi-rpc", "key").is_err());
        std::fs::remove_file(&state).unwrap();
        sessions.try_set("pi-rpc", "key", "id").unwrap();
        assert_eq!(
            sessions.try_get("pi-rpc", "key").unwrap().as_deref(),
            Some("id")
        );
    }

    #[test]
    fn round_trips_ids_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = SessionStore::load(dir.path());
            assert_eq!(store.get("codex", "forgejo:o/r:1"), None);
            store.set("codex", "forgejo:o/r:1", "session-a");
        }
        let reloaded = SessionStore::load(dir.path());
        assert_eq!(
            reloaded.get("codex", "forgejo:o/r:1"),
            Some("session-a".to_owned())
        );
        // A different agent or conversation is independent.
        assert_eq!(reloaded.get("claude", "forgejo:o/r:1"), None);
        assert_eq!(reloaded.get("codex", "forgejo:o/r:2"), None);
    }

    #[test]
    fn deterministic_ids_are_stable_and_distinct() {
        let store = SessionStore::default();
        let a = store.deterministic_id("claude", "forgejo:o/r:1");
        let b = store.deterministic_id("claude", "forgejo:o/r:1");
        let c = store.deterministic_id("claude", "forgejo:o/r:2");
        assert_eq!(a, b);
        assert_ne!(a, c);
        // uuid v5 shape
        assert_eq!(a.len(), 36);
    }
}
