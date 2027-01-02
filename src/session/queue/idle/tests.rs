use super::super::tests::{explicit_config, message, wait_for_capacity, wait_for_drain};
use super::*;
use crate::session::ThreadState;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct Forge {
    comments: Mutex<Vec<ForgeMessage>>,
    owner: Mutex<String>,
    child: Mutex<Option<Issue>>,
    indirect: Mutex<Option<Issue>>,
    closed: AtomicBool,
    uncertain: AtomicBool,
    fail_read: AtomicBool,
    reads: AtomicUsize,
    author_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    race: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Forge {
    fn add(&self, mut m: ForgeMessage, author: &str, body: &str) -> ForgeMessage {
        m.body = body.into();
        m.author = author.into();
        m.event = "issue_comment".into();
        let mut comments = self.comments.lock().unwrap();
        m.comment_id = Some(comments.len() as i64 + 1);
        comments.push(m.clone());
        m
    }

    fn reminders(&self) -> Vec<ForgeMessage> {
        self.comments
            .lock()
            .unwrap()
            .iter()
            .filter(|m| marked(&m.body))
            .cloned()
            .collect()
    }
}

#[async_trait]
impl ForgeApi for Forge {
    async fn issue(&self, m: &ForgeMessage) -> Result<Option<Issue>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self.fail_read.swap(false, Ordering::Relaxed) {
            return Err(BotError::ForgeApi("503 Service Unavailable".into()));
        }
        if m.number == Some(2) {
            return Ok(self.child.lock().unwrap().clone());
        }
        if m.number == Some(3) {
            return Ok(self.indirect.lock().unwrap().clone());
        }
        let owner = self.owner.lock().unwrap().clone();
        Ok(Some(Issue {
            number: m.number.unwrap(),
            closed: self.closed.load(Ordering::Relaxed),
            closed_at: None,
            assignees: (!owner.is_empty()).then_some(owner).into_iter().collect(),
            author: "alice".into(),
            body: if m.is_pull_request {
                "Closes o/r#1".into()
            } else {
                String::new()
            },
            title: None,
        }))
    }
    async fn pull_request_author(&self, _: &ForgeMessage) -> Result<Option<String>> {
        let gate = self.author_gate.lock().unwrap().take();
        if let Some((ready, release)) = gate {
            ready.send(()).unwrap();
            release.await.unwrap();
        }
        Ok(Some("alice".into()))
    }

    async fn idle_snapshot(
        &self,
        m: &ForgeMessage,
        _reviewer: Option<&str>,
    ) -> Result<Option<(Issue, Vec<IssueComment>)>> {
        let Some(issue) = self.issue(m).await? else {
            return Ok(None);
        };
        Ok(Some((issue, self.issue_comments(m).await?)))
    }
    async fn issues_for(&self, m: &ForgeMessage, relation: Issues) -> Result<Vec<Issue>> {
        match (relation, m.number) {
            (Issues::Dependencies, Some(1)) => {
                Ok(self.child.lock().unwrap().clone().into_iter().collect())
            }
            (Issues::Dependencies, Some(2)) => {
                Ok(self.indirect.lock().unwrap().clone().into_iter().collect())
            }
            _ => Ok(vec![]),
        }
    }
    async fn task_prerequisites(&self, m: &ForgeMessage, _: &str) -> Result<HashSet<u64>> {
        assert_eq!(m.number, Some(2));
        Ok(HashSet::from([3]))
    }
    async fn conversation(&self, m: &ForgeMessage) -> Result<Vec<(String, String)>> {
        Ok(self
            .issue_comments(m)
            .await?
            .into_iter()
            .map(|c| (c.author, c.body))
            .collect())
    }
    async fn issue_comments(&self, m: &ForgeMessage) -> Result<Vec<IssueComment>> {
        if let Some(race) = self.race.lock().unwrap().take() {
            race();
        }
        Ok(self
            .comments
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.number == m.number)
            .map(|c| IssueComment {
                id: c.comment_id,
                author: c.author.clone(),
                body: c.body.clone(),
                edited: false,
            })
            .collect())
    }
    async fn post_issue_comment(&self, m: &ForgeMessage, body: &str) -> Result<()> {
        let sender = if body.starts_with("@worker ") {
            "shylock-reviewer"
        } else {
            "worker"
        };
        self.add(m.clone(), sender, body);
        if self.uncertain.swap(false, Ordering::Relaxed) {
            return Err(BotError::ForgeApi("response lost".into()));
        }
        Ok(())
    }
    async fn post_comment(&self, _: &url::Url, body: &str) -> Result<()> {
        assert!(body.contains("terminated by an administrator"), "{body}");
        Ok(())
    }
}

struct AgentStub;
#[async_trait]
impl Agent for AgentStub {
    fn name(&self) -> &str {
        "custom"
    }
    async fn run(&self, request: &AgentRequest, _: &AgentContext) -> Result<AgentOutcome> {
        if request.message == "hold" {
            std::future::pending::<()>().await;
        }
        if request.message == "fail" {
            return Ok(AgentOutcome::failure("failed", Duration::ZERO));
        }
        Ok(AgentOutcome::success("ok", Duration::ZERO))
    }
}

fn setup(dir: &std::path::Path) -> (Config, Arc<Forge>) {
    let mut config = explicit_config(dir);
    config.session.recover = false;
    config.policy.allowed_users = vec!["alice".into()];
    let forge = config.forges.forgejo.as_mut().unwrap();
    forge.bot_username = Some("worker".into());
    forge.token = Some("worker-token".into());
    let reviewer = config.users.get_mut("shylock-reviewer").unwrap();
    reviewer.token = Some("peer-token".into());
    reviewer.agent = Some("custom".into());
    let api = Arc::new(Forge::default());
    *api.owner.lock().unwrap() = "worker".into();
    (config, api)
}

