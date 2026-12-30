//! Embedded runtime state. All connections use the same migration and locking
//! protocol, including clients constructed independently of the dispatcher.
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use rusqlite::{Connection, TransactionBehavior};

use crate::error::Result;

#[derive(Clone, Debug)]
pub(crate) struct Database(Arc<Mutex<Connection>>);

// The scheduler makes synchronous decisions while holding admission locks.
// Hand the Tokio worker's other tasks to the pool before waiting for either
// the connection or SQLite. Synchronous callers and single-thread test
// runtimes have no multithread worker to hand off.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

impl Database {
    pub(crate) fn open(configured_dir: &Path) -> Result<Self> {
        let expanded = crate::config::expand_tilde(configured_dir);
        let dir = expanded.as_path();
        blocking(|| {
            std::fs::create_dir_all(dir)?;
            let path = dir.join("forge-bot.db");
            // Contains private push keys, prompts and session identifiers.
            if let Err(error) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error.into());
            }
            let mut conn = Connection::open(&path)?;
            conn.busy_timeout(Duration::from_secs(10))?;
            conn.pragma_update(None, "foreign_keys", true)?;
            let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            if mode != "wal" {
                return Err(anyhow::anyhow!("cannot enable WAL for {}", path.display()).into());
            }
            conn.pragma_update(None, "synchronous", "FULL")?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let version: usize = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            const MIGRATIONS: &[&str] = &[
                include_str!("schema/001.sql"),
                include_str!("schema/002.sql"),
                include_str!("schema/003.sql"),
                include_str!("schema/004.sql"),
            ];
            if version > MIGRATIONS.len() {
                return Err(anyhow::anyhow!(
                    "unsupported database version {version} in {}",
                    path.display()
                )
                .into());
            }
            for (index, sql) in MIGRATIONS.iter().enumerate().skip(version) {
                tx.execute_batch(sql)?;
                if index == 0 {
                    crate::session::store::import_legacy(&tx, dir, configured_dir).map_err(
                        |error| {
                            anyhow::anyhow!(
                                "cannot migrate JSON state in {}: {error:#}",
                                dir.display()
                            )
                        },
                    )?;
                }
                tx.pragma_update(None, "user_version", index + 1)?;
            }
            tx.commit()?;
            Ok(Self(Arc::new(Mutex::new(conn))))
        })
    }

    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        blocking(|| f(&self.0.lock().expect("database mutex poisoned")))
    }

    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        blocking(|| {
            let mut conn = self.0.lock().expect("database mutex poisoned");
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = f(&tx)?;
            tx.commit()?;
            Ok(result)
        })
    }
}

/// Read a legacy file only during the version-zero transaction. An absent
/// file is normal, but an unreadable or invalid file must abort the upgrade.
pub(crate) fn legacy<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid {}", path.display()))?),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(T::default())
        }
        Err(e) => Err(anyhow::Error::new(e)
            .context(format!("cannot read {}", path.display()))
            .into()),
    }
}

#[cfg(test)]
impl Database {
    pub(crate) fn block_inserts(&self, table: &str) {
        self.read(|db| {
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT,'test failure'); END"
            ))?;
            Ok(())
        })
        .unwrap();
    }

    pub(crate) fn unblock_inserts(&self) {
        self.read(|db| Ok(db.execute_batch("DROP TRIGGER fail")?))
            .unwrap();
    }
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_transaction_yields_the_worker_and_readers_see_only_committed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let writer = Database::open(dir.path()).unwrap();
    let reader = Database::open(dir.path()).unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let transaction = tokio::spawn(async move {
        writer.write(|db| {
            db.execute("INSERT INTO auto_triggers(key) VALUES ('uncommitted')", [])?;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5))
                .expect("worker unavailable");
            Ok(())
        })
    });
    ready.await.unwrap();
    let count = |db: &Connection| {
        Ok(db.query_row("SELECT count(*) FROM auto_triggers", [], |r| {
            r.get::<_, usize>(0)
        })?)
    };
    let before = reader.clone();
    tokio::spawn(async move {
        assert_eq!(before.read(count).unwrap(), 0);
        release.send(()).unwrap();
    })
    .await
    .unwrap();
    transaction.await.unwrap().unwrap();
    assert_eq!(reader.read(count).unwrap(), 1);
}
