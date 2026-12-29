//! Version zero is the legacy directory tree. Never rename, truncate or
//! delete its contents, even when completing an interrupted admission.
use std::path::PathBuf;

use anyhow::Context;

use super::*;
use crate::database::legacy;

#[derive(Default, Deserialize)]
struct Selections {
    #[serde(default)]
    ascensions: BTreeMap<String, i8>,
    #[serde(flatten)]
    users: BTreeMap<String, ConversationSelection>,
}

fn files(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(vec![]);
        }
        Err(e) => {
            return Err(anyhow::Error::new(e)
                .context(format!("cannot scan {}", path.display()))
                .into());
        }
    };
    let mut paths = entries
        .map(|e| e.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

pub(crate) fn import_legacy(db: &Connection, dir: &Path, configured_dir: &Path) -> Result<()> {
    let mut completed_reviews = HashSet::new();
    for path in files(&dir.join("sessions"))? {
        if path.extension().is_some_and(|e| e == "json") {
            let raw =
                std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
            let session = serde_json::from_slice(&raw)
                .with_context(|| format!("invalid {}", path.display()))?;
            insert_session(db, &session)
                .with_context(|| format!("cannot import {}", path.display()))?;
            // The first live PR review was recorded on its receiving run
            // before the old queue acknowledged and removed the review job.
            for run in session.runs {
                if run.finished_at.is_some()
                    && run.summary.as_deref() != Some(INTERRUPTED_SUMMARY)
                    && let Some(review) = run.pr_review_job
                    && review != run.job_id
                {
                    completed_reviews.insert(review);
                }
            }
        }
    }
    for (slot, value) in legacy::<BTreeMap<String, String>>(&dir.join("agent-sessions.json"))? {
        db.execute("INSERT INTO agent_sessions VALUES (?1,?2)", [slot, value])?;
    }
    for (user, entry) in
        legacy::<BTreeMap<String, StoredUserSettings>>(&dir.join("agent-settings.json"))?
    {
        db.execute(
            "INSERT INTO agent_settings VALUES (?1,?2)",
            [user, serde_json::to_string(&entry)?],
        )?;
    }
    for (key, settings) in
        legacy::<BTreeMap<String, UserAgentSettings>>(&dir.join("repository-agent-settings.json"))?
    {
        let (repo, user): (String, String) =
            serde_json::from_str(&key).context("invalid repository-agent-settings.json key")?;
        db.execute(
            "INSERT INTO repository_agent_settings VALUES (?1,?2,?3)",
            [repo, user, serde_json::to_string(&settings)?],
        )?;
    }
    crate::poller::import_cursors(db, dir)?;
    for key in legacy::<Vec<String>>(&dir.join("auto-triggers.json"))? {
        crate::auto_trigger::remember(db, &key)?;
    }
    crate::web_push::import_subscriptions(db, dir, configured_dir)?;

    // Resolve the committed selection snapshot before retiring any jobs.
    let jobs = files(&dir.join("jobs"))?;
    let mut staged = None;
    for path in &jobs {
        if path.extension().is_some_and(|e| e == "selection")
            && path.with_extension("json").try_exists()?
            && staged.replace(path.clone()).is_some()
        {
            return Err(anyhow::anyhow!("multiple committed .selection snapshots in jobs").into());
        }
    }
    let path = staged.unwrap_or_else(|| dir.join("conversation-selections.json"));
    let selections: Selections = legacy(&path)?;
    for (key, choice) in selections.users {
        save_selection(db, &key, &choice)?;
    }
    for (key, offset) in selections.ascensions {
        db.execute(
            "INSERT INTO ascensions VALUES (?1,?2)",
            params![key, offset],
        )?;
    }
    for path in jobs {
        if let Some(ext @ ("json" | "halt" | "done" | "waiting")) =
            path.extension().and_then(|e| e.to_str())
        {
            import_job(db, &path, ext, &completed_reviews)
                .with_context(|| format!("cannot import {}", path.display()))?;
        }
    }
    Ok(())
}

fn import_job(
    db: &Connection,
    path: &Path,
    ext: &str,
    completed_reviews: &HashSet<Uuid>,
) -> Result<()> {
    let raw = std::fs::read_to_string(path)?;
    if matches!(ext, "done" | "waiting") {
        // Rejections can have a zero-byte marker. Both kinds are tombstones.
        let id: Uuid = path
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .parse()
            .context("invalid Navigator marker id")?;
        db.execute(
            "INSERT INTO jobs(id,state,payload) VALUES (?1,?2,?3)",
            params![id.to_string(), ext, raw],
        )?;
        return Ok(());
    }
    let record: RecoveredJob = serde_json::from_str(&raw)?;
    let job = record.job;
    // A legacy crash could leave a completed job between writing the
    // result and unlinking its file. Interrupted attempts remain replayable.
    if job.navigator.is_none() {
        // Legacy verification attached its cursor only in memory. Renaming
        // the original delivery to .halt left no child to clean up.
        if ext == "halt"
            && !job
                .auto_key
                .as_deref()
                .is_some_and(|key| key.starts_with("navigator:"))
        {
            return Err(anyhow::anyhow!("quarantined job lacks Navigator cursor").into());
        }
        let finished: bool = db.query_row(
            "SELECT COALESCE((SELECT finished_at IS NOT NULL AND (payload ->> 'summary') IS NOT ?2
                              FROM runs WHERE job_id=?1 ORDER BY id DESC LIMIT 1),0)",
            params![job.id.to_string(), INTERRUPTED_SUMMARY],
            |row| row.get(0),
        )?;
        if ext == "halt" || finished || completed_reviews.contains(&job.id) {
            // A setup failure could be saved before retiring its tentative Pi choice.
            SessionStore::settle_effort(db, &job, false)?;
            if let Some(key) = job.auto_key {
                crate::auto_trigger::remember(db, &key)?;
            }
            return Ok(());
        }
    }
    // Older deferred turns were saved under their predecessor's filename.
    // Retain the load_recheck field until the scheduler takes ownership.
    let id = job.navigator.as_ref().map_or(job.id, |nav| nav.id);
    let state = if ext == "halt" { "halt" } else { "pending" };
    db.execute(
        "INSERT INTO jobs VALUES (?1,?2,?3,?4,?5)",
        params![
            id.to_string(),
            job.session_key(),
            timestamp(job.created_at),
            state,
            raw
        ],
    )?;
    Ok(())
}