fn start(config: &Config, api: &Arc<Forge>) -> Arc<Dispatcher> {
    start_with(config, api.clone())
}

fn start_with(config: &Config, api: Arc<dyn ForgeApi>) -> Arc<Dispatcher> {
    let mut registry = crate::agent::fixtures::registry(config);
    registry.insert_for_test("custom", Arc::new(AgentStub));
    Dispatcher::new(
        Arc::new(config.clone()),
        Arc::new(registry),
        Arc::new(SessionStore::open(&config.session.dir).unwrap()),
        api,
        Policy::new(&config.policy),
    )
    .unwrap()
}

async fn submit(d: &Dispatcher, m: ForgeMessage) -> Result<Option<Uuid>> {
    let (mention, agent) = d.route(&m)?.unwrap();
    d.submit(m, mention, &agent).await
}

async fn run(d: &Dispatcher, m: ForgeMessage) -> i64 {
    assert!(submit(d, m).await.unwrap().is_some());
    wait_for_drain(&d.inner.sessions).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while d.inner.busy_workers.load(Ordering::SeqCst) > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    d.database()
        .read(|db| Ok(db.query_row("SELECT max(activity) FROM idle_receipts", [], |r| r.get(0))?))
        .unwrap()
}

#[tokio::test]
async fn spaced_follow_ups_survive_replay_and_end_in_one_pet_warning() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.pet.url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut alerts) = mpsc::unbounded_channel();
    let router = axum::Router::new().route(
        "/v1/alerts",
        axum::routing::post(
            move |axum::Json(alert): axum::Json<serde_json::Value>| async move {
                tx.send(alert).unwrap();
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            },
        ),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let d = start(&config, &api);
    let request = api.add(
        message("o/r"),
        "alice",
        "@worker --agent=custom --model=chosen implement",
    );
    let t = run(&d, request.clone()).await;
    for i in 1..=3 {
        let deadline = t + i as i64 * 60000;
        d.check_idle(deadline - 1000).await.unwrap();
        assert_eq!(api.reminders().len(), i - 1);
        d.check_idle(deadline).await.unwrap();
        let posts = api.reminders();
        assert_eq!(posts.len(), i);
        assert!(posts[i - 1].body.starts_with("@worker Please continue"));
        assert_eq!(d.sessions()[0].runs.len(), i);
        run(&d, posts[i - 1].clone()).await;
        assert_eq!(submit(&d, posts[i - 1].clone()).await.unwrap(), None);
        let session = &d.sessions()[0];
        assert_eq!(session.runs.len(), i + 1);
        let saved = d
            .inner
            .sessions
            .try_conversation_selection(&request, Some("shylock-bot"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.model.as_deref(), Some("chosen"));
        assert_eq!(saved.agent, "custom");
        assert!(!session.runs[i].prompt.as_ref().unwrap().contains(MARK));
        assert!(
            session.runs[i]
                .prompt
                .as_ref()
                .unwrap()
                .contains("Please continue")
        );
        api.add(request.clone(), "worker", "forge-bot: running");
    }
    d.check_idle(t + 239999).await.unwrap();
    assert!(alerts.try_recv().is_err());
    d.check_idle(t + 240000).await.unwrap();
    let alert = tokio::time::timeout(Duration::from_secs(2), alerts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alert["url"], "http://localhost:3000/o/r/issues/1");
    assert!(
        alert["body"]
            .as_str()
            .unwrap()
            .contains("@worker received 3")
    );
    drop(d);
    let d = start(&config, &api);
    d.check_idle(t + 300000).await.unwrap();
    assert!(alerts.try_recv().is_err());
    assert_eq!(api.reminders().len(), 3);
    let fresh = api.add(request, "alice", "@worker try again");
    let t = run(&d, fresh).await;
    d.check_idle(t + 60000).await.unwrap();
    assert_eq!(api.reminders().len(), 4);
    assert!(api.reminders()[3].body.ends_with(":1 -->"));
}

#[tokio::test]
async fn ambiguous_write_reconciles_before_retry_and_restart_deduplicates_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.session.idle_timeout_secs = 7;
    config.session.idle_mention_limit = 1;
    let d = start(&config, &api);
    let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    api.uncertain.store(true, Ordering::Relaxed);
    d.check_idle(t + 6999).await.unwrap();
    assert!(api.reminders().is_empty());
    d.check_idle(t + 7000).await.unwrap();
    let post = api.reminders()[0].clone();
    drop(d);
    let d = start(&config, &api);
    d.check_idle(t + 14000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
    let mut spoof = post.clone();
    spoof.author = "alice".into();
    assert!(matches!(
        submit(&d, spoof).await,
        Err(BotError::Unauthorized(_))
    ));
    run(&d, post.clone()).await;
    drop(d);
    let d = start(&config, &api);
    assert_eq!(submit(&d, post).await.unwrap(), None);
    assert_eq!(d.sessions()[0].runs.len(), 2);
    d.check_idle(t + 21000).await.unwrap();
    d.check_idle(t + 28000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
}

#[tokio::test]
async fn latest_user_and_original_pr_survive_linking_and_other_users_activity() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    let pr = pull(&api);
    let t = run(&d, api.add(pr.clone(), "alice", "@shylock-reviewer review")).await;
    let id = Uuid::new_v4();
    let key = SessionStore::key(&pr, Some("shylock-bot"));
    d.inner.admissions.lock().unwrap().waiting.insert(id, key);
    d.check_idle(t + 60000).await.unwrap();
    assert!(api.reminders().is_empty());
    d.inner.admissions.lock().unwrap().waiting.remove(&id);
    let old = SessionStore::object_key(&pr, Some("shylock-bot"));
    d.inner
        .admissions
        .lock()
        .unwrap()
        .executing
        .insert(old.clone());
    d.check_idle(t + 120000).await.unwrap();
    assert!(api.reminders().is_empty());
    d.inner.settle_idle(&old);
    d.check_idle(t + 180000).await.unwrap();
    let posts = api.reminders();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].body.starts_with("@shylock-reviewer "));
    assert_eq!(
        posts[0].location.as_str(),
        "http://localhost:3000/else/project/pulls/12"
    );
    assert_eq!(posts[0].reply_target, ReplyTarget::Conversation);
    run(&d, posts[0].clone()).await;
    api.closed.store(true, Ordering::Relaxed);
    d.check_idle(t + 240000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
}

