//! A webhook is a hint. Recheck closure on the original forge before
//! deleting a thread's scratch, including after missed events or a restart.
use super::*;
use crate::executor::thread::{self, Record, Storage};
use crate::location::ForgeKind;

pub(super) async fn sweep_loop(inner: Arc<Inner>) {
    loop {
        inner.sweep_thread_tmp(None).await;
        tokio::time::sleep(Duration::from_secs(900)).await;
    }
}

impl Inner {
    pub(super) fn check_thread_tmp(self: &Arc<Self>, key: String) {
        if !self.config.executor.direct {
            let inner = self.clone();
            tokio::spawn(async move {
                inner.sweep_thread_tmp(Some(key)).await;
            });
        }
    }

    async fn sweep_thread_tmp(self: &Arc<Self>, key: Option<String>) {
        let instances: HashSet<_> = [ForgeKind::Forgejo, ForgeKind::GitHub, ForgeKind::GitLab]
            .into_iter()
            .filter_map(|kind| thread::instance(&self.config.forges, kind))
            .collect();
        for storage in instances.into_iter().flat_map(thread::locations) {
            if let Err(error) = self.check_storage(storage, key.clone()).await {
                tracing::warn!(%error, "cannot inspect thread scratch");
            }
        }
    }

    async fn check_storage(self: &Arc<Self>, storage: Storage, key: Option<String>) -> Result<()> {
        let records = tokio::task::spawn_blocking(move || {
            storage
                .records(key.as_deref())
                .map(|records| (storage, records))
        })
        .await
        .map_err(std::io::Error::other)??;
        let (storage, records) = records;
        for record in records {
            if let Err(error) = self.check_record(&storage, record).await {
                tracing::warn!(%error, "thread scratch cleanup deferred");
            }
        }
        Ok(())
    }

