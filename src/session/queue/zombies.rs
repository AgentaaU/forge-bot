//! Read-only issue verification for the status and run history pages.
use super::*;
use crate::location::ForgeKind;
use crate::session::{Session, ThreadState, store::IssueMention};
use tokio::task::JoinSet;

const MAX_ISSUES: usize = 64;
const MAX_CONCURRENT: usize = 8;
const STATUS_TIMEOUT: Duration = Duration::from_secs(3);

impl Dispatcher {
    pub(crate) async fn status_threads(&self, query: Option<&str>) -> Result<Vec<ThreadStatus>> {
        Ok(self.status_view(query, None).await?.0)
    }

    pub(crate) async fn status_view(
        &self,
        query: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(Vec<ThreadStatus>, Option<Session>)> {
        let view = self.local_status(None)?;
        let mut zombies = HashMap::new();
        let verify = async {
            let mut checks = status::search(&view.threads, query)
                .into_iter()
                .filter_map(|thread| {
                    if detail.is_some_and(|key| key != thread.key) {
                        return None;
                    }
                    let mention = *view.inactive.get(&thread.key)?;
                    let (id, _) = status::split_user_key(&thread.key)?;
                    let user = self.identities().get(id).filter(|u| u.is_agent())?;
                    let message = thread.issue_lookup()?;
                    let api = self.inner.api_for(Some(id)).clone();
                    let login = user.login.clone();
                    let key = thread.key.clone();
                    Some(async move {
                        let issue = api.status_issue(&message).await.ok()??;
                        let responsible = issue.assigned_to(&login)
                            || (mention.direct && issue.assignees.is_empty());
                        (responsible && !issue.closed && Some(issue.number) == message.number)
                            .then_some((key, mention))
                    })
                })
                .take(MAX_ISSUES);
            let mut reads = JoinSet::new();
            loop {
                for check in checks.by_ref().take(MAX_CONCURRENT - reads.len()) {
                    reads.spawn(check);
                }
                match reads.join_next().await {
                    Some(Ok(Some((key, mention)))) => {
                        zombies.insert(key, mention);
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        };
        let _ = tokio::time::timeout(STATUS_TIMEOUT, verify).await;

        // The GET can outlast an entire new run. Only apply its result to the
        // same dispatch, still inactive in the snapshot used for rendering.
        let mut view = self.local_status(detail)?;
        for thread in &mut view.threads {
            if let Some(verified) = zombies.get(&thread.key)
                && view.inactive.get(&thread.key) == Some(verified)
            {
                thread.state = ThreadState::Zombie;
            }
        }
        status::sort_threads(&mut view.threads);
        Ok((view.threads, view.detail))
    }

    fn local_status(&self, detail: Option<&str>) -> Result<LocalStatus> {
        let mut snapshot = self.inner.sessions.status_snapshot(true, detail)?;
        let detail = snapshot.detail.take();
        let mut mentions = std::mem::take(&mut snapshot.mentions);
        let threads = self.thread_snapshot(snapshot, false);

        // The session key already folds linked PRs onto the issue. Suppress
        // warnings across every user before narrowing the view to one row.
        let mut suppress = |key: &str| {
            mentions.remove(&status::conversation_key(key).to_ascii_lowercase());
        };
        for thread in &threads {
            if thread.state.active() {
                suppress(&thread.key);
            }
        }
        {
            let admissions = self.inner.admissions.lock().unwrap();
            for key in admissions.waiting.values().chain(&admissions.executing) {
                suppress(key);
            }
        }

        Ok(LocalStatus {
            threads,
            detail,
            inactive: mentions.into_values().collect(),
        })
    }
}

struct LocalStatus {
    threads: Vec<ThreadStatus>,
    detail: Option<Session>,
    inactive: HashMap<String, IssueMention>,
}

impl ThreadStatus {
    fn issue_lookup(&self) -> Option<ForgeMessage> {
        let (kind, _) = status::conversation_key(&self.key).split_once(':')?;
        let forge = match kind {
            "forgejo" => ForgeKind::Forgejo,
            "gitea" => ForgeKind::Gitea,
            "github" => ForgeKind::GitHub,
            "gitlab" => ForgeKind::GitLab,
            _ => return None,
        };
        let repo = &self.repository;
        if repo.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || !part
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_.".contains(c))
        }) {
            return None;
        }
        let message = ForgeMessage {
            forge,
            repository: repo.clone(),
            number: Some(self.number.filter(|n| *n > 0)?),
            location: self.location.parse().ok()?,
            is_pull_request: false,
            body: String::new(),
            author: String::new(),
            event: "status".into(),
            comment_id: None,
            review_id: None,
            linked_issue: None,
            title: None,
            reply_target: Default::default(),
        };
        (SessionStore::key(&message, None) == status::conversation_key(&self.key))
            .then_some(message)
    }
}