#[tokio::test]
async fn defer_on_revoked_authority_missing_tokens_bad_reads_ownership_and_closure_race() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    drop(d);
    let mut changed = config.clone();
    changed.policy.allowed_users = vec!["other".into()];
    start(&changed, &api).check_idle(t + 60000).await.unwrap();
    let mut changed = config.clone();
    changed.users.get_mut("shylock-reviewer").unwrap().token = None;
    start(&changed, &api).check_idle(t + 120000).await.unwrap();
    let d = start(&config, &api);
    api.fail_read.store(true, Ordering::Relaxed);
    d.check_idle(t + 180000).await.unwrap();
    api.fail_read.store(false, Ordering::Relaxed);
    *api.owner.lock().unwrap() = "someone".into();
    d.check_idle(t + 240000).await.unwrap();
    *api.owner.lock().unwrap() = "worker".into();
    let inner = d.inner.clone();
    *api.race.lock().unwrap() = Some(Box::new(move || {
        inner.admissions.lock().unwrap().waiting.insert(
            Uuid::new_v4(),
            SessionStore::key(&message("o/r"), Some("shylock-reviewer")),
        );
    }));
    d.check_idle(t + 300000).await.unwrap();
    d.inner.admissions.lock().unwrap().waiting.clear();
    let closing = api.clone();
    *api.race.lock().unwrap() = Some(Box::new(move || {
        closing.closed.store(true, Ordering::Relaxed)
    }));
    d.check_idle(t + 360000).await.unwrap();
    assert!(api.reminders().is_empty());
}

#[tokio::test]
async fn navigator_discussion_waits_on_children_and_stays_a_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Navigator;
    *api.owner.lock().unwrap() = "shylock-reviewer".into();
    let d = start(&config, &api);
    let t = run(
        &d,
        api.add(
            message("o/r"),
            "alice",
            "@shylock-reviewer --follow-up check",
        ),
    )
    .await;
    let mut child = api.issue(&message("o/r")).await.unwrap().unwrap();
    child.number = 2;
    child.assignees = vec!["worker".into()];
    *api.child.lock().unwrap() = Some(child);
    d.check_idle(t + 60000).await.unwrap();
    assert!(api.reminders().is_empty());
    api.child.lock().unwrap().as_mut().unwrap().closed = true;
    d.check_idle(t + 120000).await.unwrap();
    let post = api.reminders()[0].clone();
    assert!(post.body.starts_with("@shylock-reviewer --follow-up "));
    run(&d, post).await;
    assert_eq!(d.sessions()[0].runs.len(), 2);
}

#[tokio::test]
async fn active_and_cancelled_runs_never_generate_reminders() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    let request = api.add(message("o/r"), "alice", "@worker hold");
    let key = SessionStore::key(&request, Some("shylock-bot"));
    submit(&d, request).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !d.inner.running.lock().unwrap().contains_key(&key) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let t = Utc::now().timestamp_millis();
    d.check_idle(t + 60000).await.unwrap();
    assert!(d.terminate(&key));
    wait_for_drain(&d.inner.sessions).await;
    drop(d);
    start(&config, &api).check_idle(t + 120000).await.unwrap();
    assert!(api.reminders().is_empty());
}

#[tokio::test]
async fn planner_reconciles_before_reminding_and_open_child_is_independent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Planner;
    *api.owner.lock().unwrap() = "shylock-reviewer".into();
    let d = start(&config, &api);
    let parent = api.add(message("o/r"), "alice", "@shylock-reviewer plan");
    run(&d, parent.clone()).await;
    let mut child = api.issue(&parent).await.unwrap().unwrap();
    child.number = 2;
    child.assignees = vec!["worker".into()];
    *api.child.lock().unwrap() = Some(child);
    let mut work = message("o/r");
    work.number = Some(2);
    work.location.set_path("/o/r/issues/2");
    let t = run(&d, api.add(work, "shylock-reviewer", "@worker implement")).await;
    d.check_idle(t + 60000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
    assert_eq!(api.reminders()[0].number, Some(2));
    api.child.lock().unwrap().as_mut().unwrap().closed = true;
    d.check_idle(t + 120000).await.unwrap();
    wait_for_drain(&d.inner.sessions).await;
    assert_eq!(api.reminders().len(), 1);
    let session = d
        .session(&SessionStore::key(&parent, Some("shylock-reviewer")))
        .unwrap();
    assert_eq!(session.runs.len(), 2);
    assert!(
        session.runs[1]
            .prompt
            .as_ref()
            .unwrap()
            .contains("Closed dependencies [2]")
    );
}

#[tokio::test]
async fn indirect_blockers_prevent_the_first_orchestrator_reminder() {
    check_indirect_blockers(false).await;
}