    async fn check_record(self: &Arc<Self>, storage: &Storage, record: Record) -> Result<()> {
        let Some((user, key)) = status::split_user_key(&record.key) else {
            return Ok(());
        };
        let parts: Vec<_> = key.split(':').collect();
        let [forge, repo, kind, number] = parts.as_slice() else {
            return Ok(());
        };
        let forge = match *forge {
            "forgejo" => ForgeKind::Forgejo,
            "gitea" => ForgeKind::Gitea,
            "github" => ForgeKind::GitHub,
            "gitlab" => ForgeKind::GitLab,
            _ => return Ok(()),
        };
        let Ok(number) = number.parse::<u64>() else {
            return Ok(());
        };
        if thread::instance(&self.config.forges, forge) != Some(storage.instance)
            || number == 0
            || !matches!(*kind, "pr" | "issue")
            || !repo.contains('/')
            || repo.split('/').any(|s| {
                matches!(s, "" | "." | "..")
                    || !s.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))
            })
        {
            return Ok(());
        }
        let host = &self.user_for(Some(user))?.host_user;
        if !self
            .executor
            .account(host)
            .is_some_and(|a| a.uid == record.uid)
            || !self
                .api_for(Some(user))
                .thread_closed(forge, repo, number, *kind == "pr")
                .await?
        {
            return Ok(());
        }
        let group = crate::config::expand_tilde(&self.config.executor.cgroup_root).join(host);
        let inner = self.clone();
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || {
            // Serialize with durable admission. The exclusive lease also
            // excludes pooled clients and commands still draining after exit.
            let cleanup = inner.workspace_cleanup.blocking_lock();
            if inner.active.lock().unwrap().contains_key(&record.key)
                || inner
                    .sessions
                    .complete_pending_jobs()?
                    .iter()
                    .any(|job| job.session_key() == record.key)
                || !crate::executor::tmp::idle(&group)?
            {
                return Ok(());
            }
            let purge = storage.claim(&record)?;
            drop(cleanup);
            purge()?;
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{message, test_config};
    use super::*;
    use axum::{Json, Router, routing::get};
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    async fn fixture(
        dir: &tempfile::TempDir,
        app: Router,
        web: &str,
    ) -> (Arc<Dispatcher>, Storage, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let meta = dir.path().metadata().unwrap();
        let mut config = test_config(dir.path());
        config.session.recover = false;
        config.forges.forgejo.as_mut().unwrap().web_url = Some(web.into());
        config.forges.forgejo.as_mut().unwrap().base_url = format!("http://{addr}");
        config.executor.cgroup_root = dir.path().join("groups");
        let group = config.executor.cgroup_root.join("agent");
        fs::create_dir_all(&group).unwrap();
        let events = group.join("cgroup.events");
        fs::write(&events, "populated 0").unwrap();
        fs::write(
            &config.executor.passwd_file,
            format!(
                "agent:x:{}:{}::{}:/bin/sh\n",
                meta.uid(),
                meta.gid(),
                dir.path().display()
            ),
        )
        .unwrap();
        let api = Arc::new(HttpForgeApi::new(config.clone()).unwrap());
        let config = Arc::new(config);
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let dispatcher = Dispatcher::new(
            config.clone(),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api,
            Policy::new(&config.policy),
        )
        .unwrap();
        let storage = Storage {
            instance: thread::instance(&config.forges, ForgeKind::Forgejo).unwrap(),
            path: dir.path().join("scratch"),
            owner: meta.uid(),
        };
        (dispatcher, storage, server)
    }

    const KEY: &str = "user:default:forgejo:o/r:issue:1";

    #[tokio::test]
    async fn delayed_closed_response_cannot_purge_an_intervening_turn() {
        use tokio::sync::Notify;
        let started = Arc::new(Notify::new());
        let respond = Arc::new(Notify::new());
        let app = Router::new().route("/api/v1/repos/o/r/issues/1", get({
            let started = started.clone();
            let respond = respond.clone();
            move || {
                let started = started.clone();
                let respond = respond.clone();
                async move {
                    started.notify_one();
                    respond.notified().await;
                    Json(serde_json::json!({"number":1,"html_url":"http://forge.local/o/r/issues/1","state":"closed"}))
                }
            }
        }));
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, storage, server) = fixture(&dir, app, "http://forge.local").await;
        let inner = &dispatcher.inner;
        let account = inner.executor.account("agent").unwrap();
        drop(storage.acquire(KEY, account).unwrap());
        let check = tokio::spawn({
            let inner = inner.clone();
            let storage = storage.clone();
            async move {
                inner
                    .check_storage(storage, Some(KEY.into()))
                    .await
                    .unwrap()
            }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let lease = storage.acquire(KEY, account).unwrap();
        let sentinel = lease.test_path(&storage).join("reopened");
        fs::write(&sentinel, "new").unwrap();
        drop(lease);
        respond.notify_one();
        check.await.unwrap();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "new");
        respond.notify_one();
        inner.check_storage(storage, None).await.unwrap();
        assert!(!sentinel.exists());
        server.abort();
    }

    #[tokio::test]
    async fn same_key_on_two_forges_never_shares_storage_or_closure() {
        fn app(host: &'static str, state: &'static str) -> Router {
            Router::new().route("/api/v1/repos/o/r/issues/1", get(move || async move {
                Json(serde_json::json!({"number":1,"html_url":format!("https://{host}/o/r/issues/1"),"state":state}))
            }))
        }
        let dir = tempfile::tempdir().unwrap();
        let (a, first, server_a) =
            fixture(&dir, app("one.local", "open"), "https://one.local").await;
        let (b, second, server_b) =
            fixture(&dir, app("two.local", "closed"), "https://two.local").await;
        assert_eq!(first.path, second.path);
        let account = a.inner.executor.account("agent").unwrap();
        let lease = first.acquire(KEY, account).unwrap();
        let keep = lease.test_path(&first).join("sentinel");
        fs::write(&keep, "open").unwrap();
        drop(lease);
        let lease = second.acquire(KEY, account).unwrap();
        let remove = lease.test_path(&second).join("sentinel");
        assert!(!remove.exists());
        fs::write(&remove, "closed").unwrap();
        drop(lease);
        a.inner.check_storage(first.clone(), None).await.unwrap();
        assert!(keep.exists() && remove.exists());
        b.inner
            .check_storage(first.clone(), Some(KEY.into()))
            .await
            .unwrap();
        b.inner.check_storage(second, None).await.unwrap();
        assert_eq!(fs::read_to_string(keep).unwrap(), "open");
        assert!(!remove.exists());
        assert_eq!(first.records(None).unwrap().len(), 1);
        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn cleanup_requires_verified_closure_and_a_drained_thread() {
        let app = Router::new()
            .route("/api/v1/repos/o/r/issues/1", get(|| async {
                Json(serde_json::json!({"number":1,"html_url":"http://forge.local/o/r/issues/1","state":"closed"}))
            }))
            .route("/api/v1/repos/o/r/pulls/2", get(|| async {
                Json(serde_json::json!({"number":2,"html_url":"http://forge.local/o/r/pulls/2","state":"open"}))
            }))
            .route("/api/v1/repos/o/r/pulls/3", get(|| async {
                Json(serde_json::json!({"number":3,"html_url":"http://forge.local/o/r/pulls/3","state":"closed"}))
            }));
        let dir = tempfile::tempdir().unwrap();
        let (dispatcher, storage, server) = fixture(&dir, app, "http://forge.local").await;
        let inner = &dispatcher.inner;
        let sessions = &inner.sessions;
        let events = dir.path().join("groups/agent/cgroup.events");
        let account = inner.executor.account("agent").unwrap();
        let key = SessionStore::key(&message("o/r"), Some("default"));
        let open = "user:default:forgejo:o/r:pr:2";
        let closed = "user:default:forgejo:o/r:pr:3";
        let unavailable = "user:default:forgejo:o/r:pr:4";
        for name in [&key, open, closed, unavailable] {
            drop(storage.acquire(name, account).unwrap());
        }
        let job: Job = serde_json::from_value(serde_json::json!({
            "id":Uuid::new_v4(), "created_at":Utc::now(), "user_id":"default", "agent":"codex",
            "mention":{"message":"continue"},
            "message":ForgeMessage {
                is_pull_request:true, number:Some(3),
                linked_issue:Some(crate::forge::IssueRef {repository:Some("o/r".into()),number:1}),
                ..message("other/project")
            }
        }))
        .unwrap();
        assert_eq!(job.session_key(), key);
        sessions.save_job(&job).unwrap();
        let exists = |name| !storage.records(Some(name)).unwrap().is_empty();
        inner.check_storage(storage.clone(), None).await.unwrap();
        assert!(exists(&key) && exists(open) && exists(unavailable) && !exists(closed));
        sessions.remove_job(job.id).unwrap();
        inner.active.lock().unwrap().insert(
            key.clone(),
            ActiveRun {
                job_id: job.id,
                started_at: Utc::now(),
                cancel: oneshot::channel().0,
                recheck_parent: None,
            },
        );
        inner
            .check_storage(storage.clone(), Some(key.clone()))
            .await
            .unwrap();
        assert!(exists(&key));
        inner.active.lock().unwrap().remove(&key);
        for state in ["populated 1", "invalid"] {
            fs::write(&events, state).unwrap();
            inner
                .check_storage(storage.clone(), Some(key.clone()))
                .await
                .unwrap();
            assert!(exists(&key));
        }
        fs::write(&events, "populated 0").unwrap();
        inner
            .check_storage(storage.clone(), Some(key.clone()))
            .await
            .unwrap();
        assert!(!exists(&key) && exists(open) && exists(unavailable));
        server.abort();
    }
}