#[tokio::test]
async fn indirect_blockers_prevent_delivery_of_a_stale_orchestrator_reminder() {
    check_indirect_blockers(true).await;
}

async fn check_indirect_blockers(already_posted: bool) {
    for reopened in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, api) = setup(dir.path());
        for (login, role) in [
            ("lead", UserRole::Orchestrator),
            ("plan", UserRole::Planner),
        ] {
            let mut user = config.users["shylock-reviewer"].clone();
            user.role = role;
            config.users.insert(login.into(), user);
        }
        *api.owner.lock().unwrap() = "lead".into();
        let d = start(&config, &api);
        let parent = api.add(message("o/r"), "alice", "@lead coordinate");
        let t = run(&d, parent.clone()).await;
        if already_posted {
            d.check_idle(t + 60000).await.unwrap();
            assert_eq!(api.reminders().len(), 1);
        }
        let mut child = api.issue(&parent).await.unwrap().unwrap();
        child.author = "lead".into();
        child.assignees = vec!["worker".into()];
        child.number = 2;
        child.closed = true;
        *api.child.lock().unwrap() = Some(child.clone());
        child.number = 3;
        child.closed = !reopened;
        *api.indirect.lock().unwrap() = Some(child);
        let mut task = message("o/r");
        task.number = Some(3);
        api.add(task.clone(), "lead", "@worker implement");
        if !reopened {
            api.add(task, "worker", "Implementation PR: #7");
        }
        if already_posted {
            submit(&d, api.reminders()[0].clone())
                .await
                .unwrap()
                .unwrap();
            wait_for_drain(&d.inner.sessions).await;
        } else {
            d.check_idle(t + 60000).await.unwrap();
            assert!(api.reminders().is_empty());
        }
        assert_eq!(
            d.session(&SessionStore::key(&parent, Some("lead")))
                .unwrap()
                .runs
                .len(),
            1
        );
    }
}

fn pull(api: &Forge) -> ForgeMessage {
    *api.owner.lock().unwrap() = "shylock-reviewer".into();
    let mut pr = message("else/project");
    pr.location = "http://localhost:3000/else/project/pulls/12#issuecomment-1"
        .parse()
        .unwrap();
    pr.number = Some(12);
    pr.is_pull_request = true;
    pr.linked_issue = crate::forge::forgejo_issue_ref("Closes o/r#1");
    pr
}

fn add_human(config: &mut Config) {
    config.users.insert(
        "alice".into(),
        crate::config::UserConfig {
            role: UserRole::Human,
            host_user: String::new(),
            agent: None,
            agent_model: None,
            token: None,
        },
    );
}

fn held(config: &Config, api: &Arc<Forge>) -> Arc<Dispatcher> {
    Dispatcher::with_sampler(
        Arc::new(config.clone()),
        Arc::new(crate::agent::fixtures::registry(config)),
        Arc::new(SessionStore::open(&config.session.dir).unwrap()),
        api.clone(),
        Policy::new(&config.policy),
        || crate::load::Readings {
            cpu_busy: Some(98.),
            ..Default::default()
        },
    )
    .unwrap()
}

#[tokio::test]
async fn repeat_dispatch_retires_a_linked_pr_receipt_created_after_admission() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    let hold = api.add(message("other/repo"), "alice", "@worker hold");
    let key = SessionStore::key(&hold, Some("shylock-bot"));
    submit(&d, hold).await.unwrap().unwrap();
    wait_for_capacity(&d, |capacity| capacity.busy == 1).await;

    let pr = pull(&api);
    *api.owner.lock().unwrap() = "worker".into();
    let pr_key = SessionStore::key(&pr, Some("shylock-bot"));
    for request in [
        api.add(pr, "alice", "@worker fix the PR"),
        api.add(message("o/r"), "alice", "@worker --repeat check"),
    ] {
        submit(&d, request).await.unwrap().unwrap();
    }
    assert_eq!(d.capacity().queued, 2);
    assert!(d.terminate(&key));
    wait_for_drain(&d.inner.sessions).await;
    wait_for_capacity(&d, |capacity| capacity.busy == 0).await;
    let runs = d.inner.sessions.get(&pr_key).unwrap().runs;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].message.as_deref(), Some("fix the PR"));
    assert!(runs[1].repeat);
    assert!(runs.iter().all(|run| run.success == Some(true)));
    d.check_idle(Utc::now().timestamp_millis() + 120000)
        .await
        .unwrap();
    assert!(api.reminders().is_empty());
}

#[tokio::test]
async fn repeat_leaves_the_open_issue_quiet_until_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    let repeat = api.add(message("o/r"), "alice", "@worker --repeat check");
    submit(&d, repeat).await.unwrap().unwrap();
    wait_for_drain(&d.inner.sessions).await;
    drop(d);
    let d = start(&config, &api);
    d.check_idle(t + 120000).await.unwrap();
    assert!(api.reminders().is_empty());
    let t = run(&d, api.add(message("o/r"), "alice", "@worker follow up")).await;
    d.check_idle(t + 120000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
}

#[tokio::test]
async fn slow_poll_does_not_lose_a_confirmed_intermediate_post() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.session.idle_timeout_secs = 2;
    let d = start(&config, &api);
    let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    d.check_idle(t + 2000).await.unwrap();
    let post = api.reminders()[0].clone();
    d.check_idle(t + 15000).await.unwrap();
    assert_eq!(api.reminders().len(), 1);
    run(&d, post.clone()).await;
    assert_eq!(submit(&d, post).await.unwrap(), None);
    assert_eq!(d.sessions()[0].runs.len(), 2);
    d.check_idle(t + 17000).await.unwrap();
    assert_eq!(api.reminders().len(), 2);
}

#[tokio::test]
async fn delayed_review_rechecks_live_pull_and_original_request() {
    for merged in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (config, api) = setup(dir.path());
        let d = start(&config, &api);
        let t = run(&d, api.add(pull(&api), "alice", "@shylock-reviewer review")).await;
        d.check_idle(t + 60000).await.unwrap();
        let post = api.reminders()[0].clone();
        if merged {
            api.closed.store(true, Ordering::Relaxed);
        } else {
            api.comments.lock().unwrap()[0].body.clear();
        }
        submit(&d, post).await.unwrap().unwrap();
        wait_for_drain(&d.inner.sessions).await;
        assert_eq!(d.sessions()[0].runs.len(), 1);
    }
}

#[tokio::test]
async fn recovered_peer_reminder_rechecks_revoked_original_caller() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    let d = start(&config, &api);
    let t = run(&d, api.add(pull(&api), "alice", "@shylock-reviewer review")).await;
    d.check_idle(t + 60000).await.unwrap();
    drop(d);
    let d = held(&config, &api);
    submit(&d, api.reminders()[0].clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.inner.sessions.pending_jobs().unwrap().len(), 1);
    drop(d);
    config.session.recover = true;
    config.policy.allowed_users = vec!["other".into()];
    let d = start(&config, &api);
    wait_for_drain(&d.inner.sessions).await;
    assert_eq!(d.sessions()[0].runs.len(), 1);
}

#[tokio::test]
async fn reviewer_replies_to_original_caller_instead_of_transport_sender() {
    for (caller, route) in [
        ("alice", "without mentions."),
        ("builder", "Start with @builder only"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, api) = setup(dir.path());
        add_human(&mut config);
        let mut builder = config.users["shylock-bot"].clone();
        builder.role = UserRole::Planner;
        config.users.insert("builder".into(), builder);
        let d = start(&config, &api);
        let t = run(&d, api.add(pull(&api), caller, "@shylock-reviewer review")).await;
        d.check_idle(t + 60000).await.unwrap();
        let post = api.reminders()[0].clone();
        assert_eq!(post.author, "worker");
        run(&d, post).await;
        let session = &d.sessions()[0];
        let prompt = session.runs[1].prompt.as_ref().unwrap();
        assert!(
            prompt.contains(route) && !prompt.contains("@worker") && !prompt.contains("@alice"),
            "{prompt}"
        );
    }
}

#[tokio::test]
async fn later_navigator_step_starts_a_full_quiet_interval_on_the_goal() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Navigator;
    *api.owner.lock().unwrap() = "shylock-reviewer".into();
    let d = held(&config, &api);
    let goal = api.add(message("o/r"), "alice", "@shylock-reviewer research");
    submit(&d, goal).await.unwrap().unwrap();
    let mut job = d.inner.sessions.pending_jobs().unwrap().pop().unwrap();
    let sequence = job.navigator.as_ref().unwrap().id;
    drop(d);
    let d = start(&config, &api);
    let store = &d.inner.sessions;
    for n in [10, 11] {
        job.id = Uuid::new_v4();
        job.message.number = Some(n);
        job.message.location.set_path(&format!("/o/r/issues/{n}"));
        store.save_job(&job).unwrap();
        store.begin_dispatch(&job, false).unwrap();
        store
            .record_dispatch(&job, "custom", "research", 1, false)
            .unwrap();
        d.database()
            .write(|db| {
                db.execute("UPDATE idle_receipts SET activity=0", [])?;
                Ok(())
            })
            .unwrap();
        store
            .finish(
                &job.session_key(),
                job.id,
                "custom",
                &AgentOutcome::success("ok", Duration::ZERO),
            )
            .unwrap();
        if n == 10 {
            d.inner.settle_idle(&job.session_key());
        }
    }
    let now = Utc::now().timestamp_millis();
    d.check_idle(now).await.unwrap();
    assert!(api.reminders().is_empty());
    store.archive_navigation(sequence).unwrap();
    d.inner.settle_idle(&job.session_key());
    let t: i64 = d
        .database()
        .read(|db| Ok(db.query_row("SELECT activity FROM idle_receipts", [], |r| r.get(0))?))
        .unwrap();
    assert!(t >= now);
    d.check_idle(t + 59999).await.unwrap();
    assert!(api.reminders().is_empty());
    d.check_idle(t + 60000).await.unwrap();
    let post = api.reminders()[0].clone();
    assert_eq!(post.number, Some(1));
    assert!(post.body.starts_with("@shylock-reviewer --follow-up "));
}

async fn review_server(
    config: &mut Config,
    reviews: Arc<Mutex<Value>>,
    comments: Arc<Mutex<Value>>,
    inline: Arc<Mutex<Value>>,
) -> (tokio::task::JoinHandle<()>, mpsc::UnboundedReceiver<Value>) {
    use axum::{Json, Router, routing::get};
    let head = "a".repeat(40);
    let pull = json!({
        "base":{"repo":{"full_name":"else/project"}}, "head":{"sha":head},
        "number":12,"state":"open","merged":false,"body":"Closes o/r#1",
        "user":{"login":"alice"}
    });
    let read = |data: Arc<Mutex<Value>>| move || async move { Json(data.lock().unwrap().clone()) };
    let (tx, posts) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/v1/repos/else/project/pulls/12",
            get(move || async move { Json(pull) }),
        )
        .route(
            "/api/v1/repos/else/project/pulls/12/reviews",
            get(read(reviews)),
        )
        .route(
            "/api/v1/repos/else/project/pulls/12/reviews/91/comments",
            get(read(inline)),
        )
        .route(
            "/api/v1/repos/else/project/issues/12/comments",
            get(read(comments)).post(move |Json(post): Json<Value>| async move {
                tx.send(post).unwrap();
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.forges.forgejo.as_mut().unwrap().base_url =
        format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (server, posts)
}

#[tokio::test]
async fn submitted_review_waits_for_human_help_and_other_approvals_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    add_human(&mut config);
    config.session.idle_mention_limit = 1;
    let mut request = pull(&api);
    request.author = "alice".into();
    request.body = "@shylock-reviewer review".into();
    request.event = "pull_request_comment".into();
    request.comment_id = None;
    request.review_id = Some(91);
    let d = start(&config, &api);
    let t = run(&d, request.clone()).await;
    drop(d);

    let head = "a".repeat(40);
    let reviews = Arc::new(Mutex::new(json!([{
        "id":91, "state":"COMMENT", "user":{"login":"alice"}, "body":request.body,
        "submitted_at":"2026-01-01T12:00:00Z","updated_at":"2026-01-01T12:01:00Z"
    }])));
    let help = |created: Value| {
        json!([{
            "id":4,"user":{"login":"shylock-reviewer"},"body":"@alice please help","created_at":created
        }])
    };
    let comments = Arc::new(Mutex::new(json!([])));
    let (server, mut posts) = review_server(
        &mut config,
        reviews.clone(),
        comments.clone(),
        Arc::new(Mutex::new(json!([]))),
    )
    .await;
    let restart = || {
        start_with(
            &config,
            Arc::new(HttpForgeApi::new(config.clone()).unwrap()),
        )
    };
    let d = restart();
    for (i, time) in [
        json!("2026-01-01T12:02:00Z"),
        json!("2026-01-01T12:01:00Z"),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        *comments.lock().unwrap() = help(time);
        d.check_idle(t + (i as i64 + 1) * 60000).await.unwrap();
        assert!(posts.try_recv().is_err());
    }

    // An older help request does not block. An approval by this reviewer
    // still does, without a pending merge retry or another reviewer's vote.
    *comments.lock().unwrap() = help(json!("2026-01-01T12:00:30Z"));
    reviews.lock().unwrap().as_array_mut().unwrap().push(json!({
        "id":92,"state":"APPROVED","user":{"login":"shylock-reviewer"},
        "commit_id":head,"stale":false,"dismissed":false,"official":true
    }));
    d.check_idle(t + 240000).await.unwrap();
    drop(d);
    let d = restart();
    d.check_idle(t + 300000).await.unwrap();
    assert!(posts.try_recv().is_err());
    reviews.lock().unwrap()[1]["commit_id"] = json!("b".repeat(40));
    // A tied request is ambiguous. A tied acknowledgement is harmless.
    let mut tied = help(json!("2026-01-01T12:01:00Z"));
    tied[0]["user"]["login"] = json!("alice");
    tied[0]["body"] = json!("@shylock-reviewer review again");
    *comments.lock().unwrap() = tied.clone();
    d.check_idle(t + 360000).await.unwrap();
    assert!(posts.try_recv().is_err());
    tied[0]["user"]["login"] = json!("shylock-reviewer");
    tied[0]["body"] = json!("forge-bot: 🤖 On it — running agent **custom**.");
    *comments.lock().unwrap() = tied;
    d.check_idle(t + 420000).await.unwrap();
    assert!(
        posts.try_recv().unwrap()["body"]
            .as_str()
            .unwrap()
            .starts_with("@shylock-reviewer ")
    );

    *comments.lock().unwrap() = help(json!("2026-01-01T12:02:00Z"));
    d.check_idle(t + 480000).await.unwrap();
    assert!(!alerted(&d));
    *comments.lock().unwrap() = json!([]);
    d.check_idle(t + 540000).await.unwrap();
    assert!(alerted(&d));
    server.abort();
}

#[tokio::test]
async fn last_reminder_survives_transient_read_and_replay_without_prompting_a_human() {
    for late in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, api) = setup(dir.path());
        config.session.idle_mention_limit = 1;
        add_human(&mut config);
        let d = start(&config, &api);
        let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
        d.check_idle(t + 60000).await.unwrap();
        let post = api.reminders()[0].clone();
        if late {
            let next = api.clone();
            *api.race.lock().unwrap() = Some(Box::new(move || {
                next.fail_read.store(true, Ordering::Relaxed)
            }));
        } else {
            api.fail_read.store(true, Ordering::Relaxed);
        }
        let id = submit(&d, post.clone()).await.unwrap().unwrap();
        wait_for_drain(&d.inner.sessions).await;
        assert!(!api.fail_read.load(Ordering::Relaxed));
        assert_eq!(submit(&d, post).await.unwrap(), None);
        let session = &d.sessions()[0];
        assert_eq!(session.runs.len(), 2);
        assert_eq!(session.runs[1].job_id, id);
        let prompt = session.runs[1].prompt.as_ref().unwrap();
        assert!(
            prompt.contains("Please continue") && !prompt.contains("@alice"),
            "{prompt}"
        );
        assert_eq!(api.reminders().len(), 1);
    }
}

#[tokio::test]
async fn superseded_during_setup_never_sends_the_reminder() {
    for newer_request in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (config, api) = setup(dir.path());
        let d = start(&config, &api);
        let pr = pull(&api);
        let t = run(&d, api.add(pr.clone(), "alice", "@shylock-reviewer review")).await;
        d.check_idle(t + 60000).await.unwrap();
        let (ready, waiting) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        *api.author_gate.lock().unwrap() = Some((ready, gate));
        submit(&d, api.reminders()[0].clone())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        if newer_request {
            submit(&d, api.add(pr, "alice", "@shylock-reviewer fresh request"))
                .await
                .unwrap()
                .unwrap();
        } else {
            api.closed.store(true, Ordering::Relaxed);
        }
        release.send(()).unwrap();
        wait_for_drain(&d.inner.sessions).await;
        let session = &d.sessions()[0];
        assert_eq!(session.runs.len(), if newer_request { 2 } else { 1 });
        if newer_request {
            assert!(
                session.runs[1]
                    .prompt
                    .as_ref()
                    .unwrap()
                    .contains("fresh request")
            );
        }
        assert!(!session.runs.iter().any(|r| {
            r.prompt
                .as_deref()
                .unwrap_or_default()
                .contains("Please continue")
        }));
    }
}

#[tokio::test]
async fn dispatch_transaction_rolls_back_prompt_when_receipt_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let (config, api) = setup(dir.path());
    let d = start(&config, &api);
    let t = run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    d.check_idle(t + 60000).await.unwrap();
    drop(d);
    let d = held(&config, &api);
    submit(&d, api.reminders()[0].clone())
        .await
        .unwrap()
        .unwrap();
    let store = &d.inner.sessions;
    let job = store.pending_jobs().unwrap().pop().unwrap();
    store.begin_dispatch(&job, false).unwrap();
    submit(&d, api.add(message("o/r"), "alice", "@worker supersede"))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        store.record_dispatch(&job, "custom", "stale", 1, false),
        Err(BotError::Unauthorized(_))
    ));
    assert!(d.sessions()[0].runs[1].prompt.is_none());
}

fn alerted(d: &Dispatcher) -> bool {
    d.database()
        .read(|db| {
            Ok(db.query_row("SELECT alerted FROM idle_receipts", [], |r| {
                r.get::<_, bool>(0)
            })?)
        })
        .unwrap()
}

#[tokio::test]
async fn inline_human_wait_blocks_both_reminder_and_warning() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    add_human(&mut config);
    config.session.idle_mention_limit = 1;
    let mut request = api.add(pull(&api), "alice", "@shylock-reviewer review");
    request.comment_id = Some(10);
    request.reply_target = ReplyTarget::ReviewComment(crate::forge::ReviewCommentTarget {
        review_id: 91,
        path: "src/lib.rs".into(),
        line: 5,
        extra_lines_count: 0,
    });
    let d = start(&config, &api);
    let t = run(&d, request.clone()).await;
    drop(d);
    let inline = Arc::new(Mutex::new(json!([
        {"id":10,"user":{"login":"alice"},"body":request.body},
        {"id":12,"user":{"login":"shylock-reviewer"},"body":"@alice please help"}
    ])));
    let (server, mut posts) = review_server(
        &mut config,
        Arc::new(Mutex::new(json!([]))),
        Arc::new(Mutex::new(
            json!([{"id":9,"user":{"login":"alice"},"body":"@shylock-reviewer earlier"}]),
        )),
        inline.clone(),
    )
    .await;
    let d = start_with(
        &config,
        Arc::new(HttpForgeApi::new(config.clone()).unwrap()),
    );
    d.check_idle(t + 60000).await.unwrap();
    assert!(posts.try_recv().is_err());
    inline.lock().unwrap()[1]["id"] = json!(8);
    d.check_idle(t + 120000).await.unwrap();
    assert!(posts.try_recv().is_ok());
    inline.lock().unwrap()[1]["id"] = json!(12);
    d.check_idle(t + 180000).await.unwrap();
    assert!(!alerted(&d));
    inline.lock().unwrap().as_array_mut().unwrap().pop();
    d.check_idle(t + 240000).await.unwrap();
    assert!(alerted(&d));
    server.abort();
}

#[tokio::test]
async fn zombie_follows_live_issue_even_without_reminders_or_native_assignee() {
    for (work, success) in [("implement", true), ("fail", false)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut config, api) = setup(dir.path());
        config.session.idle_timeout_secs = 0;
        config.capacity.fallback = false;
        api.owner.lock().unwrap().clear();
        let d = start(&config, &api);
        run(
            &d,
            api.add(message("o/r"), "alice", &format!("@worker {work}")),
        )
        .await;
        let changes = || d.database().read(|db| Ok(db.total_changes())).unwrap();
        let before = changes();
        let status = || d.status_threads(None);
        let thread = status().await.unwrap().pop().unwrap();
        assert_eq!(thread.state, ThreadState::Zombie);
        assert_eq!(thread.last_success, Some(success));
        assert_eq!(thread.runs, 1);
        api.closed.store(true, Ordering::Relaxed);
        assert_eq!(status().await.unwrap()[0].state, ThreadState::Idle);
        api.closed.store(false, Ordering::Relaxed);
        *api.owner.lock().unwrap() = "somebody-else".into();
        assert_eq!(status().await.unwrap()[0].state, ThreadState::Idle);
        *api.owner.lock().unwrap() = "WORKER".into();
        api.fail_read.store(true, Ordering::Relaxed);
        assert_eq!(status().await.unwrap()[0].state, ThreadState::Idle);
        assert_eq!(status().await.unwrap()[0].state, ThreadState::Zombie);
        assert_eq!(changes(), before);
        assert!(api.reminders().is_empty());
    }
}

#[tokio::test]
async fn zombie_belongs_only_to_the_latest_issue_recipient_after_linked_work() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.session.idle_timeout_secs = 0;
    let d = start(&config, &api);
    run(
        &d,
        api.add(message("o/r"), "alice", "@shylock-reviewer discuss"),
    )
    .await;
    run(
        &d,
        api.add(message("o/r"), "shylock-reviewer", "@worker implement"),
    )
    .await;
    let mut pr = pull(&api);
    pr.linked_issue = crate::forge::forgejo_issue_ref("Closes O/R#1");
    *api.owner.lock().unwrap() = "worker".into();
    let review_key = SessionStore::key(&pr, Some("shylock-reviewer"));
    submit(&d, api.add(pr, "alice", "@shylock-reviewer hold"))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !d.inner.running.lock().unwrap().contains_key(&review_key) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let reads = api.reads.load(Ordering::Relaxed);
    let threads = d.status_threads(None).await.unwrap();
    assert_eq!(threads[0].state, ThreadState::Running);
    assert!(threads[1..].iter().all(|t| t.state == ThreadState::Idle));
    assert_eq!(api.reads.load(Ordering::Relaxed), reads);
    assert!(d.terminate(&review_key));
    wait_for_drain(&d.inner.sessions).await;
    drop(d);

    let d = held(&config, &api);
    let reads = api.reads.load(Ordering::Relaxed);
    let threads = d.status_threads(None).await.unwrap();
    assert_eq!(api.reads.load(Ordering::Relaxed), reads + 1);
    assert_eq!(threads[0].state, ThreadState::Zombie);
    assert_eq!(threads[0].worker.as_deref(), Some("worker"));
    assert!(threads[1..].iter().all(|t| t.state == ThreadState::Idle));
    api.owner.lock().unwrap().clear();
    assert!(
        d.status_threads(None)
            .await
            .unwrap()
            .iter()
            .all(|t| t.state == ThreadState::Idle)
    );
    *api.owner.lock().unwrap() = "worker".into();
    submit(
        &d,
        api.add(message("o/r"), "alice", "@shylock-reviewer check"),
    )
    .await
    .unwrap()
    .unwrap();
    let threads = d.status_threads(None).await.unwrap();
    assert_eq!(threads[0].state, ThreadState::Queued);
    assert!(threads[1..].iter().all(|t| t.state == ThreadState::Idle));
}

#[tokio::test]
async fn zombie_reads_are_bounded_and_scoped_to_the_requested_page() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.session.idle_timeout_secs = 0;
    let d = held(&config, &api);
    submit(&d, api.add(message("o/r"), "alice", "@worker work"))
        .await
        .unwrap()
        .unwrap();
    let mut job = d.inner.sessions.pending_jobs().unwrap().pop().unwrap();
    drop(d);
    let d = start(&config, &api);
    let store = &d.inner.sessions;
    for n in 10..=75 {
        job.message.number = Some(n);
        job.message.location.set_path(&format!("/o/r/issues/{n}"));
        store.begin_dispatch(&job, false).unwrap();
        // A setup failure on the newest issue has no dispatch.
        if n != 75 {
            store
                .record_dispatch(&job, "custom", "work", 1, false)
                .unwrap();
        }
        store
            .finish(
                &job.session_key(),
                job.id,
                "custom",
                &AgentOutcome::failure("failed", Duration::ZERO),
            )
            .unwrap();
        job.id = Uuid::new_v4();
    }

    let threads = d.status_threads(None).await.unwrap();
    assert_eq!(api.reads.load(Ordering::Relaxed), 64);
    assert_eq!(
        threads
            .iter()
            .filter(|t| t.state == ThreadState::Zombie)
            .count(),
        64
    );
    for n in [10, 75] {
        assert_eq!(
            threads.iter().find(|t| t.number == Some(n)).unwrap().state,
            ThreadState::Idle
        );
    }
    let filtered = d.status_threads(Some("o/r/issues/10")).await.unwrap();
    assert_eq!(filtered[0].number, Some(10));
    assert_eq!(filtered[0].state, ThreadState::Zombie);
    assert_eq!(api.reads.load(Ordering::Relaxed), 65);
}

#[tokio::test]
async fn zombie_survives_v3_upgrade_linked_review_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut config, api) = setup(dir.path());
    config.session.idle_timeout_secs = 0;
    let d = start(&config, &api);
    run(&d, api.add(message("o/r"), "alice", "@worker implement")).await;
    drop(d);

    // Recreate v3 with an actual issue receipt and no run-level provenance.
    let db = Connection::open(dir.path().join("forge-bot.db")).unwrap();
    db.execute_batch(
        "DROP INDEX runs_issue_mentions;
        UPDATE runs SET payload=json_remove(payload,'$.issue_mention');
        PRAGMA user_version=3;",
    )
    .unwrap();
    drop(db);

    let d = start(&config, &api);
    let pr = pull(&api);
    api.owner.lock().unwrap().clear();
    let (ready, waiting) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    *api.author_gate.lock().unwrap() = Some((ready, gate));
    let review = api.add(pr, "alice", "@shylock-reviewer review");
    tokio::join!(run(&d, review), async {
        tokio::time::timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        let threads = d.status_threads(None).await.unwrap();
        assert_eq!(threads[0].state, ThreadState::Running);
        assert_eq!(threads[1].state, ThreadState::Idle);
        release.send(()).unwrap();
    });
    assert_eq!(
        d.status_threads(None).await.unwrap()[0].state,
        ThreadState::Zombie
    );
    drop(d);
    let d = start(&config, &api);
    let threads = d.status_threads(None).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0].state, ThreadState::Zombie);
    assert_eq!(threads[0].worker.as_deref(), Some("worker"));
    assert_eq!(threads[1].state, ThreadState::Idle);
    assert_eq!(threads[1].last_success, Some(true));
}
