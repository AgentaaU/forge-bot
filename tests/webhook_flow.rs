//! End-to-end webhook flow tests.
//!
//! These exercise the whole path: signed HTTP webhook → Forgejo adapter →
//! mention extraction → policy → dispatcher → agent.

#[path = "support/agents.rs"]
mod fixtures;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use forge_bot::agent::AgentRegistry;
use forge_bot::config::{AgentConfig, Config, PolicyConfig, UserConfig, UserRole};
use forge_bot::forge::hmac_sha256_hex;
use forge_bot::forge_api::NoopForgeApi;
use forge_bot::session::{Dispatcher, SessionStore};

fn database(dir: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join("forge-bot.db")).unwrap()
}

fn block_inserts(dir: &std::path::Path, table: &str) {
    database(dir)
        .execute_batch(&format!(
            "CREATE TRIGGER fail BEFORE INSERT ON {table}
         BEGIN SELECT RAISE(ABORT,'test failure'); END"
        ))
        .unwrap();
}

fn receipts(dir: &std::path::Path) -> Vec<String> {
    database(dir)
        .prepare("SELECT key FROM auto_triggers ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn set_receipts(dir: &std::path::Path, keys: &[String]) {
    let mut conn = database(dir);
    let tx = conn.transaction().unwrap();
    tx.execute("DELETE FROM auto_triggers", []).unwrap();
    for key in keys {
        tx.execute("INSERT INTO auto_triggers(key) VALUES (?1)", [key])
            .unwrap();
    }
    tx.commit().unwrap();
}

const SECRET: &str = "hush";

const PAYLOAD: &str = r#"{
    "action": "created",
    "issue": {
        "number": 1,
        "title": "initial plan",
        "html_url": "http://forge.local:3000/shylock/forge-bot/issues/1"
    },
    "comment": {
        "id": 77,
        "body": "@shylock-bot --agent=custom please do the thing",
        "html_url": "http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-77",
        "user": {"login": "shylock"}
    },
    "repository": {"full_name": "shylock/forge-bot"},
    "sender": {"login": "shylock"}
}"#;

struct Harness {
    dispatcher: Arc<Dispatcher>,
    app: axum::Router,
    sessions: Arc<SessionStore>,
    agents: Arc<AgentRegistry>,
}

// Keep the account and workspace visible while removing the random test root.
fn snapshot_prompt(name: &str, dir: &tempfile::TempDir, prompt: &str) {
    insta::assert_snapshot!(name, prompt.replace(dir.path().to_str().unwrap(), "[root]"));
}

fn harness(dir: &std::path::Path) -> Harness {
    harness_with(dir, |_| {})
}

#[allow(clippy::field_reassign_with_default)]
fn harness_with(dir: &std::path::Path, configure: impl FnOnce(&mut Config)) -> Harness {
    harness_with_api(dir, configure, Arc::new(NoopForgeApi))
}

#[allow(clippy::field_reassign_with_default)]
fn harness_with_api(
    dir: &std::path::Path,
    configure: impl FnOnce(&mut Config),
    api: Arc<dyn forge_bot::forge_api::ForgeApi>,
) -> Harness {
    harness_with_sampler(dir, configure, api, || forge_bot::load::Readings {
        cpu_busy: Some(10.),
        memory_available: Some(80.),
        io_some_avg10: Some(0.),
    })
}

#[allow(clippy::field_reassign_with_default)]
fn harness_with_sampler(
    dir: &std::path::Path,
    configure: impl FnOnce(&mut Config),
    api: Arc<dyn forge_bot::forge_api::ForgeApi>,
    sampler: impl Fn() -> forge_bot::load::Readings + Send + Sync + 'static,
) -> Harness {
    let mut config = Config::default();
    config.bind = "127.0.0.1:0".into();
    config.auth = true;
    config.admin_token = Some("test-operator-token".into());
    config.policy.allow_all = true;
    config.workspace.enabled = false;
    config.workspace.root = dir.join("workspaces");
    config.reply.ack = false;
    config.reply.result = false;
    config.session.dir = dir.to_path_buf();
    config.session.workers = 1;
    config.agent_sequence = vec!["custom".into()];
    // The executor resolves explicit host_users at startup; give every test a
    // passwd fixture with the accounts the explicit-user test configures.
    let passwd = dir.join("passwd");
    std::fs::write(
        &passwd,
        format!(
            "agent:x:1000:1000::{}:/bin/bash\nreviewer:x:1001:1001::{}:/bin/bash\nplanner:x:1002:1002::{}:/bin/bash\n",
            dir.join("home/agent").display(),
            dir.join("home/reviewer").display(),
            dir.join("home/planner").display()
        ),
    )
    .unwrap();
    config.executor.passwd_file = passwd;
    config.executor.set_direct_for_tests();
    config.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: "http://forge.local:3000".into(),
        webhook_secret: Some(SECRET.into()),
        token: None,
        bot_username: Some("shylock-bot".into()),
        ..Default::default()
    });
    // Every run belongs to a configured user.
    config.users.insert(
        "default".into(),
        UserConfig {
            role: UserRole::Default,
            host_user: "agent".into(),
            agent: None,
            agent_model: None,
            token: None,
        },
    );
    // `cat` echoes the prompt, standing in for a real CLI agent.
    config.agents.overrides.insert(
        "custom".into(),
        AgentConfig {
            command: Some("cat".into()),
            ..Default::default()
        },
    );
    configure(&mut config);

    let config = Arc::new(config);
    let adapters = forge_bot::build_adapters(&config);
    let policy = forge_bot::build_policy(&config);
    let sessions = Arc::new(SessionStore::open(dir).unwrap());
    let agents = Arc::new(fixtures::registry(&config));
    let dispatcher = Dispatcher::with_sampler(
        config.clone(),
        agents.clone(),
        sessions.clone(),
        api,
        policy,
        sampler,
    )
    .unwrap();

    let mut state = forge_bot::webhook::AppState::new(
        config.clone(),
        adapters,
        agents.clone(),
        dispatcher.clone(),
    );
    state.forge_bot_exe = env!("CARGO_BIN_EXE_forge-bot");

    Harness {
        dispatcher,
        app: forge_bot::webhook::router(state),
        sessions,
        agents,
    }
}

fn signed_request(event: &str, payload: &str) -> Request<Body> {
    let signature = hmac_sha256_hex(SECRET.as_bytes(), payload.as_bytes());
    Request::builder()
        .method("POST")
        .uri("/webhooks/forgejo")
        .header("x-forgejo-event", event)
        .header("x-forgejo-signature", signature)
        .header("content-type", "application/json")
        .body(Body::from(payload.to_owned()))
        .unwrap()
}

fn pr_payload(mergeable: bool) -> Value {
    json!({
        "number": 7, "state": "open", "title": "Fix it", "body": "",
        "user": {"login": "shylock"},
        "mergeable": mergeable,
        "head": {"sha": "head123"},
        "base": {"sha": "base123", "ref": "main"}
    })
}

async fn mock_pr_api(pr: Value) -> (String, tokio::task::JoinHandle<()>) {
    let list = pr.clone();
    let app = Router::new()
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7",
            get(move || {
                let pr = pr.clone();
                async move { Json(pr) }
            }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls",
            get(move || async move { Json(vec![list]) }),
        )
        // A conversation comment on a PR is enriched by looking for a review
        // thread; an empty page tells the adapter there is none.
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7/reviews",
            get(|| async { Json(Vec::<Value>::new()) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

async fn assert_unsigned_rejected(app: &Router, event: &str, payload: &str) {
    let mut request = signed_request(event, payload);
    request.headers_mut().remove("x-forgejo-signature");
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

async fn accepted(app: &Router, event: &str, payload: &str) -> usize {
    let response = app
        .clone()
        .oneshot(signed_request(event, payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["accepted"]
        .as_u64()
        .unwrap() as usize
}

/// Wait for every queued job to finish so a test can inspect the session
/// records the runs produced.
async fn wait_for_jobs(sessions: &SessionStore) {
    for _ in 0..400 {
        if sessions.pending_jobs().unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("jobs did not drain");
}

fn configure_ci(config: &mut Config, url: &str) {
    config.policy.allow_all = false;
    config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
    config.policy.allowed_users = vec!["shylock".into()];
    let forgejo = config.forges.forgejo.as_mut().unwrap();
    forgejo.base_url = url.into();
    forgejo.token = Some("test".into());
}

#[tokio::test]
async fn ci_failure_requires_signature_and_current_open_pr_and_retries_denied_writes() {
    let dir = tempfile::tempdir().unwrap();
    let (db, url, server) = Workflow::start().await;
    {
        let mut s = db.0.lock().unwrap();
        s["pr"] = pr_payload(true);
        s["comments"]["7"] = json!([]);
    }
    let payload = json!({
        "action": "failure", "run": {
            "id": 88, "commit_sha": "merge123", "html_url": "https://forge.test/actions/runs/88",
            "repository": {"full_name": "shylock/forge-bot"},
            "event_payload": "{\"pull_request\":{\"number\":7,\"head\":{\"sha\":\"head123\"}}}"
        }
    })
    .to_string();
    let disabled = harness_with(dir.path(), |config| {
        configure_ci(config, &url);
        config.forges.forgejo.as_mut().unwrap().webhook_secret = None;
    });
    let response = disabled
        .app
        .clone()
        .oneshot(signed_request("action_run_failure", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let enabled = stale_harness(dir.path(), &url);
    assert_unsigned_rejected(&enabled.app, "action_run_failure", &payload).await;
    assert_eq!(db.0.lock().unwrap()["comments"]["7"], json!([]));

    // A denied write is retryable. A stale or closed PR must never be notified.
    db.0.lock().unwrap()["deny_comments"] = json!(true);
    let failed = enabled
        .app
        .clone()
        .oneshot(signed_request("action_run_failure", &payload))
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    db.0.lock().unwrap()["deny_comments"] = json!(false);
    let stale = payload.replace("head123", "oldhead");
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &stale).await,
        0
    );
    db.0.lock().unwrap()["pr"]["state"] = json!("closed");
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &payload).await,
        0
    );
    assert_eq!(db.0.lock().unwrap()["comments"]["7"], json!([]));

    db.0.lock().unwrap()["pr"]["state"] = json!("open");
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &payload).await,
        0
    );
    assert_eq!(
        db.0.lock().unwrap()["comments"]["7"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // A distinct run on the same head gets its own comment.
    let next = json!({"run":{"id":89, "index":42, "commit_sha":"head123",
        "repository":{"full_name":"shylock/forge-bot"}}});
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &next.to_string()).await,
        0
    );
    let s = db.0.lock().unwrap();
    let comments = s["comments"]["7"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert!(
        comments[1]["body"]
            .as_str()
            .unwrap()
            .contains(&format!("{url}/shylock/forge-bot/actions/runs/42"))
    );
    assert!(enabled.sessions.pending_jobs().unwrap().is_empty());
    server.abort();
}

fn ci_event() -> String {
    let trigger = json!({"pull_request":{"number":7, "user":{"login":"shylock"}}});
    json!({"run": {"id": 88, "commit_sha":"head123", "html_url":"https://forge.test/actions/runs/88",
        "repository":{"full_name":"shylock/forge-bot"},
        "event_payload": trigger.to_string()}}).to_string()
}

#[tokio::test]
async fn ci_skips_recorded_runs_and_requires_a_peer_for_the_default_creator() {
    let dir = tempfile::tempdir().unwrap();
    let mut pr = pr_payload(true);
    pr["user"]["login"] = json!("shylock-bot");
    let (url, server) = mock_pr_api(pr).await;
    SessionStore::open(dir.path()).unwrap();
    set_receipts(dir.path(), &["ci:shylock/forge-bot:88:7".into()]);
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let h = harness_with_api(dir.path(), |config| configure_ci(config, &url), api.clone());
    assert_eq!(accepted(&h.app, "action_run_failure", &ci_event()).await, 0);
    let new_run = ci_event().replace("88", "89");
    let response = h
        .app
        .oneshot(signed_request("action_run_failure", &new_run))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(api.comments().is_empty());
    assert!(h.sessions.pending_jobs().unwrap().is_empty());
    server.abort();
}

fn ci_comment(base: &str, id: u64, sender: &str, body: &str) -> String {
    let event = json!({
        "action":"created", "repository":{"full_name":"shylock/forge-bot"},
        "issue":{"number":7, "title":"Fix it", "pull_request":{},
                 "html_url":format!("{base}/shylock/forge-bot/pulls/7")}
    });
    thread_comment(event, id, sender, body).to_string()
}

#[tokio::test]
async fn failed_ci_mentions_only_the_live_creator_and_routes_once() {
    for (creator, sender, recipient) in [
        ("shylock", "shylock-bot", None),
        ("review-bot", "shylock-bot", Some("review-bot")),
        ("SHYLOCK-BOT", "review-bot", Some("default")),
    ] {
        let (db, base, server) = Workflow::start().await;
        {
            let mut s = db.0.lock().unwrap();
            s["pr"] = pr_payload(true);
            s["pr"]["user"]["login"] = json!(creator);
            s["comments"]["7"] = json!([]);
        }
        let dir = tempfile::tempdir().unwrap();
        let h = stale_harness(dir.path(), &base);
        // The payload always says shylock, even when the live creator is an agent.
        let event = ci_event();
        let results = tokio::join!(
            accepted(&h.app, "action_run_failure", &event),
            accepted(&h.app, "action_run_failure", &event)
        );
        assert_eq!(results, (0, 0));
        assert!(h.sessions.pending_jobs().unwrap().is_empty());

        // A fresh session directory must still recognize the published request.
        let restart = tempfile::tempdir().unwrap();
        let h = stale_harness(restart.path(), &base);
        assert_eq!(accepted(&h.app, "action_run_failure", &event).await, 0);
        let comment = {
            let s = db.0.lock().unwrap();
            let comments = s["comments"]["7"].as_array().unwrap();
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0]["user"]["login"], sender);
            let body = comments[0]["body"].as_str().unwrap();
            assert!(body.starts_with(&format!("@{creator} ")));
            assert_eq!(body.matches('@').count(), 1);
            assert!(body.contains("investigate"));
            assert!(body.contains("https://forge.test/actions/runs/88"));
            ci_comment(&base, 78, sender, body)
        };
        assert_eq!(
            accepted(&h.app, "issue_comment", &comment).await,
            usize::from(recipient.is_some())
        );
        assert_eq!(accepted(&h.app, "issue_comment", &comment).await, 0);
        let jobs = h.sessions.pending_jobs().unwrap();
        assert_eq!(jobs.len(), usize::from(recipient.is_some()));
        if let Some(user) = recipient {
            assert_eq!(jobs[0].user_id.as_deref(), Some(user));
            assert!(jobs[0].message.is_pull_request);
            assert_eq!(jobs[0].message.number, Some(7));
        }
        server.abort();
    }
}

#[tokio::test]
async fn ci_redelivery_after_sender_change_keeps_one_comment_and_one_job() {
    let (db, base, server) = Workflow::start().await;
    {
        let mut s = db.0.lock().unwrap();
        s["pr"] = pr_payload(true);
        s["pr"]["user"]["login"] = json!("shylock-bot");
        s["comments"]["7"] = json!([]);
    }
    let dir = tempfile::tempdir().unwrap();
    let planner = |config: &mut Config| {
        add_planner(config, "plan-bot");
        config.users.get_mut("plan-bot").unwrap().token = Some("planner-token".into());
    };
    let first = pr_harness(dir.path(), &base, planner);
    let event = ci_event();
    assert_eq!(accepted(&first.app, "action_run_failure", &event).await, 0);
    let comment = db.0.lock().unwrap()["comments"]["7"][0].clone();
    assert_eq!(comment["user"]["login"], "plan-bot");
    let delivery = ci_comment(&base, 78, "plan-bot", comment["body"].as_str().unwrap());
    assert_eq!(accepted(&first.app, "issue_comment", &delivery).await, 1);
    drop(first);

    // A new reviewer takes precedence over the planner for future requests.
    let second = pr_harness(dir.path(), &base, |config| {
        planner(config);
        add_reviewer(config);
    });
    assert_eq!(accepted(&second.app, "action_run_failure", &event).await, 0);
    let comments = db.0.lock().unwrap()["comments"]["7"].clone();
    for (i, posted) in comments.as_array().unwrap().iter().enumerate() {
        let delivery = ci_comment(
            &base,
            78 + i as u64,
            posted["user"]["login"].as_str().unwrap(),
            posted["body"].as_str().unwrap(),
        );
        assert_eq!(accepted(&second.app, "issue_comment", &delivery).await, 0);
    }
    assert_eq!(comments, json!([comment]));
    let jobs = second.sessions.pending_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].user_id.as_deref(), Some("default"));
    server.abort();
}

#[tokio::test]
async fn ci_marker_on_forge_requires_a_trusted_agent_but_can_outlive_sender_selection() {
    let (db, base, server) = Workflow::start().await;
    {
        let mut s = db.0.lock().unwrap();
        s["pr"] = pr_payload(true);
        s["pr"]["user"]["login"] = json!("shylock-bot");
        s["comments"]["7"] = json!([
            {"user":{"login":"PLAN-BOT"}, "body":"Earlier request\n\n<!-- forge-bot:ci:88 -->"},
            {"user":{"login":"shylock"}, "body":"Copied marker\n\n<!-- forge-bot:ci:89 -->"}
        ]);
    }
    let dir = tempfile::tempdir().unwrap();
    let h = pr_harness(dir.path(), &base, |config| {
        add_planner(config, "plan-bot");
        add_reviewer(config);
    });
    for event in [ci_event(), ci_event().replace("88", "89")] {
        assert_eq!(accepted(&h.app, "action_run_failure", &event).await, 0);
    }
    let s = db.0.lock().unwrap();
    let comments = s["comments"]["7"].as_array().unwrap();
    assert_eq!(comments.len(), 3);
    assert_eq!(comments[2]["user"]["login"], "review-bot");
    assert!(
        comments[2]["body"]
            .as_str()
            .unwrap()
            .contains("actions/runs/89")
    );
    server.abort();
}

#[tokio::test]
async fn ci_branch_failure_retries_only_the_blocked_pr_in_either_order() {
    for order in [[7, 8], [8, 7]] {
        let (db, base, server) = Workflow::start().await;
        {
            let mut s = db.0.lock().unwrap();
            s["pr"] = pr_payload(true);
            s["pr"]["user"]["login"] = json!("shylock-bot");
            s["replacement"] = pr_payload(true);
            s["replacement"]["number"] = json!(8);
            s["open_pulls"] = json!(order.map(|number| json!({"number":number})));
            s["comments"]["7"] = json!([]);
            s["comments"]["8"] = json!([]);
        }
        let dir = tempfile::tempdir().unwrap();
        let h = pr_harness(dir.path(), &base, |_| {});
        let event = json!({"run":{"id":88, "commit_sha":"head123",
            "repository":{"full_name":"shylock/forge-bot"}}})
        .to_string();
        for _ in 0..2 {
            let response = h
                .app
                .clone()
                .oneshot(signed_request("action_run_failure", &event))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let s = db.0.lock().unwrap();
            assert_eq!(s["comments"]["7"], json!([]));
            let human = s["comments"]["8"].as_array().unwrap();
            assert_eq!(human.len(), 1, "order {order:?}");
            assert!(human[0]["body"].as_str().unwrap().starts_with("@shylock "));
        }
        drop(h);
        let repaired = pr_harness(dir.path(), &base, add_reviewer);
        assert_eq!(
            accepted(&repaired.app, "action_run_failure", &event).await,
            0
        );
        let s = db.0.lock().unwrap();
        for pr in ["7", "8"] {
            assert_eq!(s["comments"][pr].as_array().unwrap().len(), 1);
        }
        server.abort();
    }
}

#[tokio::test]
async fn ci_mention_resumes_the_creators_conversation_and_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let mut pr = pr_payload(true);
    pr["user"]["login"] = json!("plan-bot");
    let (url, server) = mock_pr_api(pr).await;
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let harness = harness_with_api(
        dir.path(),
        |config| {
            add_planner(config, "plan-bot");
            config.agent_sequence = vec!["custom".into(), "other".into()];
            config.agents.overrides.insert(
                "other".into(),
                AgentConfig {
                    command: Some("cat".into()),
                    ..Default::default()
                },
            );
            configure_ci(config, &url);
        },
        api.clone(),
    );
    let key = "user:plan-bot:forgejo:shylock/forge-bot:pr:7";
    let mention = ci_comment(
        &url,
        77,
        "shylock",
        "@plan-bot --agent=other please do the thing",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &mention).await, 1);
    wait_for_jobs(&harness.sessions).await;

    assert_eq!(
        accepted(&harness.app, "action_run_failure", &ci_event()).await,
        0
    );
    let comments = api.comments();
    assert_eq!(comments.len(), 1);
    let reply = ci_comment(&url, 78, "shylock-bot", &comments[0].1);
    assert_eq!(accepted(&harness.app, "issue_comment", &reply).await, 1);
    wait_for_jobs(&harness.sessions).await;
    assert_eq!(harness.sessions.list().len(), 1);
    let session = harness.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(session.runs[1].agent, "other");
    assert!(
        session.runs[1]
            .prompt
            .as_ref()
            .unwrap()
            .contains("https://forge.test/actions/runs/88")
    );
    server.abort();
}

#[tokio::test]
async fn accepts_signed_mention_and_runs_agent() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent.args = Some(vec![
            "-c".into(),
            r#"grep -q 'please do the thing' && echo 'please do the thing'"#.into(),
        ]);
    });
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    // The job runs asynchronously; wait for it to drain.
    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let key = "user:default:forgejo:shylock/forge-bot:issue:1";
    let session = harness.sessions.get(key).expect("session should exist");
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].success, Some(true));
    snapshot_prompt(
        "signed_mention",
        &dir,
        session.runs[0].summary.as_deref().unwrap(),
    );
}

fn add_planner(config: &mut Config, login: &str) {
    config.users.insert(
        login.into(),
        toml::from_str(
            r#"
            role = "planner"
            host_user = "planner"
        "#,
        )
        .unwrap(),
    );
}

fn add_orchestration_users(config: &mut Config) {
    for (login, role) in [
        ("lead-bot", UserRole::Orchestrator),
        ("plan-bot", UserRole::Planner),
    ] {
        add_planner(config, login);
        let user = config.users.get_mut(login).unwrap();
        user.role = role;
        user.token = Some(format!("{login}-token"));
    }
}

fn plan_bot_comment(url: &str, id: u64, body: &str) -> Value {
    json!({
        "action": "created",
        "issue": {"number": 1, "html_url": url},
        "comment": {"id": id, "body": body, "user": {"login": "plan-bot"},
                    "html_url": format!("{url}#issuecomment-{id}")},
        "repository": {"full_name": "shylock/forge-bot"},
        "sender": {"login": "plan-bot"}
    })
}

async fn send_github_comment(harness: &Harness, payload: String) {
    let signature = hmac_sha256_hex(SECRET.as_bytes(), payload.as_bytes());
    let request = Request::post("/webhooks/github")
        .header("x-github-event", "issue_comment")
        .header("x-hub-signature-256", format!("sha256={signature}"))
        .header("content-type", "application/json")
        .body(Body::from(payload))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    wait_for_jobs(&harness.sessions).await;
}

#[tokio::test]
async fn github_issue_reviews_and_coordination_keep_direct_forge_replies() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.forges.github = Some(forge_bot::config::GithubConfig {
            webhook_secret: Some(SECRET.into()),
            ..Default::default()
        });
        for (login, role) in [
            ("review-bot", UserRole::Reviewer),
            ("plan-z", UserRole::Planner),
            ("plan-bot", UserRole::Planner),
            ("lead-bot", UserRole::Orchestrator),
            ("lead-z", UserRole::Orchestrator),
            ("lead-peer", UserRole::Orchestrator),
        ] {
            add_planner(config, login);
            config.users.get_mut(login).unwrap().role = role;
        }
    });
    for (id, login, task) in [
        (
            77,
            "review-bot",
            "Review this proposal about pulls/7 and {{ login }}.",
        ),
        (80, "review-bot", "Reassess the proposal"),
        (78, "plan-bot", "Plan the change"),
        (79, "lead-bot", "Coordinate the work"),
    ] {
        let mut event = work_event(1);
        event["issue"]["html_url"] = json!("https://github.com/shylock/forge-bot/issues/1");
        let payload = thread_comment(event, id, "shylock", &format!("@{login} {task}"));
        send_github_comment(&harness, payload.to_string()).await;
        let session = harness
            .sessions
            .get(&format!("user:{login}:github:shylock/forge-bot:issue:1"))
            .unwrap();
        let run = session.runs.last().unwrap();
        let prompt = run.prompt.as_deref().unwrap();
        assert_eq!(run.summary.as_deref(), Some(prompt.trim_end()));
        let name = if id == 80 { "review_follow_up" } else { login };
        snapshot_prompt(&format!("github_{name}"), &dir, prompt);
    }
}

#[tokio::test]
async fn github_comment_with_forgejo_planner_login_uses_default_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        add_planner(config, "plan-bot");
        config.forges.github = Some(forge_bot::config::GithubConfig {
            webhook_secret: Some(SECRET.into()),
            ..Default::default()
        });
    });
    let payload = plan_bot_comment(
        "https://github.com/shylock/forge-bot/issues/1",
        77,
        "@shylock-bot Explain the failing test. Do not make changes.",
    )
    .to_string();
    send_github_comment(&harness, payload).await;
    let session = harness
        .sessions
        .get("user:default:github:shylock/forge-bot:issue:1")
        .unwrap();
    let prompt = session.runs[0].summary.as_ref().unwrap();
    snapshot_prompt("github_default", &dir, prompt);
}

// Forgejo is the durable record in these tests. The server survives replacing
// the dispatcher, including starting one with an entirely empty session dir.
#[derive(Clone)]
struct Workflow(Arc<std::sync::Mutex<Value>>);

impl Workflow {
    fn handoff_event(&self, n: u64) -> String {
        self.child_handoff_event(1, n)
    }

    fn child_handoff_event(&self, parent: u64, n: u64) -> String {
        let s = self.0.lock().unwrap();
        let comments = s["comments"][n.to_string()].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        let body = comments[0]["body"].as_str().unwrap();
        let author = comments[0]["user"]["login"].as_str().unwrap();
        assert_eq!(author, "lead-bot");
        assert!(body.contains(&format!("/issues/{parent})")));
        assert_eq!(body.matches('@').count(), 1);
        assert_eq!(
            s["issues"][n.to_string()]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        review_event(100 + n, n, author, body)
    }

    async fn wait_for_comments(&self, issue: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.0.lock().unwrap()["comments"][issue]
                .as_array()
                .unwrap()
                .len()
                < count
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery did not publish its comment");
    }

    fn finish_merge(s: &mut Value) {
        s["pr"]["merged"] = json!(true);
        s["pr"]["state"] = json!("closed");
        s["pr"]["merge_commit_sha"] = s["pr"]["head"]["sha"].clone();
    }

    // A native schedule follows the PR across pushes, even if the
    // replacement head's review has not been marked stale yet.
    fn pass_ci(s: &mut Value) {
        s["green"] = json!(true);
        if s["scheduled"] == true {
            Self::finish_merge(s);
        }
    }

    async fn advance_retry(&self, seconds: u64, condition: impl Fn(&Value) -> bool) {
        tokio::task::yield_now().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !condition(&self.0.lock().unwrap()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("merge retry did not run");
    }

    async fn start() -> (Self, String, tokio::task::JoinHandle<()>) {
        fn relation(s: &Value, issue: &Value) -> Value {
            let mut row = issue.clone();
            if s["partial_relations"] == true {
                row["user"] = Value::Null;
                row["body"] = Value::Null;
            }
            row
        }
        use axum::extract::{Path, Query, State};
        type Params = Query<std::collections::HashMap<String, String>>;
        let mut state = json!({"issues":{}, "comments":{}, "timeline":{}, "deps":{"1":[2,3],"2":[],"3":[2]},
            "closed":[], "assigned":[], "dependency_posts":[], "fail":false, "reviews":[],
            "pr":{"number":7,"user":{"login":"shylock-bot"},"body":"Implementation issue: #1",
                "merged":false,"head":{"sha":"a".repeat(40)}, "base":{"repo":{"full_name":"shylock/forge-bot"}}}});
        for (n, user) in [("1", "lead-bot"), ("2", "shylock-bot"), ("3", "")] {
            state["issues"][n] = json!({"number":n.parse::<u64>().unwrap(),"repository":{"full_name":"shylock/forge-bot"},
                "user":{"login":"shylock"}, "body":"@lead-bot coordinate setup", "state":"open",
                "assignees":if user.is_empty(){json!([])}else{json!([{"login":user}])}});
            state["comments"][n] = json!([]);
        }
        let db = Self(Arc::new(std::sync::Mutex::new(state)));
        let update_issue = |State(db): State<Self>,
                            Path(n): Path<String>,
                            headers: axum::http::HeaderMap,
                            Json(body): Json<Value>| async move {
            let mut s = db.0.lock().unwrap();
            if s["fail"] == true {
                return Err(StatusCode::FORBIDDEN);
            }
            if body["state"] == "closed" {
                assert_eq!(s["issues"][&n]["state"], "open");
                s["issues"][&n]["state"] = json!("closed");
                s["closed"].as_array_mut().unwrap().push(json!(n));
            } else {
                if s["check_owner"] == true {
                    assert_eq!(headers["authorization"], "token lead-token");
                }
                if n == "104" && s["fail_assignment"] == true {
                    s["fail_assignment"] = json!(false);
                    return Err(StatusCode::BAD_GATEWAY);
                }
                s["assigned"].as_array_mut().unwrap().push(json!(n));
                s["issues"][&n]["assignees"] = json!([{"login":body["assignees"][0]}]);
                if s["unlink_on_assign"] == true {
                    s["deps"]["1"] = json!([]);
                }
            }
            Ok(Json(s["issues"][&n].clone()))
        };
        let list_issues = |State(db): State<Self>, Query(params): Params| async move {
            let state = &params["state"];
            let s = db.0.lock().unwrap();
            let needle = params.get("q").map(|q| q.trim_matches('"'));
            assert_eq!(state == "closed", needle.is_some());
            Json(
                s["issues"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(n, v)| {
                        v["state"] == *state
                            && needle.is_none_or(|q| s["comments"][*n].to_string().contains(q))
                    })
                    .map(|(_, v)| v.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let timeline = |State(db): State<Self>, Path(n): Path<String>, Query(params): Params| async move {
            let mut s = db.0.lock().unwrap();
            let number = params["page"].parse::<usize>().unwrap();
            s["last_timeline_page"] = json!(number);
            if s["fail_timeline_page"] == number {
                return Err(StatusCode::BAD_GATEWAY);
            }
            // Forgejo can return fewer than the requested limit, a page-local
            // count and no next link, even when more events follow.
            let page = s["timeline"][n]
                .get(number - 1)
                .cloned()
                .unwrap_or(json!([]));
            let count = page.as_array().map_or(0, Vec::len);
            Ok(([("x-total-count", count.to_string())], Json(page)))
        };
        let router =
            Router::new()
                .route("/issues", get(list_issues).post(
                    |State(db): State<Self>, Json(mut issue): Json<Value>| async move {
                        let mut s = db.0.lock().unwrap();
                        let n = 98 + s["issues"].as_object().unwrap().len();
                        issue["number"] = json!(n);
                        issue["repository"] = json!({"full_name":"shylock/forge-bot"});
                        issue["user"] = json!({"login":"nav"});
                        issue["state"] = json!("open");
                        if s["reopen_on_creation"]["creating"] == n {
                            let work = s["reopen_on_creation"]["work"].to_string();
                            s["issues"][&work]["state"] = json!("open");
                            s["issues"][&work]["closed_at"] = Value::Null;
                        }
                        s["issues"][n.to_string()] = issue.clone();
                        s["comments"][n.to_string()] = json!([]);
                        s["deps"][n.to_string()] = json!([]);
                        Json(issue)
                    }
                ))
                .route(
                    "/issues/{n}",
                    get(|State(db): State<Self>, Path(n): Path<String>| async move {
                        let slow = {
                            let mut s = db.0.lock().unwrap();
                            if s["fail_issue_once"] == n {
                                s["fail_issue_once"] = Value::Null;
                                return Err(StatusCode::SERVICE_UNAVAILABLE);
                            }
                            if s["unreadable_issue"] == n {
                                return Err(StatusCode::FORBIDDEN);
                            }
                            let left = s["slow_reads"].as_u64().unwrap_or_default();
                            let slow = n == "1" && left > 0;
                            if slow {
                                s["slow_reads"] = json!(left - 1);
                            }
                            slow
                        };
                        if slow {
                            tokio::time::pause();
                            tokio::time::advance(Duration::from_secs(16)).await;
                            tokio::time::resume();
                        }
                        Ok(Json(db.0.lock().unwrap()["issues"][&n].clone()))
                    })
                    .patch(update_issue),
                )
                .route("/issues/comments", get(|State(db): State<Self>| async move {
                    let s = db.0.lock().unwrap();
                    Json(s["polled"].as_array().cloned().unwrap_or_default())
                }))
                .route("/issues/{n}/timeline", get(timeline))
                .route(
                    "/issues/{n}/comments",
                    get(|State(db): State<Self>, Path(n): Path<String>| async move {
                        let mut state = db.0.lock().unwrap();
                        if let Some(dir) = state["hide_selections_after_history"].take().as_str() {
                            database(std::path::Path::new(dir)).execute_batch(
                                "ALTER TABLE conversation_selections RENAME TO offline"
                            ).unwrap();
                        }
                        Json(state["comments"][&n].clone())
                    })
                    .post(
                        |State(db): State<Self>,
                         Path(n): Path<String>,
                         headers: axum::http::HeaderMap,
                         Json(mut body): Json<Value>| async move {
                            if body["body"].as_str().is_some_and(|text| text.contains("<!-- forge-bot:stale:")) {
                                assert_eq!(headers["authorization"], "token reviewer-token");
                            }
                            if body["body"].as_str().is_some_and(|text| text.contains("<!-- forge-bot:ci:")) {
                                let sender = match headers["authorization"].to_str().unwrap() {
                                    "token worker-token" => "shylock-bot",
                                    "token planner-token" => "plan-bot",
                                    "token reviewer-token" => "review-bot",
                                    other => panic!("unexpected CI sender {other}"),
                                };
                                body["user"] = json!({"login":sender});
                            }
                            let handoff = body["body"].as_str().unwrap().contains("[parent plan]");
                            if handoff || body["body"].as_str().unwrap().starts_with("Cannot confirm the assignment") {
                                body["user"] = json!({"login":"lead-bot"});
                            }
                            if body["user"].is_null() {
                                body["user"] = json!({"login":"review-bot"});
                            }
                            let mut s = db.0.lock().unwrap();
                            if s["check_owner"] == true {
                                assert_eq!(headers["authorization"], "token lead-token");
                            }
                            let link = n == "1" && body["body"].as_str().unwrap().contains("work issue #104");
                            let fail_link = link && s["fail_link"].is_string();
                            if fail_link {
                                let save = s["fail_link"] == "save";
                                s["fail_link"] = Value::Null;
                                if !save {
                                    return StatusCode::BAD_GATEWAY;
                                }
                            }
                            let reopen = n == "1" && s["reopen_on_decision"].as_str().is_some_and(|needle| body["body"].as_str().unwrap().contains(needle));
                            if reopen {
                                s["reopen_on_decision"] = Value::Null;
                            }
                            if reopen || (s["reopen_on_report"] == true && n == "103")
                                || (s["reopen_on_final"] == true && n == "105")
                                || (s["reopen_on_assignment"] == true && link)
                            {
                                s["issues"]["102"]["state"] = json!("open");
                                s["issues"]["102"]["closed_at"] = Value::Null;
                            }
                            if s["navigator"] == true {
                                body["user"] = json!({"login":"nav"});
                            }
                            if s["deny_comments"] == true {
                                return StatusCode::FORBIDDEN;
                            }
                            if s["fail_resolution"] == true
                                && body["body"].as_str().unwrap().contains("Closure confirmed")
                            {
                                return StatusCode::SERVICE_UNAVAILABLE;
                            }
                            let verdict = body["body"].as_str().unwrap().ends_with(":acceptance -->");
                            let lost = (s["lose_acceptance"] == true && verdict)
                                || (s["lose_handoff"] == true && handoff);
                            if lost && handoff {
                                s["lose_handoff"] = json!(false);
                            }
                            if verdict {
                                match s["change_on_acceptance"].as_str() {
                                    Some("reassign") => s["issues"]["1"]["assignees"] = json!([{"login":"human"}]),
                                    Some("reopen") => s["issues"]["104"]["state"] = json!("open"),
                                    Some("reopen-sibling") if body["body"].as_str().unwrap().starts_with("Work #104 ") => {
                                        s["issues"]["108"]["state"] = json!("open");
                                        s["issues"]["108"]["closed_at"] = Value::Null;
                                    }
                                    _ => {}
                                }
                            }
                            s["comments"][n].as_array_mut().unwrap().push(body);
                            if lost || fail_link {
                                s["lose_acceptance"] = json!(false);
                                return StatusCode::BAD_GATEWAY;
                            }
                            StatusCode::CREATED
                        },
                    ),
                )
                .route(
                    "/issues/{n}/dependencies",
                    get(|State(db): State<Self>, Path(n): Path<String>| async move {
                        let mut s = db.0.lock().unwrap();
                        if let Some(reads) = s["dependency_reads"].as_array_mut() {
                            reads.push(json!(n));
                        }
                        if s["dependency_fault"] == "read" {
                            return Err(StatusCode::BAD_GATEWAY);
                        }
                        Ok(Json(
                            s["deps"][n]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|id| relation(&s, &s["issues"][id.to_string()]))
                                .collect::<Vec<_>>(),
                        ))
                    }).post(|State(db): State<Self>, Path(n): Path<String>, Json(body): Json<Value>| async move {
                        let mut s = db.0.lock().unwrap();
                        s["dependency_posts"].as_array_mut().unwrap().push(json!([n, body["index"]]));
                        if s["dependency_fault"] == "write" { return StatusCode::FORBIDDEN; }
                        s["deps"][n].as_array_mut().unwrap().push(body["index"].clone());
                        StatusCode::CREATED
                    }),
                )
                .route(
                    "/issues/{n}/blocks",
                    get(|State(db): State<Self>, Path(n): Path<u64>| async move {
                        let mut s = db.0.lock().unwrap();
                        if s["fail_blocks"] == n {
                            let remaining = s["good_parent_reads"].as_u64().unwrap_or_default();
                            if remaining == 0 {
                                return Err(StatusCode::BAD_GATEWAY);
                            }
                            s["good_parent_reads"] = json!(remaining - 1);
                        }
                        Ok(Json(
                            s["deps"]
                                .as_object()
                                .unwrap()
                                .iter()
                                .filter(|(_, v)| v.as_array().unwrap().contains(&json!(n)))
                                .map(|(k, _)| relation(&s, &s["issues"][k]))
                                .collect::<Vec<_>>(),
                        ))
                    }),
                )
                .route("/pulls", get(|State(db): State<Self>, Query(params): Params| async move {
                    let s = db.0.lock().unwrap();
                    let mut headers = axum::http::HeaderMap::new();
                    if let Some(pagination) = s["pagination"].as_str() {
                        assert_eq!(params["state"], "open");
                        if pagination != "link" {
                            headers.insert("x-total-count", "51".parse().unwrap());
                        }
                        if params["page"] == "1" {
                            if pagination != "count" {
                                headers.insert("link", r#"<?page=2>; rel="next""#.parse().unwrap());
                            }
                            let others = (10..60).map(|n| json!({"number":n,"base":{"ref":"other"}})).collect();
                            return (headers, Json(Value::Array(others)));
                        }
                        assert_eq!(params["page"], "2");
                    }
                    if s["open_pulls"].is_array() {
                        return (headers, Json(s["open_pulls"].clone()));
                    }
                    (headers, Json(json!([s["pr"]])))
                }))
                .route(
                    "/pulls/{n}",
                    get(|State(db): State<Self>, Path(n): Path<u64>| async move {
                        let mut s = db.0.lock().unwrap();
                        s["pull_reads"] = json!(s["pull_reads"].as_u64().unwrap_or(0) + 1);
                        if s["replacement"]["number"] == n {
                            return Json(s["replacement"].clone());
                        }
                        assert_eq!(s["pr"]["number"], n);
                        Json(s["pr"].clone())
                    }),
                )
                .route(
                    "/pulls/{n}/reviews",
                    get(|State(db): State<Self>, Path(n): Path<u64>, Query(params): Params| async move {
                        let mut s = db.0.lock().unwrap();
                        assert_eq!(s["pr"]["number"], n);
                        if !s["after_reviews"].is_null() {
                            s["pr"] = s["after_reviews"].take();
                        }
                        s["review_reads"] = json!(s["review_reads"].as_u64().unwrap_or(0) + 1);
                        let reviews = s["reviews"].as_array().unwrap();
                        let page = params["page"].parse::<usize>().unwrap();
                        if s["fail_page"] == page {
                            return Err(StatusCode::BAD_GATEWAY);
                        }
                        let rows = reviews.iter().skip(page - 1).take(1).collect::<Vec<_>>();
                        Ok(([("x-total-count",reviews.len().to_string())], Json(json!(rows))))
                    }),
                )
                .route("/pulls/7/reviews/{id}/comments", get(|| async { Json(json!([])) }))
                .route("/branches/{branch}", get(|State(db): State<Self>, Path(branch): Path<String>| async move {
                    let s = db.0.lock().unwrap();
                    assert_eq!(branch, "release/next");
                    Json(s["rules"].clone())
                }))
                .route("/pulls/7/merge", post(|State(db): State<Self>, headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                    let mut s = db.0.lock().unwrap();
                    s["posts"].as_array_mut().unwrap().push(json!([headers["authorization"].to_str().unwrap(),body]));
                    if s["push_at_write"] == true {
                        s["pr"]["head"]["sha"] = json!("c".repeat(40));
                    }
                    if s["conflict"] == true || body["head_commit_id"] != s["pr"]["head"]["sha"] {
                        return (StatusCode::CONFLICT,"Wrong commit ID");
                    }
                    if s["blocked"] == true {
                        return (StatusCode::METHOD_NOT_ALLOWED, r#"{"message":"Please try again later"}"#);
                    }
                    if body["merge_when_checks_succeed"] == false {
                        if s["green"] == true {
                            Self::finish_merge(&mut s);
                            return (StatusCode::OK, "");
                        }
                        return (StatusCode::METHOD_NOT_ALLOWED, r#"{"message":"not allowed to merge [reason: Not all required status checks successful]"}"#);
                    }
                    if s["scheduled"] == true {
                        return (StatusCode::CONFLICT,"pull request is already scheduled to auto merge when checks succeed");
                    }
                    s["scheduled"] = json!(true);
                    (StatusCode::CREATED,"")
                }))
                .with_state(db.clone());
        let app = Router::new().nest("/api/v1/repos/shylock/forge-bot", router);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (db, base, server)
    }
}

fn workflow_harness(dir: &std::path::Path, base: &str, review: bool) -> Harness {
    workflow_with_load(dir, base, review, false)
}

fn workflow_api(base: &str) -> Arc<dyn forge_bot::forge_api::ForgeApi> {
    let mut cfg = Config::default();
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: base.into(),
        token: Some("test".into()),
        ..Default::default()
    });
    Arc::new(forge_bot::forge_api::HttpForgeApi::new(cfg).unwrap())
}

fn workflow_with_load(dir: &std::path::Path, base: &str, review: bool, held: bool) -> Harness {
    harness_with_sampler(
        dir,
        |config| {
            config.policy.allow_all = false;
            config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
            config.policy.allowed_users = vec!["shylock".into()];
            config.reply.result = true;
            add_orchestration_users(config);
            add_planner(config, "nav");
            config.users.get_mut("nav").unwrap().role = UserRole::Navigator;
            if review {
                add_planner(config, "review-bot");
                config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
            }
            let agent = config.agents.overrides.get_mut("custom").unwrap();
            agent.env.insert(
                "ISSUES".into(),
                format!("{base}/api/v1/repos/shylock/forge-bot/issues"),
            );
            agent.command = Some("sh".into());
            // Simulate the agent doing its own forge writes.
            agent.args = Some(vec!["-c".into(), r#"
set -eu
prompt=$(cat)
case "$prompt" in *'Call ID '*|*'forge-bot:parent:'*|*'Return only JSON'*) exit 9;; esac
issue=$ISSUES/$FORGE_BOT_ISSUE_NUMBER
write() { curl -fsS -o /dev/null -X "$1" -H 'Content-Type: application/json' --data "$3" "$2"; }
case "$prompt" in
  *'Plan the migration'*'assign this implementation issue to shylock-bot'*'Start with @shylock-bot only'*)
    write POST "$issue/comments" '{"user":{"login":"plan-bot"},"body":"Migration plan and validation steps."}'
    write PATCH "$issue" '{"assignees":["shylock-bot"]}'
    write POST "$issue/comments" '{"user":{"login":"plan-bot"},"body":"@shylock-bot implement plan #'"$FORGE_BOT_ISSUE_NUMBER"'"}';;
  *'Closed dependencies [2, 3]'*'close this parent only after acceptance'*)
    write POST "$issue/comments" '{"user":{"login":"lead-bot"},"body":"Integrated checks passed."}'
    write PATCH "$issue" '{"state":"closed"}';;
  *'implement task 3'*|*'implement plan #88'*|*'Implement and validate this issue using its scope and checks.'*)
    write POST "$issue/comments" '{"user":{"login":"shylock-bot"},"body":"Verified without a PR. Checks passed."}'
    write PATCH "$issue" '{"state":"closed"}';;
esac
echo "Verified the current task. $*"
"#.into(), "fixture".into()]);
        },
        workflow_api(base),
        move || forge_bot::load::Readings {
            memory_available: Some(if held { 5. } else { 75. }),
            ..Default::default()
        },
    )
}

async fn closed_event(h: &Harness, n: u64) {
    wake_issue(h, n).await;
    assert_idle(h).await;
}

fn sequential_event(db: &Workflow, issue: u64, id: u64, body: &str) -> String {
    let mut event = thread_comment(work_event(issue), id, "shylock", body);
    event["comment"]["issue_url"] = event["issue"]["html_url"].clone();
    db.0.lock().unwrap()["comments"][issue.to_string()]
        .as_array_mut()
        .unwrap()
        .push(event["comment"].clone());
    event.to_string()
}

async fn waiting_for(h: &Harness, count: usize) {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let capacity = h.dispatcher.capacity();
            if capacity.free() == 1
                && capacity.queued == count
                && h.sessions.pending_jobs().unwrap().len() == count
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected only parked sequential jobs");
}

async fn wake_issue(h: &Harness, number: u64) {
    let event = json!({"action":"closed","issue":{"number":number},"repository":{"full_name":"shylock/forge-bot"}});
    assert_eq!(accepted(&h.app, "issues", &event.to_string()).await, 0);
}

#[tokio::test]
async fn sequential_jobs_release_original_requests_once_and_keep_prompts_identical() {
    let mut prompts = vec![];
    for sequential in [true, false] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            for n in 1..=3 {
                add_workflow_issue(&mut s, n, &[]);
            }
            s["navigator"] = json!(true);
            s["issues"]["3"]["assignees"] = json!([{"login":"nav"}]);
        }
        let h = navigator_codex_harness(dir.path(), workflow_api(&base), "items");
        let second = if sequential {
            "@shylock-bot --after=1 --agent=codex --ascension=+1 do it"
        } else {
            "@shylock-bot --agent=codex --ascension=+1 do it"
        };
        let third = if sequential {
            "@nav --effort=xhigh --after=2 --max_round=1 do it"
        } else {
            "@nav --effort=xhigh --max_round=1 do it"
        };
        let two = sequential_event(&db, 2, 82, second);
        let three = sequential_event(&db, 3, 83, third);
        if sequential {
            let one = sequential_event(&db, 1, 81, "@shylock-bot do it");
            for event in [&one, &two, &three] {
                assert_eq!(accepted(&h.app, "issue_comment", event).await, 1);
            }
            waiting_for(&h, 2).await;
            assert_eq!(h.sessions.list().len(), 1);
            assert_eq!(h.sessions.list()[0].runs[0].success, Some(true));
            let threads = h.dispatcher.threads().unwrap();
            for n in [2, 3] {
                assert!(
                    threads
                        .iter()
                        .any(|t| t.number == Some(n) && t.after == Some(n - 1))
                );
            }
            {
                let s = db.0.lock().unwrap();
                assert_eq!(s["deps"], json!({"1":[],"2":[],"3":[]}));
                assert_eq!(s["dependency_posts"], json!([]));
                assert_eq!(s["assigned"], json!([]));
                assert_eq!(s["issues"].as_object().unwrap().len(), 3);
            }
            // A stale close event and duplicate deliveries are not authority.
            wake_issue(&h, 1).await;
            assert_eq!(accepted(&h.app, "issue_comment", &two).await, 0);
            let other = review_event(84, 4, "shylock", "@shylock-bot independent");
            assert_eq!(accepted(&h.app, "issue_comment", &other).await, 1);
            waiting_for(&h, 2).await;
            assert!(
                h.sessions
                    .get("user:default:forgejo:shylock/forge-bot:issue:4")
                    .is_some()
            );
            assert_eq!(h.sessions.list().len(), 2);
            db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
            wake_issue(&h, 1).await;
            wake_issue(&h, 1).await;
            waiting_for(&h, 1).await;
            assert_eq!(h.sessions.list().len(), 3);
            assert_eq!(db.0.lock().unwrap()["issues"].as_object().unwrap().len(), 3);
            db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
            closed_event(&h, 2).await;
            closed_event(&h, 2).await;
            assert_eq!(accepted(&h.app, "issue_comment", &three).await, 0);
        } else {
            for event in [&two, &three] {
                assert_eq!(accepted(&h.app, "issue_comment", event).await, 1);
                assert_idle(&h).await;
            }
        }
        assert_idle(&h).await;
        let mut rendered = Vec::new();
        for (key, effort) in [
            ("default:forgejo:shylock/forge-bot:issue:2", "high"),
            ("nav:forgejo:shylock/forge-bot:issue:101", "xhigh"),
        ] {
            let session = h.sessions.get(&format!("user:{key}")).unwrap();
            assert_eq!(session.runs.len(), 1);
            let run = &session.runs[0];
            assert_eq!(run.message.as_deref(), Some("do it"));
            assert_eq!(run.effort.as_deref(), Some(effort));
            rendered.push(
                run.prompt
                    .as_ref()
                    .unwrap()
                    .replace(dir.path().to_str().unwrap(), "[root]"),
            );
        }
        assert_eq!(h.sessions.list().len(), if sequential { 6 } else { 4 });
        {
            let s = db.0.lock().unwrap();
            // Only Navigator's real implementation handoff creates a link.
            assert_eq!(s["dependency_posts"], json!([["3", 104]]));
            assert_eq!(s["deps"]["2"], json!([]));
            assert_eq!(s["deps"]["3"], json!([104]));
        }
        prompts.push(rendered);
        server.abort();
    }
    assert_eq!(prompts[0], prompts[1]);
}

#[tokio::test]
async fn sequential_jobs_recover_recheck_and_never_inherit_after() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        add_workflow_issue(&mut s, 2, &[1]);
        s["issues"]["1"]["state"] = json!("closed");
    }
    let pending = sequential_event(&db, 2, 82, "@shylock-bot --model=chosen --after=1 do it");
    {
        let h = workflow_with_load(dir.path(), &base, false, true);
        assert_eq!(accepted(&h.app, "issue_comment", &pending).await, 1);
        assert_eq!(db.0.lock().unwrap()["deps"]["2"], json!([1]));
    }
    // While the prerequisite is already closed, revoke the original
    // author's permission and recover. A new authorized request in the
    // same conversation can run, but must not release the older delivery.
    {
        let denied = harness_with_api(
            dir.path(),
            |config| {
                config.policy.allow_all = false;
                config.policy.allowed_users = vec!["other".into()];
            },
            workflow_api(&base),
        );
        let authorized = review_event(87, 2, "other", "@shylock-bot new request");
        assert_eq!(accepted(&denied.app, "issue_comment", &authorized).await, 1);
        waiting_for(&denied, 1).await;
        assert_eq!(
            denied.sessions.list()[0].runs[0].message.as_deref(),
            Some("new request")
        );
    }
    // Removing a coincident native link neither cancels nor releases the job.
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["state"] = json!("open");
        s["deps"]["2"] = json!([]);
    }
    let h = workflow_harness(dir.path(), &base, false);
    assert_eq!(accepted(&h.app, "issue_comment", &pending).await, 0);
    let next = review_event(83, 2, "shylock", "@shylock-bot independent");
    assert_eq!(accepted(&h.app, "issue_comment", &next).await, 1);
    waiting_for(&h, 1).await;
    let runs = || {
        h.sessions
            .get("user:default:forgejo:shylock/forge-bot:issue:2")
            .unwrap()
            .runs
    };
    assert_eq!(runs()[1].message.as_deref(), Some("independent"));
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["state"] = json!("closed");
        s["issues"]["2"]["assignees"] = json!([{"login":"other"}]);
        s["polled"] = s["comments"]["2"].clone();
    }
    wake_issue(&h, 1).await;
    let poller = workflow_poller(&h, dir.path(), &base);
    poller.tick().await.unwrap();
    assert_eq!(runs().len(), 2);
    db.0.lock().unwrap()["issues"]["2"]["assignees"] = json!([]);
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    assert_eq!(runs().len(), 3);
    assert_eq!(runs()[2].message.as_deref(), Some("do it"));
    assert_eq!(db.0.lock().unwrap()["dependency_posts"], json!([]));
    server.abort();
}

#[tokio::test]
async fn sequential_wait_ignores_large_native_graph_of_open_prerequisite() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["dependency_reads"] = json!([]);
        let history: Vec<_> = (3..=35).collect();
        for &number in &history {
            add_workflow_issue(&mut s, number, &[]);
            s["issues"][number.to_string()]["state"] = json!("closed");
        }
        add_workflow_issue(&mut s, 1, &history);
        add_workflow_issue(&mut s, 2, &[]);
    }
    let h = workflow_harness(dir.path(), &base, false);
    let event = sequential_event(&db, 2, 81, "@shylock-bot --after=1 wait");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    waiting_for(&h, 1).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(h.sessions.pending_jobs().unwrap()[0].after, Some(1));
    {
        let mut s = db.0.lock().unwrap();
        let reads = s["dependency_reads"].as_array().unwrap();
        assert!(!reads.is_empty() && reads.iter().all(|n| n == "2"));
        assert_eq!(s["dependency_posts"], json!([]));
        s["issues"]["1"]["state"] = json!("closed");
    }
    closed_event(&h, 1).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    server.abort();
}

#[tokio::test]
async fn sequential_jobs_reject_wait_cycles_before_and_after_recovery() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        for n in 1..=3 {
            add_workflow_issue(&mut s, n, &[]);
        }
    }
    for (restart, id) in [(false, 83), (true, 84)] {
        let h = workflow_harness(dir.path(), &base, false);
        if !restart {
            let first = sequential_event(&db, 2, 81, "@shylock-bot --after=1 wait");
            let second = sequential_event(&db, 3, 82, "@shylock-bot --after=2 wait");
            for event in [&first, &second] {
                assert_eq!(accepted(&h.app, "issue_comment", event).await, 1);
            }
        }
        waiting_for(&h, 2).await;
        let event = sequential_event(&db, 1, id, "@shylock-bot --after=3 cycle");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        assert!(h.sessions.list().is_empty());
    }
    let s = db.0.lock().unwrap();
    assert_eq!(
        s["comments"]["1"]
            .to_string()
            .matches("create a cycle")
            .count(),
        2
    );
    assert_eq!(s["dependency_posts"], json!([]));
    server.abort();
}

#[tokio::test]
async fn sequential_waits_and_native_dependencies_check_cycles_independently() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        add_workflow_issue(&mut s, 2, &[]);
        add_workflow_issue(&mut s, 3, &[2]);
    }
    let h = workflow_harness(dir.path(), &base, false);
    // Only a mixed traversal can follow 1 -> 3 -> 2 -> 1.
    let first = sequential_event(&db, 2, 81, "@shylock-bot --after=1 wait");
    let second = sequential_event(&db, 1, 82, "@shylock-bot --after=3 wait");
    for event in [&first, &second] {
        assert_eq!(accepted(&h.app, "issue_comment", event).await, 1);
    }
    waiting_for(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(db.0.lock().unwrap()["dependency_posts"], json!([]));

    // The native 1 -> 3 link is also safe. Adding 2 -> 1 would now
    // complete a purely native cycle and must fail before the POST.
    let api = workflow_api(&base);
    let issue = |n| graph_job("default", "custom", n).message;
    api.add_dependency(&issue(1), 3).await.unwrap();
    let error = api.add_dependency(&issue(2), 1).await.unwrap_err();
    assert!(error.to_string().contains("cycle"));
    let s = db.0.lock().unwrap();
    assert_eq!(s["dependency_posts"], json!([["1", 3]]));
    assert_eq!(s["deps"], json!({"1":[3],"2":[],"3":[2]}));
    server.abort();
}

#[tokio::test]
async fn native_dependency_check_follows_closed_issues_and_requires_a_complete_graph() {
    let (db, base, server) = Workflow::start().await;
    let api = workflow_api(&base);
    let parent = graph_job("default", "custom", 1).message;
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        add_workflow_issue(&mut s, 2, &[3]);
        add_workflow_issue(&mut s, 3, &[1]);
        s["issues"]["3"]["state"] = json!("closed");
    }
    let cycle = api.add_dependency(&parent, 2).await.unwrap_err();
    assert!(cycle.to_string().contains("cycle"));

    {
        let mut s = db.0.lock().unwrap();
        for n in 3..=34 {
            add_workflow_issue(&mut s, n, &[n + 1]);
        }
        add_workflow_issue(&mut s, 35, &[]);
    }
    let incomplete = api.add_dependency(&parent, 2).await.unwrap_err();
    assert!(incomplete.to_string().contains("full prerequisite graph"));
    assert_eq!(db.0.lock().unwrap()["dependency_posts"], json!([]));
    server.abort();
}

#[tokio::test]
async fn sequential_active_wait_cannot_form_a_cycle_on_restart() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let recovery = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        add_workflow_issue(&mut s, 2, &[]);
        s["issues"]["1"]["state"] = json!("closed");
    }
    let h = close_only_harness(dir.path(), &base, |agent| {
        agent.command = Some("sh".into());
        agent
            .env
            .insert("GATE".into(), dir.path().display().to_string());
        agent.args = Some(vec![
            "-ec".into(),
            r#"
            cat >/dev/null
            touch "$GATE/started"
            while [ ! -f "$GATE/resume" ]; do sleep 0.01; done
        "#
            .into(),
        ]);
    });
    let first = sequential_event(&db, 2, 81, "@shylock-bot --after=1 original");
    assert_eq!(accepted(&h.app, "issue_comment", &first).await, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("open");
    let reverse = sequential_event(&db, 1, 82, "@shylock-bot --after=2 reverse");
    let admitted = accepted(&h.app, "issue_comment", &reverse).await;
    // Snapshot the files that would survive a crash before the worker exits.
    let snapshot = SessionStore::open(recovery.path()).unwrap();
    for job in h.sessions.pending_jobs().unwrap() {
        snapshot.save_job(&job).unwrap();
    }
    std::fs::write(dir.path().join("resume"), "").unwrap();
    assert_eq!(admitted, 0);
    assert!(
        db.0.lock().unwrap()["comments"]["1"]
            .to_string()
            .contains("create a cycle")
    );
    assert_idle(&h).await;
    let restarted = workflow_harness(recovery.path(), &base, false);
    waiting_for(&restarted, 1).await;
    assert!(restarted.sessions.list().is_empty());
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
    closed_event(&restarted, 1).await;
    assert_eq!(
        restarted.sessions.list()[0].runs[0].message.as_deref(),
        Some("original")
    );
    server.abort();
}

#[tokio::test]
async fn sequential_unreadable_wait_blocks_cycles_and_plan_dispatch() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["1"]["body"] = json!("Task");
        s["deps"]["1"] = json!([]);
    }
    let body = "@lead-bot --after=4 coordinate setup";
    let event = sequential_event(&db, 1, 81, body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    waiting_for(&h, 1).await;
    let job = h.sessions.pending_jobs().unwrap().pop().unwrap();
    let conn = database(dir.path());
    let saved = serde_json::to_string(&job).unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([2, 3]);
        s["issues"]["2"]["state"] = json!("closed");
        s["timeline"]["1"] = json!([[
            {"type":"comment","user":{"login":"shylock"},"body":body,"id":81},
            dependency_event("lead-bot", 2),
            dependency_event("lead-bot", 3)
        ]]);
    }
    // Exercise both decode and read failures, including when run as root.
    for id in [82, 83] {
        if id == 82 {
            conn.execute("UPDATE jobs SET payload='{'", []).unwrap();
        } else {
            conn.execute_batch("ALTER TABLE jobs RENAME TO unavailable")
                .unwrap();
        }
        wake_issue(&h, 2).await;
        assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
        let reverse = sequential_event(&db, 4, id, "@shylock-bot --after=1 wait");
        assert_eq!(accepted(&h.app, "issue_comment", &reverse).await, 0);
    }
    assert_eq!(
        db.0.lock().unwrap()["comments"]["4"]
            .to_string()
            .matches("job queue could not be read")
            .count(),
        2
    );

    conn.execute_batch("ALTER TABLE unavailable RENAME TO jobs")
        .unwrap();
    conn.execute("UPDATE jobs SET payload=?1", [saved]).unwrap();
    waiting_for(&h, 1).await;
    let retry = sequential_event(&db, 4, 84, "@shylock-bot --after=1 wait");
    assert_eq!(accepted(&h.app, "issue_comment", &retry).await, 0);
    assert!(
        db.0.lock().unwrap()["comments"]["4"]
            .to_string()
            .contains("create a cycle")
    );
    assert_eq!(db.0.lock().unwrap()["comments"]["3"], json!([]));
    server.abort();
}

#[tokio::test]
async fn sequential_jobs_reject_invalid_waits_but_need_no_dependency_write_access() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, false);
    for (id, value, fault) in [
        (90, "0", ""),
        (91, "2", ""),
        (93, "1", "read"),
        (94, "8", "missing"),
        (96, "7", "pr"),
    ] {
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 1, &[]);
            add_workflow_issue(&mut s, 2, &[]);
            add_workflow_issue(&mut s, 7, &[]);
            s["issues"]["7"]["pull_request"] = json!({});
            s["dependency_fault"] = json!(fault);
        }
        let event = sequential_event(&db, 2, id, &format!("@shylock-bot --after={value} do it"));
        for _ in 0..2 {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        }
        let s = db.0.lock().unwrap();
        assert_eq!(s["deps"]["2"], json!([]));
        let comments = s["comments"]["2"].as_array().unwrap();
        assert_eq!(comments.len(), 2);
        assert!(
            comments[1]["body"]
                .as_str()
                .unwrap()
                .contains("No job started")
        );
    }
    assert_idle(&h).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["state"] = json!("closed");
        s["dependency_fault"] = json!("write");
    }
    let event = sequential_event(&db, 2, 97, "@shylock-bot --after=1 do it");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    let s = db.0.lock().unwrap();
    assert_eq!(s["deps"]["2"], json!([]));
    assert_eq!(s["dependency_posts"], json!([]));
    server.abort();
}

#[tokio::test]
async fn sequential_jobs_recheck_authority_original_comment_and_reviewed_merge() {
    // One probe makes several forge reads. Keep the fault stable across
    // them so a single probe cannot combine two different scenarios.
    for fault in ["merge", "read", "edit", "blocker"] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            for n in 1..=3 {
                add_workflow_issue(&mut s, n, &[]);
            }
            reviewed_task(&mut s, 1);
        }
        let pending = sequential_event(&db, 2, 85, "@shylock-bot --after=1 do it");
        let denied = review_event(86, 2, "stranger", "@shylock-bot --after=1 do it");
        // Admit the valid request under a load hold, then install the
        // fault before the recovered scheduler can start its first probe.
        let original = {
            let held = workflow_with_load(dir.path(), &base, true, true);
            assert_eq!(accepted(&held.app, "issue_comment", &denied).await, 0);
            assert_eq!(db.0.lock().unwrap()["deps"]["2"], json!([]));
            assert_eq!(accepted(&held.app, "issue_comment", &pending).await, 1);
            held.sessions.pending_jobs().unwrap().pop().unwrap()
        };
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["1"]["state"] = json!("closed");
            match fault {
                "merge" => s["pr"]["merged"] = json!(false),
                "read" => s["dependency_fault"] = json!("read"),
                "edit" => s["comments"]["2"][0]["user"]["login"] = json!("stranger"),
                "blocker" => s["deps"]["2"] = json!([3]),
                _ => unreachable!(),
            }
        }
        let h = workflow_harness(dir.path(), &base, true);
        wake_issue(&h, 1).await;
        let poller = workflow_poller(&h, dir.path(), &base);
        poller.tick().await.unwrap();
        // Only a request in the same conversation must wait for the
        // original probe. An unrelated issue can run concurrently with it.
        let sentinel = review_event(100, 2, "shylock", "@shylock-bot other");
        assert_eq!(accepted(&h.app, "issue_comment", &sentinel).await, 1);
        waiting_for(&h, 1).await;
        let runs = || h.sessions.get(&original.session_key()).unwrap().runs;
        assert_eq!(runs().len(), 1, "{fault}");
        assert_eq!(runs()[0].message.as_deref(), Some("other"), "{fault}");
        assert_eq!(
            h.sessions.pending_jobs().unwrap()[0].id,
            original.id,
            "{fault}"
        );

        {
            let mut s = db.0.lock().unwrap();
            s["pr"]["merged"] = json!(true);
            s["dependency_fault"] = Value::Null;
            s["comments"]["2"][0]["user"]["login"] = json!("shylock");
            s["issues"]["3"]["state"] = json!("closed");
        }
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        let runs = runs();
        assert_eq!(runs.len(), 2, "{fault}");
        assert_eq!(runs[1].job_id, original.id, "{fault}");
        server.abort();
    }
}

#[tokio::test]
async fn sequential_rejected_navigator_cannot_authorize_acceptance() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, false);
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["issues"]["3"]["assignees"] = json!([{"login":"nav"}]);
        s["unreadable_issue"] = json!("1");
    }
    let event = sequential_event(&db, 3, 81, "@nav --after=1 investigate");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        assert!(
            s["comments"]["3"][1]["body"]
                .as_str()
                .unwrap()
                .contains("No job started")
        );
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    // A native link to the same issue cannot prove admission.
    {
        let mut s = db.0.lock().unwrap();
        s["unreadable_issue"] = Value::Null;
        s["deps"]["3"] = json!([1, 2]);
        s["issues"]["1"]["state"] = json!("closed");
    }
    closed_event(&h, 1).await;
    assert!(h.sessions.list().is_empty());
    // A separate ordinary request still authorizes its own plan.
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["3"] = json!([2]);
        s["issues"]["3"]["body"] = json!("@nav verify the existing work");
    }
    closed_event(&h, 2).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    server.abort();
}

async fn parked_navigator_wait(
    h: &Harness,
    db: &Workflow,
    linked: bool,
) -> forge_bot::session::Job {
    {
        let mut s = db.0.lock().unwrap();
        s["navigator"] = json!(true);
        s["issues"]["3"]["body"] = json!("Goal");
        s["issues"]["3"]["assignees"] = json!([{"login":"nav"}]);
        if !linked {
            s["deps"]["3"] = json!([]);
        }
    }
    let event = sequential_event(db, 3, 81, "@nav --after=2 --max_round=1 investigate");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    waiting_for(h, 1).await;
    h.sessions.pending_jobs().unwrap().pop().unwrap()
}

#[tokio::test]
async fn sequential_navigator_wait_is_not_a_native_child_or_authority_to_accept_one() {
    for linked in [false, true] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), "none");
        let job = parked_navigator_wait(&h, &db, linked).await;
        assert_eq!(job.after, Some(2));
        assert!(
            serde_json::to_value(&job.navigator)
                .unwrap()
                .get("after")
                .is_none()
        );
        db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
        closed_event(&h, 2).await;
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["3"]["state"],
            if linked { "open" } else { "closed" }
        );
        assert_eq!(s["deps"]["3"], if linked { json!([2]) } else { json!([]) });
        assert_eq!(s["dependency_posts"], json!([]));
        server.abort();
    }
}

#[tokio::test]
async fn sequential_navigator_recovers_legacy_wait_with_reused_or_expired_link_receipt() {
    for (reused, prerequisite, expected_goal) in [
        (true, "closed", "closed"),
        (false, "closed", "closed"),
        (true, "open", "open"),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), "none");
        let job = parked_navigator_wait(&h, &db, true).await;
        db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
        closed_event(&h, 2).await;
        drop(h);

        // Replay the saved conclusion as a pre-upgrade crash just before goal
        // closure. Only the Navigator checkpoint still carries the wait.
        let conn = database(dir.path());
        let payload: String = conn
            .query_row(
                "SELECT payload FROM jobs WHERE state='done' AND id=?1",
                [job.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let mut checkpoint: Value = serde_json::from_str(&payload).unwrap();
        assert!(checkpoint["navigator"]["phase"]["Concluding"].is_array());
        assert!(checkpoint.get("after").is_none());
        let key = job.auto_key.unwrap();
        let delivery = key.strip_suffix(":queue-only").unwrap();
        checkpoint["auto_key"] = json!(delivery);
        checkpoint["navigator"]["after"] = json!(2);
        let mut receipts = vec![delivery.to_owned()];
        if reused {
            receipts.push(format!("reused:2:{delivery}"));
        }
        set_receipts(dir.path(), &receipts);
        conn.execute(
            "UPDATE jobs SET payload=?1,state='pending' WHERE id=?2",
            [checkpoint.to_string(), job.id.to_string()],
        )
        .unwrap();

        let comments = {
            let mut s = db.0.lock().unwrap();
            assert_eq!(s["issues"]["3"]["state"], "open");
            s["issues"]["2"]["state"] = json!(prerequisite);
            s["comments"]["3"].clone()
        };
        let recovered = navigator_harness(dir.path(), workflow_api(&base), "none");
        assert_idle(&recovered).await;
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["3"]["state"], expected_goal, "reused={reused}");
        assert_eq!(s["comments"]["3"], comments);
        assert_eq!(s["deps"]["3"], json!([2]));
        assert_eq!(s["dependency_posts"], json!([]));
        server.abort();
    }
}

#[tokio::test]
async fn sequential_navigator_does_not_accept_unrelated_dependencies() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "none");
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["navigator"] = json!(true);
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["3"]["body"] = json!("Goal");
        s["issues"]["3"]["assignees"] = json!([{"login":"nav"}]);
    }
    let event = sequential_event(&db, 3, 81, "@nav --after=1 --max_round=1 do it");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
    closed_event(&h, 1).await;
    closed_event(&h, 2).await;
    assert!(dir.path().join("101").exists());
    let key = "user:nav:forgejo:shylock/forge-bot:issue:3";
    assert!(h.sessions.get(key).is_none());
    // An independent plan can still accept the original child.
    db.0.lock().unwrap()["issues"]["3"]["body"] = json!("@nav verify the existing work");
    closed_event(&h, 2).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 1);
    assert_eq!(
        session.runs[0].message.as_deref(),
        Some("Closed dependencies [2].")
    );
    server.abort();
}

#[tokio::test]
async fn sequential_follow_up_preserves_dispatch_of_existing_child() {
    check_coordinator_follow_up(3).await;
}

#[tokio::test]
async fn sequential_follow_up_new_prerequisite_is_never_dispatched_as_a_child() {
    check_coordinator_follow_up(4).await;
}

async fn check_coordinator_follow_up(after: u64) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    if after == 4 {
        add_workflow_issue(&mut db.0.lock().unwrap(), 4, &[]);
    }
    let body = format!("@lead-bot --after={after} summarize progress");
    let event = sequential_event(&db, 1, 81, &body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    let poller = workflow_poller(&h, dir.path(), &base);
    for _ in 0..2 {
        wake_issue(&h, 2).await;
        poller.tick().await.unwrap();
    }
    db.handoff_event(3);
    assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3"]));
    assert!(h.sessions.list().is_empty());
    assert_eq!(h.sessions.pending_jobs().unwrap().len(), 1);
    db.0.lock().unwrap()["issues"]["3"]["state"] = json!("closed");
    if after == 4 {
        // Only the follow-up waits for #4. It cannot hold final acceptance.
        wake_issue(&h, 3).await;
        poller.tick().await.unwrap();
        waiting_for(&h, 1).await;
        assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3"]));
        assert_eq!(
            h.sessions.list()[0].runs[0].message.as_deref(),
            Some("Closed dependencies [2, 3].")
        );
        db.0.lock().unwrap()["issues"]["4"]["state"] = json!("closed");
    }
    closed_event(&h, after).await;
    let session = h
        .sessions
        .get("user:lead-bot:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    let messages: Vec<_> = session
        .runs
        .iter()
        .filter_map(|r| r.message.as_deref())
        .collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages.contains(&"summarize progress"));
    assert!(messages.contains(&"Closed dependencies [2, 3]."));
    server.abort();
}

#[tokio::test]
async fn sequential_deleted_request_leaves_native_dispatch_unchanged() {
    check_lost_schedule_evidence(4, LostEvidence::Comment).await;
    check_lost_schedule_evidence(3, LostEvidence::Comment).await;
}

#[tokio::test]
async fn sequential_fresh_session_preserves_real_children_regardless_of_link_order() {
    check_lost_schedule_evidence(4, LostEvidence::Session).await;
    check_lost_schedule_evidence(4, LostEvidence::LaterChild).await;
    check_lost_schedule_evidence(4, LostEvidence::LaterChildRestart).await;
    check_lost_schedule_evidence(3, LostEvidence::Session).await;
}

#[tokio::test]
async fn sequential_upgrade_preserves_an_old_scheduling_link_as_a_prerequisite() {
    check_lost_schedule_evidence(4, LostEvidence::LegacyLink).await;
}

#[tokio::test]
async fn sequential_delivery_alone_does_not_prove_a_reused_link() {
    check_lost_schedule_evidence(4, LostEvidence::LinkReceipt).await;
    check_lost_schedule_evidence(4, LostEvidence::DeliveryOnly).await;
    check_lost_schedule_evidence(4, LostEvidence::BothReceipts).await;
    check_lost_schedule_evidence(3, LostEvidence::LinkReceipt).await;
}

#[tokio::test]
async fn cancelled_wait_distinguishes_legacy_prerequisite_from_later_child() {
    check_lost_schedule_evidence(4, LostEvidence::CancelledLegacy).await;
    check_lost_schedule_evidence(4, LostEvidence::CancelledQueueOnly).await;
}

#[derive(PartialEq)]
enum LostEvidence {
    LinkReceipt,
    CancelledLegacy,
    CancelledQueueOnly,
    DeliveryOnly,
    BothReceipts,
    LaterChildRestart,
    Comment,
    LegacyLink,
    Session,
    LaterChild,
}

async fn check_lost_schedule_evidence(after: u64, lost: LostEvidence) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    add_workflow_issue(&mut db.0.lock().unwrap(), 4, &[]);
    let body = format!("@lead-bot --after={after} summarize progress");
    let event = sequential_event(&db, 1, 81, &body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_eq!(db.0.lock().unwrap()["deps"]["1"], json!([2, 3]));
    let mut receipts = receipts(dir.path());
    assert!(
        !receipts
            .iter()
            .any(|r| r.starts_with("dependency:") || r.starts_with("reused:"))
    );
    let h = match lost {
        LostEvidence::LegacyLink
        | LostEvidence::LinkReceipt
        | LostEvidence::CancelledLegacy
        | LostEvidence::DeliveryOnly
        | LostEvidence::BothReceipts => {
            // Old jobs and deliveries used the same unversioned receipt.
            let mut job = h.sessions.pending_jobs().unwrap().pop().unwrap();
            let key = job.auto_key.as_mut().unwrap();
            let old = key.strip_suffix(":queue-only").unwrap().to_owned();
            assert!(old.starts_with("delivery:"));
            receipts.retain(|r| r != key);
            if lost != LostEvidence::BothReceipts {
                receipts.push(old.clone());
            }
            *key = old;
            if lost == LostEvidence::DeliveryOnly {
                h.sessions.remove_job(job.id).unwrap();
            } else {
                h.sessions.save_job(&job).unwrap();
            }
            drop(h);
            if after == 3 {
                db.0.lock().unwrap()["timeline"]["1"] = json!([[
                    dependency_event("lead-bot", 3),
                    {"type":"comment","user":{"login":"shylock"},"body":body,"id":81}
                ]]);
            } else {
                db.0.lock().unwrap()["deps"]["1"] = json!([2, 3, 4]);
            }
            if lost == LostEvidence::LegacyLink {
                receipts.push("dependency:shylock/forge-bot:1:4".into());
            }
            set_receipts(dir.path(), &receipts);
            if lost == LostEvidence::CancelledLegacy {
                harness_with_api(
                    dir.path(),
                    |cfg| {
                        cfg.session.recover = true;
                        add_orchestration_users(cfg);
                    },
                    workflow_api(&base),
                )
            } else {
                close_only_harness(dir.path(), &base, |_| {})
            }
        }
        LostEvidence::CancelledQueueOnly => {
            db.0.lock().unwrap()["deps"]["1"] = json!([2, 3, 4]);
            h
        }
        LostEvidence::LaterChildRestart => {
            drop(h);
            db.0.lock().unwrap()["deps"]["1"] = json!([2, 3, 4]);
            let h = close_only_harness(dir.path(), &base, |_| {});
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
            h
        }
        LostEvidence::LaterChild | LostEvidence::Session => {
            drop(h);
            if lost == LostEvidence::LaterChild {
                db.0.lock().unwrap()["deps"]["1"] = json!([2, 3, 4]);
            }
            close_only_harness(fresh.path(), &base, |_| {})
        }
        LostEvidence::Comment => {
            db.0.lock().unwrap()["comments"]["1"]
                .as_array_mut()
                .unwrap()
                .remove(0);
            h
        }
    };
    let h = if matches!(
        lost,
        LostEvidence::CancelledLegacy | LostEvidence::CancelledQueueOnly
    ) {
        let key = h.sessions.pending_jobs().unwrap()[0].session_key();
        assert!(h.dispatcher.terminate_queued(&key).await.unwrap());
        drop(h);
        let h = close_only_harness(dir.path(), &base, |_| {});
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        h
    } else {
        h
    };
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    wake_issue(&h, 2).await;
    db.handoff_event(3);
    if matches!(
        lost,
        LostEvidence::LaterChild
            | LostEvidence::LaterChildRestart
            | LostEvidence::CancelledQueueOnly
    ) {
        db.handoff_event(4);
        assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3", "4"]));
    } else {
        let s = db.0.lock().unwrap();
        assert_eq!(s["assigned"], json!(["3"]));
        assert_eq!(s["comments"]["4"], json!([]));
    }
    server.abort();
}

fn description_event(db: &Workflow, number: u64, body: &str) -> Value {
    let mut event = work_event(number);
    event["action"] = json!("opened");
    event["issue"]["user"] = json!({"login":"shylock"});
    event["issue"]["body"] = json!(body);
    event.as_object_mut().unwrap().remove("comment");
    db.0.lock().unwrap()["issues"][number.to_string()]["body"] = json!(body);
    event
}

fn opening_request(db: &Workflow, number: u64, body: &str) -> String {
    description_event(db, number, body).to_string()
}

fn edit_request(db: &Workflow, number: u64, editor: &str, body: &str) -> String {
    let mut edit = description_event(db, number, body);
    edit["action"] = json!("edited");
    edit["sender"]["login"] = json!(editor);
    edit.to_string()
}

#[tokio::test]
async fn cancelled_description_edit_suppresses_only_that_version_across_editors() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    db.0.lock().unwrap()["issues"]["1"]["body"] = json!("plain parent");
    let h = harness_with_sampler(
        dir.path(),
        |cfg| {
            cfg.session.recover = false;
            add_orchestration_users(cfg);
        },
        workflow_api(&base),
        || forge_bot::load::Readings {
            cpu_busy: Some(99.),
            ..Default::default()
        },
    );
    let body = "@lead-bot coordinate the work";
    let edit = edit_request(&db, 1, "other", body);
    assert_eq!(accepted(&h.app, "issues", &edit).await, 1);
    let key = h.sessions.pending_jobs().unwrap()[0].session_key();
    assert!(h.dispatcher.terminate_queued(&key).await.unwrap());
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    wake_issue(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    drop(h);

    let h = close_only_harness(dir.path(), &base, |_| {});
    wake_issue(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    let replay = opening_request(&db, 1, body);
    assert_eq!(accepted(&h.app, "issues", &replay).await, 0);
    db.0.lock().unwrap()["issues"]["1"]["body"] = json!("@lead-bot new plan");
    wake_issue(&h, 2).await;
    db.handoff_event(3);
    assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3"]));
    server.abort();
}

#[tokio::test]
async fn sequential_worker_description_prevents_a_second_handoff() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    db.0.lock().unwrap()["deps"]["1"] = json!([2]);
    let event = opening_request(&db, 3, "@shylock-bot --after=2 do it");
    assert_eq!(accepted(&h.app, "issues", &event).await, 1);
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([2, 3]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["assigned"], json!([]));
    assert!(!s["comments"]["3"].to_string().contains("[parent plan]"));
    let runs = &h.sessions.list()[0].runs;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].message.as_deref(), Some("do it"));
    server.abort();
}

#[tokio::test]
async fn sequential_accepted_opening_does_not_resolve_a_pending_edit() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    db.0.lock().unwrap()["deps"]["1"] = json!([2]);
    let event = opening_request(&db, 3, "@shylock-bot --after=2 do it");
    assert_eq!(accepted(&h.app, "issues", &event).await, 1);
    let edit = edit_request(&db, 3, "shylock", "@shylock-bot --after=2 changed");
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([2, 3]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    wake_issue(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    assert_eq!(accepted(&h.app, "issues", &edit).await, 1);
    // The original job remains parked because its body no longer matches.
    waiting_for(&h, 1).await;
    let runs = &h.sessions.list()[0].runs;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].message.as_deref(), Some("changed"));
    server.abort();
}

#[tokio::test]
async fn sequential_close_before_opening_waits_for_worker_description() {
    check_deferred_description(Opening::Accepted).await;
}

#[tokio::test]
async fn sequential_rejected_opening_releases_deferred_worker_without_polling() {
    check_deferred_description(Opening::MissingIssue).await;
}

#[tokio::test]
async fn sequential_stale_opening_does_not_dispatch_over_an_edit() {
    check_deferred_description(Opening::Edited { edit_first: false }).await;
    check_deferred_description(Opening::Edited { edit_first: true }).await;
}

#[derive(PartialEq)]
enum Opening {
    Accepted,
    MissingIssue,
    Edited { edit_first: bool },
}

async fn check_deferred_description(opening: Opening) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    let body = if opening == Opening::MissingIssue {
        "@shylock-bot --after=4 do it"
    } else {
        "@shylock-bot --after=2 do it"
    };
    let event = opening_request(&db, 3, body);
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    closed_event(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    if let Opening::Edited { edit_first } = opening {
        let edit = edit_request(&db, 3, "shylock", "@shylock-bot --after=2 changed");
        let deliveries = if edit_first {
            [(&edit, 1), (&event, 0)]
        } else {
            [(&event, 0), (&edit, 1)]
        };
        for (payload, count) in deliveries {
            assert_eq!(accepted(&h.app, "issues", payload).await, count);
        }
        assert_eq!(accepted(&h.app, "issues", &edit).await, 0);
    } else {
        assert_eq!(
            accepted(&h.app, "issues", &event).await,
            usize::from(opening == Opening::Accepted)
        );
    }
    assert_eq!(accepted(&h.app, "issues", &event).await, 0);
    let task = run_worker_handoffs(&h, &db).await;
    match opening {
        Opening::Accepted => assert_eq!(task, "do it"),
        Opening::Edited { .. } => assert_eq!(task, "changed"),
        Opening::MissingIssue => assert!(
            task.starts_with("Implement and validate this issue"),
            "{task}"
        ),
    }
    server.abort();
}

async fn run_worker_handoffs(h: &Harness, db: &Workflow) -> String {
    let comments = db.0.lock().unwrap()["comments"]["3"].clone();
    for (i, comment) in comments.as_array().unwrap().iter().enumerate() {
        let body = comment["body"].as_str().unwrap();
        if body.contains("[parent plan]") {
            let delivery = review_event(103 + i as u64, 3, "lead-bot", body);
            assert_eq!(accepted(&h.app, "issue_comment", &delivery).await, 1);
        }
    }
    assert_idle(h).await;
    let session = h
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:3")
        .unwrap();
    assert_eq!(session.runs.len(), 1);
    session.runs[0].message.clone().unwrap()
}

#[tokio::test]
async fn sequential_rejected_worker_edit_allows_coordinator_dispatch() {
    for (editor, close_first) in [("other", false), ("other", true), ("shylock", false)] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = close_only_harness(dir.path(), &base, |_| {});
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["3"]["body"] = json!("Plain text");
            add_workflow_issue(&mut s, 4, &[]);
            if editor == "shylock" {
                s["unreadable_issue"] = json!("4");
            }
        }
        let edit = edit_request(&db, 3, editor, "@shylock-bot --after=4 do it");
        if close_first {
            db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
            closed_event(&h, 2).await;
            assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
        }
        assert_eq!(accepted(&h.app, "issues", &edit).await, 0);
        {
            let s = db.0.lock().unwrap();
            assert!(
                s["comments"]["3"][0]["body"]
                    .as_str()
                    .unwrap()
                    .contains("No job started")
            );
            assert_eq!(s["deps"]["3"], json!([2]));
        }
        if !close_first {
            db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
            closed_event(&h, 2).await;
            let poller = workflow_poller(&h, dir.path(), &base);
            poller.tick().await.unwrap();
            poller.tick().await.unwrap();
        }
        assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3"]));
        let task = run_worker_handoffs(&h, &db).await;
        assert!(
            task.starts_with("Implement and validate this issue"),
            "{task}"
        );
        server.abort();
    }
}

#[tokio::test]
async fn busy_repeat_releases_a_child_deferred_by_close_before_webhook() {
    tokio::time::timeout(Duration::from_secs(6), check_deferred_repeat(false))
        .await
        .expect("busy rejection must release the child without polling");
}

#[tokio::test]
async fn late_busy_repeat_releases_the_only_queue_slot_before_reconciliation() {
    tokio::time::timeout(Duration::from_secs(6), check_deferred_repeat(true))
        .await
        .expect("repeat and competing --after submission must both finish");
}

async fn check_deferred_repeat(late: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(
        dir.path(),
        |cfg| {
            cfg.session.recover = false;
            cfg.session.queue_capacity = 1;
            add_orchestration_users(cfg);
            add_reviewer(cfg);
            let agent = cfg.agents.overrides.get_mut("custom").unwrap();
            agent.command = Some("sh".into());
            agent.args = Some(vec![
                "-ec".into(),
                r#"cat >/dev/null; if [ "$FORGE_BOT_IS_PULL_REQUEST" = true ]; then exec sleep 60; fi"#
                    .into(),
            ]);
        },
        workflow_api(&base),
    );
    db.0.lock().unwrap()["comments"]["7"] = json!([]);
    db.0.lock().unwrap()["pr"]["body"] = json!("Addresses #3");
    let review =
        review_event(80, 7, "shylock", "@review-bot review").replace("Closes #1", "Addresses #3");
    let key = "user:review-bot:forgejo:shylock/forge-bot:issue:3";
    let start_review = async || {
        assert_eq!(accepted(&h.app, "issue_comment", &review).await, 1);
        while !h.sessions.get(key).is_some_and(|s| s.is_running()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    if !late {
        start_review().await;
    }
    let body = if late {
        "@shylock-bot --repeat --after=2 do it"
    } else {
        "@shylock-bot --repeat do it"
    };
    let repeat = sequential_event(&db, 3, 81, body);
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    wake_issue(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));

    let mut delivery = std::pin::pin!(accepted(&h.app, "issue_comment", &repeat));
    if late {
        // Stop polling the webhook inside --after verification, between
        // the initial busy check and the final locked admission check.
        db.0.lock().unwrap()["dependency_reads"] = json!([]);
        tokio::select! {
            biased;
            _ = async {
                while db.0.lock().unwrap()["dependency_reads"][0] != "3" {
                    tokio::task::yield_now().await;
                }
            } => (),
            _ = &mut delivery => panic!("repeat finished before checking dependencies"),
        }
        start_review().await;

        // Pause the repeat while the forge is answering its busy reply.
        tokio::select! {
            biased;
            _ = async {
                while db.0.lock().unwrap()["comments"]["3"][1].is_null() {
                    tokio::task::yield_now().await;
                }
            } => (),
            _ = &mut delivery => panic!("repeat finished before the busy reply"),
        }
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 4, &[]);
            s["dependency_reads"] = json!([]);
        }
        let other = sequential_event(&db, 4, 82, "@shylock-bot --after=2 independent");
        let (submitted, rejected) =
            tokio::join!(accepted(&h.app, "issue_comment", &other), async {
                // The second request holds reconciliation during this read
                // and needs the only queue slot before it can release the lock.
                while db.0.lock().unwrap()["dependency_reads"][0] != "4" {
                    tokio::task::yield_now().await;
                }
                delivery.await
            });
        assert_eq!((submitted, rejected), (1, 0));
    } else {
        assert_eq!(delivery.await, 0);
    }
    assert_eq!(accepted(&h.app, "issue_comment", &repeat).await, 0);
    {
        let s = db.0.lock().unwrap();
        let comments = s["comments"]["3"].to_string();
        assert_eq!(comments.matches("already running").count(), 1);
        assert_eq!(s["assigned"], json!(["3"]));
        assert_eq!(comments.matches("[parent plan]").count(), 1);
    }
    assert!(h.dispatcher.terminate(key));
    assert_idle(&h).await;
    server.abort();
}

#[tokio::test]
async fn sequential_close_before_webhook_rechecks_rejected_worker() {
    for reject in [false, true] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = close_only_harness(dir.path(), &base, |_| {});
        let event = sequential_event(&db, 3, 81, "@shylock-bot --after=4 do it");
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 4, &[]);
            s["issues"]["4"]["state"] = json!("closed");
            s["issues"]["2"]["state"] = json!("closed");
            if reject {
                s["unreadable_issue"] = json!("4");
            }
        }
        closed_event(&h, 2).await;
        assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
        assert_eq!(
            accepted(&h.app, "issue_comment", &event).await,
            usize::from(!reject)
        );
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        assert_idle(&h).await;
        let s = db.0.lock().unwrap();
        assert_eq!(s["assigned"], if reject { json!(["3"]) } else { json!([]) });
        assert_eq!(
            s["comments"]["3"]
                .to_string()
                .matches("[parent plan]")
                .count(),
            usize::from(reject)
        );
        assert_eq!(h.sessions.list().len(), usize::from(!reject));
        server.abort();
    }
}

#[tokio::test]
async fn sequential_planner_description_resumes_for_later_child() {
    check_direct_plan_start("plan-bot", true).await;
}

#[tokio::test]
async fn sequential_orchestrator_description_resumes_for_later_child() {
    check_direct_plan_start("lead-bot", true).await;
}

#[tokio::test]
async fn sequential_planner_self_assignment_preserves_direct_plan() {
    check_direct_plan_start("plan-bot", false).await;
}

#[tokio::test]
async fn sequential_orchestrator_self_assignment_preserves_direct_plan() {
    check_direct_plan_start("lead-bot", false).await;
}

async fn check_direct_plan_start(login: &str, description: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["3"]["body"] = json!("Task");
        if description {
            s["issues"]["3"]["assignees"] = json!([{"login":login}]);
        }
    }
    let body = format!("@{login} --after=1 plan this migration");
    let (kind, event) = if description {
        ("issues", opening_request(&db, 3, &body))
    } else {
        ("issue_comment", sequential_event(&db, 3, 81, &body))
    };
    assert_eq!(accepted(&h.app, kind, &event).await, 1);
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
    closed_event(&h, 1).await;
    let key = format!("user:{login}:forgejo:shylock/forge-bot:issue:3");
    assert_eq!(h.sessions.get(&key).unwrap().runs.len(), 1);
    {
        let mut s = db.0.lock().unwrap();
        let mut history = vec![dependency_event(login, 2)];
        if !description {
            history.push(json!({"type":"comment","user":{"login":"shylock"},"body":body,"id":81}));
            s["issues"]["3"]["assignees"] = json!([{"login":login}]);
            history.push(json!({"type":"assignees","user":{"login":login},"assignee":{"login":login},"removed_assignee":false}));
        }
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4]);
        history.push(dependency_event(login, 4));
        s["timeline"]["3"] = json!([history]);
    }
    closed_event(&h, 4).await;
    workflow_poller(&h, dir.path(), &base).tick().await.unwrap();
    assert_idle(&h).await;
    let session = h.sessions.get(&key).unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(
        session.runs[1].message.as_deref(),
        Some("Closed dependencies [4].")
    );
    // Removing the assignee and starting a new assignment must end
    // the original plan, even when the same account takes it again.
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 5, &[]);
        s["issues"]["5"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4, 5]);
        s["timeline"]["3"][0].as_array_mut().unwrap().extend([
            json!({"type":"assignees","user":{"login":login},"assignee":{"login":login},"removed_assignee":true}),
            json!({"type":"assignees","user":{"login":login},"assignee":{"login":login},"removed_assignee":false}),
            dependency_event(login, 5),
        ]);
    }
    closed_event(&h, 5).await;
    assert_eq!(h.sessions.get(&key).unwrap().runs.len(), 2);
    server.abort();
}

#[tokio::test]
async fn sequential_poll_resolves_worker_request_before_dispatch() {
    check_polled_worker(false, false).await;
    check_polled_worker(false, true).await;
}

#[tokio::test]
async fn sequential_close_defers_dispatch_until_poll_resolves_worker_request() {
    check_polled_worker(true, false).await;
    check_polled_worker(true, true).await;
}

async fn check_polled_worker(close_first: bool, reject: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    sequential_event(&db, 3, 81, "@shylock-bot --after=4 do it");
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["issues"]["2"]["state"] = json!("closed");
        s["polled"] = s["comments"]["3"].clone();
        if reject {
            s["unreadable_issue"] = json!("4");
        }
    }
    if close_first {
        closed_event(&h, 2).await;
        assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    }
    let poller = workflow_poller(&h, dir.path(), &base);
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    {
        let mut s = db.0.lock().unwrap();
        // Include any handoff the coordinator posted in the next poll.
        for comment in s["comments"]["3"].as_array_mut().unwrap() {
            if comment["body"].as_str().unwrap().contains("[parent plan]") {
                let url = work_event(3)["issue"]["html_url"].clone();
                comment["id"] = json!(82);
                comment["issue_url"] = url.clone();
                comment["html_url"] = json!(format!("{}#issuecomment-82", url.as_str().unwrap()));
            }
        }
        s["polled"] = s["comments"]["3"].clone();
    }
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    let session = h
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:3")
        .unwrap();
    assert_eq!(session.runs.len(), 1);
    let message = session.runs[0].message.as_deref().unwrap();
    if reject {
        assert!(
            message.starts_with("Implement and validate this issue"),
            "{message}"
        );
    } else {
        assert_eq!(message, "do it");
    }
    assert_eq!(
        db.0.lock().unwrap()["assigned"],
        if reject { json!(["3"]) } else { json!([]) }
    );
    server.abort();
}

#[tokio::test]
async fn sequential_planner_only_accepts_its_own_later_children() {
    check_scheduled_plan("plan-bot").await;
}

#[tokio::test]
async fn sequential_orchestrator_only_accepts_its_own_later_children() {
    check_scheduled_plan("lead-bot").await;
}

async fn check_scheduled_plan(login: &str) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["3"]["body"] = json!("Task");
        s["issues"]["3"]["assignees"] = json!([{"login":login}]);
    }
    let body = format!("@{login} --after=1 plan this migration");
    // An earlier rejected copy of the same command cannot move the
    // beginning of this plan back before the unrelated link.
    db.0.lock().unwrap()["unreadable_issue"] = json!("1");
    let rejected = sequential_event(&db, 3, 80, &body);
    assert_eq!(accepted(&h.app, "issue_comment", &rejected).await, 0);
    db.0.lock().unwrap()["unreadable_issue"] = Value::Null;
    let event = sequential_event(&db, 3, 81, &body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["state"] = json!("closed");
        s["timeline"]["3"] = json!([[
            {"type":"comment","user":{"login":"shylock"},"body":body,"id":80},
            dependency_event(login, 2),
            {"type":"comment","user":{"login":"shylock"},"body":body,"id":81}], []]);
    }
    closed_event(&h, 1).await;
    closed_event(&h, 2).await;
    let key = format!("user:{login}:forgejo:shylock/forge-bot:issue:3");
    let session = h.sessions.get(&key).unwrap();
    assert_eq!(session.runs.len(), 1);
    assert_eq!(
        session.runs[0].message.as_deref(),
        Some("plan this migration")
    );
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4]);
        s["timeline"]["3"][1] = json!([dependency_event(login, 4)]);
    }
    closed_event(&h, 4).await;
    let session = h.sessions.get(&key).unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(
        session.runs[1].message.as_deref(),
        Some("Closed dependencies [4].")
    );
    server.abort();
}

#[tokio::test]
async fn sequential_rejected_worker_does_not_block_coordinator_dispatch() {
    for rejected in [true, false] {
        check_scheduled_dispatch("shylock", rejected).await;
    }
}

#[tokio::test]
async fn sequential_rejected_self_handoff_does_not_block_coordinator_dispatch() {
    for rejected in [true, false] {
        check_scheduled_dispatch("lead-bot", rejected).await;
    }
}

async fn check_scheduled_dispatch(author: &str, rejected: bool) {
    let self_handoff = author == "lead-bot";
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        if rejected {
            s["unreadable_issue"] = json!("4");
        }
    }
    let event = if self_handoff {
        let event = thread_comment(
            work_event(3),
            81,
            author,
            "@lead-bot --after=4 handle child for #1",
        );
        let mut s = db.0.lock().unwrap();
        s["issues"]["3"]["body"] = json!("Child");
        s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
        s["comments"]["3"] = json!([event["comment"]]);
        event.to_string()
    } else {
        sequential_event(&db, 3, 81, "@shylock-bot --after=4 do it")
    };
    assert_eq!(
        accepted(&h.app, "issue_comment", &event).await,
        usize::from(!rejected)
    );
    {
        let mut s = db.0.lock().unwrap();
        if rejected {
            s["issues"]["3"]["assignees"] = json!([]);
        }
        s["unreadable_issue"] = Value::Null;
        s["issues"]["4"]["state"] = json!("closed");
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    // After an accepted self-handoff runs, even an unassigned child must
    // stay deduplicated on the next close.
    if self_handoff && !rejected {
        db.0.lock().unwrap()["issues"]["3"]["assignees"] = json!([]);
    }
    closed_event(&h, 2).await;
    let s = db.0.lock().unwrap();
    assert_eq!(
        s["assigned"],
        if rejected { json!(["3"]) } else { json!([]) }
    );
    let handoffs = s["comments"]["3"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|comment| comment["body"].as_str().unwrap().contains("[parent plan]"))
        .count();
    assert_eq!(handoffs, usize::from(rejected));
    server.abort();
}

#[tokio::test]
async fn sequential_rejected_navigator_selection_is_skipped_on_recovery() {
    check_navigator_selection_after_rejection("").await;
}

#[tokio::test]
async fn sequential_navigator_recovers_selection_from_matching_handoff() {
    check_navigator_selection_after_rejection("--after=3").await;
}

async fn check_navigator_selection_after_rejection(options: &str) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "early-satisfied");
    db.0.lock().unwrap()["issues"]["3"]["state"] = json!("closed");
    navigator_request(&h, &db, 77, "Improve onboarding", options).await;
    db.0.lock().unwrap()["unreadable_issue"] = json!("2");
    let event = sequential_event(&db, 1, 78, "@nav --after=2 --model=sample Check progress");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    db.0.lock().unwrap()["unreadable_issue"] = Value::Null;

    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), "early-satisfied");
    set_navigator_work(&db, 102, Some(20));
    closed_event(&restarted, 102).await;
    let sequence = std::fs::read_to_string(fresh.path().join("sequence")).unwrap();
    assert_eq!(sequence.lines().count(), 3, "{sequence}");
    assert!(
        sequence.lines().all(|run| run.contains("--model chosen ")),
        "{sequence}"
    );
    server.abort();
}

fn scheduled_handoff(db: &Workflow, recipient: &str) -> String {
    let body = format!("@{recipient} --after=2 handle child for #1");
    let event = thread_comment(work_event(3), 83, "lead-bot", &body);
    let mut s = db.0.lock().unwrap();
    s["issues"]["1"]["body"] = json!("Parent");
    s["deps"]["1"] = json!([3]);
    add_workflow_issue(&mut s, 3, &[]);
    s["issues"]["3"]["assignees"] = json!([{"login":recipient}]);
    s["comments"]["3"] = json!([event["comment"]]);
    s["timeline"]["3"] = json!([[
        {"type":"assignees","user":{"login":"lead-bot"},"assignee":{"login":recipient},"removed_assignee":false},
        {"type":"comment","user":{"login":"lead-bot"},"body":body}
    ], [], []]);
    event.to_string()
}

#[tokio::test]
async fn sequential_self_handoff_does_not_accept_its_prerequisite() {
    check_self_handoff(false).await;
}

#[tokio::test]
async fn cancelled_self_handoff_cannot_authorize_acceptance_after_restart() {
    check_self_handoff(true).await;
}

async fn check_self_handoff(cancel: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let event = scheduled_handoff(&db, "lead-bot");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["deps"]["3"], json!([]));
        assert_eq!(s["dependency_posts"], json!([]));
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([4]);
        s["timeline"]["3"][1] = json!([dependency_event("lead-bot", 4)]);
    }
    let key = "user:lead-bot:forgejo:shylock/forge-bot:issue:3";
    if cancel {
        let parked = h.sessions.pending_jobs().unwrap().pop().unwrap();
        assert!(h.dispatcher.terminate_queued(key).await.unwrap());
        closed_event(&h, 4).await;
        assert!(h.sessions.list().is_empty());
        let restarted = specialist_harness(dir.path(), &base, UserRole::Planner);
        assert_eq!(accepted(&restarted.app, "issue_comment", &event).await, 0);
        closed_event(&restarted, 4).await;
        assert!(restarted.sessions.list().is_empty());

        // Simulate interruption between receipt replacement and file removal.
        restarted.sessions.save_job(&parked).unwrap();
        let recovered = harness_with_api(
            dir.path(),
            |config| {
                config.session.recover = true;
                add_orchestration_users(config);
            },
            workflow_api(&base),
        );
        assert!(recovered.sessions.pending_jobs().unwrap().is_empty());
        assert_eq!(recovered.dispatcher.capacity().queued, 0);
        server.abort();
        return;
    }
    // A parked handoff cannot yet authorize acceptance of a real link.
    wake_issue(&h, 4).await;
    waiting_for(&h, 1).await;
    assert!(h.sessions.list().is_empty());
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 1);
    assert_eq!(
        session.runs[0].message.as_deref(),
        Some("handle child for #1")
    );
    // Once the handoff runs, the genuine child can trigger acceptance.
    closed_event(&h, 4).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(
        session.runs[1].message.as_deref(),
        Some("Closed dependencies [4].")
    );
    server.abort();
}

enum ParentFault {
    Read,
    MissingLink,
    FinalRead,
}

async fn retry_scheduled_handoff(fault: ParentFault) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let event = scheduled_handoff(&db, "shylock-bot");
    if matches!(fault, ParentFault::FinalRead) {
        let mut s = db.0.lock().unwrap();
        s["issues"]["2"]["state"] = json!("closed");
        s["fail_blocks"] = json!(3);
        // Permit admission and the initial parent check in the probe.
        s["good_parent_reads"] = json!(2);
    }
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    let original = h.sessions.pending_jobs().unwrap().pop().unwrap();
    if !matches!(fault, ParentFault::FinalRead) {
        {
            let mut s = db.0.lock().unwrap();
            if matches!(fault, ParentFault::Read) {
                s["fail_blocks"] = json!(3);
            } else {
                s["deps"]["1"] = json!([]);
            }
            s["issues"]["2"]["state"] = json!("closed");
        }
        wake_issue(&h, 2).await;
    }
    // A later request in the same conversation cannot overtake the check.
    let other = review_event(84, 3, "shylock", "@shylock-bot independent");
    assert_eq!(accepted(&h.app, "issue_comment", &other).await, 1);
    let key = original.session_key();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !h
            .sessions
            .get(&key)
            .is_some_and(|s| s.runs.last().is_some_and(|r| r.finished_at.is_some()))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        h.sessions
            .pending_jobs()
            .unwrap()
            .iter()
            .filter(|j| j.id == original.id)
            .count(),
        1
    );
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["fail_blocks"] = Value::Null;
        s["deps"]["1"] = json!([3]);
    }
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let session = h.sessions.get(&key).unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(session.runs[1].job_id, original.id);
    server.abort();
}

#[tokio::test]
async fn sequential_handoff_survives_failed_parent_read() {
    retry_scheduled_handoff(ParentFault::Read).await;
}

#[tokio::test]
async fn sequential_handoff_survives_missing_parent_link() {
    retry_scheduled_handoff(ParentFault::MissingLink).await;
}

#[tokio::test]
async fn sequential_handoff_survives_failed_final_parent_check() {
    retry_scheduled_handoff(ParentFault::FinalRead).await;
}

#[tokio::test]
async fn sequential_capacity_hold_invalidates_a_successful_probe() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["issues"]["1"]["state"] = json!("closed");
        s["slow_reads"] = json!(2);
    }
    let count = std::sync::atomic::AtomicUsize::new(0);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let h = harness_with_sampler(
        dir.path(),
        |config| config.session.recover = false,
        workflow_api(&base),
        move || {
            let sample = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tx.send(sample).unwrap();
            forge_bot::load::Readings {
                memory_available: Some(if sample == 1 { 5. } else { 80. }),
                ..Default::default()
            }
        },
    );
    let event = sequential_event(&db, 2, 82, "@shylock-bot --after=1 do it");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_eq!(rx.recv().await, Some(0));
    assert_eq!(rx.recv().await, Some(1));
    // The refresh after a slow successful probe actually held dispatch.
    // Reopen before host recovery. Only the independent request can run.
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("open");
    assert_eq!(h.dispatcher.capacity().busy, 0);
    tokio::time::pause();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .unwrap(),
        Some(2)
    );
    tokio::time::resume();
    let other = review_event(84, 2, "shylock", "@shylock-bot independent");
    assert_eq!(accepted(&h.app, "issue_comment", &other).await, 1);
    waiting_for(&h, 1).await;
    assert_eq!(
        h.sessions.list()[0].runs[0].message.as_deref(),
        Some("independent")
    );
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
    closed_event(&h, 1).await;
    assert_eq!(
        h.sessions.list()[0].runs[1].message.as_deref(),
        Some("do it")
    );
    server.abort();
}

#[tokio::test]
async fn sequential_slow_forge_read_refreshes_load_without_repeating_the_probe() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 1, &[]);
        s["issues"]["1"]["state"] = json!("closed");
        s["slow_reads"] = json!(5);
    }
    let event = sequential_event(&db, 2, 82, "@shylock-bot --after=1 do it");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    wait_for_jobs(&h.sessions).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    // One admission read and one final probe, both slower than the host sample.
    assert_eq!(db.0.lock().unwrap()["slow_reads"], json!(3));
    server.abort();
}

#[tokio::test]
async fn workflow_human_delivery_is_durable_without_assignment_checks() {
    let (_db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    for expected in [1, 0] {
        // The parent belongs to the coordinator. A direct human comment to
        // the worker is still valid and must not be treated as a handoff.
        let h = workflow_harness(dir.path(), &base, false);
        assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, expected);
        assert_idle(&h).await;
        assert_eq!(h.sessions.list()[0].runs.len(), 1);
    }
    server.abort();
}

async fn merge_event(h: &Harness, pr: u64) {
    let event = json!({"repository":{"full_name":"shylock/forge-bot"},"action":"closed","pull_request":{"number":pr}});
    assert_eq!(
        accepted(&h.app, "pull_request", &event.to_string()).await,
        0
    );
    assert_idle(h).await;
}

// Work already dispatched with reciprocal links still uses reviewer closure.
fn reviewed_task(s: &mut Value, number: u64) {
    let key = number.to_string();
    s["issues"][&key]["assignees"] = json!([{"login":"shylock-bot"}]);
    s["comments"][&key] = json!([{"user":{"login":"shylock-bot"},"body":"Implementation PR: #7"}]);
    s["pr"]["body"] = json!(format!("Implementation issue: #{number}"));
    s["pr"]["merged"] = json!(true);
    s["pr"]["merged_at"] = json!("2026-12-16T12:00:00Z");
    s["pr"]["merge_commit_sha"] = json!("a".repeat(40));
    s["reviews"] = json!([{"id":3,"user":{"login":"review-bot"},"state":"APPROVED",
        "commit_id":"a".repeat(40),"dismissed":false,"stale":false}]);
}

fn pending_review(s: &mut Value, required: u64) {
    reviewed_task(s, 1);
    s["deps"]["1"] = json!([]);
    s["pr"]["state"] = json!("open");
    s["pr"]["merged"] = json!(false);
    s["pr"]["draft"] = json!(false);
    s["pr"]["base"]["ref"] = json!("release/next");
    s["pr"]["base"]["sha"] = json!("b".repeat(40));
    s["pr"]["merge_base"] = s["pr"]["base"]["sha"].clone();
    s["reviews"][0]["official"] = json!(true);
    s["rules"] = json!({"name":"release/next","user_can_merge":true,"required_approvals":required});
    s["posts"] = json!([]);
}

fn merge_requests(token: &str, count: usize) -> Value {
    let request = json!([format!("token {token}"), {
        "Do": "fast-forward-only",
        "merge_when_checks_succeed": false,
        "head_commit_id": "a".repeat(40)
    }]);
    Value::Array(vec![request; count])
}

fn approval_event(id: u64, login: &str, content: &str) -> String {
    json!({"repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"html_url":"http://forge.local:3000/shylock/forge-bot/pulls/7"},
        "sender":{"login":login},
        "review":{"id":id,"type":"pull_request_review_approved","content":content}})
    .to_string()
}

const APPROVAL: &str = "pull_request_approved";

#[tokio::test]
async fn closing_reference_wakes_dependents_on_forgejo_closure_without_a_backlink() {
    for review in [false, true] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        db.0.lock().unwrap()["pr"]["body"] = json!("Closes #2");
        let h = workflow_harness(dir.path(), &base, review);
        merge_event(&h, 7).await;
        assert!(h.sessions.list().is_empty());
        {
            let mut s = db.0.lock().unwrap();
            s["pr"]["merged"] = json!(true);
            // Forgejo applies the closing reference on merge.
            s["issues"]["2"]["state"] = json!("closed");
        }
        closed_event(&h, 2).await;
        merge_event(&h, 7).await;
        closed_event(&h, 2).await;
        let s = db.0.lock().unwrap();
        assert_eq!(s["closed"], json!([]));
        assert_eq!(s["comments"]["2"], json!([]));
        assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 1);
        server.abort();
    }
}

fn stale_harness(dir: &std::path::Path, base: &str) -> Harness {
    stale_with_policy(
        dir,
        base,
        PolicyConfig {
            allowed_repos: vec!["shylock/forge-bot".into()],
            allowed_users: vec!["shylock".into(), "creator".into(), "ignored".into()],
            ignored_users: vec!["Ignored".into()],
            ..Default::default()
        },
    )
}

fn stale_with_policy(dir: &std::path::Path, base: &str, policy: PolicyConfig) -> Harness {
    pr_harness(dir, base, |config| {
        config.policy = policy;
        add_reviewer(config);
    })
}

fn add_reviewer(config: &mut Config) {
    add_planner(config, "review-bot");
    let reviewer = config.users.get_mut("review-bot").unwrap();
    reviewer.role = UserRole::Reviewer;
    reviewer.token = Some("reviewer-token".into());
}

fn pr_harness(dir: &std::path::Path, base: &str, users: impl FnOnce(&mut Config)) -> Harness {
    let configure = |config: &mut Config| {
        let passwd = config.executor.passwd_file.clone();
        config.executor = Default::default();
        config.executor.passwd_file = passwd;
        configure_ci(config, base);
        config.users.get_mut("default").unwrap().token = Some("worker-token".into());
        users(config);
    };
    // Keep mentioned jobs queued while testing the live per-user HTTP clients.
    harness_with_sampler(dir, configure, Arc::new(NoopForgeApi), || {
        forge_bot::load::Readings {
            memory_available: Some(5.),
            ..Default::default()
        }
    })
}

fn approved_stale_pull(s: &mut Value) {
    pending_review(s, 1);
    s["pr"]["merge_base"] = json!("c".repeat(40));
    s["comments"]["7"] = json!([]);
}

fn stale_push() -> String {
    json!({"ref":"refs/heads/release/next", "repository":{"full_name":"shylock/forge-bot"}})
        .to_string()
}

#[tokio::test]
async fn default_policy_allows_reviewer_mentions_without_enabling_ci_or_merges() {
    check_peer_mentions(PolicyConfig::default()).await;
}

#[tokio::test]
async fn peer_mentions_use_forge_access_outside_the_local_allowlists() {
    check_peer_mentions(PolicyConfig {
        allowed_repos: vec!["other/repo".into()],
        allowed_users: vec!["stranger".into()],
        ..Default::default()
    })
    .await;
}

async fn check_peer_mentions(policy: PolicyConfig) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_with_policy(dir.path(), &base, policy);
    let approval = approval_event(3, "review-bot", "");
    pending_review(&mut db.0.lock().unwrap(), 1);
    assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["posts"], json!([]));
        approved_stale_pull(&mut s);
        s["pr"]["user"]["login"] = json!("stranger");
    }
    assert_eq!(accepted(&h.app, "push", &stale_push()).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["comments"]["7"], json!([]));
        s["pr"]["user"]["login"] = json!("shylock-bot");
        s["deny_comments"] = json!(true);
    }
    // The reviewer cannot post when Forgejo denies write access. Redelivery
    // after permission is granted must still produce exactly one comment.
    let response = h
        .app
        .clone()
        .oneshot(signed_request("push", &stale_push()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(h.sessions.pending_jobs().unwrap().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["comments"]["7"], json!([]));
        s["deny_comments"] = json!(false);
    }
    assert_eq!(accepted(&h.app, "push", &stale_push()).await, 0);
    assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
    let body = {
        let s = db.0.lock().unwrap();
        let comments = s["comments"]["7"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        comments[0]["body"].as_str().unwrap().to_owned()
    };
    assert!(body.starts_with("@shylock-bot "));
    let ci = ci_event().replace("head123", &"a".repeat(40));
    assert_eq!(accepted(&h.app, "action_run_failure", &ci).await, 0);
    assert!(h.sessions.pending_jobs().unwrap().is_empty());

    for (id, author, expected) in [
        (80, "stranger", 0),
        (81, "shylock-bot", 0),
        (82, "review-bot", 1),
    ] {
        let thread = json!({
            "action":"created", "repository":{"full_name":"shylock/forge-bot"},
            "issue":{"number":7, "pull_request":{}, "html_url":format!("{base}/shylock/forge-bot/pulls/7")}
        });
        let payload = thread_comment(thread, id, author, &body);
        assert_eq!(
            accepted(&h.app, "issue_comment", &payload.to_string()).await,
            expected,
            "{author}"
        );
    }
    assert_eq!(h.sessions.pending_jobs().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn approved_stale_pull_mentions_only_creator_once_per_head_and_base() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_harness(dir.path(), &base);
    {
        let mut s = db.0.lock().unwrap();
        approved_stale_pull(&mut s);
        s["pr"]["mergeable"] = json!(true);
        s["replacement"] = json!({"number":8, "merged":true});
    }
    let push = stale_push();
    assert_unsigned_rejected(&h.app, "push", &push).await;
    let other = push.replace("release/next", "other");
    assert_eq!(accepted(&h.app, "push", &other).await, 0);
    assert_eq!(db.0.lock().unwrap()["comments"]["7"], json!([]));
    let merged = json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":8,"merged":true,"base":{"ref":"release/next"}}})
    .to_string();
    let results = tokio::join!(
        accepted(&h.app, "push", &push),
        accepted(&h.app, "pull_request", &merged)
    );
    assert_eq!(results, (0, 0));
    assert_eq!(
        db.0.lock().unwrap()["comments"]["7"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let approval = approval_event(3, "review-bot", "");
    let restart = tempfile::tempdir().unwrap();
    let h = stale_harness(restart.path(), &base);
    assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        let comments = s["comments"]["7"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        let body = comments[0]["body"].as_str().unwrap();
        assert!(body.starts_with("@shylock-bot This approved PR"));
        assert_eq!(body.matches('@').count(), 1);
        assert!(body.contains("rerun local checks"));
        assert!(body.contains("request fresh review immediately, without waiting for remote CI"));
        s["pr"]["base"]["sha"] = json!("d".repeat(40));
        s["pr"]["mergeable"] = json!(false);
    }
    assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["comments"]["7"].as_array().unwrap().len(), 2);
        s["pr"]["head"]["sha"] = json!("e".repeat(40));
        s["reviews"][0]["commit_id"] = json!("e".repeat(40));
    }
    assert_eq!(accepted(&h.app, "pull_request", &merged).await, 0);
    let s = db.0.lock().unwrap();
    assert_eq!(s["comments"]["7"].as_array().unwrap().len(), 3);
    assert_eq!(s["posts"], json!([]));
    assert!(h.sessions.list().is_empty());
    server.abort();
}

#[tokio::test]
async fn stale_approval_defers_when_merge_base_becomes_unknown() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_harness(dir.path(), &base);
    let approval = approval_event(3, "review-bot", "");
    for unknown in [Value::Null, json!("abc"), json!("z".repeat(40))] {
        {
            let mut s = db.0.lock().unwrap();
            approved_stale_pull(&mut s);
            s["after_reviews"] = s["pr"].clone();
            s["after_reviews"]["merge_base"] = unknown;
        }
        assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
        let s = db.0.lock().unwrap();
        assert!(s["after_reviews"].is_null());
        assert_eq!(s["posts"], json!([]));
        assert_eq!(s["comments"]["7"], json!([]));
    }
    server.abort();
}

#[tokio::test]
async fn stale_push_finds_approved_pull_after_a_capped_page() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_harness(dir.path(), &base);
    for pagination in ["both", "link", "count"] {
        {
            let mut s = db.0.lock().unwrap();
            approved_stale_pull(&mut s);
            s["pagination"] = json!(pagination);
        }
        assert_eq!(accepted(&h.app, "push", &stale_push()).await, 0);
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["comments"]["7"].as_array().unwrap().len(),
            1,
            "{pagination}"
        );
        assert_eq!(s["posts"], json!([]));
    }
    server.abort();
}

#[tokio::test]
async fn stale_description_mention_queues_review_and_notifies_creator_once() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_harness(dir.path(), &base);
    let edit = {
        let mut s = db.0.lock().unwrap();
        approved_stale_pull(&mut s);
        s["pr"]["body"] = json!("@review-bot please review");
        s["pr"]["html_url"] = json!(format!("{base}/shylock/forge-bot/pulls/7"));
        json!({"action":"edited","repository":{"full_name":"shylock/forge-bot"},
            "sender":{"login":"shylock"}, "pull_request":s["pr"]})
        .to_string()
    };
    for expected in [1, 0] {
        assert_eq!(accepted(&h.app, "pull_request", &edit).await, expected);
        assert_eq!(h.sessions.pending_jobs().unwrap().len(), 1);
        let s = db.0.lock().unwrap();
        let comments = s["comments"]["7"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        assert!(
            comments[0]["body"]
                .as_str()
                .unwrap()
                .starts_with("@shylock-bot ")
        );
        assert_eq!(s["posts"], json!([]));
    }
    server.abort();
}

#[tokio::test]
async fn stale_notification_requires_live_approval_and_trusted_creator() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = stale_harness(dir.path(), &base);
    for case in [
        "current",
        "unknown",
        "unapproved",
        "dismissed",
        "wrong_head",
        "threshold",
        "untrusted",
        "ignored",
        "draft",
        "changed",
        "creator",
    ] {
        {
            let mut s = db.0.lock().unwrap();
            approved_stale_pull(&mut s);
            s["pr"]["user"]["login"] = json!("creator");
            match case {
                "current" => s["pr"]["merge_base"] = json!("b".repeat(40)),
                "unknown" => s["pr"]["merge_base"] = Value::Null,
                "unapproved" => s["reviews"] = json!([]),
                "dismissed" => s["reviews"][0]["dismissed"] = json!(true),
                "wrong_head" => s["reviews"][0]["commit_id"] = json!("f".repeat(40)),
                "threshold" => s["rules"]["required_approvals"] = json!(2),
                "untrusted" | "ignored" => s["pr"]["user"]["login"] = json!(case),
                "draft" => s["pr"]["draft"] = json!(true),
                "changed" => {
                    s["after_reviews"] = s["pr"].clone();
                    s["after_reviews"]["base"]["sha"] = json!("d".repeat(40));
                }
                _ => {}
            }
        }
        assert_eq!(accepted(&h.app, "push", &stale_push()).await, 0);
        let s = db.0.lock().unwrap();
        let comments = s["comments"]["7"].as_array().unwrap();
        assert_eq!(comments.len(), usize::from(case == "creator"), "{case}");
        if case == "creator" {
            assert!(
                comments[0]["body"]
                    .as_str()
                    .unwrap()
                    .starts_with("@creator ")
            );
        }
        assert_eq!(s["posts"], json!([]));
    }
    server.abort();
}

#[tokio::test]
async fn approval_before_ci_retries_as_reviewer_and_only_merge_closes_issue() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    pending_review(&mut db.0.lock().unwrap(), 2);
    let h = harness_with(dir.path(), |config| {
        // Exercise production per-user HTTP clients without launching agents.
        let passwd = config.executor.passwd_file.clone();
        config.executor = Default::default();
        config.executor.passwd_file = passwd;
        config.forges.forgejo.as_mut().unwrap().base_url = base;
        config.policy.allow_all = false;
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        config.users.get_mut("default").unwrap().token = Some("worker-token".into());
        add_planner(config, "review-bot");
        let reviewer = config.users.get_mut("review-bot").unwrap();
        reviewer.role = UserRole::Reviewer;
        reviewer.token = Some("reviewer-token".into());
    });
    let first = approval_event(3, "review-bot", "");
    assert_eq!(accepted(&h.app, APPROVAL, &first).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["posts"], json!([]));
        let mut second = s["reviews"][0].clone();
        second["id"] = json!(4);
        second["user"]["login"] = json!("shylock");
        s["reviews"].as_array_mut().unwrap().push(second);
    }
    let second = approval_event(4, "shylock", "");
    let mut forged = signed_request(APPROVAL, &second);
    forged
        .headers_mut()
        .insert("x-forgejo-signature", "bad".parse().unwrap());
    assert_eq!(
        h.app.clone().oneshot(forged).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(db.0.lock().unwrap()["posts"], json!([]));
    for _ in 0..2 {
        assert_eq!(accepted(&h.app, APPROVAL, &second).await, 0);
    }
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["posts"], merge_requests("reviewer-token", 2));
        assert_eq!(s["closed"], json!([]));
        assert_eq!(s["pr"]["merged"], false);
    }
    // Both deliveries share one timer. The first retry still finds pending CI.
    db.advance_retry(16, |s| s["posts"].as_array().unwrap().len() >= 3)
        .await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["posts"], merge_requests("reviewer-token", 3));
        Workflow::pass_ci(&mut s);
        assert_eq!(s["pr"]["merged"], false);
    }
    db.advance_retry(31, |s| s["pr"]["merged"] == true).await;
    merge_event(&h, 7).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["posts"], merge_requests("reviewer-token", 4));
    assert_eq!(s["pr"]["merge_commit_sha"], "a".repeat(40));
    assert_eq!(s["closed"], json!(["1"]));
    server.abort();
}

#[tokio::test]
async fn approval_after_ci_merges_without_another_event() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, true);
    {
        let mut s = db.0.lock().unwrap();
        pending_review(&mut s, 1);
        Workflow::pass_ci(&mut s);
    }
    let approval = approval_event(3, "review-bot", "");
    assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
    let s = db.0.lock().unwrap();
    assert_eq!(s["pr"]["merged"], true);
    assert_eq!(s["pr"]["merge_commit_sha"], "a".repeat(40));
    assert_eq!(s["posts"], merge_requests("test", 1));
    server.abort();
}

#[tokio::test]
async fn pending_approval_never_follows_a_push_or_a_revoked_review() {
    for case in [
        "push",
        "push_at_write",
        "other_reviewer",
        "dismissed",
        "threshold",
        "retarget",
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = workflow_harness(dir.path(), &base, true);
        pending_review(&mut db.0.lock().unwrap(), 1);
        let approval = approval_event(3, "review-bot", "");
        assert_eq!(accepted(&h.app, APPROVAL, &approval).await, 0);
        // Change the live PR *after* the handler has returned. CI can
        // succeed on B while A's approval is still reported as current.
        {
            let mut s = db.0.lock().unwrap();
            assert_eq!(s["posts"], merge_requests("test", 1));
            match case {
                "push" | "other_reviewer" => s["pr"]["head"]["sha"] = json!("c".repeat(40)),
                "push_at_write" => s["push_at_write"] = json!(true),
                "dismissed" => s["reviews"][0]["dismissed"] = json!(true),
                "threshold" => s["rules"]["required_approvals"] = json!(2),
                "retarget" => s["pr"]["base"]["ref"] = json!("main"),
                _ => unreachable!(),
            }
            if case == "other_reviewer" {
                s["reviews"][0]["dismissed"] = json!(true);
                let mut other = s["reviews"][0].clone();
                other["id"] = json!(4);
                other["user"]["login"] = json!("someone");
                other["dismissed"] = json!(false);
                other["commit_id"] = s["pr"]["head"]["sha"].clone();
                s["reviews"].as_array_mut().unwrap().push(other);
            }
            Workflow::pass_ci(&mut s);
            s["pull_reads"] = json!(0);
            s["review_reads"] = json!(0);
        }
        db.advance_retry(16, |s| match case {
            "dismissed" | "threshold" => s["review_reads"] == 1,
            "push_at_write" => s["posts"].as_array().unwrap().len() == 2,
            _ => s["pull_reads"] == 1,
        })
        .await;
        if case == "other_reviewer" {
            let other = approval_event(4, "someone", "");
            assert_eq!(accepted(&h.app, APPROVAL, &other).await, 0);
        } else {
            // Wait for the in-flight retry to release the reconciliation
            // lock before asserting that it made no further writes.
            let event = json!({"repository":{"full_name":"shylock/forge-bot"},
                "action":"label_updated","pull_request":{"number":7}});
            assert_eq!(
                accepted(&h.app, "pull_request", &event.to_string()).await,
                0
            );
        }
        let s = db.0.lock().unwrap();
        let attempts = if case == "push_at_write" { 2 } else { 1 };
        assert_eq!(s["posts"], merge_requests("test", attempts), "{case}");
        assert_eq!(s["pr"]["merged"], false, "{case}");
        server.abort();
    }
}

#[tokio::test]
async fn approval_requires_live_target_and_complete_reads_and_preserves_mentions() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, true);
    let event = approval_event(3, "review-bot", "");
    let mut state = db.0.lock().unwrap().clone();
    pending_review(&mut state, 1);
    for case in [
        "draft",
        "closed",
        "head",
        "base",
        "retarget",
        "rules",
        "permission",
        "page",
        "incomplete",
        "conflict",
        "blocked",
    ] {
        {
            let mut s = db.0.lock().unwrap();
            *s = state.clone();
            s["after_reviews"] = s["pr"].clone();
            match case {
                "draft" => s["pr"]["draft"] = json!(true),
                "closed" => s["pr"]["state"] = json!("closed"),
                "head" => s["after_reviews"]["head"]["sha"] = json!("c".repeat(40)),
                "base" => s["after_reviews"]["base"]["sha"] = json!("c".repeat(40)),
                "retarget" => s["after_reviews"]["base"]["ref"] = json!("main"),
                "rules" => s["rules"]["required_approvals"] = Value::Null,
                "permission" => s["rules"]["user_can_merge"] = json!(false),
                "incomplete" => s["reviews"][0]["official"] = Value::Null,
                "page" => {
                    s["reviews"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"id":4,"state":"COMMENT"}));
                    s["fail_page"] = json!(2);
                }
                "conflict" | "blocked" => s[case] = json!(true),
                _ => unreachable!(),
            }
        }
        let response = h
            .app
            .clone()
            .oneshot(signed_request(APPROVAL, &event))
            .await
            .unwrap();
        let failed = matches!(
            case,
            "rules" | "permission" | "page" | "incomplete" | "conflict" | "blocked"
        );
        assert_eq!(
            response.status(),
            if failed {
                StatusCode::BAD_GATEWAY
            } else {
                StatusCode::ACCEPTED
            },
            "{case}"
        );
        let mut s = db.0.lock().unwrap();
        let attempted = matches!(case, "conflict" | "blocked");
        let expected = if attempted {
            merge_requests("test", 1)
        } else {
            json!([])
        };
        assert_eq!(s["posts"], expected, "{case}");
        Workflow::pass_ci(&mut s);
        assert_eq!(s["pr"]["merged"], false, "{case}");
        assert_eq!(s["closed"], json!([]));
    }
    state["rules"]["required_approvals"] = json!(0);
    Workflow::pass_ci(&mut state);
    *db.0.lock().unwrap() = state;
    // A peer notification still needs the live PR. The forge returns 404
    // for this private repository, so the lookup is retryable and no merge runs.
    let denied = event.replace("shylock/forge-bot", "other/private");
    let response = h
        .app
        .clone()
        .oneshot(signed_request(APPROVAL, &denied))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(db.0.lock().unwrap()["posts"], json!([]));
    let mention = approval_event(5, "shylock", "@shylock-bot --agent=custom check again");
    assert_eq!(accepted(&h.app, APPROVAL, &mention).await, 1);
    assert_idle(&h).await;
    assert_eq!(db.0.lock().unwrap()["pr"]["merged"], true);
    server.abort();
}

// Exercise close-only recovery. No poll or startup scan can rescue a missed wakeup.
fn close_only_harness(
    dir: &std::path::Path,
    base: &str,
    configure: impl FnOnce(&mut AgentConfig),
) -> Harness {
    harness_with_api(
        dir,
        |cfg| {
            cfg.session.recover = false;
            add_orchestration_users(cfg);
            configure(cfg.agents.overrides.get_mut("custom").unwrap());
        },
        workflow_api(base),
    )
}

fn worker_assignment() -> Value {
    json!([[{"type":"assignees", "user":{"login":"lead-bot"},
        "assignee":{"login":"shylock-bot"}, "removed_assignee":false}]])
}

#[tokio::test]
async fn workflow_replay_waits_for_live_gap_handoff_and_repairs_an_interruption() {
    for interrupted in [false, true] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            s["deps"]["1"] = json!([2]);
            s["deps"]["3"] = json!([]);
            s["issues"]["2"]["state"] = json!("closed");
            s["timeline"]["3"] = worker_assignment();
        }
        let h = close_only_harness(dir.path(), &base, |agent| {
            agent.command = Some("sh".into());
            agent
                .env
                .insert("GATE".into(), dir.path().display().to_string());
            agent.env.insert(
                "ISSUES".into(),
                format!("{base}/api/v1/repos/shylock/forge-bot/issues"),
            );
            agent
                .env
                .insert("INTERRUPT".into(), interrupted.to_string());
            agent.args = Some(vec!["-ec".into(), r#"
prompt=$(cat)
[ "$FORGE_BOT_ISSUE_NUMBER" = 1 ] || exit 0
case "$prompt" in *'Closed dependencies [2]'*) ;; *) exit 1;; esac
write() { curl -fsS -o /dev/null -X "$1" -H 'Content-Type: application/json' --data "$3" "$ISSUES/$2"; }
write POST 1/dependencies '{"index":3}'
[ "$(curl -fsS "$ISSUES/3/comments")" = '[]' ]
write PATCH 3 '{"assignees":["shylock-bot"]}'
touch "$GATE/assigned"
while [ ! -f "$GATE/resume" ]; do sleep 0.01; done
[ "$INTERRUPT" = false ] || exit 1
write POST 3/comments '{"user":{"login":"lead-bot"},"body":"@shylock-bot fix gap from #1"}'
"#.into()]);
        });
        let event = json!({"action":"closed","issue":{"number":2},"repository":{"full_name":"shylock/forge-bot"}}).to_string();
        accepted(&h.app, "issues", &event).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join("assigned").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        for _ in 0..2 {
            accepted(&h.app, "issues", &event).await;
        }
        let during = db.0.lock().unwrap()["comments"]["3"].clone();
        std::fs::write(dir.path().join("resume"), "").unwrap();
        assert_idle(&h).await;
        assert_eq!(during, json!([]));
        let comments = db.0.lock().unwrap()["comments"]["3"].clone();
        assert_eq!(comments.as_array().unwrap().len(), 1);
        let body = comments[0]["body"].as_str().unwrap();
        assert_eq!(body.contains("[parent plan]"), interrupted);
        let work = review_event(101, 3, "lead-bot", body);
        assert_eq!(accepted(&h.app, "issue_comment", &work).await, 1);
        assert_idle(&h).await;
        assert_eq!(
            h.sessions
                .get("user:default:forgejo:shylock/forge-bot:issue:3")
                .unwrap()
                .runs
                .len(),
            1
        );
        server.abort();
    }
}

#[tokio::test]
async fn workflow_replay_recovers_assigned_child_of_external_prerequisite() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([3]);
        s["issues"]["2"]["state"] = json!("closed");
        s["deny_comments"] = json!(true);
    }
    closed_event(&h, 2).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["3"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["3"], json!([]));
        s["timeline"]["3"] = worker_assignment();
        s["deny_comments"] = json!(false);
    }
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    db.handoff_event(3);
    assert!(h.sessions.list().is_empty());
    server.abort();
}

#[tokio::test]
async fn workflow_replay_retries_failed_dispatch_after_pre_assignment_prose() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    let body = "Ask @shylock-bot later";
    let prose = json!({"type":"comment","user":{"login":"lead-bot"},"body":body});
    let event = review_event(101, 3, "lead-bot", body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([3]);
        s["issues"]["2"]["state"] = json!("closed");
        s["comments"]["3"] = json!([prose]);
        s["deny_comments"] = json!(true);
    }
    closed_event(&h, 2).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["3"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["3"], json!([prose]));
        s["timeline"]["3"] = worker_assignment();
        s["timeline"]["3"][0]
            .as_array_mut()
            .unwrap()
            .insert(0, prose);
        s["deny_comments"] = json!(false);
    }
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let comments = db.0.lock().unwrap()["comments"]["3"].clone();
    assert_eq!(comments.as_array().unwrap().len(), 2);
    let handoff = comments[1]["body"].as_str().unwrap();
    assert!(handoff.starts_with("@shylock-bot ") && handoff.contains("[parent plan]"));
    server.abort();
}

#[tokio::test]
async fn workflow_replay_retries_after_post_assignment_status() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([3]);
        s["issues"]["2"]["state"] = json!("closed");
        s["deny_comments"] = json!(true);
    }
    closed_event(&h, 2).await;
    let body = "Assignment succeeded but the handoff to @shylock-bot is still pending.";
    let note = json!({"id":101, "type":"comment","user":{"login":"lead-bot"},"body":body});
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["3"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["3"], json!([]));
        s["deny_comments"] = json!(false);
        s["comments"]["3"] = json!([note]);
        s["timeline"]["3"] = worker_assignment();
        s["timeline"]["3"][0].as_array_mut().unwrap().push(note);
    }
    let event = review_event(101, 3, "lead-bot", body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let comments = db.0.lock().unwrap()["comments"]["3"].clone();
    assert_eq!(comments.as_array().unwrap().len(), 2);
    let handoff = comments[1]["body"].as_str().unwrap();
    assert!(handoff.starts_with("@shylock-bot ") && handoff.contains("[parent plan]"));
    server.abort();
}

#[tokio::test]
async fn workflow_replay_preserves_direct_plan_across_matching_status_suffixes() {
    for suffix in ["", " coordinate this plan"] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = specialist_harness(dir.path(), &base, UserRole::Orchestrator);
        let request = format!("@specialist{suffix}");
        let note = format!("Assigned to {request}");
        let direct = json!({"id":104,"type":"comment","user":{"login":"shylock"},"body":request});
        let status = json!({"id":105,"type":"comment","user":{"login":"lead-bot"},"body":note});
        {
            let mut s = db.0.lock().unwrap();
            specialist_assignment(&mut s);
            s["deps"]["3"] = json!([]);
            s["comments"]["3"] = json!([direct]);
            s["timeline"]["3"][0][2] = direct;
        }
        let event = review_event(104, 3, "shylock", &request);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        assert_eq!(
            h.sessions.get(SPECIALIST_KEY).unwrap().runs[0].success,
            Some(true)
        );
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 4, &[5]);
            add_workflow_issue(&mut s, 5, &[]);
            s["deps"]["3"] = json!([4, 5]);
            s["comments"]["3"]
                .as_array_mut()
                .unwrap()
                .push(status.clone());
            s["timeline"]["3"][1] = json!([
                dependency_event("specialist", 4),
                status,
                dependency_event("specialist", 5)
            ]);
        }
        let event = review_event(105, 3, "lead-bot", &note);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        db.0.lock().unwrap()["issues"]["5"]["state"] = json!("closed");
        closed_event(&h, 5).await;
        closed_event(&h, 5).await;
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["4"]["assignees"],
            json!([{"login":"shylock-bot"}]),
            "{suffix:?}"
        );
        assert_eq!(s["comments"]["4"].as_array().unwrap().len(), 1);
        server.abort();
    }
}

#[tokio::test]
async fn workflow_replay_recovers_planner_from_forge_without_session_history() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let original = format!("Please {SPECIALIST_HANDOFF}");
    {
        let mut s = db.0.lock().unwrap();
        specialist_assignment(&mut s);
        s["comments"]["3"][0]["body"] = json!(original);
        s["timeline"]["3"][0][2]["body"] = json!(original);
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["issues"]["4"]["assignees"] = json!([{"login":"shylock-bot"}]);
        s["deps"]["3"] = json!([2, 4]);
        s["timeline"]["3"][1] = json!([dependency_event("specialist", 4)]);
    }
    // A bare dependency, unrelated request or another user's handoff is insufficient.
    for (author, body) in [
        ("specialist", "@shylock-bot implement #4 for #9"),
        ("lead-bot", "@shylock-bot implement #4 for #3"),
        ("specialist", "Ask @shylock-bot about #3"),
    ] {
        db.0.lock().unwrap()["comments"]["4"] = json!([{"user":{"login":author},"body":body}]);
        closed_event(&h, 4).await;
        assert!(h.sessions.get(SPECIALIST_KEY).is_none());
    }
    db.0.lock().unwrap()["comments"]["4"] = json!([{
        "user":{"login":"specialist"},"body":"@shylock-bot implement #4 for #3"
    }]);
    closed_event(&h, 4).await;
    closed_event(&h, 4).await;
    let session = h.sessions.get(SPECIALIST_KEY).unwrap();
    assert_eq!(session.runs.len(), 1);
    let prompt = session.runs[0].prompt.as_deref().unwrap();
    assert!(
        prompt.starts_with("Resume acceptance") && prompt.contains("Closed dependencies [4]"),
        "{prompt}"
    );
    server.abort();
}

async fn replay_edited_planner_comment(issue: u64, note: &str) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || close_only_harness(dir.path(), &base, |_| {});
    let h = start();
    let number = issue.to_string();
    let created = "2026-12-22T12:00:00Z";
    let mut event = thread_comment(work_event(issue), 104, "shylock", "@plan-bot plan setup");
    event["comment"]["type"] = json!("comment");
    event["comment"]["created_at"] = json!(created);
    event["comment"]["updated_at"] = json!(created);
    {
        let mut s = db.0.lock().unwrap();
        if issue == 1 {
            s["issues"]["1"]["body"] = json!("Setup");
            s["timeline"]["1"] = json!([[]]);
        } else {
            s["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
            s["timeline"]["3"] = worker_assignment();
        }
        s["comments"][&number] = json!([event["comment"]]);
        s["timeline"][&number][0]
            .as_array_mut()
            .unwrap()
            .push(event["comment"].clone());
    }
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    assert_idle(&h).await;
    let planner = format!("user:plan-bot:forgejo:shylock/forge-bot:issue:{issue}");
    assert_eq!(
        h.sessions.get(&planner).unwrap().runs[0].success,
        Some(true)
    );

    // Forgejo keeps the original ID when prose replaces the planner request.
    event["action"] = json!("edited");
    event["comment"]["body"] = json!(note);
    event["comment"]["updated_at"] = json!("2026-12-22T12:01:00Z");
    {
        let mut s = db.0.lock().unwrap();
        s["comments"][&number][0] = event["comment"].clone();
        *s["timeline"][&number][0]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap() = event["comment"].clone();
        s["issues"]["2"]["state"] = json!("closed");
    }
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        0
    );
    drop(h);

    let restarted = start();
    closed_event(&restarted, 2).await;
    closed_event(&restarted, 2).await;
    let comments = db.0.lock().unwrap()["comments"]["3"].clone();
    let worker = "user:default:forgejo:shylock/forge-bot:issue:3";
    if issue == 1 {
        assert_eq!(db.0.lock().unwrap()["issues"]["3"]["assignees"], json!([]));
        assert_eq!(comments, json!([]));
        assert!(restarted.sessions.get(worker).is_none());
    } else {
        assert_eq!(comments.as_array().unwrap().len(), 2);
        let handoff = comments[1]["body"].as_str().unwrap();
        assert!(handoff.starts_with("@shylock-bot ") && handoff.contains("[parent plan]"));
        let work = review_event(105, 3, "lead-bot", handoff);
        assert_eq!(accepted(&restarted.app, "issue_comment", &work).await, 1);
        assert_idle(&restarted).await;
        let session = restarted.sessions.get(worker).unwrap();
        assert_eq!(session.runs.len(), 1);
        assert_eq!(session.runs[0].success, Some(true));
    }
    server.abort();
}

#[tokio::test]
async fn workflow_edited_comment_cannot_start_a_different_agents_plan() {
    replay_edited_planner_comment(1, "Waiting for @lead-bot to start.").await;
}

#[tokio::test]
async fn workflow_edited_comment_cannot_suppress_worker_dispatch() {
    replay_edited_planner_comment(3, "Waiting for @shylock-bot to start.").await;
}

#[tokio::test]
async fn workflow_upgrade_recovers_human_plan_from_description() {
    use sha2::{Digest, Sha256};

    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || close_only_harness(dir.path(), &base, |_| {});
    let h = start();
    let command = "@lead-bot coordinate setup";
    let original = format!("Please {command}");
    let event = |body: &str| {
        json!({
            "action":"opened", "repository":{"full_name":"shylock/forge-bot"},
            "issue":{"number":1,"user":{"login":"shylock"},"body":body,
                "html_url":"http://forge.local:3000/shylock/forge-bot/issues/1"}
        })
        .to_string()
    };
    assert_eq!(accepted(&h.app, "issues", &event(command)).await, 1);
    assert_idle(&h).await;
    assert_eq!(h.sessions.list()[0].runs[0].success, Some(true));
    drop(h);

    // The old parser routed the same instruction, but the delivery receipt
    // hashes the original description including the text before the handle.
    let digest = |body: &str| hex::encode(Sha256::digest(body));
    let changed = database(dir.path())
        .execute(
            "UPDATE auto_triggers SET key=replace(key,?1,?2) WHERE instr(key,?1)>0",
            [digest(command), digest(&original)],
        )
        .unwrap();
    assert!(changed > 0);

    let restarted = start();
    let edited = format!("{original} again");
    assert_eq!(accepted(&restarted.app, "issues", &event(&edited)).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["body"] = json!(edited);
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&restarted, 2).await;
    assert_eq!(db.0.lock().unwrap()["issues"]["3"]["assignees"], json!([]));
    db.0.lock().unwrap()["issues"]["1"]["body"] = json!(original);
    closed_event(&restarted, 2).await;
    closed_event(&restarted, 2).await;
    db.handoff_event(3);
    server.abort();
}

#[tokio::test]
async fn workflow_upgrade_recovers_human_plan_only_from_delivered_comment() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || close_only_harness(dir.path(), &base, |_| {});
    let h = start();
    let command = "@lead-bot coordinate setup";
    let original = format!("Please {command}");
    db.0.lock().unwrap()["issues"]["1"]["body"] = json!("Setup");
    let event = review_event(104, 1, "shylock", command);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    assert_eq!(h.sessions.list()[0].runs[0].success, Some(true));
    drop(h);

    let restarted = start();
    let fresh = review_event(105, 1, "shylock", &original);
    assert_eq!(accepted(&restarted.app, "issue_comment", &fresh).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["1"] = json!([{"id":105,"user":{"login":"shylock"},"body":original,
            "created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"}]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&restarted, 2).await;
    assert_eq!(db.0.lock().unwrap()["issues"]["3"]["assignees"], json!([]));
    db.0.lock().unwrap()["comments"]["1"][0]["id"] = json!(104);
    // Restoring the exact comment cannot override a later policy change.
    let revoked = harness_with_api(
        dir.path(),
        |cfg| {
            cfg.session.recover = false;
            add_orchestration_users(cfg);
            cfg.policy.ignored_users = vec!["shylock".into()];
        },
        workflow_api(&base),
    );
    closed_event(&revoked, 2).await;
    assert_eq!(db.0.lock().unwrap()["issues"]["3"]["assignees"], json!([]));
    drop(revoked);
    closed_event(&restarted, 2).await;
    closed_event(&restarted, 2).await;
    db.handoff_event(3);
    server.abort();
}

#[tokio::test]
async fn workflow_upgrade_preserves_human_worker_dispatch_on_current_assignment() {
    for (id, timeline_id, before_assignment) in [
        (104, 104, false),
        (105, 105, false),
        (105, 104, false),
        (104, 104, true),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let start = || close_only_harness(dir.path(), &base, |_| {});
        let h = start();
        let command = "@shylock-bot implement #3 for #1";
        let original = format!("Please {command}");
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["2"]["state"] = json!("closed");
            s["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
            let mut comment =
                json!({"id":id,"type":"comment","user":{"login":"shylock"},"body":original});
            s["comments"]["3"] = json!([comment]);
            comment["id"] = json!(timeline_id);
            s["timeline"]["3"] = worker_assignment();
            s["timeline"]["3"][0]
                .as_array_mut()
                .unwrap()
                .insert(if before_assignment { 0 } else { 1 }, comment);
        }
        let event = review_event(104, 3, "shylock", command);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        assert_eq!(h.sessions.list()[0].runs[0].success, Some(true));
        drop(h);
        let restarted = start();
        let fresh = review_event(105, 3, "shylock", &original);
        assert_eq!(accepted(&restarted.app, "issue_comment", &fresh).await, 0);
        closed_event(&restarted, 2).await;
        closed_event(&restarted, 2).await;
        let comments = db.0.lock().unwrap()["comments"]["3"].clone();
        let delivered = id == 104 && timeline_id == 104 && !before_assignment;
        assert_eq!(
            comments.as_array().unwrap().len(),
            if delivered { 1 } else { 2 }
        );
        if !delivered {
            assert!(
                comments[1]["body"]
                    .as_str()
                    .unwrap()
                    .starts_with("@shylock-bot ")
            );
        }
        assert_eq!(restarted.sessions.list()[0].runs.len(), 1);
        server.abort();
    }
}

#[tokio::test]
async fn workflow_upgrade_preserves_an_existing_child_dispatch() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || close_only_harness(dir.path(), &base, |_| {});
    let h = start();
    let command = "@shylock-bot --agent=custom implement #3 for #1";
    let original = format!("Please {command}");
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
        s["timeline"]["3"] = worker_assignment();
        let comment =
            json!({"id":101,"type":"comment","user":{"login":"lead-bot"},"body":original});
        s["comments"]["3"] = json!([comment]);
        s["timeline"]["3"][0].as_array_mut().unwrap().push(comment);
    }
    // Seed the run the old parser admitted, retaining the original forge text.
    let event = review_event(101, 3, "lead-bot", command);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    drop(h);

    let restarted = start();
    let fresh = review_event(102, 3, "lead-bot", &original);
    assert_eq!(accepted(&restarted.app, "issue_comment", &fresh).await, 0);
    closed_event(&restarted, 2).await;
    closed_event(&restarted, 2).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["3"]["state"], "open");
    assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 1);
    assert_eq!(s["comments"]["3"][0]["body"], original);
    let worker = restarted
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:3")
        .unwrap();
    assert_eq!(worker.runs.len(), 1);
    assert_eq!(worker.runs[0].success, Some(true));
    server.abort();
}

#[tokio::test]
async fn workflow_rejected_worker_mention_does_not_suppress_handoff() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    let body = "@shylock-bot:codex implement #3";
    let event = review_event(101, 3, "lead-bot", body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["3"] = json!([
            {"user":{"login":"lead-bot"}, "body":body},
            {"user":{"login":"lead-bot"}, "body":"Ask @shylock-bot later"},
            {"user":{"login":"lead-bot"}, "body":"@shylock reports @shylock-bot is busy"}
        ]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let comments = db.0.lock().unwrap()["comments"]["3"].clone();
    assert_eq!(comments.as_array().unwrap().len(), 4);
    let work = review_event(102, 3, "lead-bot", comments[3]["body"].as_str().unwrap());
    assert_eq!(accepted(&h.app, "issue_comment", &work).await, 1);
    assert_idle(&h).await;
    server.abort();
}

#[tokio::test]
async fn workflow_rejected_parent_mention_cannot_authorize_acceptance() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = close_only_harness(dir.path(), &base, |_| {});
    let body = "@lead-bot:codex coordinate";
    let event = review_event(101, 1, "shylock", body);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["body"] = json!(body);
        s["comments"]["1"] =
            json!([{"user":{"login":"shylock"}, "body":"Please @lead-bot coordinate"}]);
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["3"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    server.abort();
}

#[tokio::test]
async fn workflow_planner_still_resumes_to_dispatch_ready_work() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["assignees"] = json!([{"login":"plan-bot"}]);
        s["issues"]["1"]["body"] = json!("@plan-bot plan it");
        s["issues"]["2"]["state"] = json!("closed");
    }
    let h = workflow_harness(dir.path(), &base, false);
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    let session = h
        .sessions
        .get("user:plan-bot:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(session.runs.len(), 1);
    assert!(
        session.runs[0]
            .prompt
            .as_ref()
            .unwrap()
            .contains("Ready and unassigned [3]")
    );
    assert_eq!(db.0.lock().unwrap()["comments"]["3"], json!([]));
    server.abort();
}

fn workflow_poller(h: &Harness, dir: &std::path::Path, base: &str) -> forge_bot::poller::Poller {
    let mut cfg = Config::default();
    cfg.session.dir = dir.to_owned();
    cfg.poller.repositories = vec!["shylock/forge-bot".into()];
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: base.to_owned(),
        ..Default::default()
    });
    forge_bot::poller::Poller::new(Arc::new(cfg), h.dispatcher.clone()).unwrap()
}

#[tokio::test]
async fn poller_retries_parent_handoff_after_ascensions_recover() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(
        dir.path(),
        |config| {
            config.session.recover = false;
            add_orchestration_users(config);
        },
        workflow_api(&base),
    );
    let poller = workflow_poller(&h, dir.path(), &base);
    let conn = database(dir.path());
    conn.execute_batch(
        "INSERT INTO ascensions VALUES ('forgejo:shylock/forge-bot:issue:1', -2);
         ALTER TABLE ascensions RENAME TO offline",
    )
    .unwrap();
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    poller.tick().await.unwrap();
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    assert_eq!(db.0.lock().unwrap()["comments"]["3"], json!([]));

    conn.execute_batch("ALTER TABLE offline RENAME TO ascensions")
        .unwrap();
    poller.tick().await.unwrap();
    assert!(db.handoff_event(3).contains("@shylock-bot --ascension=-2 "));
    poller.tick().await.unwrap();
    let state = db.0.lock().unwrap();
    assert_eq!(state["assigned"], json!(["3"]));
    assert_eq!(state["comments"]["3"].as_array().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn incomplete_orchestrator_prompt_reports_the_missing_peer_before_dispatch() {
    for (number, peer, missing) in [
        (3, UserRole::Orchestrator, "planner_login"),
        (7, UserRole::Planner, "orchestrator_login"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = harness_with_api(
            dir.path(),
            |config| {
                for (id, role) in [("lead", UserRole::Orchestrator), ("specialist", peer)] {
                    add_planner(config, id);
                    let user = config.users.get_mut(id).unwrap();
                    user.role = role;
                    user.token = Some(format!("{id}-token"));
                }
            },
            api.clone(),
        );
        for id in [101, 102] {
            let event = review_event(id, number, "shylock", "@lead coordinate");
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
            assert_idle(&h).await;
        }
        let sessions = h.sessions.list();
        let runs = &sessions[0].runs;
        assert_eq!(runs.len(), 2);
        for run in runs {
            assert_eq!(run.success, Some(false));
            assert!(run.prompt.is_none());
            assert!(run.summary.as_deref().unwrap().contains(missing));
        }
        let comments = api.comments();
        assert_eq!(comments.len(), 2);
        assert!(comments.iter().all(|(_, body)| body.contains(missing)));
    }
}

#[tokio::test]
async fn first_inline_orchestrator_comment_needs_no_delegation_targets() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        add_planner(config, "lead");
        config.users.get_mut("lead").unwrap().role = UserRole::Orchestrator;
    });
    let mut event: Value =
        serde_json::from_str(&review_event(101, 7, "shylock", "@lead status")).unwrap();
    event["comment"]["pull_request_review_id"] = json!(23);
    event["comment"]["path"] = json!("src/lib.rs");
    event["comment"]["position"] = json!(9);
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    assert_idle(&h).await;

    let sessions = h.sessions.list();
    let run = &sessions[0].runs[0];
    assert_eq!(run.success, Some(true));
    assert!(
        run.prompt
            .as_deref()
            .unwrap()
            .starts_with("Follow-up comment from ")
    );
}

#[tokio::test]
async fn orchestrator_follow_up_needs_no_targets_but_acceptance_requires_them() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = |with_planner: bool| {
        harness_with_api(
            dir.path(),
            |config| {
                config.session.recover = false;
                add_orchestration_users(config);
                if !with_planner {
                    config.users.get_mut("plan-bot").unwrap().token = None;
                }
            },
            workflow_api(&base),
        )
    };
    let h = start(true);
    let event = review_event(90, 1, "shylock", "@lead-bot coordinate");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    drop(h);
    let h = start(false);
    let event = review_event(91, 1, "shylock", "@lead-bot status");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    for n in ["2", "3"] {
        db.0.lock().unwrap()["issues"][n]["state"] = json!("closed");
    }
    closed_event(&h, 3).await;
    let session = h
        .sessions
        .get("user:lead-bot:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(session.runs.len(), 3);
    let follow_up = session.runs[1].prompt.as_deref().unwrap();
    assert_eq!(
        follow_up,
        "Follow-up comment from http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-91:\nstatus\n"
    );
    assert!(session.runs[2].prompt.is_none());
    assert_eq!(session.runs[2].success, Some(false));
    assert!(
        db.0.lock().unwrap()["comments"]["1"][0]["body"]
            .as_str()
            .unwrap()
            .contains("planner_login")
    );

    drop(h);
    for (with_planner, expected_runs) in [(false, 3), (true, 4), (false, 4)] {
        let h = start(with_planner);
        closed_event(&h, 3).await;
        workflow_poller(&h, dir.path(), &base).tick().await.unwrap();
        assert_idle(&h).await;
        let session = h
            .sessions
            .get("user:lead-bot:forgejo:shylock/forge-bot:issue:1")
            .unwrap();
        assert_eq!(session.runs.len(), expected_runs);
        if with_planner {
            let acceptance = &session.runs[3];
            assert!(
                acceptance
                    .prompt
                    .as_deref()
                    .unwrap()
                    .starts_with("Resume acceptance")
            );
            assert_eq!(acceptance.success, Some(true));
        }
        assert_eq!(
            db.0.lock().unwrap()["comments"]["1"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|comment| comment["body"].as_str().unwrap().contains("planner_login"))
                .count(),
            1
        );
    }
    server.abort();
}

#[tokio::test]
async fn forgejo_issue_prompts_skip_specialists_without_tokens() {
    for eligible in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = mock_pr_api(pr_payload(true)).await;
        let h = harness_with(dir.path(), |config| {
            configure_ci(config, &url);
            for (id, role) in [
                ("lead", UserRole::Orchestrator),
                ("planner-a", UserRole::Planner),
                ("planner-z", UserRole::Planner),
                ("peer-a", UserRole::Orchestrator),
                ("peer-z", UserRole::Orchestrator),
            ] {
                add_planner(config, id);
                let user = config.users.get_mut(id).unwrap();
                user.role = role;
                if id == "lead" || id == "planner-z" || (eligible && id == "peer-z") {
                    user.token = Some(format!("{id}-token"));
                }
            }
        });
        for (n, kind, event) in [
            (
                3,
                "issue",
                review_event(93, 3, "shylock", "@lead coordinate"),
            ),
            (7, "pr", ci_comment(&url, 97, "shylock", "@lead coordinate")),
        ] {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
            assert_idle(&h).await;
            let session = h
                .sessions
                .get(&format!("user:lead:forgejo:shylock/forge-bot:{kind}:{n}"))
                .unwrap();
            let prompt = session.runs[0].prompt.as_deref().unwrap();
            assert!(prompt.contains("@shylock-bot"));
            assert_eq!(
                prompt.contains("@lead (orchestrator)"),
                kind == "issue" && !eligible,
                "{prompt}"
            );
            for prefix in ["planner", "peer"] {
                assert_eq!(
                    prompt.contains(&format!("@{prefix}-a")),
                    kind == "pr",
                    "{prompt}"
                );
                assert_eq!(
                    prompt.contains(&format!("@{prefix}-z")),
                    kind == "issue" && (eligible || prefix == "planner"),
                    "{prompt}"
                );
            }
        }
        server.abort();
    }
}

fn specialist_harness(dir: &std::path::Path, base: &str, role: UserRole) -> Harness {
    harness_with_api(
        dir,
        |config| {
            config.session.recover = false;
            if role == UserRole::Orchestrator {
                add_planner(config, "plan-bot");
                config.users.get_mut("plan-bot").unwrap().token = Some("planner-token".into());
            }
            for (login, role) in [("lead-bot", UserRole::Orchestrator), ("specialist", role)] {
                add_planner(config, login);
                let user = config.users.get_mut(login).unwrap();
                user.role = role;
                user.token = Some(format!("{login}-token"));
            }
        },
        workflow_api(base),
    )
}

const SPECIALIST_KEY: &str = "user:specialist:forgejo:shylock/forge-bot:issue:3";
const SPECIALIST_HANDOFF: &str = "@specialist handle #3 for #1";

fn dependency_event(login: &str, number: u64) -> Value {
    json!({"type":"add_dependency","user":{"login":login},"dependent_issue":{
        "number":number,"repository":{"full_name":"shylock/forge-bot"}
    }})
}

fn specialist_assignment(s: &mut Value) {
    s["issues"]["2"]["state"] = json!("closed");
    s["issues"]["3"]["assignees"] = json!([{"login":"specialist"}]);
    let handoff = json!({"type":"comment","user":{"login":"lead-bot"},"body":SPECIALIST_HANDOFF});
    s["comments"]["3"] = json!([handoff]);
    s["timeline"]["3"] = json!([[
        dependency_event("lead-bot", 2),
        {"type":"assignees","user":{"login":"lead-bot"},"assignee":{"login":"specialist"},"removed_assignee":false},
        handoff
    ], []]);
}

fn add_workflow_issue(s: &mut Value, number: u64, dependencies: &[u64]) {
    let n = number.to_string();
    s["issues"][&n] = json!({"number":number,"repository":{"full_name":"shylock/forge-bot"},
        "user":{"login":"shylock"},"body":"Reused task","state":"open","assignees":[]});
    s["comments"][&n] = json!([]);
    s["deps"][&n] = json!(dependencies);
}

#[tokio::test]
async fn planner_handoff_waits_for_implementation_before_releasing_a_shared_dependent() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let request = "@plan-bot Plan the migration for #86.";
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 86, &[87, 88, 89]);
        add_workflow_issue(&mut s, 87, &[]);
        add_workflow_issue(&mut s, 88, &[]);
        add_workflow_issue(&mut s, 89, &[87, 88]);
        s["issues"]["86"]["body"] = json!("@lead-bot coordinate the migration");
        s["issues"]["86"]["assignees"] = json!([{"login":"lead-bot"}]);
        s["issues"]["87"]["assignees"] = json!([{"login":"shylock-bot"}]);
        s["issues"]["88"]["assignees"] = json!([{"login":"plan-bot"}]);
        s["comments"]["88"] = json!([{"user":{"login":"lead-bot"},"body":request}]);
    }
    let h = workflow_harness(dir.path(), &base, false);
    let event = review_event(188, 88, "lead-bot", request);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    let session = h
        .sessions
        .get("user:plan-bot:forgejo:shylock/forge-bot:issue:88")
        .unwrap();
    assert_eq!(session.runs[0].success, Some(true));
    let prompt = session.runs[0].prompt.as_deref().unwrap();
    assert!(prompt.contains("Delegate only outstanding work that has not already been dispatched"));
    assert!(prompt.contains(
        "When ready, assign this implementation issue to shylock-bot and dispatch once in a separate top-level comment linking the plan."
    ));
    assert!(!prompt.contains("child issues"));
    assert!(!prompt.contains("dependencies"));
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);

    // The plan and handoff are visible, but even an early close event cannot release #89.
    db.0.lock().unwrap()["issues"]["87"]["state"] = json!("closed");
    closed_event(&h, 87).await;
    closed_event(&h, 88).await;
    let implementation = {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["88"]["state"], "open");
        assert_eq!(s["assigned"], json!(["88"]));
        assert_eq!(s["issues"]["89"]["assignees"], json!([]));
        assert_eq!(s["comments"]["89"], json!([]));
        assert_eq!(
            s["issues"]["88"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["88"].as_array().unwrap().len(), 3);
        assert_eq!(s["comments"]["88"][0]["body"], request);
        assert_eq!(
            s["comments"]["88"][1]["body"],
            "Migration plan and validation steps."
        );
        let handoff = &s["comments"]["88"][2];
        assert_eq!(handoff["user"]["login"], "plan-bot");
        assert_eq!(handoff["body"], "@shylock-bot implement plan #88");
        review_event(288, 88, "plan-bot", handoff["body"].as_str().unwrap())
    };
    for expected in [1, 0] {
        assert_eq!(
            accepted(&h.app, "issue_comment", &implementation).await,
            expected
        );
        assert_idle(&h).await;
    }
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["88"]));
    closed_event(&h, 88).await;
    closed_event(&h, 88).await;
    closed_event(&h, 87).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["assigned"], json!(["88", "89"]));
        assert_eq!(s["issues"]["86"]["state"], "open");
        assert_eq!(
            s["issues"]["86"]["assignees"],
            json!([{"login":"lead-bot"}])
        );
    }
    let dispatch = db.child_handoff_event(86, 89);
    assert!(dispatch.contains("@shylock-bot Implement"));
    for expected in [1, 0] {
        assert_eq!(accepted(&h.app, "issue_comment", &dispatch).await, expected);
        assert_idle(&h).await;
    }
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["88", "89"]));
    server.abort();
}

#[tokio::test]
async fn lone_orchestrator_can_coordinate_a_separate_child_once() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let key = "user:lead-bot:forgejo:shylock/forge-bot:issue:3";
    let body = "@lead-bot --ascension=+1 Coordinate this child for #1.";
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["3"]["body"] = json!("Nested work");
        s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    for (n, text) in [
        (7, body),
        (1, body),
        (3, "@lead-bot status"),
        (3, "@lead-bot coordinate for #10"),
        (3, "@lead-bot coordinate for other/repo#1"),
        (
            3,
            "@lead-bot coordinate for [#1](http://forge.local:3000/other/repo/issues/1)",
        ),
        (
            3,
            "@lead-bot coordinate for http://forge.local:3000/other/repo/issues/1",
        ),
        (3, "Status from @lead-bot for #1"),
    ] {
        let event = review_event(100, n, "lead-bot", text);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0, "{text}");
    }
    let event = review_event(103, 3, "lead-bot", body);
    for (issue, field, invalid) in [
        ("1", "state", json!("closed")),
        ("1", "assignees", json!([{"login":"specialist"}])),
        ("3", "assignees", json!([])),
        ("3", "state", json!("closed")),
    ] {
        let original = {
            let mut s = db.0.lock().unwrap();
            std::mem::replace(&mut s["issues"][issue][field], invalid)
        };
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        db.0.lock().unwrap()["issues"][issue][field] = original;
    }
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["3"] = json!([{"user":{"login":"lead-bot"},"body":body}]);
        s["timeline"]["3"] = json!([[
            {"type":"assignees","assignee":{"login":"lead-bot"}},
            dependency_event("lead-bot", 2),
            {"type":"comment","user":{"login":"lead-bot"},"body":body}
        ], []]);
    }
    for expected in [1, 0] {
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, expected);
        assert_idle(&h).await;
    }
    closed_event(&h, 2).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 1);
    let prompt = session.runs[0].prompt.as_deref().unwrap();
    assert!(
        prompt.contains("@lead-bot --ascension=+1 (orchestrator)"),
        "{prompt}"
    );
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["comments"]["1"], json!([]));
        assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 1);
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4]);
        s["timeline"]["3"][1] = json!([dependency_event("lead-bot", 4)]);
    }
    closed_event(&h, 4).await;
    closed_event(&h, 4).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 2);
    let prompt = session.runs[1].prompt.as_deref().unwrap();
    assert!(prompt.contains("Closed dependencies [4]"), "{prompt}");
    assert!(
        prompt.contains("@lead-bot --ascension=+1 (orchestrator)"),
        "{prompt}"
    );
    server.abort();
}

#[tokio::test]
async fn sequential_unverified_self_handoff_cannot_start_a_plan() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    scheduled_handoff(&db, "lead-bot");
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        add_workflow_issue(&mut s, 5, &[4]);
        s["deps"]["3"] = json!([2, 4, 5]);
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["4"]["state"] = json!("closed");
        s["timeline"]["3"][1] = json!([
            dependency_event("lead-bot", 2),
            dependency_event("lead-bot", 4),
            dependency_event("lead-bot", 5)
        ]);
    }
    closed_event(&h, 4).await;
    workflow_poller(&h, dir.path(), &base).tick().await.unwrap();
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    assert!(h.sessions.list().is_empty());
    server.abort();
}

#[tokio::test]
async fn sequential_nested_self_follow_up_reuses_existing_child() {
    check_nested_schedule("lead-bot", NestedWait::Child, false).await;
    check_nested_schedule("lead-bot", NestedWait::Child, true).await;
}

#[tokio::test]
async fn sequential_nested_human_follow_up_reuses_existing_child() {
    check_nested_schedule("shylock", NestedWait::Child, false).await;
}

#[tokio::test]
async fn sequential_nested_follow_up_does_not_block_its_own_prerequisite() {
    check_nested_schedule("shylock", NestedWait::Dependent, false).await;
    check_nested_schedule("lead-bot", NestedWait::Dependent, false).await;
}

#[tokio::test]
async fn sequential_nested_wait_never_gets_a_worker_on_recovery() {
    check_nested_schedule("lead-bot", NestedWait::Independent, true).await;
    check_nested_schedule("shylock", NestedWait::Independent, true).await;
    check_nested_schedule("lead-bot", NestedWait::Independent, false).await;
}

#[tokio::test]
async fn sequential_nested_dispatch_still_waits_for_the_original_prerequisite() {
    check_nested_schedule("lead-bot", NestedWait::OriginalBlocker, false).await;
}

#[derive(Clone, Copy, PartialEq)]
enum NestedWait {
    Child,
    Dependent,
    Independent,
    OriginalBlocker,
}

async fn check_nested_schedule(author: &str, wait: NestedWait, restart: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let after = if wait == NestedWait::Child { 5 } else { 6 };
    let body = format!("@lead-bot --after={after} summarize progress for #1");
    let event = thread_comment(work_event(3), 81, author, &body);
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 3, &[4, 5]);
        add_workflow_issue(&mut s, 4, &[]);
        add_workflow_issue(&mut s, 5, &[4]);
        add_workflow_issue(
            &mut s,
            6,
            if wait == NestedWait::Dependent {
                &[5]
            } else {
                &[]
            },
        );
        s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
        let plan = json!({"type":"comment","user":{"login":"lead-bot"},"body":"@lead-bot coordinate for #1"});
        s["comments"]["3"] = json!([plan, event["comment"]]);
        let mut history = Vec::new();
        if wait == NestedWait::OriginalBlocker {
            s["deps"]["3"] = json!([2, 4, 5]);
            history.push(dependency_event("lead-bot", 2));
        }
        history.extend([
            plan,
            dependency_event("lead-bot", 4),
            dependency_event("lead-bot", 5),
            json!({"type":"comment","user":{"login":author},"id":81,"body":body}),
        ]);
        s["timeline"]["3"] = json!([history]);
    }
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    {
        let mut s = db.0.lock().unwrap();
        assert!(!s["deps"]["3"].as_array().unwrap().contains(&json!(6)));
        assert_eq!(s["dependency_posts"], json!([]));
        s["issues"]["4"]["state"] = json!("closed");
    }
    let h = if restart {
        drop(h);
        specialist_harness(fresh.path(), &base, UserRole::Planner)
    } else {
        h
    };
    wake_issue(&h, 4).await;
    if wait == NestedWait::OriginalBlocker {
        assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
        db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
        wake_issue(&h, 2).await;
    }
    let poller = workflow_poller(&h, if restart { fresh.path() } else { dir.path() }, &base);
    poller.tick().await.unwrap();
    assert_eq!(db.0.lock().unwrap()["assigned"], json!(["5"]));
    db.child_handoff_event(3, 5);
    assert_eq!(db.0.lock().unwrap()["comments"]["6"], json!([]));
    assert!(h.sessions.list().is_empty());
    assert_eq!(
        h.sessions.pending_jobs().unwrap().len(),
        usize::from(!restart)
    );

    // An independent wait cannot delay acceptance of the native plan.
    db.0.lock().unwrap()["issues"]["5"]["state"] = json!("closed");
    if after == 6 {
        wake_issue(&h, 5).await;
        poller.tick().await.unwrap();
        waiting_for(&h, usize::from(!restart)).await;
        assert_eq!(
            h.sessions.list()[0].runs[0].message.as_deref(),
            Some("Closed dependencies [4, 5].")
        );
        assert_eq!(db.0.lock().unwrap()["assigned"], json!(["5"]));
        db.0.lock().unwrap()["issues"]["6"]["state"] = json!("closed");
    }
    closed_event(&h, after).await;
    closed_event(&h, after).await;
    let session = h
        .sessions
        .get("user:lead-bot:forgejo:shylock/forge-bot:issue:3")
        .unwrap();
    let messages: Vec<_> = session
        .runs
        .iter()
        .filter_map(|r| r.message.as_deref())
        .collect();
    assert_eq!(messages.len(), if restart { 1 } else { 2 }, "{messages:?}");
    assert!(
        messages.contains(&"Closed dependencies [4, 5]."),
        "{messages:?}"
    );
    assert_eq!(messages.contains(&"summarize progress for #1"), !restart);
    server.abort();
}

#[tokio::test]
async fn nested_orchestrator_releases_its_own_children_from_forge_history() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 3, &[4, 5]);
        add_workflow_issue(&mut s, 4, &[]);
        add_workflow_issue(&mut s, 5, &[4]);
        s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
        s["comments"]["3"] = json!([{"user":{"login":"lead-bot"},
            "body":"@lead-bot --ascension=+1 Coordinate for [parent](http://forge.local:3000/shylock/forge-bot/issues/1)."}]);
        s["timeline"]["3"] = json!([[
            {"type":"comment","user":{"login":"lead-bot"},"body":s["comments"]["3"][0]["body"]},
            dependency_event("lead-bot", 4),
            dependency_event("lead-bot", 5)
        ]]);
        s["issues"]["4"]["state"] = json!("closed");
        s["issues"]["1"]["state"] = json!("closed");
    }
    closed_event(&h, 4).await;
    assert_eq!(db.0.lock().unwrap()["comments"]["5"], json!([]));
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("open");
    closed_event(&h, 4).await;
    closed_event(&h, 4).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["comments"]["5"].as_array().unwrap().len(), 1);
    let handoff = s["comments"]["5"][0]["body"].as_str().unwrap();
    assert!(handoff.starts_with("@shylock-bot --ascension=+1 "));
    assert!(handoff.contains("/issues/3)"));
    server.abort();
}

#[tokio::test]
async fn recovered_self_handoff_uses_the_first_link_boundary_and_last_explicit_offset() {
    for (reference, retry, expected) in [
        ("#1", None, Some(" --ascension=+1")),
        (
            "[parent](http://forge.local:3000/shylock/forge-bot/issues/1)",
            Some("+0"),
            Some(""),
        ),
        ("#1", Some("-2"), Some(" --ascension=-2")),
        (
            "[#1](http://forge.local:3000/other/repo/issues/1)",
            None,
            None,
        ),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = specialist_harness(dir.path(), &base, UserRole::Planner);
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 3, &[2, 4, 5]);
            add_workflow_issue(&mut s, 4, &[]);
            add_workflow_issue(&mut s, 5, &[4]);
            s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
            s["issues"]["4"]["state"] = json!("closed");
            let comment = |offset: &str| {
                json!({"type":"comment","user":{"login":"lead-bot"},
                "body":format!("@lead-bot --ascension={offset} coordinate for {reference}")})
            };
            s["comments"]["3"] = json!([comment("+1")]);
            s["timeline"]["3"] = json!([[
                {"type":"assignees","assignee":{"login":"lead-bot"}},
                dependency_event("lead-bot", 2), comment("+1"),
                dependency_event("lead-bot", 4), dependency_event("lead-bot", 5)
            ]]);
            if let Some(offset) = retry {
                s["comments"]["3"]
                    .as_array_mut()
                    .unwrap()
                    .push(comment(offset));
                s["timeline"]["3"][0]
                    .as_array_mut()
                    .unwrap()
                    .push(comment(offset));
            }
        }
        closed_event(&h, 4).await;
        assert_eq!(db.0.lock().unwrap()["comments"]["5"], json!([]));
        db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
        closed_event(&h, 2).await;
        {
            let mut s = db.0.lock().unwrap();
            if let Some(option) = expected {
                let body = s["comments"]["5"][0]["body"].as_str().unwrap();
                assert!(
                    body.starts_with(&format!("@shylock-bot{option} Implement")),
                    "{body}"
                );
            } else {
                assert_eq!(s["comments"]["5"], json!([]));
            }
            s["issues"]["5"]["state"] = json!("closed");
        }
        closed_event(&h, 5).await;
        let session = h
            .sessions
            .get("user:lead-bot:forgejo:shylock/forge-bot:issue:3");
        if let Some(option) = expected {
            let session = session.unwrap();
            assert_eq!(session.runs.len(), 1);
            let prompt = session.runs[0].prompt.as_deref().unwrap();
            assert!(prompt.contains("Closed dependencies [4, 5]"), "{prompt}");
            for login in ["shylock-bot", "specialist", "lead-bot"] {
                assert!(prompt.contains(&format!("@{login}{option} (")), "{prompt}");
            }
        } else {
            assert!(session.is_none());
        }
        server.abort();
    }
}

#[derive(Debug, Clone, Copy)]
enum PeerHistory {
    PreviousAssignment { parent_linked: bool },
    RejectedStatus,
    ProseAfterLink,
}

#[tokio::test]
async fn direct_plan_survives_a_peer_handoff_from_an_earlier_assignment() {
    for parent_linked in [false, true] {
        check_direct_plan(PeerHistory::PreviousAssignment { parent_linked }).await;
    }
}

#[tokio::test]
async fn direct_plan_survives_a_rejected_peer_request_after_linking_a_child() {
    check_direct_plan(PeerHistory::RejectedStatus).await;
    check_direct_plan(PeerHistory::ProseAfterLink).await;
}

async fn check_direct_plan(history: PeerHistory) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Orchestrator);
    let request = "@specialist coordinate this plan";
    let mut comments = vec![];
    let mut timeline = vec![];
    if let PeerHistory::PreviousAssignment { .. } = history {
        let old = json!({"type":"comment","user":{"login":"lead-bot"},"body":SPECIALIST_HANDOFF});
        comments.push(old.clone());
        timeline.extend([
            json!({"type":"assignees","user":{"login":"lead-bot"},"assignee":{"login":"specialist"},"removed_assignee":false}),
            old,
            json!({"type":"assignees","assignee":{"login":"specialist"},"removed_assignee":true}),
        ]);
    }
    let assigner = if matches!(history, PeerHistory::ProseAfterLink) {
        "lead-bot"
    } else {
        "shylock"
    };
    let direct = json!({"type":"comment","user":{"login":"shylock"},"body":request});
    comments.push(direct.clone());
    timeline.extend([
        json!({"type":"assignees","user":{"login":assigner},"assignee":{"login":"specialist"},"removed_assignee":false}),
        direct,
    ]);
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 3, &[]);
        if !matches!(
            history,
            PeerHistory::PreviousAssignment {
                parent_linked: true
            } | PeerHistory::ProseAfterLink
        ) {
            s["issues"]["1"]["state"] = json!("closed");
            s["deps"]["1"] = json!([]);
        }
        s["issues"]["3"]["assignees"] = json!([{"login":"specialist"}]);
        s["comments"]["3"] = json!(comments);
        s["timeline"]["3"] = json!([timeline]);
    }
    let event = review_event(104, 3, "shylock", request);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    assert_eq!(
        h.sessions.get(SPECIALIST_KEY).unwrap().runs[0].success,
        Some(true)
    );
    let status = if matches!(history, PeerHistory::ProseAfterLink) {
        // Same instruction as the successful direct request, but after the link.
        "Please @specialist coordinate this plan"
    } else {
        "@specialist status"
    };
    timeline.push(dependency_event("specialist", 4));
    if matches!(
        history,
        PeerHistory::RejectedStatus | PeerHistory::ProseAfterLink
    ) {
        let peer = json!({"type":"comment","user":{"login":"lead-bot"},"body":status});
        comments.push(peer.clone());
        timeline.push(peer);
    }
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        s["deps"]["3"] = json!([4]);
        s["comments"]["3"] = json!(comments);
        s["timeline"]["3"] = json!([timeline]);
    }
    if let PeerHistory::RejectedStatus = history {
        let event = review_event(105, 3, "lead-bot", status);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        assert!(
            db.0.lock().unwrap()["comments"]["3"]
                .to_string()
                .contains("Cannot verify assignment")
        );
        assert_eq!(h.sessions.get(SPECIALIST_KEY).unwrap().runs.len(), 1);
    }
    db.0.lock().unwrap()["issues"]["4"]["state"] = json!("closed");
    closed_event(&h, 4).await;
    workflow_poller(&h, dir.path(), &base).tick().await.unwrap();
    assert_idle(&h).await;
    let session = h.sessions.get(SPECIALIST_KEY).unwrap();
    assert_eq!(session.runs.len(), 2, "{history:?}");
    let prompt = session.runs[1].prompt.as_deref().unwrap();
    assert!(
        prompt.starts_with("Resume acceptance") && prompt.contains("Closed dependencies [4]"),
        "{prompt}"
    );

    // Without the human request, neither peer comment authorizes a run.
    drop(h);
    let fresh = tempfile::tempdir().unwrap();
    let h = specialist_harness(fresh.path(), &base, UserRole::Orchestrator);
    {
        let mut s = db.0.lock().unwrap();
        comments.retain(|event| event["body"] != request);
        timeline.retain(|event| event["body"] != request);
        s["comments"]["3"] = json!(comments);
        s["timeline"]["3"] = json!([timeline]);
    }
    closed_event(&h, 4).await;
    assert!(h.sessions.get(SPECIALIST_KEY).is_none(), "{history:?}");
    server.abort();
}

#[tokio::test]
async fn workflow_upgrade_recovers_delegated_planner_acceptance() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || specialist_harness(dir.path(), &base, UserRole::Planner);
    let h = start();
    specialist_assignment(&mut db.0.lock().unwrap());
    let event = review_event(103, 3, "lead-bot", SPECIALIST_HANDOFF);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    assert_eq!(
        h.sessions.get(SPECIALIST_KEY).unwrap().runs[0].success,
        Some(true)
    );
    drop(h);

    // Restore the original pre-upgrade text and the planner's subsequent link.
    let original = format!("Please {SPECIALIST_HANDOFF}");
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["3"][0]["body"] = json!(original);
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4]);
        s["timeline"]["3"][1] = json!([dependency_event("specialist", 4)]);
    }
    let restarted = start();
    let fresh = review_event(104, 3, "lead-bot", &original);
    assert_eq!(accepted(&restarted.app, "issue_comment", &fresh).await, 0);
    // A different timeline comment cannot establish the handoff.
    closed_event(&restarted, 4).await;
    assert_eq!(
        restarted.sessions.get(SPECIALIST_KEY).unwrap().runs.len(),
        1
    );
    {
        let mut s = db.0.lock().unwrap();
        s["timeline"]["3"][0][2]["body"] = json!(original);
        s["timeline"]["3"][1] = json!([dependency_event("lead-bot", 4)]);
    }
    // Only links the specialist added after the handoff identify children.
    closed_event(&restarted, 4).await;
    assert_eq!(
        restarted.sessions.get(SPECIALIST_KEY).unwrap().runs.len(),
        1
    );
    // Even an exact timeline match and later link cannot turn unexecuted prose
    // into a request. Only the original instruction ran on this assignment.
    {
        let mut s = db.0.lock().unwrap();
        s["timeline"]["3"][1] = json!([dependency_event("specialist", 4)]);
        s["comments"]["3"][0]["body"] = json!("Ask @specialist later");
        s["timeline"]["3"][0][2]["body"] = json!("Ask @specialist later");
    }
    closed_event(&restarted, 4).await;
    assert_eq!(
        restarted.sessions.get(SPECIALIST_KEY).unwrap().runs.len(),
        1
    );
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["3"][0]["body"] = json!(original);
        s["timeline"]["3"][0][2]["body"] = json!(original);
    }
    // The identical text on a different comment did not receive the original delivery.
    db.0.lock().unwrap()["comments"]["3"][0]["id"] = json!(104);
    db.0.lock().unwrap()["timeline"]["3"][0][2]["id"] = json!(104);
    closed_event(&restarted, 4).await;
    assert_eq!(
        restarted.sessions.get(SPECIALIST_KEY).unwrap().runs.len(),
        1
    );
    db.0.lock().unwrap()["comments"]["3"][0]["id"] = json!(103);
    db.0.lock().unwrap()["timeline"]["3"][0][2]["id"] = json!(103);
    closed_event(&restarted, 4).await;
    closed_event(&restarted, 4).await;
    let session = restarted.sessions.get(SPECIALIST_KEY).unwrap();
    assert_eq!(session.runs.len(), 2);
    let prompt = session.runs[1].prompt.as_deref().unwrap();
    assert!(
        prompt.starts_with("Resume acceptance") && prompt.contains("Closed dependencies [4]"),
        "{prompt}"
    );
    server.abort();
}

#[tokio::test]
async fn peer_handoff_after_self_assignment_resumes_its_own_plan() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Orchestrator);
    {
        let mut s = db.0.lock().unwrap();
        specialist_assignment(&mut s);
        // The old parent is still open and linked, so its self-handoff is
        // independently valid even though that assignment ended.
        add_workflow_issue(&mut s, 6, &[3]);
        s["issues"]["6"]["assignees"] = json!([{"login":"specialist"}]);
        let old = json!({"type":"comment","user":{"login":"specialist"},"body":"@specialist coordinate for #6"});
        s["comments"]["3"]
            .as_array_mut()
            .unwrap()
            .insert(0, old.clone());
        s["timeline"]["3"][0].as_array_mut().unwrap().splice(0..0, [
            json!({"type":"assignees","assignee":{"login":"specialist"},"removed_assignee":false}),
            old,
            json!({"type":"assignees","assignee":{"login":"specialist"},"removed_assignee":true}),
        ]);
    }
    let event = review_event(103, 3, "lead-bot", SPECIALIST_HANDOFF);
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    {
        let mut s = db.0.lock().unwrap();
        add_workflow_issue(&mut s, 4, &[]);
        s["issues"]["4"]["state"] = json!("closed");
        s["deps"]["3"] = json!([2, 4]);
        let retry = json!({"type":"comment","user":{"login":"lead-bot"},"body":"@specialist retry #3 for #1"});
        s["comments"]["3"]
            .as_array_mut()
            .unwrap()
            .push(retry.clone());
        s["timeline"]["3"][1] = json!([dependency_event("specialist", 4), retry]);
    }
    closed_event(&h, 4).await;
    closed_event(&h, 4).await;
    let session = h.sessions.get(SPECIALIST_KEY).unwrap();
    assert_eq!(session.runs.len(), 2);
    let prompt = session.runs[1].prompt.as_deref().unwrap();
    assert!(
        prompt.starts_with("Resume acceptance") && prompt.contains("Closed dependencies [4]"),
        "{prompt}"
    );
    server.abort();
}

#[tokio::test]
async fn specialist_releases_reused_children_on_the_first_external_close() {
    for role in [UserRole::Planner, UserRole::Orchestrator] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = specialist_harness(dir.path(), &base, role);
        {
            let mut s = db.0.lock().unwrap();
            specialist_assignment(&mut s);
            s["deps"]["1"] = json!([3]);
            s["deps"]["3"] = json!([]);
        }
        let event = review_event(103, 3, "lead-bot", SPECIALIST_HANDOFF);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        {
            let mut s = db.0.lock().unwrap();
            add_workflow_issue(&mut s, 4, &[5]);
            add_workflow_issue(&mut s, 5, &[]);
            add_workflow_issue(&mut s, 6, &[4]);
            s["deps"]["3"] = json!([4, 6]);
            s["timeline"]["3"][1] = json!([
                dependency_event("specialist", 4),
                dependency_event("specialist", 6)
            ]);
        }
        let poller = workflow_poller(&h, dir.path(), &base);
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        assert_eq!(h.sessions.get(SPECIALIST_KEY).unwrap().runs.len(), 1);
        assert_eq!(db.0.lock().unwrap()["comments"]["4"], json!([]));

        db.0.lock().unwrap()["issues"]["5"]["state"] = json!("closed");
        closed_event(&h, 5).await;
        for replay in [false, true] {
            if replay {
                poller.tick().await.unwrap();
                assert_idle(&h).await;
            }
            let session = h.sessions.get(SPECIALIST_KEY).unwrap();
            let s = db.0.lock().unwrap();
            assert_eq!(s["comments"]["6"], json!([]));
            assert_eq!(s["issues"]["6"]["assignees"], json!([]));
            if role == UserRole::Planner {
                assert_eq!(session.runs.len(), 2);
                assert!(
                    session.runs[1]
                        .prompt
                        .as_deref()
                        .unwrap()
                        .contains("Ready and unassigned [4]")
                );
            } else {
                assert_eq!(session.runs.len(), 1);
                assert_eq!(
                    s["issues"]["4"]["assignees"],
                    json!([{"login":"shylock-bot"}])
                );
                assert_eq!(s["comments"]["4"].as_array().unwrap().len(), 1);
                assert!(
                    s["comments"]["4"][0]["body"]
                        .as_str()
                        .unwrap()
                        .contains("/issues/3)")
                );
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn nested_acceptance_wakes_when_a_prerequisite_closes_last_without_polling() {
    for role in [UserRole::Planner, UserRole::Orchestrator] {
        for shared in [true, false] {
            let (db, base, server) = Workflow::start().await;
            let dir = tempfile::tempdir().unwrap();
            let h = specialist_harness(dir.path(), &base, role);
            {
                let mut s = db.0.lock().unwrap();
                specialist_assignment(&mut s);
                if !shared {
                    s["deps"]["1"] = json!([3]);
                }
            }
            let event = review_event(103, 3, "lead-bot", SPECIALIST_HANDOFF);
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
            assert_idle(&h).await;
            {
                let mut s = db.0.lock().unwrap();
                add_workflow_issue(&mut s, 4, &[]);
                s["issues"]["4"]["user"]["login"] = json!("specialist");
                s["deps"]["3"] = json!([2, 4]);
                s["timeline"]["3"][1] = json!([dependency_event("specialist", 4)]);
                s["issues"]["2"]["state"] = json!("open");
                s["issues"]["2"]["assignees"] = json!([]);
                s["issues"]["4"]["state"] = json!("closed");
            }
            closed_event(&h, 4).await;
            assert_eq!(h.sessions.get(SPECIALIST_KEY).unwrap().runs.len(), 1);
            {
                let mut s = db.0.lock().unwrap();
                assert_eq!(s["issues"]["2"]["assignees"], json!([]));
                assert_eq!(s["comments"]["2"], json!([]));
                s["issues"]["2"]["state"] = json!("closed");
            }
            closed_event(&h, 2).await;
            closed_event(&h, 2).await;
            let session = h.sessions.get(SPECIALIST_KEY).unwrap();
            assert_eq!(session.runs.len(), 2, "{role:?}, shared={shared}");
            let prompt = session.runs[1].prompt.as_deref().unwrap();
            assert!(prompt.starts_with("Resume acceptance"));
            assert!(prompt.contains("Closed dependencies [4]"));
            server.abort();
        }
    }
}

#[tokio::test]
async fn workflow_specialist_prerequisites_do_not_start_acceptance() {
    for (role, instruction) in [
        (UserRole::Planner, "You are acting as a planner"),
        (UserRole::Orchestrator, "You are acting as an orchestrator"),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            specialist_assignment(&mut s);
            // A current handoff with no children must still gate prerequisites
            // even if there is independent authorization in the issue body.
            s["issues"]["3"]["body"] = json!("@specialist coordinate this plan");
        }
        let h = specialist_harness(dir.path(), &base, role);
        let poller = workflow_poller(&h, dir.path(), &base);
        let key = SPECIALIST_KEY;
        closed_event(&h, 2).await;
        closed_event(&h, 2).await;
        assert!(h.sessions.list().is_empty(), "{role:?}");
        // An external prerequisite can also close before the handoff arrives.
        {
            let mut s = db.0.lock().unwrap();
            s["deps"]["1"] = json!([3]);
            s["issues"]["2"]["user"]["login"] = json!("specialist");
        }
        closed_event(&h, 2).await;
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        assert!(h.sessions.list().is_empty(), "{role:?}");
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["2"]["user"]["login"] = json!("shylock");
            s["comments"]["2"] =
                json!([{"user":{"login":"specialist"},"body":"@shylock-bot see #9"}]);
        }
        closed_event(&h, 2).await;
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        assert!(h.sessions.list().is_empty(), "{role:?}");

        // A previous handoff on a sibling issue belongs to the outer plan.
        {
            let mut s = db.0.lock().unwrap();
            s["deps"]["1"] = json!([2, 3]);
            s["comments"]["2"] = json!([{"user":{"login":"specialist"},
                "body":"@shylock-bot implement #2 for #1"}]);
        }
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        assert!(h.sessions.list().is_empty(), "{role:?}");

        let event = review_event(103, 3, "lead-bot", SPECIALIST_HANDOFF);
        for expected in [1, 0] {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, expected);
            assert_idle(&h).await;
        }
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        let session = h.sessions.get(key).unwrap();
        assert_eq!(session.runs.len(), 1);
        assert!(
            session.runs[0]
                .prompt
                .as_ref()
                .unwrap()
                .contains(instruction)
        );

        // The specialist creates or reuses a child for its own implementation.
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["4"] = s["issues"]["2"].clone();
            s["issues"]["4"]["number"] = json!(4);
            s["issues"]["4"]["state"] = json!("open");
            if role == UserRole::Orchestrator {
                s["issues"]["4"]["user"]["login"] = json!("specialist");
            }
            s["comments"]["4"] =
                json!([{"user":{"login":"specialist"},"body":"@shylock-bot implement #4 for #3"}]);
            s["deps"]["4"] = json!([]);
            s["deps"]["3"] = json!([2, 4]);
            s["timeline"]["3"][1] = json!([dependency_event("specialist", 4)]);
        }
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        assert_eq!(h.sessions.get(key).unwrap().runs.len(), 1);
        db.0.lock().unwrap()["issues"]["4"]["state"] = json!("closed");
        closed_event(&h, 4).await;
        assert_eq!(h.sessions.get(key).unwrap().runs.len(), 2);
        poller.tick().await.unwrap();
        assert_idle(&h).await;
        let session = h.sessions.get(key).unwrap();
        assert_eq!(session.runs.len(), 2);
        let acceptance = session.runs[1].prompt.as_deref().unwrap();
        assert!(acceptance.starts_with("Resume acceptance"));
        assert!(acceptance.contains("Closed dependencies [4]"));
        server.abort();
    }
}

fn plan_task(s: &mut Value, number: u64, dependencies: &[u64]) {
    add_workflow_issue(s, number, dependencies);
    let task = &mut s["issues"][number.to_string()];
    task["user"]["login"] = json!("lead-bot");
    task["body"] = json!(format!("Task {number}"));
    let links: Vec<_> = dependencies
        .iter()
        .map(|&n| dependency_event("lead-bot", n))
        .collect();
    s["timeline"][number.to_string()] = json!([links]);
}

#[tokio::test]
async fn workflow_root_only_chain_requires_an_owned_path_and_rechecks_it_before_delivery() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, false);
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([5, 6]);
        plan_task(&mut s, 5, &[4]);
        plan_task(&mut s, 4, &[3]);
        plan_task(&mut s, 3, &[2]);
        plan_task(&mut s, 2, &[]);
        s["partial_relations"] = json!(true);
        s["issues"]["2"]["assignees"] = json!([{"login":"shylock-bot"}]);
        // External work, a link added by a different coordinator and a
        // task created by another author are blockers, not assignments.
        plan_task(&mut s, 6, &[7, 8, 9]);
        add_workflow_issue(&mut s, 7, &[2]);
        plan_task(&mut s, 8, &[2]);
        s["timeline"]["6"][0][1] = dependency_event("other", 8);
        plan_task(&mut s, 9, &[2]);
        s["issues"]["9"]["user"]["login"] = json!("other");
    }
    let first = review_event(
        102,
        2,
        "lead-bot",
        "@shylock-bot Implement and validate this issue using its scope and checks. See #1.",
    );
    assert_eq!(accepted(&h.app, "issue_comment", &first).await, 1);
    assert_idle(&h).await;
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["2"]));
    closed_event(&h, 2).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!(["3"]));
    let next = db.handoff_event(3);
    // A sibling assigned to the same coordinator is not the parent.
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["5"] = json!([]);
        s["issues"]["4"]["assignees"] = json!([{"login":"lead-bot"}]);
    }
    assert_eq!(accepted(&h.app, "issue_comment", &next).await, 1);
    assert_idle(&h).await;
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["2"]));
    server.abort();
}

#[tokio::test]
async fn workflow_root_only_nested_plan_retains_its_own_authority() {
    check_nested_handoff(false).await;
}

#[tokio::test]
async fn workflow_root_only_nested_handoff_rejects_a_relinked_branch() {
    check_nested_handoff(true).await;
}

async fn check_nested_handoff(relink: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    let body = "@lead-bot --ascension=+1 Coordinate this child for #1.";
    {
        let mut s = db.0.lock().unwrap();
        // Outer: 1 -> 2 -> 3. Inner: 3 -> 4 -> 5 -> 6. Both coordinators
        // use the same login; only the inner one can release 5.
        s["deps"]["1"] = json!([2]);
        plan_task(&mut s, 2, &[3]);
        plan_task(&mut s, 3, &[4]);
        plan_task(&mut s, 4, &[5]);
        plan_task(&mut s, 5, &[6]);
        plan_task(&mut s, 6, &[]);
        s["issues"]["3"]["assignees"] = json!([{"login":"lead-bot"}]);
        s["comments"]["3"] = json!([{"user":{"login":"lead-bot"},"body":body}]);
        s["timeline"]["3"] = json!([[
            {"type":"assignees","assignee":{"login":"lead-bot"},"removed_assignee":false},
            {"type":"comment","user":{"login":"lead-bot"},"body":body},
            dependency_event("lead-bot", 4)
        ]]);
        s["issues"]["6"]["state"] = json!("closed");
        s["issues"]["1"]["state"] = json!("closed");
    }
    closed_event(&h, 6).await;
    assert_eq!(db.0.lock().unwrap()["assigned"], json!([]));
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("open");
    closed_event(&h, 6).await;
    let event = db.child_handoff_event(3, 5);
    assert!(event.contains("--ascension=+1"));
    assert_eq!(db.0.lock().unwrap()["assigned"], json!(["5"]));
    if relink {
        // The path and assignees are unchanged, but #4 is now a prerequisite
        // of #3 rather than a branch that the coordinator may dispatch.
        let mut s = db.0.lock().unwrap();
        let mut removed = dependency_event("other", 4);
        removed["type"] = json!("remove_dependency");
        s["timeline"]["3"][0]
            .as_array_mut()
            .unwrap()
            .extend([removed, dependency_event("other", 4)]);
    }
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    let worker = h
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:5");
    assert_eq!(worker.map_or(0, |s| s.runs.len()), usize::from(!relink));
    server.abort();
}

#[tokio::test]
async fn workflow_root_only_diamond_releases_each_task_once_across_restart() {
    check_workflow_diamond(true).await;
}

#[tokio::test]
async fn workflow_one_worker_releases_diamond_and_accepts_only_verified_completion() {
    check_workflow_diamond(false).await;
}

async fn check_workflow_diamond(root_only: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let parent = "user:lead-bot:forgejo:shylock/forge-bot:issue:1";
    let start = || {
        harness_with_api(
            dir.path(),
            |cfg| {
                cfg.reply.ack = true;
                add_orchestration_users(cfg);
                add_reviewer(cfg);
            },
            workflow_api(&base),
        )
    };
    let poll = |h: &Harness| workflow_poller(h, dir.path(), &base);
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["body"] = json!("@lead-bot --model=parent --ascension=-2 coordinate");
        if root_only {
            s["deps"]["1"] = json!([5]);
            plan_task(&mut s, 2, &[]);
            plan_task(&mut s, 3, &[2]);
            plan_task(&mut s, 4, &[2]);
            plan_task(&mut s, 5, &[3, 4]);
            s["issues"]["2"]["assignees"] = json!([{"login":"shylock-bot"}]);
            s["partial_relations"] = json!(true);
        } else {
            s["deps"]["1"] = json!([2, 3, 4, 5]);
            add_workflow_issue(&mut s, 4, &[2]);
            add_workflow_issue(&mut s, 5, &[3, 4]);
        }
        s["lose_handoff"] = json!(true);
    }
    let h = start();
    poll(&h).tick().await.unwrap();
    assert_eq!(db.0.lock().unwrap()["comments"]["3"], json!([]));
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    closed_event(&h, 2).await;
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    db.handoff_event(3);
    db.handoff_event(4);
    drop(h);
    let h = start();
    poll(&h).tick().await.unwrap();
    let b = db.handoff_event(3);
    let c = db.handoff_event(4);
    assert!(!db.0.lock().unwrap()["lose_handoff"].as_bool().unwrap());
    for (n, event) in [(3, b), (4, c)] {
        assert!(event.contains("@shylock-bot --ascension=-2 "));
        assert!(!event.contains("--model"));
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        assert_eq!(h.sessions.list().len(), n - 2);
        assert_eq!(db.0.lock().unwrap()["issues"]["5"]["assignees"], json!([]));
        db.0.lock().unwrap()["issues"][n.to_string()]["state"] = json!("closed");
        closed_event(&h, n as u64).await;
    }
    closed_event(&h, 4).await;
    poll(&h).tick().await.unwrap();
    let d = db.handoff_event(5);
    assert_eq!(accepted(&h.app, "issue_comment", &d).await, 1);
    assert_idle(&h).await;
    assert_eq!(h.sessions.list().len(), 3);
    {
        let mut s = db.0.lock().unwrap();
        // The parent must still verify an indirect prerequisite after all
        // its direct dependencies have closed.
        reviewed_task(&mut s, if root_only { 2 } else { 5 });
        s["pr"]["merged"] = json!(false);
        s["issues"]["5"]["state"] = json!("closed");
    }
    closed_event(&h, 5).await;
    assert!(h.sessions.get(parent).is_none());
    assert_eq!(db.0.lock().unwrap()["comments"]["1"], json!([]));
    db.0.lock().unwrap()["pr"]["merged"] = json!(true);
    if root_only {
        // A partial relation row must not turn a failed author lookup into
        // permission to skip the branch at acceptance.
        db.0.lock().unwrap()["unreadable_issue"] = json!("3");
        closed_event(&h, 5).await;
        assert!(h.sessions.get(parent).is_none());
        db.0.lock().unwrap()["unreadable_issue"] = Value::Null;
    }
    poll(&h).tick().await.unwrap();
    assert_idle(&h).await;
    closed_event(&h, 5).await;
    assert_eq!(h.sessions.get(parent).unwrap().runs.len(), 1);
    drop(h);
    let h = start();
    closed_event(&h, 5).await;
    let session = h.sessions.get(parent).unwrap();
    assert_eq!(session.runs.len(), 1);
    assert!(
        session.runs[0]
            .prompt
            .as_ref()
            .unwrap()
            .contains("Closed dependencies [2, 3, 4, 5]")
    );
    // A later closure of the same set is a distinct acceptance.
    db.0.lock().unwrap()["issues"]["5"]["closed_at"] = json!("2026-12-17T12:00:00Z");
    closed_event(&h, 5).await;
    closed_event(&h, 5).await;
    assert_eq!(h.sessions.get(parent).unwrap().runs.len(), 2);
    server.abort();
}

#[tokio::test]
async fn workflow_releases_only_authorized_linked_children_and_recovers_assignment() {
    for case in [
        "unauthorized",
        "reassigned",
        "unlinked",
        "unlink_after_assignment",
        "ready",
        "manual",
        "planner",
        "orchestrator",
        "interrupted",
        "ambiguous",
        "failed",
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["2"]["state"] = json!("closed");
            s["check_owner"] = json!(true);
            match case {
                "ready" => {}
                "unlink_after_assignment" => s["unlink_on_assign"] = json!(true),
                "unauthorized" => s["issues"]["1"]["user"]["login"] = json!("stranger"),
                "reassigned" => s["issues"]["1"]["assignees"] = json!([{"login":"shylock"}]),
                "unlinked" => s["deps"]["1"] = json!([]),
                "manual" => {
                    s["comments"]["3"] =
                        json!([{"user":{"login":"lead-bot"},"body":"@shylock-bot see #1"}])
                }
                "planner" | "orchestrator" => {
                    let peer = format!("{case}-bot");
                    s["issues"]["3"]["assignees"] = json!([{"login":peer}]);
                    s["comments"]["3"] = json!([{"user":{"login":"lead-bot"},
                        "body":format!("@{peer} see #1")}]);
                }
                "interrupted" | "ambiguous" => {
                    s["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
                    let actor = if case == "interrupted" {
                        "lead-bot"
                    } else {
                        "shylock"
                    };
                    s["timeline"]["3"] = json!([[{"type":"assignees", "user":{"login":actor},
                        "assignee":{"login":"shylock-bot"}, "removed_assignee":false}]]);
                }
                "failed" => s["fail"] = json!(true),
                _ => unreachable!(),
            }
        }
        let h = pr_harness(dir.path(), &base, |config| {
            add_planner(config, "lead-bot");
            add_planner(config, "planner-bot");
            add_planner(config, "orchestrator-bot");
            config.users.get_mut("orchestrator-bot").unwrap().role = UserRole::Orchestrator;
            for login in ["planner-bot", "orchestrator-bot"] {
                config.users.get_mut(login).unwrap().token = Some(format!("{login}-token"));
            }
            let owner = config.users.get_mut("lead-bot").unwrap();
            owner.role = UserRole::Orchestrator;
            owner.token = Some("lead-token".into());
        });
        closed_event(&h, 2).await;
        closed_event(&h, 2).await;
        assert!(h.sessions.list().is_empty(), "{case}");
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(
            s["comments"]["1"].as_array().unwrap().len(),
            usize::from(matches!(case, "ambiguous" | "failed")),
            "{case}"
        );
        assert!(!s["comments"]["1"].to_string().contains('@'));
        assert_eq!(
            s["comments"]["3"].as_array().unwrap().len(),
            usize::from(matches!(
                case,
                "manual" | "planner" | "orchestrator" | "interrupted" | "ready"
            )),
            "{case}"
        );
        if matches!(case, "planner" | "orchestrator") {
            assert_eq!(
                s["issues"]["3"]["assignees"],
                json!([{"login":format!("{case}-bot")}])
            );
        } else if matches!(
            case,
            "interrupted" | "ambiguous" | "ready" | "unlink_after_assignment"
        ) {
            assert_eq!(
                s["issues"]["3"]["assignees"],
                json!([{"login":"shylock-bot"}]),
                "{case}"
            );
        } else {
            assert_eq!(s["issues"]["3"]["assignees"], json!([]), "{case}");
        }
        server.abort();
    }
}

#[tokio::test]
async fn failed_dependency_refresh_releases_the_original_graph_for_reconciliation() {
    let (db, base, server) = Workflow::start().await;
    let old = tempfile::tempdir().unwrap();
    let held = workflow_with_load(old.path(), &base, false, true);
    for n in ["2", "3"] {
        db.0.lock().unwrap()["issues"][n]["state"] = json!("closed");
    }
    wake_issue(&held, 2).await;
    let pending = held.sessions.pending_jobs().unwrap();
    assert_eq!(pending.len(), 1);
    let dir = tempfile::tempdir().unwrap();
    SessionStore::open(dir.path())
        .unwrap()
        .save_job(&pending[0])
        .unwrap();
    let original = receipts(old.path());
    assert_eq!(original.len(), 1);
    set_receipts(dir.path(), &original);
    // A restart without a planner switches to a setup-error receipt for this graph.
    let conn = database(dir.path());
    conn.execute_batch(
        "CREATE TRIGGER fail BEFORE INSERT ON auto_triggers
        WHEN NEW.key LIKE '%:missing-targets' BEGIN SELECT RAISE(ABORT,'test failure'); END",
    )
    .unwrap();
    let missing = harness_with_api(
        dir.path(),
        |config| {
            config.policy.allow_all = false;
            config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
            config.policy.allowed_users = vec!["shylock".into()];
            add_orchestration_users(config);
            config.users.remove("plan-bot");
        },
        workflow_api(&base),
    );
    assert_idle(&missing).await;
    assert!(missing.sessions.list().is_empty());
    assert!(receipts(dir.path()).is_empty());
    drop(missing);
    conn.execute_batch("DROP TRIGGER fail").unwrap();
    let restored = workflow_harness(dir.path(), &base, false);
    closed_event(&restored, 2).await;
    assert_eq!(restored.sessions.list()[0].runs.len(), 1);
    assert_eq!(receipts(dir.path()), original);
    server.abort();
}

#[tokio::test]
async fn workflow_recovered_update_requires_current_authorization_and_graph() {
    for change in [
        "reassigned",
        "unauthorized",
        "reopened",
        "closed",
        "accept",
        "changed",
    ] {
        let (db, base, server) = Workflow::start().await;
        let old = tempfile::tempdir().unwrap();
        let held = workflow_with_load(old.path(), &base, false, true);
        for n in ["2", "3"] {
            db.0.lock().unwrap()["issues"][n]["state"] = json!("closed");
        }
        let event = json!({"action":"closed","issue":{"number":2},"repository":{"full_name":"shylock/forge-bot"}});
        accepted(&held.app, "issues", &event.to_string()).await;
        let pending = held.sessions.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(
            pending[0]
                .mention
                .message
                .contains("Closed dependencies [2, 3]")
        );
        {
            let mut s = db.0.lock().unwrap();
            match change {
                "reassigned" => s["issues"]["1"]["assignees"] = json!([{"login":"shylock"}]),
                "unauthorized" => s["issues"]["1"]["user"]["login"] = json!("stranger"),
                "reopened" => s["issues"]["2"]["state"] = json!("open"),
                "closed" => s["issues"]["1"]["state"] = json!("closed"),
                "accept" => {}
                _ => {
                    s["issues"]["4"] = s["issues"]["3"].clone();
                    s["issues"]["4"]["number"] = json!(4);
                    s["deps"]["4"] = json!([2]);
                    s["issues"]["4"]["state"] = json!("open");
                    s["comments"]["4"] = json!([]);
                    s["deps"]["1"] = json!([4, 2, 3]);
                }
            }
        }
        // Recover the actual job file, without allowing the held scheduler to run.
        let dir = tempfile::tempdir().unwrap();
        SessionStore::open(dir.path())
            .unwrap()
            .save_job(&pending[0])
            .unwrap();
        let h = workflow_harness(dir.path(), &base, false);
        closed_event(&h, 2).await;
        let sessions = h.sessions.list();
        if change == "accept" {
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].runs.len(), 1);
            let prompt = sessions[0].runs[0].prompt.as_ref().unwrap();
            snapshot_prompt("recovered_acceptance", &dir, prompt);
        } else if change == "changed" {
            assert!(sessions.is_empty());
            assert_eq!(
                db.0.lock().unwrap()["comments"]["4"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        } else {
            assert!(sessions.is_empty(), "{change}");
        }
        assert_eq!(db.0.lock().unwrap()["comments"]["3"], json!([]), "{change}");
        if change == "reassigned" {
            // Dropping an obsolete update must not suppress a later valid acceptance.
            db.0.lock().unwrap()["issues"]["1"]["assignees"] = json!([{"login":"lead-bot"}]);
            closed_event(&h, 2).await;
            assert_eq!(h.sessions.list()[0].runs.len(), 1);
        }
        server.abort();
    }
}

#[tokio::test]
async fn workflow_reopen_invalidates_previous_merge_even_after_empty_restart() {
    for first_page_len in [44, 50] {
        check_reopened_issue(first_page_len).await;
    }
}

async fn check_reopened_issue(first_page_len: usize) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, true);
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([]);
        reviewed_task(&mut s, 1);
    }
    merge_event(&h, 7).await;
    drop(h);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["closed"], json!(["1"]));
        s["issues"]["1"]["state"] = json!("open");
        s["comments"]["1"]
            .as_array_mut()
            .unwrap()
            .push(json!({"user":{"login":"shylock"},"body":"Acceptance failed."}));
        let mut events: Vec<_> = (1..=49)
            .map(|id| json!({"id":id,"type":"comment"}))
            .collect();
        events.push(json!({"type":"close","created_at":"2026-12-16T20:00:01+08:00"}));
        events.push(json!({"type":"reopen","created_at":"2026-12-16T20:00:02+08:00"}));
        let (first, second) = events.split_at(first_page_len);
        s["timeline"]["1"] = json!([first, second, null]);
    }
    let fresh = tempfile::tempdir().unwrap();
    let h = workflow_harness(fresh.path(), &base, true);
    merge_event(&h, 7).await;
    merge_event(&h, 7).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["closed"], json!(["1"]));
        assert_eq!(s["issues"]["1"]["state"], "open");
        // A new reviewed delivery after the reopen is eligible.
        s["comments"]["1"]
            .as_array_mut()
            .unwrap()
            .push(json!({"user":{"login":"shylock-bot"},"body":"Implementation PR: #8"}));
        s["pr"]["number"] = json!(8);
        s["pr"]["merged_at"] = json!("2026-12-16T12:03:00Z");
        s["pr"]["head"]["sha"] = json!("b".repeat(40));
        s["pr"]["merge_commit_sha"] = json!("b".repeat(40));
        s["reviews"][0]["commit_id"] = json!("b".repeat(40));
    }
    merge_event(&h, 8).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["closed"], json!(["1", "1"]));
    assert_eq!(s["last_timeline_page"], 3);
    server.abort();
}

#[tokio::test]
async fn native_closure_after_reopen_supersedes_the_previous_legacy_delivery() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        reviewed_task(&mut s, 2);
        s["timeline"]["2"] = json!([[
            {"type":"close","created_at":"2026-12-16T12:00:01Z"},
            {"type":"reopen","created_at":"2026-12-16T12:01:00Z"}
        ]]);
    }
    let h = workflow_harness(dir.path(), &base, true);
    merge_event(&h, 7).await;
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["2"]["state"], "open");
        s["replacement"] = s["pr"].clone();
        s["replacement"]["number"] = json!(8);
        s["replacement"]["body"] = json!("Closes #2");
        s["replacement"]["merged_at"] = json!("2026-12-16T12:02:00Z");
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["2"]["closed_at"] = json!("2026-12-16T12:02:01Z");
    }
    merge_event(&h, 8).await;
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    db.handoff_event(3);
    drop(h);
    let h = workflow_harness(dir.path(), &base, true);
    merge_event(&h, 7).await;
    closed_event(&h, 2).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["closed"], json!([]));
    assert_eq!(s["comments"]["2"].as_array().unwrap().len(), 1);
    assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn workflow_incomplete_timeline_never_authorizes_closure() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([]);
        reviewed_task(&mut s, 1);
        let page = json!([{"type":"comment","id":1}]);
        s["timeline"]["1"] = json!([page, page]);
        s["fail_timeline_page"] = json!(2);
    }
    let h = workflow_harness(dir.path(), &base, true);
    merge_event(&h, 7).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(s["last_timeline_page"], 2);
        s["fail_timeline_page"] = Value::Null;
    }
    // A repeated page and a malformed success response are both incomplete.
    merge_event(&h, 7).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        s["timeline"]["1"][1] = json!({"error":"unavailable"});
    }
    merge_event(&h, 7).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        s["timeline"]["1"][1] = json!([]);
    }
    merge_event(&h, 7).await;
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["1"]));
    server.abort();
}

#[tokio::test]
async fn workflow_unassigned_closed_prerequisite_still_requires_a_merge() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        reviewed_task(&mut s, 2);
        s["issues"]["2"]["assignees"] = json!([]);
        s["issues"]["2"]["state"] = json!("closed");
        s["pr"]["merged"] = json!(false);
    }
    let h = workflow_harness(dir.path(), &base, true);
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    db.0.lock().unwrap()["pr"]["merged"] = json!(true);
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    db.handoff_event(3);
    server.abort();
}

#[tokio::test]
async fn workflow_unverified_branch_holds_only_its_dependents_and_acceptance() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["2"]["state"] = json!("closed");
        s["issues"]["4"] = s["issues"]["2"].clone();
        s["issues"]["4"]["number"] = json!(4);
        s["issues"]["5"] = s["issues"]["3"].clone();
        s["issues"]["5"]["number"] = json!(5);
        s["comments"]["5"] = json!([]);
        s["deps"]["1"] = json!([2, 3, 4, 5]);
        s["deps"]["4"] = json!([]);
        s["deps"]["5"] = json!([4]);
        reviewed_task(&mut s, 4);
        s["pr"]["merged"] = json!(false);
    }
    let h = workflow_harness(dir.path(), &base, true);
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 1);
        assert_eq!(s["issues"]["5"]["assignees"], json!([]));
        s["issues"]["3"]["state"] = json!("closed");
        s["deps"]["1"] = json!([2, 3, 4]);
    }
    closed_event(&h, 3).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "open");
    server.abort();
}

#[tokio::test]
async fn workflow_new_gap_after_acceptance_dispatches_once_on_restart() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["2"]["state"] = json!("closed");
        s["deps"]["1"] = json!([2]);
        s["deps"]["3"] = json!([]);
    }
    let h = workflow_harness(dir.path(), &base, false);
    closed_event(&h, 2).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    drop(h);
    db.0.lock().unwrap()["deps"]["1"] = json!([2, 3]);
    let h = workflow_harness(dir.path(), &base, false);
    db.wait_for_comments("3", 1).await;
    for _ in 0..2 {
        closed_event(&h, 2).await;
    }
    let sessions = h.sessions.list();
    assert_eq!(sessions[0].runs.len(), 1);
    let accept = sessions[0].runs[0].prompt.as_deref().unwrap();
    snapshot_prompt("before_gap", &dir, accept);
    db.0.lock().unwrap()["issues"]["3"]["state"] = json!("closed");
    closed_event(&h, 3).await;
    closed_event(&h, 3).await;
    let sessions = h.sessions.list();
    assert_eq!(sessions[0].runs.len(), 2);
    assert!(
        sessions[0].runs[1]
            .prompt
            .as_ref()
            .unwrap()
            .contains("Closed dependencies [2, 3]")
    );
    assert_eq!(
        db.0.lock().unwrap()["comments"]["3"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn workflow_resolution_retries_independently_of_dependent_wakeup() {
    for retry in ["issue", "pr", "recovery"] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = db.0.lock().unwrap();
            s["fail"] = json!(true);
            reviewed_task(&mut s, 2);
        }
        let h = workflow_harness(dir.path(), &base, true);
        merge_event(&h, 7).await;
        {
            let mut s = db.0.lock().unwrap();
            assert_eq!(s["comments"]["2"].as_array().unwrap().len(), 2);
            s["fail"] = json!(false);
            s["fail_resolution"] = json!(true);
        }
        merge_event(&h, 7).await;
        assert_eq!(db.0.lock().unwrap()["closed"], json!(["2"]));
        assert_eq!(
            db.0.lock().unwrap()["comments"]["3"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "dependent must be dispatched despite failed comment"
        );
        assert_eq!(
            db.0.lock().unwrap()["comments"]["2"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        db.0.lock().unwrap()["fail_resolution"] = json!(false);
        match retry {
            "issue" => closed_event(&h, 2).await,
            "pr" => merge_event(&h, 7).await,
            _ => {
                let fresh = tempfile::tempdir().unwrap();
                let recovered = workflow_harness(fresh.path(), &base, true);
                db.wait_for_comments("2", 3).await;
                assert_idle(&recovered).await;
            }
        }
        assert_eq!(
            db.0.lock().unwrap()["comments"]["2"]
                .as_array()
                .unwrap()
                .len(),
            3,
            "{retry}"
        );
        merge_event(&h, 7).await;
        closed_event(&h, 2).await;
        let s = db.0.lock().unwrap();
        assert_eq!(s["closed"], json!(["2"]));
        let comments = s["comments"]["2"].as_array().unwrap();
        assert_eq!(comments.len(), 3);
        assert!(
            comments[2]["body"]
                .as_str()
                .unwrap()
                .contains("Closure confirmed")
        );
        server.abort();
    }
}

#[tokio::test]
async fn restart_rebuilds_ready_wave_and_accepts_parent_after_no_pr_delivery() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, false);
    let parent = review_event(
        78,
        1,
        "shylock",
        "@lead-bot --model=chosen coordinate setup",
    );
    assert_eq!(accepted(&h.app, "issue_comment", &parent).await, 1);
    assert_idle(&h).await;
    // A reordered webhook claims closure before the issue actually closes.
    closed_event(&h, 3).await;
    closed_event(&h, 2).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    drop(h);
    db.0.lock().unwrap()["issues"]["2"]["state"] = json!("closed");
    assert!(!dir.path().join("calls").exists());
    let h = workflow_harness(dir.path(), &base, false);
    db.wait_for_comments("3", 1).await;
    closed_event(&h, 2).await;
    let key = "user:lead-bot:forgejo:shylock/forge-bot:issue:1";
    assert_eq!(h.sessions.get(key).unwrap().runs.len(), 1);
    assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "open");
    let work = db.handoff_event(3);
    for expected in [1, 0] {
        assert_eq!(accepted(&h.app, "issue_comment", &work).await, expected);
        assert_idle(&h).await;
    }
    assert_eq!(db.0.lock().unwrap()["closed"], json!(["3"]));
    closed_event(&h, 3).await;
    closed_event(&h, 3).await;
    drop(h);
    let h = workflow_harness(dir.path(), &base, false);
    assert_eq!(accepted(&h.app, "issue_comment", &work).await, 0);
    closed_event(&h, 2).await;
    let parent = h.sessions.get(key).unwrap();
    assert_eq!(parent.runs.len(), 2);
    assert!(
        parent.runs[1]
            .summary
            .as_deref()
            .unwrap()
            .contains("--model chosen")
    );
    let s = db.0.lock().unwrap();
    assert_eq!(s["closed"], json!(["3", "1"]));
    assert_eq!(s["comments"]["3"].as_array().unwrap().len(), 2);
    assert_eq!(s["comments"]["1"].as_array().unwrap().len(), 1);
    assert_eq!(s["comments"]["1"][0]["body"], "Integrated checks passed.");
    server.abort();
}

#[tokio::test]
async fn planner_handoff_and_fresh_review_share_the_issue_via_closing_reference() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([]);
        s["issues"]["1"]["assignees"] = json!([{"login":"plan-bot"}]);
        s["pr"]["body"] = json!("Closes #1");
    }
    let h = workflow_harness(dir.path(), &base, true);
    for (id, n, author, body, stage) in [
        (
            80,
            1,
            "shylock",
            "@plan-bot Plan the migration and its tests.",
            "plan",
        ),
        (
            81,
            1,
            "plan-bot",
            "@shylock-bot implement plan #1",
            "implement",
        ),
        (82, 7, "shylock-bot", "@review-bot review a", "review"),
        (
            83,
            7,
            "review-bot",
            "@shylock-bot fix the failing test",
            "fix",
        ),
        (84, 7, "shylock-bot", "@review-bot review b", "re_review"),
    ] {
        if stage == "implement" {
            let s = db.0.lock().unwrap();
            assert_eq!(s["issues"]["1"]["state"], "open");
            assert_eq!(
                s["issues"]["1"]["assignees"],
                json!([{"login":"shylock-bot"}])
            );
            assert_eq!(s["comments"]["1"][1]["body"], body);
        }
        let event = review_event(id, n, author, body)
            .replace("Closes #1", "Addresses #2 in part.\\nCloses #1");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        let runs = h.sessions.list();
        let run = runs
            .iter()
            .flat_map(|s| &s.runs)
            .max_by_key(|r| r.started_at)
            .unwrap();
        let prompt = run.prompt.as_deref().unwrap();
        snapshot_prompt(&format!("workflow_{stage}"), &dir, prompt);
        assert_eq!(run.success, Some(true));
        assert_eq!(run.summary.as_deref(), Some("Verified the current task."));
        if stage == "plan" || stage == "implement" {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        }
    }
    assert_eq!(h.sessions.list().len(), 3);
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["1"]["state"], "open");
    assert_eq!(s["comments"]["1"].as_array().unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn legacy_reciprocal_links_require_a_matching_merge_and_retry_failed_closure() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["deps"]["1"] = json!([]);
        s["issues"]["1"]["assignees"] = json!([{"login":"shylock-bot"}]);
        s["comments"]["1"] =
            json!([{"user":{"login":"shylock-bot"},"body":"Implementation PR: #7\nTests passed."}]);
    }
    let h = workflow_harness(dir.path(), &base, true);
    let event=json!({"repository":{"full_name":"shylock/forge-bot"},"action":"closed","pull_request":{"number":7}}).to_string();
    for (merged, state, reviewed) in [
        (false, "open", "b"),
        (false, "closed", "b"),
        (true, "closed", "a"),
        (true, "closed", "b"),
    ] {
        {
            let mut s = db.0.lock().unwrap();
            s["pr"]["head"]["sha"] = json!("b".repeat(40));
            s["pr"]["merge_commit_sha"] = json!("b".repeat(40));
            s["pr"]["merged"] = json!(merged);
            s["pr"]["state"] = json!(state);
            s["reviews"] = json!([{"id":1,"user":{"login":"review-bot"},"state":"REQUEST_CHANGES"},
                {"id":2,"user":{"login":"review-bot"},"state":"APPROVED","stale":false,"dismissed":false,"commit_id":reviewed.repeat(40)}]);
            s["fail"] = json!(merged && reviewed == "b");
        }
        for _ in 0..2 {
            accepted(&h.app, "pull_request", &event).await;
        }
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(
            s["comments"]["1"].as_array().unwrap().len(),
            if s["fail"] == true { 2 } else { 1 }
        );
    }
    drop(h);
    db.0.lock().unwrap()["fail"] = json!(false);
    // Recover with no jobs, sessions, delivery receipts or private call tree.
    let fresh = tempfile::tempdir().unwrap();
    let h = workflow_harness(fresh.path(), &base, true);
    db.wait_for_comments("1", 3).await;
    accepted(&h.app, "pull_request", &event).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["closed"], json!(["1"]));
    assert!(!s["comments"]["1"].to_string().contains('@'));
    assert!(
        s["comments"]["1"][2]["body"]
            .as_str()
            .unwrap()
            .contains("Closure confirmed")
    );
    server.abort();
}

#[tokio::test]
async fn peer_handoff_outside_allowlists_still_checks_live_prerequisites() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(
        dir.path(),
        |config| {
            config.policy.allow_all = false;
            config.policy.allowed_repos = vec!["other/repo".into()];
            add_planner(config, "lead-bot");
            config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
            add_planner(config, "review-bot");
            config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
        },
        workflow_api(&base),
    );
    db.0.lock().unwrap()["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
    for (id, state, runs) in [(90, "open", 0), (91, "closed", 1)] {
        db.0.lock().unwrap()["issues"]["2"]["state"] = json!(state);
        let event = review_event(id, 3, "lead-bot", "@shylock-bot implement task 3");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        assert_eq!(h.sessions.list().len(), runs, "{state}");
    }
    server.abort();
}

#[tokio::test]
async fn handoff_refuses_missing_assignment_open_prerequisites_and_wrong_parent() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_harness(dir.path(), &base, false);
    for id in 90..=93 {
        {
            let mut s = db.0.lock().unwrap();
            match id {
                91 => s["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]),
                92 => {
                    s["deps"]["1"] = json!([]);
                    s["issues"]["2"]["state"] = json!("closed");
                }
                93 => s["issues"]["3"]["state"] = json!("closed"),
                _ => {}
            }
        }
        let event = review_event(id, 3, "lead-bot", "@shylock-bot implement task 3");
        for accepted_count in [1, 0] {
            assert_eq!(
                accepted(&h.app, "issue_comment", &event).await,
                accepted_count
            );
            assert_idle(&h).await;
        }
        assert!(h.sessions.list().is_empty());
    }
    let s = db.0.lock().unwrap();
    assert!(s["closed"].as_array().unwrap().is_empty());
    let comments = s["comments"]["3"].as_array().unwrap();
    assert_eq!(comments.len(), 3);
    assert!(comments.iter().all(|c| {
        c["body"]
            .as_str()
            .unwrap()
            .contains("Cannot verify assignment")
            && !c.to_string().contains('@')
    }));
    server.abort();
}

#[tokio::test]
async fn dismissed_approval_on_indirect_prerequisite_blocks_dispatch_and_handoff() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        // The parent depends only on 3. Task 3 depends on 2.
        s["deps"]["1"] = json!([3]);
        s["issues"]["2"]["state"] = json!("closed");
        s["comments"]["2"] =
            json!([{"user":{"login":"shylock-bot"},"body":"Implementation PR: #7"}]);
        s["pr"]["body"] = json!("Implementation issue: #2");
        s["pr"]["merged"] = json!(true);
        s["pr"]["merge_commit_sha"] = json!("a".repeat(40));
        s["reviews"] = json!([{"id":3,"user":{"login":"review-bot"},"state":"APPROVED",
            "commit_id":"a".repeat(40),"dismissed":true,"stale":false}]);
    }
    let h = workflow_harness(dir.path(), &base, true);
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    db.0.lock().unwrap()["issues"]["3"]["assignees"] = json!([{"login":"shylock-bot"}]);
    let work = review_event(94, 3, "lead-bot", "@shylock-bot implement task 3");
    assert_eq!(accepted(&h.app, "issue_comment", &work).await, 1);
    assert_idle(&h).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        assert!(
            s["comments"]["3"][0]["body"]
                .as_str()
                .unwrap()
                .contains("Cannot verify assignment")
        );
        s["issues"]["3"]["assignees"] = json!([]);
        s["reviews"][0]["dismissed"] = json!(false);
    }
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(
        db.0.lock().unwrap()["comments"]["3"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["user"]["login"],
        "lead-bot"
    );
    assert_eq!(
        db.0.lock().unwrap()["issues"]["3"]["assignees"][0]["login"],
        "shylock-bot"
    );
    server.abort();
}

#[tokio::test]
async fn navigator_acceptance_requires_authorized_parent_and_verified_closed_work() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["assignees"] = json!([{"login":"nav"}]);
        s["issues"]["1"]["body"] = json!("@nav improve setup");
        s["issues"]["1"]["user"]["login"] = json!("stranger");
        s["deps"]["1"] = json!([2]);
        s["deps"]["3"] = json!([]);
        s["issues"]["2"]["state"] = json!("closed");
        s["comments"]["2"] =
            json!([{"user":{"login":"shylock-bot"},"body":"Implementation PR: #7"}]);
        s["pr"]["body"] = json!("Implementation issue: #2");
        s["pr"]["merged"] = json!(true);
        s["pr"]["merge_commit_sha"] = json!("a".repeat(40));
        s["reviews"] = json!([{"id":3,"user":{"login":"review-bot"},"state":"APPROVED","commit_id":"a".repeat(40),"dismissed":false,"stale":false}]);
    }
    let h = workflow_harness(dir.path(), &base, true);
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["user"]["login"] = json!("shylock");
        s["reviews"][0]["dismissed"] = json!(true);
    }
    closed_event(&h, 2).await;
    assert!(h.sessions.list().is_empty());
    {
        let mut s = db.0.lock().unwrap();
        s["reviews"][0]["dismissed"] = json!(false);
        s["issues"]["1"]["body"] = json!("@nav --follow-up status?");
    }
    closed_event(&h, 2).await;
    assert!(
        h.sessions.list().is_empty(),
        "discussion cannot authorize acceptance"
    );
    db.0.lock().unwrap()["issues"]["1"]["body"] = json!("@nav improve setup");
    for _ in 0..2 {
        closed_event(&h, 2).await;
    }
    let sessions = h.sessions.list();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].key,
        "user:nav:forgejo:shylock/forge-bot:issue:1"
    );
    assert_eq!(sessions[0].runs.len(), 1);
    let prompt = sessions[0].runs[0].prompt.as_ref().unwrap();
    snapshot_prompt("navigator_acceptance", &dir, prompt);
    assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "open");
    server.abort();
}

fn review_event(id: u64, n: u64, author: &str, body: &str) -> String {
    let mut event = work_event(n);
    if n == 7 {
        event["issue"]["pull_request"] = json!({"url":"x"});
        event["issue"]["body"] = json!("Closes #1");
        event["issue"]["html_url"] = json!("http://forge.local:3000/shylock/forge-bot/pulls/7");
    }
    thread_comment(event, id, author, body).to_string()
}

fn fake_codex_agent(dir: &std::path::Path) -> AgentConfig {
    AgentConfig {
        command: Some(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake_codex_app_server.py"
            )
            .into(),
        ),
        env: [
            (
                "FAKE_CODEX_THREADS".into(),
                dir.join("threads.json").display().to_string(),
            ),
            (
                "FAKE_CODEX_LOG".into(),
                dir.join("rpc.log").display().to_string(),
            ),
        ]
        .into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn late_pr_link_introduces_review_once_in_the_resumed_issue_thread() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: Some("codex".into()),
                agent_model: None,
                token: None,
            },
        );
        config
            .agents
            .overrides
            .insert("codex".into(), fake_codex_agent(dir.path()));
    });
    for (id, number, author, request) in [
        (101, 1, "shylock", "assess the proposal"),
        (102, 7, "shylock-bot", "review before linking"),
        (103, 7, "shylock-bot", "review after linking"),
        (104, 7, "shylock-bot", "review again"),
    ] {
        let mut event = review_event(id, number, author, &format!("@reviewer {request}"));
        if id == 102 {
            event = event.replace("Closes #1", "");
        }
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
    }

    let turns: Vec<Value> = std::fs::read_to_string(dir.path().join("rpc.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|call| call["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 4);
    let sessions = h.sessions.list();
    assert_eq!(sessions.len(), 1);
    let runs = &sessions[0].runs;
    assert_eq!(runs.len(), 4);
    for (i, turn) in turns.iter().enumerate() {
        let params = &turn["params"];
        assert_eq!(
            params["threadId"],
            if i == 1 { "thread-2" } else { "thread-1" }
        );
        let text = params["input"][0]["text"].as_str().unwrap();
        assert_eq!(runs[i].prompt.as_deref(), Some(text));
        snapshot_prompt(&format!("late_pr_link_{i}"), &dir, text);
    }
}

#[tokio::test]
async fn first_linked_pr_after_issue_assessment_introduces_review_once() {
    let dir = tempfile::tempdir().unwrap();
    for (id, number, author, request) in [
        (101, 1, "shylock", "assess this proposal"),
        (102, 1, "shylock", "revisit the proposal"),
        (103, 7, "shylock-bot", "review this head"),
        (104, 7, "shylock-bot", "review the updated head"),
        (105, 1, "shylock", "update the assessment"),
        (106, 7, "shylock", "review my changes"),
    ] {
        // Reopen the shared conversation between deliveries.
        let h = two_user_routing_harness(dir.path());
        let event = review_event(id, number, author, &format!("@shylock-reviewer {request}"));
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        let session = h
            .sessions
            .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
            .unwrap();
        assert_eq!(session.runs.len(), (id - 100) as usize);
        let run = session.runs.last().unwrap();
        let text = run.summary.as_deref().unwrap();
        assert_eq!(text, run.prompt.as_deref().unwrap().trim_end());
        snapshot_prompt(&format!("first_linked_pr_{id}"), &dir, text);
    }
}

#[tokio::test]
async fn planner_hands_off_to_effective_default_login() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["shylock".into()];
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        add_planner(config, "plan-bot");
        let mut reviewer = config.users["plan-bot"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("review-bot".into(), reviewer);
    });
    let mention = "@shylock-bot --agent=custom please do the thing";
    let request = PAYLOAD.replace(mention, "@plan-bot plan this");
    assert_eq!(accepted(&harness.app, "issue_comment", &request).await, 1);
    wait_for_jobs(&harness.sessions).await;
    let session = harness
        .sessions
        .get("user:plan-bot:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    let prompt = session.runs[0].summary.as_ref().unwrap();
    snapshot_prompt("planner", &dir, prompt);

    for (id, thread, path) in [(78, "issue", "issues"), (79, "pr", "pulls")] {
        let url = format!("http://forge.local:3000/shylock/forge-bot/{path}/1");
        let mut handoff = plan_bot_comment(&url, id, "@shylock-bot implement this plan");
        if thread == "pr" {
            handoff["issue"]["pull_request"] = json!({"url": url});
        }
        assert_eq!(
            accepted(&harness.app, "issue_comment", &handoff.to_string()).await,
            1
        );
        wait_for_jobs(&harness.sessions).await;
        let session = harness
            .sessions
            .get(&format!(
                "user:default:forgejo:shylock/forge-bot:{thread}:1"
            ))
            .unwrap();
        let prompt = session.runs[0].summary.as_ref().unwrap();
        snapshot_prompt(&format!("planner_handoff_{thread}"), &dir, prompt);
    }
}

#[tokio::test]
async fn ascension_shifts_each_roles_own_effort_once_across_linked_pr_retries() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
IFS= read -r prompt || exit 2
printf '{"type":"result","result":"%s"}\n' "$*"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        add_planner(config, "plan-bot");
        let mut reviewer = config.users["plan-bot"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("review-bot".into(), reviewer);
        config.agent_sequence = vec!["claude".into()];
        config.agents.overrides.insert(
            "claude".into(),
            AgentConfig {
                command: Some(script.display().to_string()),
                ..Default::default()
            },
        );
    });
    for (id, number, user, body, expected) in [
        (
            79,
            5,
            "plan-bot",
            "@plan-bot --effort=medium plan",
            "medium",
        ),
        (80, 5, "plan-bot", "@plan-bot  --ascention=+1 do it", "high"),
        (
            81,
            6,
            "default",
            "@shylock-bot --ascension=-1 --effort=medium other",
            "low",
        ),
        (
            82,
            7,
            "default",
            "@shylock-bot --effort=medium see #5",
            "medium",
        ),
        (
            83,
            5,
            "default",
            "@shylock-bot --effort=high implement",
            "xhigh",
        ),
        (84, 6, "default", "@shylock-bot again", "low"),
        (
            85,
            5,
            "review-bot",
            "@review-bot --effort=low review",
            "medium",
        ),
        (86, 5, "review-bot", "@review-bot retry", "medium"),
        (87, 5, "default", "@shylock-bot fix", "xhigh"),
        (
            88,
            5,
            "default",
            "@shylock-bot --ascension=-0 reset",
            "high",
        ),
        (89, 5, "review-bot", "@review-bot retry", "low"),
    ] {
        let (event, payload) = if id >= 85 {
            let mut payload: Value = serde_json::from_str(REVIEW_PAYLOAD).unwrap();
            payload["review"]["id"] = json!(id);
            payload["review"]["content"] = json!(body);
            ("pull_request_comment", payload)
        } else {
            let url = format!("http://forge.local:3000/shylock/forge-bot/issues/{number}");
            let mut payload = plan_bot_comment(&url, id, body);
            payload["issue"]["number"] = json!(number);
            if id != 83 {
                payload["comment"]["user"]["login"] = json!("shylock");
                payload["sender"]["login"] = json!("shylock");
            }
            ("issue_comment", payload)
        };
        assert_eq!(
            accepted(&h.app, event, &payload.to_string()).await,
            1,
            "{body}"
        );
        wait_for_jobs(&h.sessions).await;
        let session = h
            .sessions
            .get(&format!(
                "user:{user}:forgejo:shylock/forge-bot:issue:{number}"
            ))
            .unwrap();
        let run = session.runs.last().unwrap();
        assert_eq!(run.effort.as_deref(), Some(expected), "{body}");
        let args = run.summary.as_deref().unwrap();
        assert!(args.contains(&format!("--effort {expected}")), "{args}");
        assert!(!args.contains("--model"));
    }
}

#[tokio::test]
async fn orchestrator_dispatch_and_progress_reports_use_distinct_threads() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["shylock".into()];
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        add_orchestration_users(config);
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        config.users.insert("review-bot".into(), reviewer);
    });

    for (id, number, author, body, user) in [
        (
            77,
            1,
            "shylock",
            "@lead-bot --ascension=+1 coordinate this",
            "lead-bot",
        ),
        (
            78,
            6,
            "lead-bot",
            "@shylock-bot --ascension=+1 implement for http://forge.local:3000/shylock/forge-bot/issues/1",
            "default",
        ),
        (
            80,
            3,
            "lead-bot",
            "@shylock-bot --ascension=+1 second task",
            "default",
        ),
        (79, 6, "shylock-bot", "@lead-bot completed #6", "lead-bot"),
        (
            81,
            4,
            "lead-bot",
            "@shylock-bot --ascension=+1 later wave",
            "default",
        ),
        (82, 6, "shylock", "@shylock-bot retry", "default"),
    ] {
        let url = format!("http://forge.local:3000/shylock/forge-bot/issues/{number}");
        let event = json!({
            "action": "created",
            "issue": {"number": number, "html_url": url},
            "comment": {"id": id, "body": body, "user": {"login": author},
                        "html_url": format!("{url}#issuecomment-{id}")},
            "repository": {"full_name": "shylock/forge-bot"},
            "sender": {"login": author}
        });
        assert_eq!(
            accepted(&harness.app, "issue_comment", &event.to_string()).await,
            1
        );
        wait_for_jobs(&harness.sessions).await;
        let session = harness
            .sessions
            .get(&format!(
                "user:{user}:forgejo:shylock/forge-bot:issue:{number}"
            ))
            .unwrap();
        let prompt = session.runs.last().unwrap().summary.as_ref().unwrap();
        snapshot_prompt(&format!("orchestration_{user}_{id}"), &dir, prompt);
        if id == 79 {
            let parent = harness
                .sessions
                .get("user:lead-bot:forgejo:shylock/forge-bot:issue:1")
                .unwrap();
            assert_eq!(parent.runs.len(), 1);
        }
    }
}

fn thread_comment(mut event: Value, id: u64, author: &str, body: &str) -> Value {
    let url = event["issue"]["html_url"].as_str().unwrap();
    event["comment"] = json!({"id":id, "user":{"login":author}, "body":body,
        "html_url":format!("{url}#issuecomment-{id}")});
    event["sender"]["login"] = json!(author);
    event
}

async fn assert_idle(h: &Harness) {
    // Finalizing a child can enqueue its parent after removing the child job.
    // Check all three signals together on every poll.
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let capacity = h.dispatcher.capacity();
            if capacity.busy == 0
                && capacity.queued == 0
                && h.sessions.pending_jobs().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pending jobs, workers and queue did not drain");
    let capacity = h.dispatcher.capacity();
    assert_eq!(
        (capacity.workers, capacity.free(), capacity.queued),
        (1, 1, 0)
    );
}

#[test]
fn held_webhook_resumes_once_after_restart_without_a_new_event() {
    check_webhook_restart(None, ParentUpdate::None);
}

#[test]
fn standalone_legacy_recheck_resumes_once_after_restart() {
    check_webhook_restart(Some(UserRole::Orchestrator), ParentUpdate::None);
}

#[test]
fn parent_update_supersedes_legacy_recheck_on_restart() {
    check_webhook_restart(Some(UserRole::Orchestrator), ParentUpdate::BeforeRestart);
}

#[test]
fn role_change_discards_legacy_recheck_on_restart() {
    check_webhook_restart(Some(UserRole::Planner), ParentUpdate::None);
}

#[test]
fn parent_update_during_recovered_hold_supersedes_legacy_recheck() {
    check_webhook_restart(Some(UserRole::Orchestrator), ParentUpdate::DuringHold);
}

#[test]
fn parent_update_supersedes_legacy_recheck_even_while_ack_is_pending() {
    check_webhook_restart(Some(UserRole::Orchestrator), ParentUpdate::SlowAck);
}

#[derive(Clone, Copy, PartialEq)]
enum ParentUpdate {
    None,
    BeforeRestart,
    DuringHold,
    SlowAck,
}

#[derive(Default)]
struct DelayedAck {
    hold_update: Option<i64>,
    first_update: std::sync::OnceLock<()>,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl forge_bot::forge_api::ForgeApi for DelayedAck {
    async fn post_comment(&self, _: &url::Url, _: &str) -> forge_bot::error::Result<()> {
        Ok(())
    }

    async fn reply_tracked(
        &self,
        message: &forge_bot::forge::ForgeMessage,
        _: &str,
    ) -> forge_bot::error::Result<Option<String>> {
        if let Some(id) = self.hold_update {
            return Ok((message.comment_id == Some(id)).then(|| id.to_string()));
        }
        self.started.notify_one();
        self.release.notified().await;
        Ok(None)
    }

    async fn update_reply(
        &self,
        _: &forge_bot::forge::ForgeMessage,
        _: &str,
        _: &str,
    ) -> forge_bot::error::Result<()> {
        if self.first_update.set(()).is_ok() {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

fn check_webhook_restart(recovered_role: Option<UserRole>, parent_update: ParentUpdate) {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let legacy = recovered_role.is_some();
    let dir = tempfile::tempdir().unwrap();
    let (sampled, mut samples) = tokio::sync::mpsc::unbounded_channel();
    let ack = Arc::new(DelayedAck::default());
    let start = |recovering: bool| {
        let sampled = sampled.clone();
        let first = std::sync::atomic::AtomicBool::new(true);
        harness_with_sampler(
            dir.path(),
            |config| {
                config.reply.ack = recovering && parent_update == ParentUpdate::SlowAck;
                if let Some(role) = recovered_role {
                    let mut lead = config.users["default"].clone();
                    lead.role = if recovering {
                        role
                    } else {
                        UserRole::Orchestrator
                    };
                    lead.host_user = "planner".into();
                    config.users.insert("lead-bot".into(), lead);
                }
            },
            ack.clone(),
            move || {
                let busy = !recovering || first.swap(false, std::sync::atomic::Ordering::SeqCst);
                sampled.send(busy).unwrap();
                forge_bot::load::Readings {
                    memory_available: Some(if busy { 5. } else { 75. }),
                    ..Default::default()
                }
            },
        )
    };

    let payload = if legacy {
        PAYLOAD.replace("@shylock-bot", "@lead-bot")
    } else {
        PAYLOAD.to_owned()
    };
    let update = payload
        .replace("\"id\": 77", "\"id\": 78")
        .replace("please do the thing", "stop dispatching");
    let job = runtime().block_on(async {
        let h = start(false);
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        assert_eq!(samples.recv().await, Some(true));
        assert_eq!(h.dispatcher.capacity().busy, 0);
        assert!(h.sessions.list().is_empty());
        let job = h.sessions.pending_jobs().unwrap().pop().unwrap();
        if parent_update == ParentUpdate::BeforeRestart {
            assert_eq!(accepted(&h.app, "issue_comment", &update).await, 1);
        }
        job
    });
    if legacy {
        // Older pending rechecks had a fresh run ID under the previous ID.
        let mut raw = serde_json::to_value(&job).unwrap();
        raw["load_recheck"] = json!({"checkpoint":job.id});
        raw["id"] = json!(uuid::Uuid::new_v4());
        raw["mention"]["message"] = json!("Resume after a host load hold.");
        database(dir.path())
            .execute(
                "UPDATE jobs SET id=?1,payload=?2 WHERE id=?3",
                rusqlite::params![
                    raw["id"].as_str().unwrap(),
                    raw.to_string(),
                    job.id.to_string()
                ],
            )
            .unwrap();
    }
    runtime().block_on(async {
        let h = start(true);
        if recovered_role == Some(UserRole::Planner) {
            assert_eq!(h.dispatcher.capacity().queued, 0);
            assert!(h.sessions.list().is_empty());
            return;
        }
        assert_eq!(h.dispatcher.capacity().queued, 1);
        assert_eq!(samples.recv().await, Some(true));
        assert!(h.sessions.list().is_empty());
        let mut in_flight = None;
        if matches!(
            parent_update,
            ParentUpdate::DuringHold | ParentUpdate::SlowAck
        ) {
            let app = h.app.clone();
            let submit =
                tokio::spawn(async move { accepted(&app, "issue_comment", &update).await });
            if parent_update == ParentUpdate::SlowAck {
                tokio::time::timeout(Duration::from_secs(5), ack.started.notified())
                    .await
                    .expect("parent update should reach acknowledgement");
                in_flight = Some(submit);
            } else {
                assert_eq!(submit.await.unwrap(), 1);
            }
            assert_eq!(h.dispatcher.capacity().queued, 1);
            let pending = h.sessions.pending_jobs().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].mention.message, "stop dispatching");
        }
        tokio::time::pause();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(60), samples.recv())
                .await
                .unwrap(),
            Some(false)
        );
        tokio::time::resume();
        if let Some(submit) = in_flight {
            ack.release.notify_one();
            assert_eq!(submit.await.unwrap(), 1);
        }
        wait_for_jobs(&h.sessions).await;
        let session = h.sessions.get(&job.session_key()).unwrap();
        assert_eq!(session.runs.len(), 1);
        let expected = if parent_update != ParentUpdate::None {
            "stop dispatching"
        } else if legacy {
            "Resume after a host load hold."
        } else {
            "please do the thing"
        };
        assert_eq!(session.runs[0].message.as_deref(), Some(expected));
        assert_eq!(h.dispatcher.capacity().queued, 0);
    });
    assert!(
        SessionStore::open(dir.path())
            .unwrap()
            .pending_jobs()
            .unwrap()
            .is_empty()
    );
    runtime().block_on(async {
        let h = start(true);
        assert_eq!(h.dispatcher.capacity().queued, 0);
        assert!(h.sessions.pending_jobs().unwrap().is_empty());
    });
}

#[tokio::test]
async fn explicit_users_route_by_login() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.users.clear();
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["shylock".into()];
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        let user = |role, host: &str, agent: Option<&str>| UserConfig {
            role,
            host_user: host.into(),
            agent: agent.map(str::to_owned),
            agent_model: None,
            token: None,
        };
        config.users.insert(
            "shylock-bot".into(),
            user(UserRole::Default, "agent", Some("custom")),
        );
        config.users.insert(
            "shylock-reviewer".into(),
            user(UserRole::Reviewer, "reviewer", None),
        );
    });

    // Each delivery needs its own comment id or dedupe drops it.
    let payload = |id: i64, body: &str| {
        PAYLOAD
            .replace("\"id\": 77", &format!("\"id\": {id}"))
            .replace("@shylock-bot --agent=custom please do the thing", body)
    };

    // A reviewer mention is accepted and runs the registry default adapter.
    assert_eq!(
        accepted(
            &harness.app,
            "issue_comment",
            &payload(101, "@shylock-reviewer please review")
        )
        .await,
        1
    );

    // The default user is addressed by the configured bot username.
    assert_eq!(
        accepted(
            &harness.app,
            "issue_comment",
            &payload(102, "@shylock-bot --agent=custom do it")
        )
        .await,
        1
    );

    // A comment addressing two users is rejected before acknowledgement.
    assert_eq!(
        accepted(
            &harness.app,
            "issue_comment",
            &payload(103, "@shylock-bot and @shylock-reviewer")
        )
        .await,
        0
    );

    // Configured peers can invoke each other even with a human-only allow-list.
    let peer = payload(105, "@shylock-reviewer review the updated PR")
        .replace("\"login\": \"shylock\"", "\"login\": \"shylock-bot\"");
    assert_eq!(accepted(&harness.app, "issue_comment", &peer).await, 1);
    let reply = payload(106, "@shylock-bot fix these findings")
        .replace("\"login\": \"shylock\"", "\"login\": \"shylock-reviewer\"");
    assert_eq!(accepted(&harness.app, "issue_comment", &reply).await, 1);
    let self_mention = payload(107, "@shylock-reviewer review again")
        .replace("\"login\": \"shylock\"", "\"login\": \"shylock-reviewer\"");
    assert_eq!(
        accepted(&harness.app, "issue_comment", &self_mention).await,
        0
    );

    // A mention of an unconfigured login does nothing.
    assert_eq!(
        accepted(
            &harness.app,
            "issue_comment",
            &payload(104, "@someone-else hi")
        )
        .await,
        0
    );
    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let submitter = harness
        .sessions
        .get("user:shylock-bot:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    snapshot_prompt(
        "explicit_submitter",
        &dir,
        submitter.runs[0].summary.as_deref().unwrap(),
    );
    let reviewer = harness
        .sessions
        .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(reviewer.runs.len(), 2);
    for (i, run) in reviewer.runs.iter().enumerate() {
        snapshot_prompt(
            &format!("explicit_reviewer_{i}"),
            &dir,
            run.summary.as_deref().unwrap(),
        );
    }
}

/// A harness with two configured agent users so mention routing can be
/// exercised against ambiguous and quoted comments.
fn two_user_routing_harness(dir: &std::path::Path) -> Harness {
    harness_with(dir, |config| {
        config.users.clear();
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["shylock".into()];
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        let user = |role, host: &str| UserConfig {
            role,
            host_user: host.into(),
            agent: None,
            agent_model: None,
            token: None,
        };
        config
            .users
            .insert("shylock-bot".into(), user(UserRole::Default, "agent"));
        config.users.insert(
            "shylock-reviewer".into(),
            user(UserRole::Reviewer, "reviewer"),
        );
    })
}

#[tokio::test]
async fn quoted_agent_mention_does_not_block_routing() {
    let dir = tempfile::tempdir().unwrap();
    let harness = two_user_routing_harness(dir.path());

    // Regression for issue #196: the quoted `@shylock-bot` in the report must
    // not make the comment look like it addresses two configured users.
    let payload = PAYLOAD.replace("\"id\": 77", "\"id\": 208").replace(
        "@shylock-bot --agent=custom please do the thing",
        "@shylock-reviewer please review `b8affa0`; the dry run renders `@shylock-bot` too",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);

    wait_for_jobs(&harness.sessions).await;
    let reviewer = harness
        .sessions
        .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
        .expect("reviewer session should exist");
    assert_eq!(reviewer.runs.len(), 1);
}

/// A comment whose inline backtick runs have unequal lengths is not a code
/// span, so both mentions are addressed and the ambiguous comment is rejected.
#[tokio::test]
async fn unequal_inline_backtick_runs_keep_both_mentions() {
    let dir = tempfile::tempdir().unwrap();
    let harness = two_user_routing_harness(dir.path());

    let payload = PAYLOAD.replace("\"id\": 77", "\"id\": 209").replace(
        "@shylock-bot --agent=custom please do the thing",
        "@shylock-reviewer review `literal @shylock-bot please``now",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
}

/// A code span may cross a line break inside a paragraph, so the quoted
/// `@shylock-bot` must not be routed even though it is on its own line.
#[tokio::test]
async fn inline_code_span_crossing_a_line_hides_the_mention() {
    let dir = tempfile::tempdir().unwrap();
    let harness = two_user_routing_harness(dir.path());

    let payload = PAYLOAD.replace("\"id\": 77", "\"id\": 210").replace(
        "@shylock-bot --agent=custom please do the thing",
        "@shylock-reviewer review `quoted\\n@shylock-bot`",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);

    wait_for_jobs(&harness.sessions).await;
    let reviewer = harness
        .sessions
        .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
        .expect("reviewer session should exist");
    assert_eq!(reviewer.runs.len(), 1);
}

/// A fenced block only closes on a run of the same length as its opener, and
/// only when nothing but whitespace follows it.
#[tokio::test]
async fn fence_closer_must_match_the_opening_run() {
    for (id, body) in [
        (
            211,
            "@shylock-reviewer review\\n````\\n```\\n@shylock-bot\\n````",
        ),
        (
            212,
            "@shylock-reviewer review\\n```\\n```example\\n@shylock-bot\\n```",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let harness = two_user_routing_harness(dir.path());
        let payload = PAYLOAD
            .replace("\"id\": 77", &format!("\"id\": {id}"))
            .replace("@shylock-bot --agent=custom please do the thing", body);
        assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);

        wait_for_jobs(&harness.sessions).await;
        let reviewer = harness
            .sessions
            .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
            .expect("reviewer session should exist");
        assert_eq!(reviewer.runs.len(), 1);
    }
}

/// A command after quoted text cannot start a task, even outside a code block.
#[tokio::test]
async fn later_paragraphs_cannot_launch_an_agent() {
    for (id, body) in [
        (213, r"```@shylock-bot```\n@shylock-reviewer review"),
        (214, r"    ```\n@shylock-reviewer review"),
        (
            215,
            r"Research complete.\n\n@shylock-reviewer --agent=custom review",
        ),
        (216, "Ask @shylock-reviewer to review"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let harness = two_user_routing_harness(dir.path());
        let payload = PAYLOAD
            .replace("\"id\": 77", &format!("\"id\": {id}"))
            .replace("@shylock-bot --agent=custom please do the thing", body);
        assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
    }
}

/// Escaped backticks do not delimit code, so both configured users are
/// addressed and the ambiguous comment is rejected.
#[tokio::test]
async fn escaped_backticks_keep_both_mentions_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let harness = two_user_routing_harness(dir.path());

    let payload = PAYLOAD.replace("\"id\": 77", "\"id\": 215").replace(
        "@shylock-bot --agent=custom please do the thing",
        r"@shylock-reviewer review \\`literal @shylock-bot please\\`",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
}

/// A thematic break interrupts the paragraph, so the backticks do not pair and
/// both mentions remain addressed, rejecting the ambiguous comment.
#[tokio::test]
async fn block_interrupt_stops_inline_span_routing() {
    let dir = tempfile::tempdir().unwrap();
    let harness = two_user_routing_harness(dir.path());

    let payload = PAYLOAD.replace("\"id\": 77", "\"id\": 216").replace(
        "@shylock-bot --agent=custom please do the thing",
        r"@shylock-reviewer review `quoted\n***\n@shylock-bot please`",
    );
    assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
}

#[tokio::test]
async fn unqualified_mention_uses_first_agent_in_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent.args = Some(vec![
            "-c".into(),
            r#"grep -q 'please do the thing' && echo 'please do the thing'"#.into(),
        ]);
    });
    let payload = PAYLOAD.replace("@shylock-bot --agent=custom", "@shylock-bot");

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:1")
        .expect("session should exist");
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].agent, "custom");
    assert_eq!(session.runs[0].success, Some(true));
}

const REVIEW_PAYLOAD: &str = r#"{
    "action": "reviewed",
    "number": 16,
    "pull_request": {
        "number": 16,
        "title": "feat: something",
        "body": "This closes #5.",
        "html_url": "http://forge.local:3000/shylock/forge-bot/pulls/16"
    },
    "review": {"id": 103, "type": "pull_request_review_comment", "content": "@shylock-bot --agent=custom review this please"},
    "repository": {"full_name": "shylock/forge-bot"},
    "sender": {"login": "shylock"}
}"#;

// A rejecting review is delivered under `pull_request_rejected` with
// `review.type = pull_request_review_rejected`. It is a distinct event from a
// plain review comment, so it must be handled explicitly.
const REJECTED_REVIEW_PAYLOAD: &str = r#"{
    "action": "reviewed",
    "number": 17,
    "pull_request": {
        "number": 17,
        "title": "feat: something else",
        "body": "This closes #6.",
        "html_url": "http://forge.local:3000/shylock/forge-bot/pulls/17"
    },
    "review": {"id": 104, "type": "pull_request_review_rejected", "content": "@shylock-bot --agent=custom fix the review finding"},
    "repository": {"full_name": "shylock/forge-bot"},
    "sender": {"login": "shylock"}
}"#;

#[tokio::test]
async fn handles_pull_request_review_events() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("pull_request_comment", REVIEW_PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:5")
        .expect("review session should exist");
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].success, Some(true));
    snapshot_prompt(
        "review_event",
        &dir,
        session.runs[0].summary.as_deref().unwrap(),
    );
}

#[tokio::test]
async fn full_inline_comment_collection_is_fetched_once_and_dispatched() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let comments: Vec<_> = (1..=50).map(|id| json!({
        "id":id, "user":{"login":"shylock"}, "path":"README.md", "position":id,
        "pull_request_review_id":103,
        "body":if id == 50 { "@shylock-bot --agent=custom check the last line" } else { "no action" }
    })).collect();
    let mock = Router::new().route(
        "/api/v1/repos/shylock/forge-bot/pulls/16/reviews/103/comments",
        get(move || async move {
            if count.fetch_add(1, Ordering::SeqCst) != 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            Ok(Json(comments))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        let forge = config.forges.forgejo.as_mut().unwrap();
        forge.base_url = base;
        forge.token = Some("test-token".into());
    });
    assert_eq!(
        accepted(&harness.app, "pull_request_comment", REVIEW_PAYLOAD).await,
        2
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    wait_for_jobs(&harness.sessions).await;
    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:5")
        .unwrap();
    assert_eq!(session.runs.len(), 2);
    for (i, run) in session.runs.iter().enumerate() {
        assert_eq!(run.success, Some(true));
        snapshot_prompt(
            &format!("inline_collection_{i}"),
            &dir,
            run.summary.as_deref().unwrap(),
        );
    }
    server.abort();
}

#[tokio::test]
async fn handles_rejected_review_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(signed_request(
            "pull_request_rejected",
            REJECTED_REVIEW_PAYLOAD,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:6")
        .expect("rejected-review session should exist");
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].success, Some(true));
    snapshot_prompt(
        "rejected_review",
        &dir,
        session.runs[0].summary.as_deref().unwrap(),
    );
}

#[tokio::test]
async fn rejected_review_peer_handoff_works_with_polling_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.poller.enabled = false;
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["shylock".into()];
        config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
        config.users.insert(
            "shylock-reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: None,
                agent_model: None,
                token: None,
            },
        );
    });
    let payload = REJECTED_REVIEW_PAYLOAD.replace(
        "\"sender\": {\"login\": \"shylock\"}",
        "\"sender\": {\"login\": \"shylock-reviewer\"}",
    );
    assert_eq!(
        accepted(&harness.app, "pull_request_rejected", &payload).await,
        1
    );
    for _ in 0..200 {
        if harness
            .sessions
            .get("user:default:forgejo:shylock/forge-bot:issue:6")
            .is_some_and(|s| s.runs.len() == 1 && s.runs[0].success == Some(true))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:6")
        .unwrap();
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].success, Some(true));
    snapshot_prompt(
        "rejected_review_peer",
        &dir,
        session.runs[0].summary.as_deref().unwrap(),
    );
    assert_eq!(
        accepted(&harness.app, "pull_request_rejected", &payload).await,
        0
    );
}

#[tokio::test]
async fn rejects_bad_signature() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let request = Request::builder()
        .method("POST")
        .uri("/webhooks/forgejo")
        .header("x-forgejo-event", "issue_comment")
        .header("x-forgejo-signature", "deadbeef")
        .body(Body::from(PAYLOAD.to_owned()))
        .unwrap();

    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ignores_comment_without_mention() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let payload = PAYLOAD.replace(
        "@shylock-bot --agent=custom please do the thing",
        "just a normal comment",
    );
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    // Nothing should have been queued.
    assert!(harness.sessions.pending_jobs().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_forge_returns_404() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let request = Request::builder()
        .method("POST")
        .uri("/webhooks/bitbucket")
        .body(Body::from("{}"))
        .unwrap();
    let response = harness.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn root_lists_forges_and_healthz_is_ok() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        for (id, role) in [("reviewer", UserRole::Reviewer), ("alice", UserRole::Human)] {
            config.users.insert(
                id.into(),
                UserConfig {
                    role,
                    host_user: id.into(),
                    agent: None,
                    agent_model: None,
                    token: None,
                },
            );
        }
    });

    let root = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(root.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("forge-bot"));
    assert!(text.contains("forgejo"));
    assert!(text.contains("custom"));

    let summary: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        summary["mentions"],
        serde_json::json!(["@shylock-bot", "@reviewer"])
    );
    assert_eq!(
        summary["effort_levels"],
        serde_json::json!(forge_bot::agent::EFFORT_LEVELS)
    );

    let health = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
}

#[tokio::test]
async fn role_page_shows_comment_prompts_for_each_agent_role() {
    let dir = tempfile::tempdir().unwrap();
    let app = harness(dir.path()).app;
    let response = app
        .clone()
        .oneshot(Request::get("/role").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains(r#"href="/role" aria-current="page">Role</a>"#));
    let (_, roles) = html.split_once("<h2>Default</h2>").unwrap();
    let (default, rest) = roles.split_once("<h2>Reviewer</h2>").unwrap();
    let (reviewer, rest) = rest.split_once("<h2>Planner</h2>").unwrap();
    let (planner, rest) = rest.split_once("<h2>Orchestrator</h2>").unwrap();
    let (orchestrator, rest) = rest.split_once("<h2>Navigator</h2>").unwrap();
    let (navigator, human) = rest.split_once("<h2>Human</h2>").unwrap();
    assert!(human.contains("no prompt template"));
    assert!(!human.contains("<pre>"));

    let response = app
        .oneshot(Request::get("/role.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let data: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
    let roles = data["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 6);
    for (role, (name, section)) in roles.iter().zip([
        ("Default", default),
        ("Reviewer", reviewer),
        ("Planner", planner),
        ("Orchestrator", orchestrator),
        ("Navigator", navigator),
        ("Human", human),
    ]) {
        assert_eq!(role["name"], name);
        assert!(section.contains(role["description"].as_str().unwrap()));
        if name != "Human" {
            assert_eq!(section.matches("<pre>").count(), 2);
            let initial = role["prompt"].as_str().unwrap();
            let follow_up = role["follow_up"].as_str().unwrap();
            insta::assert_snapshot!(
                format!("role_{name}"),
                format!("{initial}\n--- Follow-up ---\n{follow_up}")
            );
        }
        for key in ["prompt", "follow_up"] {
            if name == "Human" {
                assert!(role.get(key).is_none());
            } else {
                let prompt = role[key].as_str().unwrap();
                assert!(section.contains(&format!(
                    "<pre>{}</pre>",
                    forge_bot::session::status::escape_html(prompt)
                )));
            }
        }
    }
}

#[tokio::test]
async fn browser_index_links_user_pages_only() {
    let dir = tempfile::tempdir().unwrap();
    // A configured, existing CA must not add a certificate link to the index.
    let cert = dir.path().join("ca.crt");
    std::fs::write(&cert, "test CA certificate").unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.notifications.ca_cert_path = Some(cert);
    });

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/")
                .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let html = body_text(response).await;
    for path in [
        "/status",
        "/statistics",
        "/role",
        "/admin",
        "/notifications",
        "/healthz",
    ] {
        assert!(
            html.contains(&format!("href=\"{path}\"")),
            "missing {path}: {html}"
        );
    }
    for path in [
        "/status.json",
        "/notifications/diagnostics",
        "/notifications.json",
        "/notifications/ca.crt",
    ] {
        assert!(!html.contains(path), "unexpected {path}: {html}");
    }
    assert!(html.contains("forgejo"), "{html}");
    assert!(html.contains("custom"), "{html}");
    assert!(html.contains(&format!(
        "<dt>Commit</dt><dd><code>{}</code></dd>",
        env!("FORGE_BOT_COMMIT")
    )));

    // Clients that do not ask for HTML keep the JSON summary.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/")
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(json["status"], "/status");
}

#[tokio::test]
async fn root_negotiates_representation_and_varies_on_accept() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    // (Accept header, expect HTML)
    let cases = [
        (Some("application/json, text/html;q=0"), false),
        (Some("text/html-not-really"), false),
        (Some("TEXT/HTML"), true),
        (Some("text/html;q=0.5, application/json"), true),
        (Some("*/*"), false),
        (None, false),
    ];
    for (accept, expect_html) in cases {
        let mut request = Request::builder().method("GET").uri("/");
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = harness
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{accept:?}");
        assert_eq!(
            response.headers().get("vary").and_then(|v| v.to_str().ok()),
            Some("Accept"),
            "{accept:?}"
        );
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let text = body_text(response).await;
        if expect_html {
            assert!(
                content_type.starts_with("text/html"),
                "{accept:?}: {content_type}"
            );
            assert!(text.contains("href=\"/status\""), "{accept:?}");
        } else {
            assert!(
                content_type.starts_with("application/json"),
                "{accept:?}: {content_type}"
            );
            let json: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["status"], "/status", "{accept:?}");
        }
    }
}

#[tokio::test]
async fn duplicate_deliveries_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    for _ in 0..2 {
        let response = harness
            .app
            .clone()
            .oneshot(signed_request("issue_comment", PAYLOAD))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:1")
        .expect("session should exist");
    assert_eq!(session.runs.len(), 1, "the duplicate must be dropped");
}

#[tokio::test]
async fn idle_monitor_posts_without_polling_then_poll_and_webhook_share_one_delivery() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(
        dir.path(),
        |config| {
            config.session.recover = false;
            config.session.idle_timeout_secs = 2;
            config.session.idle_mention_limit = 1;
            config.poller.interval_secs = 15;
            config.forges.forgejo.as_mut().unwrap().base_url = base.clone();
            config.users.get_mut("default").unwrap().token = Some("worker-token".into());
            add_reviewer(config);
        },
        workflow_api(&base),
    );
    let event = thread_comment(
        work_event(2),
        77,
        "shylock",
        "@shylock-bot --agent=custom implement",
    );
    db.0.lock().unwrap()["comments"]["2"] = json!([event["comment"]]);
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    assert_idle(&h).await;
    // Age just the delivery receipt. The monitor runs with no poller installed.
    database(dir.path())
        .execute("UPDATE idle_receipts SET activity=0", [])
        .unwrap();
    db.wait_for_comments("2", 2).await;
    // Simulate the first poll arriving after the final warning. Neither
    // confirmation nor the warning should consume the outstanding delivery.
    tokio::time::timeout(std::time::Duration::from_secs(7), async {
        let conn = database(dir.path());
        while !conn
            .query_row("SELECT alerted FROM idle_receipts", [], |r| {
                r.get::<_, bool>(0)
            })
            .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let published = db.0.lock().unwrap()["comments"]["2"][1].clone();
    let body = published["body"].as_str().unwrap();
    assert!(body.starts_with("@shylock-bot Please continue"));
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
    let event = thread_comment(work_event(2), 78, "review-bot", body);
    let mut comment = event["comment"].clone();
    comment["issue_url"] = event["issue"]["html_url"].clone();
    comment["created_at"] = json!(chrono::Utc::now().to_rfc3339());
    db.0.lock().unwrap()["polled"] = json!([comment]);
    // A 503 after admission must retry the same durable job. The webhook
    // replay cannot create a second run or rescue a lost first one.
    db.0.lock().unwrap()["fail_issue_once"] = json!("2");
    workflow_poller(&h, dir.path(), &base).tick().await.unwrap();
    assert_idle(&h).await;
    assert!(db.0.lock().unwrap()["fail_issue_once"].is_null());
    assert_eq!(h.sessions.list()[0].runs.len(), 2);
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        0
    );
    assert_idle(&h).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 2);
    server.abort();
}

#[tokio::test]
async fn webhook_and_poller_accept_one_job_for_the_same_comment() {
    for (poll_first, navigator, peer) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
        (true, false, true),
    ] {
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let payload = if navigator {
            nav_payload("--max_round=1").replace("--model=chosen", "")
        } else if peer {
            thread_comment(work_event(1), 77, "plan-bot", "@shylock-bot implement").to_string()
        } else {
            PAYLOAD.into()
        };
        let dir = tempfile::tempdir().unwrap();
        let mut comment = serde_json::from_str::<Value>(&payload).unwrap()["comment"].clone();
        comment["issue_url"] = json!("http://forge.local/shylock/forge-bot/issues/1");
        comment["created_at"] = json!(chrono::Utc::now().to_rfc3339());
        let mock = Router::new().route(
            "/api/v1/repos/shylock/forge-bot/issues/comments",
            get(move || async move { Json(json!([comment])) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let mut poll_config = None;
        let harness = harness_with_api(
            dir.path(),
            |config| {
                if peer {
                    add_planner(config, "plan-bot");
                }
                if navigator {
                    let mut nav = config.users["default"].clone();
                    nav.role = UserRole::Navigator;
                    nav.token = Some("nav-token".into());
                    config.users.insert("nav".into(), nav);
                }
                config.forges.forgejo.as_mut().unwrap().base_url = base;
                config.poller.repositories = vec!["shylock/forge-bot".into()];
                poll_config = Some(Arc::new(config.clone()));
            },
            api.clone(),
        );
        let poll_config = poll_config.unwrap();
        let poller =
            forge_bot::poller::Poller::new(poll_config.clone(), harness.dispatcher.clone())
                .unwrap();
        if poll_first {
            poller.tick().await.unwrap();
            assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
        } else {
            assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);
            poller.tick().await.unwrap();
        }
        assert_idle(&harness).await;
        drop(poller);
        drop(harness);
        // A fresh polling cursor sees the same comment again after restart.
        database(dir.path())
            .execute("DELETE FROM poller_cursors", [])
            .unwrap();
        let harness =
            harness_with_api(dir.path(), |cfg| *cfg = (*poll_config).clone(), api.clone());
        let poller =
            forge_bot::poller::Poller::new(poll_config, harness.dispatcher.clone()).unwrap();
        poller.tick().await.unwrap();
        assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
        wait_for_jobs(&harness.sessions).await;
        let sessions = harness.sessions.list();
        assert_eq!(sessions.len(), 1);
        assert!(sessions.iter().all(|s| s.runs.len() == 1));
        // The echo fixture halts Navigator at the first malformed report.
        assert_eq!(api.issues().len(), usize::from(navigator));
        server.abort();
    }
}

#[tokio::test]
async fn identical_reviews_run_once_per_review_across_ingesters() {
    for poll_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut payload: Value = serde_json::from_str(REVIEW_PAYLOAD).unwrap();
        payload["review"].as_object_mut().unwrap().remove("id");
        let pull = payload["pull_request"].clone();
        let mut reviews = Vec::new();
        let mut hooks = Vec::new();
        let now = chrono::Utc::now();
        for (id, age) in [(1111, 3), (1112, 2)] {
            let submitted = (now - chrono::Duration::seconds(age)).to_rfc3339();
            reviews.push(json!({"id":id, "state":"COMMENT", "body":payload["review"]["content"],
                "user":payload["sender"], "submitted_at":submitted, "comments_count":0,
                "html_url":format!("{}#issuecomment-{}", pull["html_url"].as_str().unwrap(), id + 9000)}));
            payload["pull_request"]["updated_at"] = json!(submitted);
            hooks.push(payload.to_string());
        }
        let empty = || async { Json(json!([])) };
        let mock = Router::new()
            .route(
                "/api/v1/repos/shylock/forge-bot/issues/comments",
                get(empty),
            )
            .route(
                "/api/v1/repos/shylock/forge-bot/issues",
                get(move || async move { Json(json!([pull])) }),
            )
            .route(
                "/api/v1/repos/shylock/forge-bot/pulls/16/reviews",
                get(move |headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers["authorization"], "token private-review-reader");
                    Json(reviews)
                }),
            )
            .route(
                "/api/v1/repos/shylock/forge-bot/pulls/16/reviews/{id}/comments",
                get(empty),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let mut poll_config = None;
        let harness = harness_with(dir.path(), |config| {
            config.forges.forgejo.as_mut().unwrap().base_url = base;
            config.users.get_mut("default").unwrap().token = Some("private-review-reader".into());
            config.poller.repositories = vec!["shylock/forge-bot".into()];
            poll_config = Some(Arc::new(config.clone()));
        });
        let poller =
            forge_bot::poller::Poller::new(poll_config.unwrap(), harness.dispatcher.clone())
                .unwrap();
        if poll_first {
            poller.tick().await.unwrap();
        }
        for hook in hooks.iter().rev() {
            assert_eq!(
                accepted(&harness.app, "pull_request_comment", hook).await,
                usize::from(!poll_first)
            );
        }
        poller.tick().await.unwrap();
        for (id, hook) in [1111, 1112].into_iter().zip(&hooks) {
            assert_eq!(
                accepted(&harness.app, "pull_request_comment", hook).await,
                0
            );
            let mut identified: Value = serde_json::from_str(hook).unwrap();
            identified["review"]["id"] = json!(id);
            assert_eq!(
                accepted(
                    &harness.app,
                    "pull_request_comment",
                    &identified.to_string()
                )
                .await,
                0
            );
        }
        poller.tick().await.unwrap();
        wait_for_jobs(&harness.sessions).await;
        assert_eq!(harness.sessions.list()[0].runs.len(), 2);
        let mut comment: Value = serde_json::from_str(PAYLOAD).unwrap();
        comment["comment"]["id"] = json!(1111);
        assert_eq!(
            accepted(&harness.app, "issue_comment", &comment.to_string()).await,
            1
        );
        wait_for_jobs(&harness.sessions).await;
        server.abort();
    }
}

#[tokio::test]
async fn receipt_read_failure_allows_redelivery_after_repair() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    let db = database(dir.path());
    db.execute_batch("ALTER TABLE auto_triggers RENAME TO unavailable")
        .unwrap();
    let failed = h
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    db.execute_batch("ALTER TABLE unavailable RENAME TO auto_triggers")
        .unwrap();
    assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, 1);
    wait_for_jobs(&h.sessions).await;
    assert_eq!(h.sessions.list()[0].runs.len(), 1);
}

#[tokio::test]
async fn failed_webhook_persistence_allows_concurrent_redelivery() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    block_inserts(dir.path(), "jobs");
    let first = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::INTERNAL_SERVER_ERROR);
    database(dir.path())
        .execute_batch("DROP TRIGGER fail")
        .unwrap();
    let (first, second) = tokio::join!(
        accepted(&harness.app, "issue_comment", PAYLOAD),
        accepted(&harness.app, "issue_comment", PAYLOAD)
    );
    assert_eq!(first + second, 1);
    wait_for_jobs(&harness.sessions).await;
    assert_eq!(harness.sessions.list()[0].runs.len(), 1);
}

#[tokio::test]
async fn malformed_payload_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", "not json"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn unknown_agent_is_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    let payload = PAYLOAD.replace(
        "@shylock-bot --agent=custom",
        "@shylock-bot --agent=missing",
    );

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(harness.sessions.pending_jobs().unwrap().is_empty());
}

#[tokio::test]
async fn unauthorized_trigger_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["someone-else".into()];
    });

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(harness.sessions.pending_jobs().unwrap().is_empty());
}

#[tokio::test]
async fn comment_from_the_bot_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    let payload = PAYLOAD.replace(
        "\"user\": {\"login\": \"shylock\"}",
        "\"user\": {\"login\": \"shylock-bot\"}",
    );

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(harness.sessions.pending_jobs().unwrap().is_empty());
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn status_page_renders_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains("forge-bot — thread status"), "{html}");
    assert!(html.contains("No threads yet."), "{html}");
}

#[tokio::test]
async fn statistics_page_totals_tokens_by_model_agent_user_repository_and_thread() {
    let dir = tempfile::tempdir().unwrap();
    use forge_bot::agent::{AgentOutcome, TokenUsage};

    let sessions = SessionStore::open(dir.path()).unwrap();
    for (user, number, usage) in [
        (None, 1, Some((1_234_567, 1_000_000))),
        (None, 1, None),
        (Some("reviewer"), 2, Some((100, 0))),
    ] {
        let mut job = graph_job("reviewer", "custom", number);
        job.user_id = user.map(str::to_owned);
        job.message.is_pull_request = number == 2;
        job.message.location = format!("http://forge.local:3000/shylock/forge-bot/issues/{number}")
            .parse()
            .unwrap();
        sessions.begin(&job).unwrap();
        let mut outcome = AgentOutcome::success("done", Duration::ZERO);
        if let Some((prompt_tokens, cached_tokens)) = usage {
            outcome.model = Some("model-<x>".into());
            outcome.usage = Some(TokenUsage {
                prompt_tokens,
                cached_tokens,
            });
        }
        sessions
            .finish(&job.session_key(), job.id, &job.agent, &outcome)
            .unwrap();
    }
    drop(sessions);
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/statistics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let html = body_text(response).await;
    assert!(html.contains("forge-bot — token statistics"), "{html}");
    // Model names are escaped, and the per-model total adds both threads.
    assert!(html.contains("model-&lt;x&gt;"), "{html}");
    assert!(html.contains("1,234,667"), "{html}");
    assert!(html.contains("1,000,000"), "{html}");
    assert!(html.contains("81.0%"), "{html}");
    assert!(html.contains("unknown"), "{html}");
    let (_, after_models) = html.split_once("<h2>By model</h2>").unwrap();
    let (_, after_users) = after_models.split_once("<h2>By agent user</h2>").unwrap();
    let (users, _) = after_users.split_once("<h2>By repository</h2>").unwrap();
    assert!(
        users.contains("<td>—</td><td>2</td><td>1</td><td>1,234,567</td>"),
        "{users}"
    );
    assert!(
        users.contains("<td>reviewer</td><td>1</td><td>1</td><td>100</td>"),
        "{users}"
    );
    assert!(
        html.contains("href=\"http://forge.local:3000/shylock/forge-bot/issues/1\""),
        "{html}"
    );
    assert!(html.contains("forgejo:shylock/forge-bot:pr:2"), "{html}");

    let response = harness
        .app
        .oneshot(
            Request::builder()
                .uri("/statistics.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stats: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(stats["models"][0][0], "model-<x>");
    assert_eq!(stats["models"][0][1]["prompt_tokens"], 1_234_667);
    assert_eq!(stats["agent_users"][0][0], Value::Null);
    assert_eq!(stats["agent_users"][0][1]["runs"], 2);
    assert_eq!(stats["agent_users"][1][0], "reviewer");
    assert_eq!(stats["agent_users"][1][1]["prompt_tokens"], 100);
    assert_eq!(stats["repositories"][0]["cached_tokens"], 1_000_000);
    assert_eq!(
        stats["threads"][0]["key"],
        "forgejo:shylock/forge-bot:issue:1"
    );
}

#[tokio::test]
async fn statistics_page_renders_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/statistics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains("No runs recorded yet."), "{html}");
    assert!(html.contains("No agent users yet."), "{html}");
    assert!(html.contains("<dt>Cache hit</dt><dd>—</dd>"), "{html}");
}

async fn status_get(h: &Harness, uri: &str, expected: StatusCode) -> String {
    let response = h
        .app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), expected, "{uri}");
    assert_eq!(response.headers()["cache-control"], "no-store");
    body_text(response).await
}

async fn graph_harness(
    dir: &std::path::Path,
    mock: Router,
) -> (Harness, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = Config::default();
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        token: Some("test".into()),
        ..Default::default()
    });
    let app = Router::new()
        .nest("/api/v1/repos/shylock/forge-bot", mock.clone())
        .nest("/api/v1/repos/Shylock/Forge-Bot", mock);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let h = harness_with_api(
        dir,
        |config| {
            config.session.recover = false;
            config.forges.forgejo.as_mut().unwrap().web_url =
                Some("https://public.test/forge/".into());
        },
        Arc::new(forge_bot::forge_api::HttpForgeApi::new(cfg).unwrap()),
    );
    (h, server)
}

async fn two_issue_graph(dir: &std::path::Path) -> (Harness, tokio::task::JoinHandle<()>) {
    let issue = |number: u64| {
        json!({
            "number": number, "repository": {"full_name": "shylock/forge-bot"}, "state": "open"
        })
    };
    let mock = Router::new()
        .route("/issues/1", get(move || async move { Json(issue(1)) }))
        .route("/issues/2", get(move || async move { Json(issue(2)) }))
        .route(
            "/issues/2/blocks",
            get(move || async move { Json(vec![issue(1)]) }),
        )
        .route(
            "/issues/1/dependencies",
            get(move || async move { Json(vec![issue(2)]) }),
        )
        .fallback(get(|| async { Json(Vec::<Value>::new()) }));
    graph_harness(dir, mock).await
}

fn graph_job(user: &str, agent: &str, number: u64) -> forge_bot::session::Job {
    serde_json::from_value(json!({
        "id": uuid::Uuid::new_v4(), "created_at": chrono::Utc::now(),
        "user_id": user, "agent": agent, "mention": {"message": "work"},
        "message": {
            "forge": "forgejo", "repository": "shylock/forge-bot", "number": number,
            "location": format!("https://forge.test/shylock/forge-bot/issues/{number}"),
            "is_pull_request": false, "event": "issue_comment", "body": "work", "author": "shylock"
        }
    }))
    .unwrap()
}

#[tokio::test]
async fn dependency_graph_matches_cross_repo_reviews_with_mixed_case_issue_links() {
    use forge_bot::forge::{ForgeAdapter, forgejo::ForgejoAdapter};

    let dir = tempfile::tempdir().unwrap();
    let (h, server) = two_issue_graph(dir.path()).await;
    h.sessions.begin(&graph_job("default", "codex", 1)).unwrap();

    let event = review_event(100, 7, "shylock", "@reviewer review")
        .replace("shylock/forge-bot", "another/project")
        .replace("Closes #1", "Closes Shylock/Forge-Bot#2");
    let request = signed_request("issue_comment", &event);
    let mut review = graph_job("reviewer", "pi-rpc", 7);
    review.message = ForgejoAdapter::new(&Default::default())
        .parse(request.headers(), event.as_bytes())
        .unwrap()
        .remove(0);
    let session = h.sessions.begin(&review).unwrap();
    assert_eq!(
        session.key,
        "user:reviewer:forgejo:Shylock/Forge-Bot:issue:2"
    );

    // Open from each end so both the session and the graph need case folding.
    for query in [
        "key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1",
        "key=user%3Areviewer%3Aforgejo%3AShylock%2FForge-Bot%3Aissue%3A2",
    ] {
        let html = status_get(&h, &format!("/status/dependencies?{query}"), StatusCode::OK).await;
        assert!(html.contains(&format!("/status/details?{query}")));
        let (parent, child) = html.split_once("id=\"issue-2\"").unwrap();
        assert!(parent.contains("@shylock-bot (codex)"), "{query}");
        assert!(child.contains("@reviewer (pi-rpc)"), "{query}");
    }
    server.abort();
}

#[tokio::test]
async fn dependency_graph_shows_only_running_agents_on_their_own_issue() {
    use forge_bot::agent::AgentOutcome;

    let dir = tempfile::tempdir().unwrap();
    let (h, server) = two_issue_graph(dir.path()).await;
    let root = graph_job("default", "codex", 1);
    h.sessions.begin(&root).unwrap();
    h.sessions
        .begin(&graph_job("worker&one", "pi<rpc>", 2))
        .unwrap();
    let mut review = graph_job("reviewer", "codex", 7);
    review.message.is_pull_request = true;
    review.message.linked_issue = Some(forge_bot::forge::IssueRef {
        repository: None,
        number: 2,
    });
    h.sessions.begin(&review).unwrap();
    h.sessions
        .save_job(&graph_job("queued", "excluded", 2))
        .unwrap();
    let mut other = graph_job("other", "excluded", 2);
    other.message.repository = "other/repo".into();
    h.sessions.begin(&other).unwrap();
    let mut pr = graph_job("unlinked", "excluded", 2);
    pr.message.is_pull_request = true;
    h.sessions.begin(&pr).unwrap();
    let mut github = graph_job("github", "excluded", 2);
    github.message.forge = forge_bot::location::ForgeKind::GitHub;
    h.sessions.begin(&github).unwrap();

    let uri = "/status/dependencies?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1";
    let html = status_get(&h, uri, StatusCode::OK).await;
    let (parent, child) = html.split_once("id=\"issue-2\"").unwrap();
    assert!(
        parent.contains("Running · @shylock-bot (codex)"),
        "{parent}"
    );
    assert!(child.contains("@worker&amp;one (pi&lt;rpc&gt;)"));
    assert!(child.contains("@reviewer (codex)"));
    assert!(!html.contains("excluded"));
    assert_eq!(html.matches("(codex)").count(), 2);

    h.sessions
        .finish(
            &root.session_key(),
            root.id,
            "codex",
            &AgentOutcome::success("done", Duration::ZERO),
        )
        .unwrap();
    let html = status_get(&h, uri, StatusCode::OK).await;
    assert!(!html.contains("@shylock-bot"));
    assert_eq!(html.matches("Running ·").count(), 1);
    server.abort();
}

#[tokio::test]
async fn dependency_graph_walks_both_directions_from_a_linked_pr_only_on_demand() {
    use axum::extract::{Path, Query};
    type Params = Query<std::collections::HashMap<String, usize>>;
    let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = reads.clone();
    let issue = |number: u64| {
        json!({
            "number": number, "repository": {"full_name": "shylock/forge-bot"},
            "title": format!("Task <{number}> & \"title\""),
            "state": if number == 4 { "closed" } else { "open" },
        })
    };
    let mock = Router::new().route(
        "/issues/{n}",
        get(move |Path(n): Path<u64>| {
            calls.lock().unwrap().push((n, "issue".to_owned(), 0));
            async move { Json(issue(n)) }
        }),
    );
    let calls = reads.clone();
    let mock = mock.route(
        "/issues/{n}/{relation}",
        get(
            move |Path((n, relation)): Path<(u64, String)>, Query(params): Params| {
                let page = params["page"];
                calls.lock().unwrap().push((n, relation.clone(), page));
                async move {
                    let numbers = match (n, relation.as_str()) {
                        (1, "dependencies") | (4, "blocks") => vec![2, 3],
                        (2 | 3, "dependencies") => vec![4],
                        (2 | 3, "blocks") => vec![1],
                        _ => vec![],
                    };
                    let rows = numbers
                        .iter()
                        .skip(page - 1)
                        .take(1)
                        .map(|&n| issue(n))
                        .collect::<Vec<_>>();
                    ([("x-total-count", numbers.len().to_string())], Json(rows))
                }
            },
        ),
    );
    let dir = tempfile::tempdir().unwrap();
    let (h, server) = graph_harness(dir.path(), mock).await;
    let event =
        review_event(100, 7, "shylock", "@shylock-bot run").replace("Closes #1", "Closes #2");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_idle(&h).await;
    reads.lock().unwrap().clear();

    let query = "key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A2";
    let graph = format!("/status/dependencies?{query}");
    let details = format!("/status/details?{query}");
    let list = status_get(&h, "/status", StatusCode::OK).await;
    assert!(list.contains(&details) && !list.contains("/status/dependencies"));
    assert!(
        status_get(&h, &details, StatusCode::OK)
            .await
            .contains(&graph)
    );
    status_get(&h, &format!("/status/details.json?{query}"), StatusCode::OK).await;
    status_get(
        &h,
        &graph.replace("issue%3A2", "issue%3A1"),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(reads.lock().unwrap().is_empty());

    let html = status_get(&h, &graph, StatusCode::OK).await;
    server.abort();
    assert!(html.contains(&details));
    assert!(!html.contains("Incomplete") && !html.contains("refresh"));
    assert_eq!(html.matches("class=\"dependency-node\"").count(), 4);
    assert!(html.contains("id=\"issue-2\" data-depends=\"#4\" aria-current=\"true\""));
    assert!(html.contains("A → B means A depends on B"));
    assert!(html.contains("Depends on #2, #3"));
    assert_eq!(html.matches("Depends on #4").count(), 2);
    assert_eq!(html.matches("state closed").count(), 1);
    assert_eq!(html.matches("state open").count(), 3);
    assert!(html.contains("Task &lt;4&gt; &amp; &quot;title&quot;"));
    for n in 1..=4 {
        assert_eq!(
            html.matches(&format!(
                "https://public.test/forge/shylock/forge-bot/issues/{n}\""
            ))
            .count(),
            1
        );
    }
    let reads = reads.lock().unwrap();
    assert_eq!(reads.len(), 11);
    assert_eq!(reads[0], (2, "issue".into(), 0));
    for n in 1..=4 {
        for relation in ["dependencies", "blocks"] {
            assert!(reads.contains(&(n, relation.into(), 1)));
        }
    }
    assert!(reads.contains(&(1, "dependencies".into(), 2)));
    assert!(reads.contains(&(4, "blocks".into(), 2)));
}

#[tokio::test]
async fn dependency_graph_bounds_page_requests_and_keeps_earlier_pages() {
    use axum::extract::{Path, Query};
    type Params = Query<std::collections::HashMap<String, usize>>;
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let issue = |number| {
        json!({
            "number": number, "repository": {"full_name": "shylock/forge-bot"}, "state": "open",
        })
    };
    let reads = calls.clone();
    let mock = Router::new()
        .route(
            "/issues/{n}",
            get(move |Path(n): Path<u64>| async move { Json(issue(n)) }),
        )
        .route(
            "/issues/{n}/{relation}",
            get(
                move |Path((n, relation)): Path<(u64, String)>, Query(params): Params| {
                    let page = params["page"];
                    reads.lock().unwrap().push((n, relation.clone(), page));
                    async move {
                        let (total, rows) = match (n, relation.as_str()) {
                            // Page one alone exceeds the node cap.
                            (1, "dependencies") => {
                                let start = 2 + (page as u64 - 1) * 50;
                                (500, (start..start + 50).map(issue).collect())
                            }
                            // A short first page, then a failed read.
                            (100, "dependencies") if page == 1 => (3, vec![issue(101), issue(102)]),
                            (100, "dependencies") => return Err(StatusCode::SERVICE_UNAVAILABLE),
                            // No verified nodes. Both directions share the page budget.
                            (200, "dependencies") => (32, vec![json!({"number":page})]),
                            (200, "blocks") => (500, vec![json!({"number":page})]),
                            _ => (0, vec![]),
                        };
                        Ok(([("x-total-count", total.to_string())], Json(rows)))
                    }
                },
            ),
        );
    let dir = tempfile::tempdir().unwrap();
    let (h, server) = graph_harness(dir.path(), mock).await;
    for n in [1, 100, 200] {
        let event = review_event(n, n, "shylock", "@shylock-bot run");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        calls.lock().unwrap().clear();
        let uri = format!(
            "/status/dependencies?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A{n}"
        );
        let html = status_get(&h, &uri, StatusCode::OK).await;
        let calls = calls.lock().unwrap();
        assert!(html.contains("Incomplete graph"));
        match n {
            1 => {
                assert_eq!(calls.as_slice(), &[(1, "dependencies".into(), 1)]);
                assert_eq!(html.matches("class=\"dependency-node\"").count(), 32);
                assert!(html.contains("Depends on #2, #3") && html.contains(", #32</small>"));
            }
            100 => {
                assert_eq!(calls.len(), 7);
                assert_eq!(calls[1], (100, "dependencies".into(), 2));
                assert_eq!(html.matches("class=\"dependency-node\"").count(), 3);
                assert!(html.contains("Depends on #101, #102"));
            }
            _ => {
                assert_eq!(calls.len(), 64);
                assert_eq!(calls[63], (200, "blocks".into(), 32));
                assert_eq!(html.matches("class=\"dependency-node\"").count(), 1);
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn dependency_graph_flags_repeated_and_overlapping_pages() {
    use axum::extract::{Path, Query};
    type Params = Query<std::collections::HashMap<String, usize>>;
    let issue = |number: u64| {
        json!({
            "number": number, "repository": {"full_name": "shylock/forge-bot"}, "state": "open",
        })
    };
    let mock = Router::new()
        .route(
            "/issues/{n}",
            get(move |Path(n): Path<u64>| async move { Json(issue(n)) }),
        )
        .route(
            "/issues/{n}/{relation}",
            get(
                move |Path((n, relation)): Path<(u64, String)>, Query(params): Params| async move {
                    // The raw row count reaches the advertised total on page two.
                    let (total, numbers) = match (n, relation.as_str(), params["page"]) {
                        (10, "dependencies", 1 | 2) => (2, vec![2]),
                        (11, "dependencies", 1) | (12, "blocks", 1) => (4, vec![2, 3]),
                        (11, "dependencies", 2) | (12, "blocks", 2) => (4, vec![3, 4]),
                        _ => (0, vec![]),
                    };
                    let rows = numbers.into_iter().map(issue).collect::<Vec<_>>();
                    ([("x-total-count", total.to_string())], Json(rows))
                },
            ),
        );
    let dir = tempfile::tempdir().unwrap();
    let (h, server) = graph_harness(dir.path(), mock).await;
    for n in [10, 11, 12] {
        let event = review_event(n, n, "shylock", "@shylock-bot run");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
        let uri = format!(
            "/status/dependencies?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A{n}"
        );
        let html = status_get(&h, &uri, StatusCode::OK).await;
        assert!(
            html.contains("Incomplete graph"),
            "missing warning for #{n}"
        );
        match n {
            10 => assert!(html.contains("id=\"issue-10\" data-depends=\"#2\"")),
            11 => assert!(html.contains("id=\"issue-11\" data-depends=\"#2 #3 #4\"")),
            _ => {
                for dependent in 2..=4 {
                    assert!(
                        html.contains(&format!("id=\"issue-{dependent}\" data-depends=\"#12\""))
                    );
                }
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn dependency_graph_distinguishes_isolated_unavailable_and_partial_results() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    use forge_bot::location::ForgeKind;

    let sessions = SessionStore::open(dir.path()).unwrap();
    for (forge, is_pr) in [
        (ForgeKind::Forgejo, false),
        (ForgeKind::Forgejo, true),
        (ForgeKind::GitHub, false),
    ] {
        let mut job = graph_job("default", "custom", 1);
        job.user_id = None;
        job.message.forge = forge;
        job.message.is_pull_request = is_pr;
        sessions.begin(&job).unwrap();
        sessions
            .finish(
                &job.session_key(),
                job.id,
                &job.agent,
                &forge_bot::agent::AgentOutcome::success("done", Duration::ZERO),
            )
            .unwrap();
    }
    drop(sessions);
    let mut cfg = Config::default();
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: base,
        token: Some("test".into()),
        ..Default::default()
    });
    let h = harness_with_api(
        dir.path(),
        |config| config.session.recover = false,
        Arc::new(forge_bot::forge_api::HttpForgeApi::new(cfg).unwrap()),
    );
    let uri = "/status/dependencies?key=forgejo%3Ashylock%2Fforge-bot%3Aissue%3A1";
    let graph = || status_get(&h, uri, StatusCode::OK);
    assert!(
        status_get(&h, &uri.replace("issue", "pr"), StatusCode::OK)
            .await
            .contains("no linked issue")
    );
    assert!(
        status_get(&h, &uri.replace("forgejo", "github"), StatusCode::OK)
            .await
            .contains("does not support")
    );
    db.0.lock().unwrap()["deps"] = json!({"1":[]});
    let html = graph().await;
    assert!(html.contains("no dependencies or dependents"));
    assert!(html.contains("/status/details?key=forgejo%3Ashylock%2Fforge-bot%3Aissue%3A1"));

    db.0.lock().unwrap()["deps"] = json!({"1":[2],"2":[1]});
    let html = graph().await;
    assert_eq!(html.matches("class=\"dependency-node\"").count(), 2);
    assert!(html.contains("Depends on #1") && html.contains("Depends on #2"));
    assert!(!html.contains("Incomplete"));

    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["2"]["repository"]["full_name"] = json!("other/repo");
        s["issues"]["4"] = s["issues"]["3"].clone();
        s["issues"]["4"]["number"] = json!(4);
        s["deps"] = json!({"1":[2,3],"3":[4],"4":[]});
    }
    let html = graph().await;
    assert!(html.contains("Incomplete graph"));
    assert!(!html.contains("id=\"issue-2\""));
    assert!(html.contains("id=\"issue-1\" data-depends=\"#3\""));
    assert!(html.contains("id=\"issue-3\" data-depends=\"#4\""));
    assert!(html.contains("id=\"issue-4\""));
    {
        let mut s = db.0.lock().unwrap();
        s["deps"] = json!({"1":(2..=40).collect::<Vec<_>>()});
        for n in 2..=40 {
            let mut issue = s["issues"]["1"].clone();
            issue["number"] = json!(n);
            s["issues"][n.to_string()] = issue;
            s["deps"][n.to_string()] = json!([]);
        }
    }
    let html = graph().await;
    assert_eq!(html.matches("class=\"dependency-node\"").count(), 32);
    assert!(html.contains("Incomplete graph"));
    db.0.lock().unwrap()["issues"]["1"] = Value::Null;
    assert!(graph().await.contains("Could not load the issue"));
    server.abort();
}

#[tokio::test]
async fn dependency_graph_keeps_verified_issues_at_the_deadline() {
    use forge_bot::error::Result;
    use forge_bot::forge::ForgeMessage;
    use forge_bot::forge_api::{ForgeApi, Issue, Issues};

    struct SlowReader;

    #[async_trait::async_trait]
    impl ForgeApi for SlowReader {
        async fn post_comment(&self, _: &url::Url, _: &str) -> Result<()> {
            panic!("unexpected write");
        }

        async fn issue(&self, _: &ForgeMessage) -> Result<Option<Issue>> {
            Ok(Some(Issue {
                number: 1,
                closed: false,
                closed_at: None,
                assignees: vec![],
                author: String::new(),
                body: String::new(),
                title: Some("Verified issue".into()),
            }))
        }

        async fn graph_page(
            &self,
            _: &ForgeMessage,
            _: Issues,
            _: u64,
            _: usize,
        ) -> Result<forge_bot::forge_api::GraphPage> {
            std::future::pending().await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(
        dir.path(),
        |config| config.session.recover = false,
        Arc::new(SlowReader),
    );
    assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, 1);
    assert_idle(&h).await;
    tokio::time::pause();
    let uri = "/status/dependencies?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1";
    let html = tokio::time::timeout(Duration::from_secs(9), status_get(&h, uri, StatusCode::OK))
        .await
        .unwrap();
    assert!(html.contains("Incomplete graph") && html.contains("Verified issue"));
    assert!(!html.contains("no dependencies or dependents"));
}

#[tokio::test]
async fn details_show_output_while_the_agent_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent.env.insert(
            "PROMPT_FILE".into(),
            dir.path().join("input").display().to_string(),
        );
        agent.args = Some(vec![
            "-c".into(),
            "cat > \"$PROMPT_FILE\"; printf 'live tick\\n'; sleep 1; printf 'finished\\n'".into(),
        ]);
    });
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let key = "user:default:forgejo:shylock/forge-bot:issue:1";
    let mut live = None;
    for _ in 0..100 {
        if let Some(session) = harness.sessions.get(key)
            && let Some(run) = session.runs.last()
            && let Some(output) = harness.sessions.live_output(run.job_id)
            && output.text().contains("live tick")
        {
            live = Some(run.job_id);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let job_id = live.expect("output should be available before the run finishes");
    assert!(
        harness.sessions.get(key).unwrap().runs[0]
            .finished_at
            .is_none()
    );
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/status/details?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let html = body_text(response).await;
    let input = std::fs::read_to_string(dir.path().join("input")).unwrap();
    snapshot_prompt("live_details", &dir, &input);
    assert!(html.contains("<h3>Final prompt</h3>"));
    assert!(html.contains(&forge_bot::session::status::escape_html(&input)));
    assert!(html.contains("<h3>Live output</h3>"), "{html}");
    assert!(html.contains("live tick"), "{html}");

    let response = harness.app.clone().oneshot(
        Request::builder()
            .uri("/status/details.json?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1")
            .body(Body::empty()).unwrap()
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let details: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(details["thread"]["key"], key);
    assert_eq!(details["thread"]["state"], "running");
    assert_eq!(details["runs"][0]["job_id"], job_id.to_string());
    assert_eq!(details["runs"][0]["prompt"], input);
    assert!(
        details["live_output"]
            .as_str()
            .unwrap()
            .contains("live tick")
    );

    for _ in 0..200 {
        if harness.sessions.get(key).unwrap().runs[0]
            .finished_at
            .is_some()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(harness.sessions.live_output(job_id).is_none());
    let reopened = SessionStore::open(dir.path()).unwrap();
    assert_eq!(
        reopened.get(key).unwrap().runs[0].prompt.as_ref(),
        Some(&input)
    );
}

#[tokio::test]
async fn zombie_lookup_rechecks_activity_and_mention_before_rendering_history() {
    use tokio::sync::Semaphore;

    enum Change {
        FollowUp,
        LinkedReview,
        CompletedFollowUp,
    }
    for change in [
        Change::FollowUp,
        Change::LinkedReview,
        Change::CompletedFollowUp,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let waiting = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let mock = Router::new().route(
            "/issues/1",
            get({
                let waiting = waiting.clone();
                let release = release.clone();
                move || {
                    let release = release.clone();
                    waiting.add_permits(1);
                    async move {
                        release.acquire().await.unwrap().forget();
                        Json(
                            json!({"number": 1, "repository": {"full_name": "shylock/forge-bot"},
                        "state": "open", "assignees": []}),
                        )
                    }
                }
            }),
        );
        let (h, server) = graph_harness(dir.path(), mock).await;
        assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, 1);
        assert_idle(&h).await;

        let key = "user:default:forgejo:shylock/forge-bot:issue:1";
        let html_uri = format!("/status/details?key={key}");
        let json_uri = format!("/status/details.json?key={key}");
        let during_get = async {
            tokio::time::timeout(Duration::from_secs(2), waiting.acquire_many(3))
                .await
                .unwrap()
                .unwrap()
                .forget();
            if matches!(change, Change::CompletedFollowUp) {
                let next = PAYLOAD.replace("77", "78");
                assert_eq!(accepted(&h.app, "issue_comment", &next).await, 1);
                assert_idle(&h).await;
            } else {
                let mut job = graph_job("default", "custom", 1);
                if matches!(change, Change::LinkedReview) {
                    job.user_id = Some("reviewer".into());
                    job.message.is_pull_request = true;
                    job.message.number = Some(7);
                    job.message.location.set_path("/shylock/forge-bot/pulls/7");
                    job.message.linked_issue = Some(forge_bot::forge::IssueRef {
                        repository: None,
                        number: 1,
                    });
                }
                h.sessions.begin(&job).unwrap();
                h.sessions
                    .live_output(job.id)
                    .unwrap()
                    .append(b"new output");
            }
            release.add_permits(3);
        };
        let (html, details, list, ()) = tokio::join!(
            status_get(&h, &html_uri, StatusCode::OK),
            get_json(&h, &json_uri),
            get_json(&h, "/status.json"),
            during_get,
        );
        server.abort();
        let (state, count) = match change {
            Change::FollowUp => ("running", 2),
            Change::LinkedReview => ("idle", 1),
            // The old GET cannot establish ownership of a newer mention.
            Change::CompletedFollowUp => ("idle", 2),
        };
        let rows = list["threads"].as_array().unwrap();
        let selected = rows.iter().find(|row| row["key"] == key).unwrap();
        assert_eq!(selected, &details["thread"]);
        assert_eq!(selected["state"], state);
        assert_eq!(selected["runs"], count);
        assert_eq!(details["runs"].as_array().unwrap().len(), count);
        assert!(html.contains(&format!(r#"class="state {state}">{state}</span>"#)));
        assert_eq!(html.contains(r#"http-equiv="refresh""#), state == "running");
        if state == "running" {
            assert_eq!(details["live_output"], "new output");
            assert!(html.contains("new output"));
        } else {
            assert!(details["live_output"].is_null());
        }
        if matches!(change, Change::LinkedReview) {
            assert_eq!(rows[0]["state"], "running");
            assert_eq!(rows[0]["worker"], "reviewer");
        }
    }
}

#[tokio::test]
async fn zombie_status_agrees_across_routes_and_refreshes_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let issue = Arc::new(std::sync::Mutex::new(json!({
        "number": 1, "repository": {"full_name": "shylock/forge-bot"},
        "state": "open", "assignee": null, "assignees": null
    })));
    let current = issue.clone();
    let mock = Router::new().route(
        "/issues/1",
        get(move || {
            let response = current.lock().unwrap().clone();
            async move { Json(response) }
        }),
    );
    let (h, server) = graph_harness(dir.path(), mock).await;
    assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, 1);
    assert_idle(&h).await;

    // An ordinary historical attempt with no dispatched mention and a
    // standalone PR both remain idle, even with more recent activity.
    let history = graph_job("default", "custom", 2);
    h.sessions.begin(&history).unwrap();
    h.sessions
        .finish(
            &history.session_key(),
            history.id,
            "custom",
            &forge_bot::agent::AgentOutcome::success("done", Duration::ZERO),
        )
        .unwrap();
    let pr = review_event(78, 7, "shylock", "@shylock-bot review").replace("Closes #1", "");
    assert_eq!(accepted(&h.app, "issue_comment", &pr).await, 1);
    assert_idle(&h).await;

    let before = state_fingerprint(dir.path());
    let list = get_json(&h, "/status.json").await;
    let threads = list["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 3);
    let thread = &threads[0];
    assert_eq!(thread["state"], "zombie");
    assert_eq!(thread["last_success"], true);
    assert!(threads[1..].iter().all(|row| row["state"] == "idle"));
    let badge = r#"<span class="state zombie">zombie</span>"#;
    let filter = "?q=/shylock/forge-bot/issues/1";
    let html = status_get(&h, &format!("/status{filter}"), StatusCode::OK).await;
    assert!(html.contains(badge));
    assert!(html.contains("<dt>Matches</dt><dd>1 of 3</dd>"));
    assert!(html.contains(r#"<dt class="zombie">Zombie</dt><dd>1</dd>"#));
    assert!(html.contains(r#"<dt class="idle">Idle</dt><dd>0</dd>"#));
    assert_eq!(
        get_json(&h, &format!("/status.json{filter}")).await["threads"],
        json!([thread])
    );
    let query = "key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1";
    let details = status_get(&h, &format!("/status/details?{query}"), StatusCode::OK).await;
    assert!(details.contains(badge) && details.contains("<h3>Result</h3>"));
    let details = get_json(&h, &format!("/status/details.json?{query}")).await;
    assert_eq!(&details["thread"], thread);
    assert_eq!(details["runs"].as_array().unwrap().len(), 1);
    assert_eq!(state_fingerprint(dir.path()), before);

    let response = h
        .app
        .clone()
        .oneshot(
            Request::get("/admin/snapshot")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let admin: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(admin["threads"], json!([]));
    assert_eq!(
        terminate_thread(&h, json!({"key": thread["key"], "state": "zombie"})).await,
        StatusCode::NOT_FOUND
    );

    for state in ["closed", "unknown", "open"] {
        issue.lock().unwrap()["state"] = json!(state);
        let expected = if state == "open" { "zombie" } else { "idle" };
        assert_eq!(
            get_json(&h, &format!("/status.json{filter}")).await["threads"][0]["state"],
            expected
        );
    }
    for (ownership, expected) in [
        (json!({}), "idle"),
        (json!({"assignee": null}), "idle"),
        (json!({"assignees": null}), "idle"),
        (
            json!({"assignees": null, "assignee": {"login":"someone-else"}}),
            "idle",
        ),
        (json!({"assignees": []}), "zombie"),
        (json!({"assignee": {"login":"someone-else"}}), "idle"),
        (
            json!({"assignees": [], "assignee": {"login":"someone-else"}}),
            "idle",
        ),
        (
            json!({"assignees":[{"login":"shylock-bot"}], "assignee":{"login":"other"}}),
            "idle",
        ),
        (
            json!({"assignees":[{"login":"shylock-bot"}], "assignee":{"login":"SHYLOCK-BOT"}}),
            "zombie",
        ),
        (json!({"assignees": [], "assignee": null}), "zombie"),
    ] {
        let mut item =
            json!({"number": 1, "repository": {"full_name": "shylock/forge-bot"}, "state": "open"});
        item.as_object_mut()
            .unwrap()
            .extend(ownership.as_object().unwrap().clone());
        *issue.lock().unwrap() = item;
        assert_eq!(
            get_json(&h, &format!("/status.json{filter}")).await["threads"][0]["state"],
            expected,
            "{ownership}"
        );
    }
    server.abort();
    assert_eq!(
        get_json(&h, &format!("/status.json{filter}")).await["threads"][0]["state"],
        "idle"
    );
}

#[tokio::test]
async fn unassigned_forgejo_peer_handoff_stays_idle() {
    let dir = tempfile::tempdir().unwrap();
    let (db, base, server) = Workflow::start().await;
    let h = harness_with_api(dir.path(), add_reviewer, workflow_api(&base));
    // Issue 2 starts assigned to the worker, so the handoff can dispatch.
    let handoff = review_event(77, 2, "review-bot", "@shylock-bot --agent=custom implement");
    assert_eq!(accepted(&h.app, "issue_comment", &handoff).await, 1);
    assert_idle(&h).await;
    let list = get_json(&h, "/status.json").await;
    let thread = &list["threads"][0];
    assert_eq!(thread["last_success"], true);
    assert_eq!(thread["state"], "zombie");

    {
        let mut state = db.0.lock().unwrap();
        let issue = &mut state["issues"]["2"];
        issue["assignee"] = Value::Null;
        issue["assignees"] = Value::Null;
    }
    let key = thread["key"].as_str().unwrap();
    let details = get_json(&h, &format!("/status/details.json?key={key}")).await;
    assert_eq!(details["thread"]["state"], "idle");
    assert_eq!(
        get_json(&h, "/status.json").await["threads"][0],
        details["thread"]
    );
    server.abort();
}

#[tokio::test]
async fn status_json_lists_a_finished_thread() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    for id in [77, 78, 79] {
        let payload = PAYLOAD.replace("77", &id.to_string());
        assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);
        wait_for_jobs(&harness.sessions).await;
    }

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/status.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = body_text(response).await;
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let threads = value["threads"].as_array().expect("threads array");
    assert_eq!(threads.len(), 1, "{text}");
    assert_eq!(threads[0]["state"], "idle");
    assert_eq!(threads[0]["repository"], "shylock/forge-bot");
    assert_eq!(threads[0]["thread_type"], "issue");
    assert_eq!(threads[0]["number"], 1);

    let key = threads[0]["key"].as_str().unwrap();
    let uri = format!(
        "/status/details?{}",
        url::form_urlencoded::Serializer::new(String::new())
            .append_pair("key", key)
            .finish()
    );
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let details = body_text(response).await;
    assert!(details.contains("<h3>Request</h3>"), "{details}");
    assert!(details.contains("<h3>Result</h3>"), "{details}");
    let session = harness.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 3);
    assert_eq!(details.matches("<h3>Follow-up prompt ").count(), 2);
    for (number, run) in session.runs.iter().enumerate().skip(1) {
        let prompt = forge_bot::session::status::escape_html(run.prompt.as_deref().unwrap());
        assert!(details.contains(&format!(
            "<h3>Follow-up prompt {number}</h3>\n<pre>{prompt}</pre>"
        )));
    }
}

#[tokio::test]
async fn status_search_finds_a_thread_by_comment_url() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // `#` is percent-encoded so it reaches the server as part of `q`.
    let found = "https://forgejo.shylockhg.me/shylock/forge-bot/issues/1%23issuecomment-77";
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/status?q={found}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains("<dt>Matches</dt><dd>1 of 1</dd>"), "{html}");
    assert!(html.contains("shylock/forge-bot"), "{html}");

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/status.json?q={found}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(value["threads"].as_array().unwrap().len(), 1);

    let missing = "https://forgejo.shylockhg.me/shylock/forge-bot/issues/999";
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/status?q={missing}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_text(response).await;
    assert!(html.contains("No thread matches"), "{html}");
}

#[tokio::test]
async fn status_routes_do_not_change_state() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());

    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    for _ in 0..200 {
        if harness.sessions.pending_jobs().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let before = state_fingerprint(dir.path());
    assert!(
        !before.is_empty(),
        "expected persisted state to fingerprint"
    );

    // Plain and filtered reads of both the HTML and JSON views.
    for uri in [
        "/status",
        "/status.json",
        "/status/details?key=user%3Adefault%3Aforgejo%3Ashylock%2Fforge-bot%3Aissue%3A1",
        "/status?q=https%3A%2F%2Fforge.local%3A3000%2Fshylock%2Fforge-bot%2Fissues%2F1%23issuecomment-77",
        "/status.json?q=https%3A%2F%2Fforge.local%3A3000%2Fshylock%2Fforge-bot%2Fissues%2F1%23issuecomment-77",
    ] {
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let _ = body_text(response).await;
    }

    // Reading the page must not have created, rewritten or removed anything.
    assert_eq!(state_fingerprint(dir.path()), before);
}

/// Sorted `relative path -> contents` for every file under `dir`, so a test can
/// assert that reading the status page left persisted state byte-for-byte
/// unchanged.
fn state_fingerprint(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let relative = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if !relative.ends_with("-shm") {
                    files.insert(relative, std::fs::read(&path).unwrap());
                }
            }
        }
    }
    files
}

#[tokio::test]
async fn status_routes_report_storage_errors() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    // Removing the job queue makes `pending_jobs()` fail, which both routes
    // surface as a 500 rather than panicking.
    database(dir.path())
        .execute_batch("DROP TABLE jobs")
        .unwrap();

    for (uri, marker) in [
        ("/status", "failed to read thread status"),
        ("/status.json", "\"error\""),
    ] {
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(response).await;
        assert!(text.contains(marker), "{uri}: {text}");
    }
}

fn agent_payload(comment_id: u64, author: &str, body: &str) -> String {
    json!({
        "action": "created",
        "issue": {
            "number": 1,
            "title": "initial plan",
            "html_url": "http://forge.local:3000/shylock/forge-bot/issues/1"
        },
        "comment": {
            "id": comment_id,
            "body": body,
            "html_url": format!(
                "http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-{comment_id}"
            ),
            "user": {"login": author}
        },
        "repository": {"full_name": "shylock/forge-bot"},
        "sender": {"login": author}
    })
    .to_string()
}

fn with_human(config: &mut Config) {
    config.users.insert(
        "alice".into(),
        UserConfig {
            role: UserRole::Human,
            host_user: String::new(),
            agent: None,
            agent_model: None,
            token: None,
        },
    );
}

async fn notification_json(harness: &Harness, recipient: &str) -> Value {
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/notifications.json?recipient={recipient}&after=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str(&body_text(response).await).unwrap()
}

#[tokio::test]
async fn agent_comment_mentioning_a_human_records_a_notification() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    let payload = agent_payload(
        99,
        "shylock-bot",
        "I need a human to register the service account. @alice please help.",
    );
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let json = notification_json(&harness, "alice").await;
    let notifications = json["notifications"].as_array().unwrap();
    assert_eq!(notifications.len(), 1, "{json}");
    assert_eq!(notifications[0]["author"], "shylock-bot");
    assert_eq!(notifications[0]["recipient"], "alice");
    assert_eq!(notifications[0]["generation"], json["generation"]);
    assert_eq!(notifications[0]["repository"], "shylock/forge-bot");
    assert!(
        notifications[0]["message"]
            .as_str()
            .unwrap()
            .contains("register the service account")
    );

    // The page lists the configured human.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    assert!(html.contains("value=\"alice\""), "{html}");
}

#[tokio::test]
async fn human_mention_from_a_non_agent_does_not_notify() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    let payload = agent_payload(100, "shylock", "hey @alice please look at this");
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let json = notification_json(&harness, "alice").await;
    assert!(
        json["notifications"].as_array().unwrap().is_empty(),
        "{json}"
    );
}

#[tokio::test]
async fn notification_endpoint_rejects_a_missing_recipient() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn retried_agent_comment_notifies_a_human_once() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);
    let payload = agent_payload(101, "shylock-bot", "@alice please approve the request");

    for _ in 0..2 {
        let response = harness
            .app
            .clone()
            .oneshot(signed_request("issue_comment", &payload))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    let json = notification_json(&harness, "alice").await;
    assert_eq!(json["notifications"].as_array().unwrap().len(), 1, "{json}");
}

async fn get_json(harness: &Harness, uri: &str) -> Value {
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    serde_json::from_str(&body_text(response).await).unwrap()
}

#[tokio::test]
async fn human_author_does_not_get_the_agent_policy_exemption() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.policy.allow_all = false;
        config.policy.allowed_users = vec!["someone-else".into()];
        with_human(config);
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: None,
                agent_model: None,
                token: Some("reviewer-token".into()),
            },
        );
    });

    // A configured human is a notification recipient, not an agent, so it must
    // clear the normal allow-list instead of inheriting the handoff exemption.
    let payload = agent_payload(200, "alice", "@shylock-bot --agent=custom please do it");
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(body["accepted"], 0, "{body}");

    // A genuine agent-to-peer handoff still uses the exemption.
    let payload = agent_payload(201, "shylock-bot", "@reviewer --agent=custom please review");
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(body["accepted"], 1, "{body}");
}

#[tokio::test]
async fn notifications_page_serves_a_service_worker() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications/sw.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.contains("javascript"), "{content_type}");
    // The broad scope is what lets `navigator.serviceWorker.ready` resolve on
    // both `/notifications` and `/notify`.
    assert_eq!(
        response
            .headers()
            .get("service-worker-allowed")
            .and_then(|value| value.to_str().ok()),
        Some("/")
    );
    let script = body_text(response).await;
    assert!(script.contains("addEventListener"), "{script}");

    // The page registers that worker and prefers `showNotification`, the only
    // notification API available on Android and iOS browsers.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_text(response).await;
    assert!(
        html.contains("navigator.serviceWorker.register('/notifications/sw.js', { scope: '/' })"),
        "{html}"
    );
    assert!(html.contains("registration.showNotification"), "{html}");
}

#[tokio::test]
async fn notifications_page_links_an_installable_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.contains("manifest"), "{content_type}");
    let manifest: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(manifest["display"], "standalone", "{manifest}");
    assert_eq!(manifest["start_url"], "/notifications", "{manifest}");

    // Without a manifest and the Apple meta tag, an iOS Home Screen save is a
    // bookmark that reopens in the default browser.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_text(response).await;
    assert!(html.contains("rel=\"manifest\""), "{html}");
    assert!(html.contains("/notifications.webmanifest"), "{html}");
    assert!(
        html.contains("name=\"apple-mobile-web-app-capable\" content=\"yes\""),
        "{html}"
    );
}

#[tokio::test]
async fn notifications_serve_png_icon_and_badge() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    for uri in ["/notifications/icon.png", "/notifications/badge.png"] {
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/png"),
            "{uri}"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{uri} is not a PNG");
    }
}

#[tokio::test]
async fn notifications_serve_the_configured_ca_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    // No CA configured: the route reports that rather than serving anything.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications/ca.crt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // With a configured file, the bytes are served as a certificate download.
    let cert = dir.path().join("ca.crt");
    std::fs::write(&cert, b"-----BEGIN CERTIFICATE-----\n").unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.notifications.ca_cert_path = Some(cert.clone());
        with_human(config);
    });
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications/ca.crt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/x-x509-ca-cert")
    );
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"forge-bot-ca.crt\"")
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"-----BEGIN CERTIFICATE-----\n");
}

#[tokio::test]
async fn notifications_store_and_return_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);

    // Nothing uploaded yet.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications/diagnostics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let report = json!({
        "userAgent": "Android Chrome",
        "notificationPermission": "granted",
        "displayTest": "resolved",
    });
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/notifications/diagnostics")
                .header("content-type", "application/json")
                .body(Body::from(report.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/notifications/diagnostics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(body["userAgent"], "Android Chrome", "{body}");
    assert_eq!(body["displayTest"], "resolved", "{body}");

    // A non-object body is rejected rather than stored.
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/notifications/diagnostics")
                .header("content-type", "application/json")
                .body(Body::from("[]"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn notifications_json_resets_a_stale_generation() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);
    let payload = agent_payload(102, "shylock-bot", "@alice please rotate the key");
    let response = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let json = notification_json(&harness, "alice").await;
    let generation = json["generation"].as_str().unwrap().to_owned();
    let id = json["notifications"][0]["id"].as_u64().unwrap();

    // The current generation keeps the cursor, so the entry is not redelivered.
    let current = get_json(
        &harness,
        &format!("/notifications.json?recipient=alice&after={id}&generation={generation}"),
    )
    .await;
    assert!(
        current["notifications"].as_array().unwrap().is_empty(),
        "{current}"
    );

    // A generation from a previous process resets the cursor, so a page left
    // open across a restart does not skip the new entries.
    let stale = get_json(
        &harness,
        &format!("/notifications.json?recipient=alice&after={id}&generation=previous-process"),
    )
    .await;
    assert_eq!(
        stale["notifications"].as_array().unwrap().len(),
        1,
        "{stale}"
    );
}

#[tokio::test]
async fn ci_policy_denies_before_api_access() {
    for mode in ["empty", "excluded"] {
        let dir = tempfile::tempdir().unwrap();
        let harness = harness_with(dir.path(), |config| {
            // No token and an unreachable API: denied scope must return before either is used.
            config.forges.forgejo.as_mut().unwrap().base_url = "http://127.0.0.1:1".into();
            if mode == "excluded" {
                config.policy.allowed_repos = vec!["other/repo".into()];
            }
        });
        assert_eq!(
            accepted(&harness.app, "action_run_failure", &ci_event()).await,
            0
        );
        assert!(harness.sessions.pending_jobs().unwrap().is_empty());
    }
}

#[tokio::test]
async fn automatic_ci_checks_the_live_pr_author_including_configured_identities() {
    for (author, expected) in [
        (Some("untrusted"), 0),
        (None, 0),
        (Some("default"), 0),     // A table key, not the default agent's login.
        (Some("alice"), 0),       // A human notification recipient.
        (Some("plan-bot"), 0),    // An explicitly ignored agent.
        (Some("SHYLOCK-BOT"), 1), // The default agent's effective login.
    ] {
        let mut pr = pr_payload(false);
        pr["user"] = author.map(|a| json!({"login": a})).unwrap_or(Value::Null);
        let (url, server) = mock_pr_api(pr).await;
        // An empty user list permits ordinary mentions by anyone in this
        // repository. It must still exclude untrusted PRs from CI recovery.
        for repo_only in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
            let harness = harness_with_api(
                dir.path(),
                |config| {
                    configure_ci(config, &url);
                    if repo_only {
                        config.policy.allowed_users.clear();
                    }
                    with_human(config);
                    add_planner(config, "plan-bot");
                    config.policy.ignored_users = vec!["PLAN-BOT".into()];
                    add_planner(config, "peer-bot");
                    config.users.get_mut("peer-bot").unwrap().token = Some("peer-token".into());
                },
                api.clone(),
            );

            // The event names shylock regardless of the live PR author.
            assert_eq!(
                accepted(&harness.app, "action_run_failure", &ci_event()).await,
                0,
                "{author:?}, repo_only={repo_only}"
            );
            assert_eq!(api.comments().len(), expected, "{author:?}");
            assert!(harness.sessions.pending_jobs().unwrap().is_empty());
        }
        server.abort();
    }
}

#[tokio::test]
async fn push_api_registers_humans_and_rejects_invalid_subscriptions() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("vapid.pem");
    std::fs::write(&key, include_bytes!("fixtures/vapid-test.pem")).unwrap();
    let harness = harness_with(dir.path(), |config| {
        with_human(config);
        config.notifications.vapid_private_key_path = Some(key);
        config.notifications.vapid_subject = Some("mailto:operator@example.com".into());
    });
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notifications/push")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let data: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(data["transport"], "web_push");
    assert_eq!(data["public_key"].as_str().unwrap().len(), 87);
    assert!(data.get("private_key").is_none());
    let mut body = serde_json::json!({
        "recipient": "alice",
        "subscription": {
            "endpoint": "https://fcm.googleapis.com/test",
            "expirationTime": null,
            "keys": {
                "p256dh": "BGa4N1PI79lboMR_YrwCiCsgp35DRvedt7opHcf0yM3iOBTSoQYqQLwWxAfRKE6tsDnReWmhsImkhDF_DBdkNSU",
                "auth": "EvcWjEgzr4rbvhfi3yds0A"
            }
        }
    });
    for (recipient, expected) in [
        ("alice", StatusCode::NO_CONTENT),
        ("ALICE", StatusCode::NO_CONTENT),
        ("shylock-bot", StatusCode::BAD_REQUEST),
        ("unknown", StatusCode::BAD_REQUEST),
    ] {
        body["recipient"] = recipient.into();
        let response = harness
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/notifications/push")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    body["recipient"] = "alice".into();
    body["subscription"]["endpoint"] = "https://localhost/private".into();
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/notifications/push")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/notifications/push")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"endpoint":"https://fcm.googleapis.com/test"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn push_api_reports_missing_configuration_without_changing_mode() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), with_human);
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notifications/push")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let data: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(data["transport"], "web_push");
    assert!(
        data["error"]
            .as_str()
            .unwrap()
            .contains("vapid_private_key_path")
    );
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/notifications/push")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"endpoint":"https://fcm.googleapis.com/test"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn push_api_honors_explicit_polling_mode() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        with_human(config);
        config.notifications.transport = forge_bot::config::NotificationTransport::Polling;
    });
    let response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/notifications/push")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let data: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(data, serde_json::json!({"transport": "polling"}));
}

#[tokio::test]
async fn admin_resets_only_the_selected_agent_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    h.agents
        .mark_unavailable("custom", Duration::from_secs(3600));
    h.agents
        .mark_unavailable("codex", Duration::from_secs(3600));
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains("Reset cooldown"));
    assert!(html.contains("Remaining capacity"));
    assert!(
        html.contains("0 of 1 worker slot busy, 1 free; no jobs queued."),
        "{html}"
    );
    assert!(html.contains("capacity limit"));
    assert!(!h.agents.is_available("custom"));

    for (agent, expected) in [
        ("missing", StatusCode::NOT_FOUND),
        ("custom", StatusCode::NO_CONTENT),
        ("custom", StatusCode::NO_CONTENT),
    ] {
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/reset-cooldown")
                    .header("authorization", "Bearer test-operator-token")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"agent": agent}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert!(h.agents.is_available("custom"));
    assert_eq!(h.agents.cooldown_remaining("custom"), None);
    assert!(!h.agents.is_available("codex"));

    for method in ["GET", "POST"] {
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/admin/reset-cooldown")
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::from("agent=codex"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_client_error());
        assert!(!h.agents.is_available("codex"));
    }
}

async fn terminate_thread(h: &Harness, body: Value) -> StatusCode {
    h.app
        .clone()
        .oneshot(
            Request::post("/admin/terminate-thread")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn admin_terminates_only_the_selected_queued_thread() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_sampler(
        dir.path(),
        |config| config.auth = false,
        Arc::new(NoopForgeApi),
        || forge_bot::load::Readings {
            cpu_busy: Some(99.),
            ..Default::default()
        },
    );
    for (id, number) in [(77, 1), (78, 1), (79, 2)] {
        let event = review_event(id, number, "shylock", "@shylock-bot queued");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    }
    let key = "user:default:forgejo:shylock/forge-bot:issue:1";
    let html = get_admin(h.app.clone()).await;
    assert!(html.contains(&format!(r#"data-key="{key}" data-state="queued""#)));
    assert!(html.contains("Queued (2)"));
    let snapshot = get_json(&h, "/admin/snapshot").await;
    let threads = snapshot["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    assert!(threads.iter().all(|t| t["state"] == "queued"));

    assert_eq!(
        terminate_thread(&h, json!({"key":key,"state":"running"})).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(h.dispatcher.capacity().queued, 3);
    let cancel = json!({"key":key,"state":"queued"});
    assert_eq!(
        terminate_thread(&h, cancel.clone()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(terminate_thread(&h, cancel).await, StatusCode::NOT_FOUND);
    assert_eq!(h.dispatcher.capacity().queued, 1);
    assert!(!get_admin(h.app.clone()).await.contains(key));
    let reopened = SessionStore::open(dir.path()).unwrap();
    let remaining = reopened.pending_jobs().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].message.number, Some(2));
    assert!(reopened.list().is_empty());
}

#[tokio::test]
async fn admin_shows_running_during_blocked_startup_acknowledgement() {
    for stop_running in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(DelayedAck {
            hold_update: Some(77),
            ..Default::default()
        });
        let h = harness_with_api(
            dir.path(),
            |cfg| {
                cfg.auth = false;
                cfg.reply.ack = true;
            },
            api.clone(),
        );
        let first = review_event(77, 1, "shylock", "@shylock-bot first");
        assert_eq!(accepted(&h.app, "issue_comment", &first).await, 1);
        tokio::time::timeout(Duration::from_secs(3), api.started.notified())
            .await
            .unwrap();
        assert!(h.sessions.list().is_empty());
        let key = h.sessions.pending_jobs().unwrap()[0].session_key();
        let second = review_event(78, 1, "shylock", "@shylock-bot second");
        assert_eq!(accepted(&h.app, "issue_comment", &second).await, 1);
        let html = get_admin(h.app.clone()).await;
        assert!(html.contains(&format!(r#"data-key="{key}" data-state="running""#)));
        let snapshot = get_json(&h, "/admin/snapshot").await;
        let threads = snapshot["threads"].as_array().unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0]["state"], "running");
        assert!(threads[0]["running_since"].is_string());
        assert_eq!(threads[0]["queued"], 1);
        assert_eq!(
            terminate_thread(&h, json!({"key":key, "state":"queued"})).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(h.dispatcher.capacity().queued, 1);
        if stop_running {
            assert_eq!(
                terminate_thread(&h, json!({"key":key, "state":"running"})).await,
                StatusCode::NO_CONTENT
            );
        } else {
            api.release.notify_one();
        }
        assert_idle(&h).await;
        let session = h.sessions.get(&key).unwrap();
        assert_eq!(session.runs.len(), if stop_running { 1 } else { 2 });
        assert_eq!(
            session.runs.last().unwrap().message.as_deref(),
            Some("second")
        );
        assert!(session.runs.iter().all(|run| run.success == Some(true)));
    }
}

#[tokio::test]
async fn admin_ignores_unrecovered_jobs_even_on_an_owned_thread() {
    let dir = tempfile::tempdir().unwrap();
    let held = || {
        harness_with_sampler(
            dir.path(),
            |config| {
                config.auth = false;
                config.session.recover = false;
            },
            Arc::new(NoopForgeApi),
            || forge_bot::load::Readings {
                cpu_busy: Some(99.),
                ..Default::default()
            },
        )
    };
    let old = held();
    let event = review_event(77, 1, "shylock", "@shylock-bot old");
    assert_eq!(accepted(&old.app, "issue_comment", &event).await, 1);
    let h = held();
    let key = h.sessions.pending_jobs().unwrap()[0].session_key();
    assert!(!get_admin(h.app.clone()).await.contains(&key));
    let event = review_event(78, 1, "shylock", "@shylock-bot new");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    assert_eq!(
        get_json(&h, "/admin/snapshot").await["threads"][0]["queued"],
        1
    );
    assert!(h.dispatcher.terminate_queued(&key).await.unwrap());
    assert_eq!(get_json(&h, "/admin/snapshot").await["threads"], json!([]));
    assert_eq!(h.sessions.pending_jobs().unwrap().len(), 1);
}

#[tokio::test]
async fn admin_cancels_queued_navigator_without_starting_research() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = workflow_with_load(dir.path(), &base, false, true);
    let event = review_event(84, 3, "shylock", "@nav research options");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    let key = h.sessions.pending_jobs().unwrap()[0].session_key();
    assert_eq!(
        terminate_thread(&h, json!({"key":key, "state":"queued"})).await,
        StatusCode::NO_CONTENT
    );
    assert_idle(&h).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    let state = db.0.lock().unwrap();
    assert_eq!(state["issues"].as_object().unwrap().len(), 3);
    assert!(
        state["comments"]["3"]
            .to_string()
            .contains("cancelled by administrator")
    );
    server.abort();
}

#[tokio::test]
async fn admin_terminated_after_job_stays_cancelled_when_prerequisite_closes() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = specialist_harness(dir.path(), &base, UserRole::Planner);
    add_workflow_issue(&mut db.0.lock().unwrap(), 1, &[]);
    let event = sequential_event(&db, 2, 82, "@shylock-bot --after=1 wait");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    // The independent request can start only once the first job is parked.
    let other = review_event(83, 2, "shylock", "@shylock-bot independent");
    assert_eq!(accepted(&h.app, "issue_comment", &other).await, 1);
    waiting_for(&h, 1).await;
    let key = h.sessions.pending_jobs().unwrap()[0].session_key();
    assert_eq!(
        terminate_thread(&h, json!({"key":key})).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.dispatcher.capacity().queued, 0);
    db.0.lock().unwrap()["issues"]["1"]["state"] = json!("closed");
    closed_event(&h, 1).await;
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    assert_eq!(h.sessions.get(&key).unwrap().runs.len(), 1);
    server.abort();
}

#[tokio::test]
async fn admin_terminate_rejects_threads_that_are_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains("Running and queued threads"));
    assert!(html.contains("No running or queued threads."));
    assert!(!html.contains("Terminate thread</button>"));

    // A form post cannot stop a run; only the JSON body reaches the handler.
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/terminate-thread")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"key": "forgejo:o/r:issue:1"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/terminate-thread")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::from("key=forgejo:o/r:issue:1"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_client_error());
}

#[tokio::test]
async fn reported_models_follow_the_reporting_adapter_not_the_queued_adapter() {
    use forge_bot::agent::AgentOutcome;
    use forge_bot::forge::ForgeMessage;
    use forge_bot::location::ForgeKind;
    use forge_bot::mention::Mention;
    use forge_bot::session::Job;

    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["custom".into(), "claude".into()];
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: Some("claude".into()),
                agent_model: None,
                token: None,
            },
        );
    });
    let mut job = Job {
        after: None,
        navigator: None,
        navigator_follow_up: false,
        repeat: false,
        auto_key: None,
        recovered_effort: None,
        model_agent: None,
        configured_model_agent: None,
        id: uuid::Uuid::new_v4(),
        message: ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: "http://forge.local:3000/shylock/forge-bot/issues/1"
                .parse()
                .unwrap(),
            body: "go".into(),
            author: "shylock".into(),
            repository: "shylock/forge-bot".into(),
            comment_id: Some(1),
            review_id: None,
            number: Some(1),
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
            message: "go".into(),
        },
        agent: "custom".into(),
        user_id: Some("default".into()),
        created_at: chrono::Utc::now(),
        status_comment: None,
        waiting: false,
    };
    h.sessions.begin(&job).unwrap();
    h.sessions
        .finish(
            &job.session_key(),
            job.id,
            "custom",
            &AgentOutcome {
                model: Some("custom-only-model".into()),
                ..AgentOutcome::success("done", Duration::ZERO)
            },
        )
        .unwrap();
    job.id = uuid::Uuid::new_v4();
    job.agent = "claude".into();
    // Persist without submitting: the follow-up remains queued throughout
    // rendering, reproducing the mixed adapter/model status snapshot.
    h.sessions.save_job(&job).unwrap();

    let summary = h
        .app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let summary: serde_json::Value = serde_json::from_str(&body_text(summary).await).unwrap();
    assert_eq!(
        summary["models_by_agent"],
        serde_json::json!({"custom": ["custom-only-model"]})
    );

    let response = h
        .app
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body_text(response).await;
    let row = |user: &str| {
        html.split("<tr>")
            .find(|row| row.contains(&format!("data-user=\"{user}\"")))
            .unwrap()
    };
    let option = "<option value=\"custom-only-model\">custom-only-model</option>";
    assert!(row("default").contains(option), "{html}");
    assert!(!row("reviewer").contains(option), "{html}");
}

async fn get_admin(app: axum::Router) -> String {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_text(response).await
}

#[tokio::test]
async fn admin_sets_each_agent_users_model_and_effort() {
    let dir = tempfile::tempdir().unwrap();
    let configure = |config: &mut Config| {
        // `claude` supports effort; `custom` does not. The default user runs
        // `claude`, the reviewer runs `custom`, and a human is not an agent.
        config.agent_sequence = vec!["claude".into(), "custom".into(), "codex".into()];
        config.agents.overrides.insert(
            "claude".into(),
            AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: Some("custom".into()),
                agent_model: Some("review-model".into()),
                token: None,
            },
        );
        config.users.insert(
            "alice".into(),
            UserConfig {
                role: UserRole::Human,
                host_user: String::new(),
                agent: None,
                agent_model: None,
                token: None,
            },
        );
    };
    let start = || harness_with(dir.path(), configure);
    let h = start();

    let post = |app: axum::Router, body: Body, json: bool| async move {
        let mut request = Request::builder()
            .method("POST")
            .uri("/admin/agent-settings")
            .header("authorization", "Bearer test-operator-token");
        if json {
            request = request.header("content-type", "application/json");
        }
        app.oneshot(request.body(body).unwrap()).await.unwrap()
    };

    let html = get_admin(h.app.clone()).await;
    assert!(html.contains("Agent models and effort"), "{html}");
    assert!(html.contains("data-user=\"default\""), "{html}");
    assert!(html.contains("data-user=\"reviewer\""), "{html}");
    assert!(html.contains("<select data-model"), "{html}");
    assert!(!html.contains("input[data-model]"), "{html}");
    assert!(html.contains("Configured default (review-model)"), "{html}");
    assert!(
        html.contains("<option value=\"review-model\">review-model</option>"),
        "{html}"
    );
    assert!(
        html.contains("<option value=\"\" selected>Agent default</option>"),
        "{html}"
    );
    assert!(
        html.contains("<option data-custom-model>Custom model…</option>"),
        "{html}"
    );
    assert!(html.contains("Not supported by this agent"), "{html}");
    assert!(html.contains(r#"aria-label="Fast mode for default" disabled"#));
    assert!(!html.contains("data-user=\"alice\""), "{html}");

    let rejected = [
        (json!({"user": "missing"}), StatusCode::NOT_FOUND),
        (
            json!({"user": "alice", "model": "x"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"user": "default", "model": "has space"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"user": "default", "model": "m".repeat(201)}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"user": "default", "effort": "max"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"user": "reviewer", "effort": "high"}),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (body, expected) in rejected {
        let response = post(h.app.clone(), Body::from(body.to_string()), true).await;
        assert_eq!(response.status(), expected, "{body}");
    }
    for effort in ["max", "ultra", "persistent"] {
        let body =
            json!({"user": "reviewer", "agent": "codex", "effort": effort, "fast_mode": true});
        let response = post(h.app.clone(), Body::from(body.to_string()), true).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{body}");
        assert_eq!(
            h.dispatcher.user_settings("reviewer").effort.as_deref(),
            Some(effort)
        );
        let html = get_admin(h.app.clone()).await;
        assert!(html.contains(r#"aria-label="Fast mode for reviewer" checked"#));
        assert!(html.contains(&format!(
            "<option value=\"{effort}\" selected>{effort}</option>"
        )));
    }
    let body = json!({"user": "reviewer", "agent": "", "effort": ""});
    assert_eq!(
        post(h.app.clone(), Body::from(body.to_string()), true)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    // Only the JSON body reaches the handler, so a cross-origin form cannot
    // change a model or effort.
    let response = post(
        h.app.clone(),
        Body::from("user=default&model=gpt-form"),
        false,
    )
    .await;
    assert!(response.status().is_client_error());
    assert!(!get_admin(h.app.clone()).await.contains("gpt-form"));

    let response = post(
        h.app.clone(),
        Body::from(json!({"user": "default", "model": " gpt-fast ", "effort": "high"}).to_string()),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = post(
        h.app.clone(),
        Body::from(json!({"user": "reviewer", "model": "review-2"}).to_string()),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let html = get_admin(h.app.clone()).await;
    assert!(
        html.contains("<option value=\"gpt-fast\" selected>gpt-fast</option>"),
        "{html}"
    );
    assert!(
        html.contains("<option value=\"high\" selected>high</option>"),
        "{html}"
    );
    assert!(html.contains("value=\"review-2\""), "{html}");
    let saved: String = database(dir.path())
        .query_row(
            "SELECT group_concat(payload) FROM agent_settings",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        saved.contains("gpt-fast") && saved.contains("review-2"),
        "{saved}"
    );

    // Adapter choices are validated against the selected adapter's effort support.
    for (body, expected) in [
        (
            json!({"user":"reviewer", "agent":"missing"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"user":"reviewer", "agent":"custom", "effort":"high"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"user":"reviewer", "agent":"claude", "effort":"high"}),
            StatusCode::NO_CONTENT,
        ),
    ] {
        assert_eq!(
            post(h.app.clone(), Body::from(body.to_string()), true)
                .await
                .status(),
            expected
        );
    }
    assert_eq!(
        h.dispatcher.user_agent("reviewer").as_deref(),
        Some("claude")
    );
    assert!(
        get_admin(h.app.clone())
            .await
            .contains("value=\"claude\" selected data-effort-levels=\"low medium high xhigh\"")
    );
    assert!(
        database(dir.path())
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_settings WHERE payload ->> 'agent'='claude')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    // The owner of ordinary model/effort settings must never select the adapter.
    assert_eq!(start().dispatcher.user_agent("reviewer"), None);
    for (body, active, restored) in [
        (
            json!({"agent":"claude","persist":true}),
            Some("claude"),
            Some("claude"),
        ),
        (json!({"agent":"custom"}), Some("custom"), Some("claude")),
        (
            json!({"agent":"claude","model":"chosen","effort":"high","persist":true}),
            Some("claude"),
            Some("claude"),
        ),
        (json!({"agent":"","persist":true}), None, None),
    ] {
        let mut request = body.clone();
        request["user"] = json!("reviewer");
        assert_eq!(
            post(h.app.clone(), Body::from(request.to_string()), true)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(h.dispatcher.user_agent("reviewer").as_deref(), active);
        let restarted = start();
        assert_eq!(
            restarted.dispatcher.user_agent("reviewer").as_deref(),
            restored
        );
        assert_eq!(restarted.dispatcher.user_agent("default"), None);
        let settings = restarted.dispatcher.user_settings("reviewer");
        assert_eq!(settings.model.as_deref(), body["model"].as_str());
        assert_eq!(settings.effort.as_deref(), body["effort"].as_str());
    }

    // A save that cannot be persisted is reported and changes nothing.
    block_inserts(dir.path(), "agent_settings");
    let response = post(
        h.app.clone(),
        Body::from(
            json!({"user": "default", "agent": "custom", "model": "gpt-lost", "persist":true})
                .to_string(),
        ),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(h.dispatcher.user_agent("default"), None);
    assert_eq!(start().dispatcher.user_agent("default"), None);
    assert!(!get_admin(h.app.clone()).await.contains("gpt-lost"));
    database(dir.path())
        .execute_batch("DROP TRIGGER fail")
        .unwrap();

    // An empty save restores the configured defaults.
    let response = post(
        h.app.clone(),
        Body::from(json!({"user": "default"}).to_string()),
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let html = get_admin(h.app.clone()).await;
    assert!(!html.contains("gpt-fast"), "{html}");
}

#[tokio::test]
async fn admin_ranking_updates_selection_and_rejects_invalid_lists() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["custom".into(), "codex".into()];
    });
    for (agents, expected) in [
        (json!(["codex", "custom"]), StatusCode::NO_CONTENT),
        (json!(["custom"]), StatusCode::BAD_REQUEST),
        (json!(["custom", "custom"]), StatusCode::BAD_REQUEST),
        (json!(["custom", "missing"]), StatusCode::BAD_REQUEST),
    ] {
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/agent-ranking")
                    .header("authorization", "Bearer test-operator-token")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"agents": agents}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(h.agents.ordered_names(), ["codex", "custom"]);
        assert_eq!(h.agents.default_name(), "codex");
    }
    h.agents
        .mark_unavailable("codex", Duration::from_secs(3600));
    assert_eq!(h.agents.available_names(), ["custom"]);
    assert!(h.agents.resolve(Some("custom")).is_ok());
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_text(response).await;
    assert!(html.contains("Move up"));
    assert!(
        html.find("data-ranked data-name=\"codex\"").unwrap()
            < html.find("data-ranked data-name=\"custom\"").unwrap()
    );
    let response = h
        .app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/agent-ranking")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::from("agents=custom"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    assert_eq!(h.agents.ordered_names(), ["codex", "custom"]);
    let fresh = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["custom".into(), "codex".into()];
    });
    assert_eq!(fresh.agents.ordered_names(), ["custom", "codex"]);
}

#[tokio::test]
async fn ranking_refreshes_default_dependent_user_controls() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["custom".into(), "claude".into()];
        config.users.get_mut("default").unwrap().agent = None;
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: Some("claude".into()),
                agent_model: Some("claude-provider-model".into()),
                token: None,
            },
        );
    });
    let admin = |app: axum::Router| async move {
        body_text(
            app.oneshot(
                Request::builder()
                    .uri("/admin")
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await
    };
    let before = admin(h.app.clone()).await;
    assert!(
        before.contains("selected data-effort-levels=\"\">Configured default (custom)</option>")
    );
    assert!(before.contains(r#"<select data-effort disabled aria-label="Effort for default">"#));
    let default_row = before
        .split("<td>default</td>")
        .nth(1)
        .unwrap()
        .split("</tr>")
        .next()
        .unwrap();
    assert!(!default_row.contains("claude-provider-model"));
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/agent-ranking")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"agents": ["claude", "custom"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let after = admin(h.app.clone()).await;
    assert!(after.contains(
        "selected data-effort-levels=\"low medium high xhigh\">Configured default (claude)</option>"
    ));
    assert!(after.contains(r#"<select data-effort aria-label="Effort for default">"#));
    assert!(after.contains("window.location.reload()"));
    let default_row = after
        .split("<td>default</td>")
        .nth(1)
        .unwrap()
        .split("</tr>")
        .next()
        .unwrap();
    assert!(default_row.contains("claude-provider-model"));
    assert!(after.contains("<option value=\"high\""));
}

async fn save_pi_effort(h: &Harness, model: &str, effort: &str, expected: StatusCode) {
    let body = json!({"user":"default", "agent":"pi-rpc", "model":model, "effort":effort});
    save_agent_settings(h, body, expected).await;
}

async fn save_agent_settings(h: &Harness, body: Value, expected: StatusCode) {
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/agent-settings")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), expected, "{body}");
}

#[tokio::test]
async fn admin_fast_mode_applies_only_to_selected_codex_turns() {
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        harness_with(dir.path(), |config| {
            config.agent_sequence = vec!["codex".into(), "custom".into()];
            config
                .agents
                .overrides
                .insert("codex".into(), fake_codex_agent(dir.path()));
        })
    };
    let h = start();
    save_agent_settings(
        &h,
        json!({"user":"default", "fast_mode":true}),
        StatusCode::NO_CONTENT,
    )
    .await;
    drop(h);

    // A fast-only override survives restart without pinning a model or effort.
    let h = start();
    save_agent_settings(
        &h,
        json!({"user":"default", "agent":"custom", "fast_mode":true}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(h.dispatcher.user_settings("default").fast_mode);
    let repo = "shylock/forge-bot";
    for (id, settings) in [
        (1, None),
        (
            2,
            Some(json!({"user":"default", "repository":repo, "fast_mode":false})),
        ),
        (
            3,
            Some(json!({"user":"default", "repository":repo, "fast_mode":true, "effort":"high"})),
        ),
        (
            4,
            Some(json!({"user":"default", "repository":repo, "reset":true})),
        ),
        (5, Some(json!({"user":"default", "fast_mode":false}))),
    ] {
        if let Some(body) = settings {
            save_agent_settings(&h, body, StatusCode::NO_CONTENT).await;
        }
        let event = review_event(id, 1, "shylock", "@shylock-bot do it");
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
    }
    assert!(h.dispatcher.user_settings("default").is_empty());
    let turns: Vec<Value> = std::fs::read_to_string(dir.path().join("rpc.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|call| call["method"] == "turn/start")
        .map(|call| call["params"].clone())
        .collect();
    assert_eq!(turns.len(), 5);
    for (turn, fast) in turns.iter().zip([true, false, true, true, false]) {
        assert_eq!(turn["threadId"], "thread-1");
        assert!(turn.get("serviceTier").is_none());
        assert_eq!(
            turn.get("serviceTierForTurn"),
            fast.then(|| json!("priority")).as_ref()
        );
    }
    assert_eq!(turns[2]["effort"], "high");
}

#[tokio::test]
async fn admin_discovers_and_caches_models_per_user_and_resolved_agent() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    std::fs::create_dir_all(dir.path().join("home/reviewer")).unwrap();
    let log = dir.path().join("catalog.log");
    let fixture = format!(
        "{}/tests/fixtures/fake_model_catalog.py",
        env!("CARGO_MANIFEST_DIR")
    );
    let h = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["codex".into(), "pi-rpc".into()];
        config.agents.overrides.insert(
            "codex".into(),
            AgentConfig {
                command: Some(fixture.clone()),
                env: [
                    ("CATALOG_LOG".into(), log.display().to_string()),
                    ("CATALOG_ID".into(), "first".into()),
                ]
                .into(),
                ..Default::default()
            },
        );
        config.pi_rpc.command = fixture;
        config
            .pi_rpc
            .env
            .insert("CATALOG_LOG".into(), log.display().to_string());
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: Some("codex".into()),
                agent_model: None,
                token: Some("review-token".into()),
            },
        );
        config.users.insert(
            "human".into(),
            UserConfig {
                role: UserRole::Human,
                host_user: String::new(),
                agent: None,
                agent_model: None,
                token: Some("human-token".into()),
            },
        );
    });
    let query = |user: &'static str, agent: Option<&'static str>| {
        let app = h.app.clone();
        async move {
            let mut body = json!({"user": user});
            if let Some(agent) = agent {
                body["agent"] = json!(agent);
            }
            let response = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/admin/agent-models")
                        .header("authorization", "Bearer test-operator-token")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, body)
        }
    };
    let codex_catalog = json!({
        "supported": true,
        "models": ["first", "second"],
        "reasoning_efforts": {"first": ["max", "ultra"]},
    });
    let pi_catalog = json!({
        "supported": true,
        "models": ["openai-codex/gpt-6.3-astra", "test/both", "test/pi-model"],
        "reasoning_efforts": {
            "": ["medium", "high"], "test/pi-model": ["medium", "high"],
            "openai-codex/gpt-6.3-astra": ["high", "max"],
            "test/both": ["max", "persistent"],
        },
    });
    for user in ["default", "default", "reviewer"] {
        let (status, body) = query(user, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            codex_catalog
        );
    }
    // Separate users do not share catalog cache entries.
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    for user in ["missing", "human"] {
        assert_eq!(query(user, None).await.0, StatusCode::BAD_REQUEST);
    }
    assert!(h.agents.set_ranking(vec!["pi-rpc".into(), "codex".into()]));
    let (status, body) = query("default", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), pi_catalog);
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 3);
    // Discovery follows runtime choices and can preview an unsaved adapter.
    h.dispatcher
        .set_user_agent("reviewer", Some("pi-rpc".into()));
    for (agent, catalog) in [
        (None, &pi_catalog),
        (Some(""), &codex_catalog),
        (Some("codex"), &codex_catalog),
    ] {
        let (status, body) = query("reviewer", agent).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&serde_json::from_slice::<Value>(&body).unwrap(), catalog);
    }
    assert_eq!(
        query("reviewer", Some("missing")).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.dispatcher.user_agent("reviewer").as_deref(),
        Some("pi-rpc")
    );
    assert!(h.sessions.user_settings("reviewer").is_empty());
    // None of these read-only requests stores a model override.
    assert!(h.sessions.user_settings("default").is_empty());

    // Validate the same per-model capabilities on direct POST, not just in JS.
    let before_saves = std::fs::read_to_string(&log).unwrap().lines().count();
    for (model, effort, expected) in [
        ("openai-codex/gpt-6.3-astra", "max", StatusCode::NO_CONTENT),
        (
            "openai-codex/gpt-6.3-astra",
            "persistent",
            StatusCode::BAD_REQUEST,
        ),
        ("test/both", "persistent", StatusCode::NO_CONTENT),
        ("test/both", "high", StatusCode::BAD_REQUEST),
        ("", "max", StatusCode::BAD_REQUEST),
    ] {
        save_pi_effort(&h, model, effort, expected).await;
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().lines().count(),
        before_saves
    );

    // A new OpenAI key may change Pi's catalog for both users. Keep the
    // cached Codex catalog and the current adapter selection.
    let calls = || std::fs::read_to_string(&log).unwrap().lines().count();
    let before = calls();
    pi_login(
        &h,
        "application/json",
        json!({"api_key":"sk-test"}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(query("reviewer", Some("codex")).await.0, StatusCode::OK);
    assert_eq!(calls(), before);
    for user in ["default", "reviewer"] {
        assert_eq!(query(user, None).await.0, StatusCode::OK);
    }
    assert_eq!(calls(), before + 2);
}

#[tokio::test]
async fn pi_effort_uses_the_configured_model_and_preserves_saved_choices_when_discovery_fails() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    let start = |fail| {
        harness_with(dir.path(), |config| {
            config.agent_sequence = vec!["pi-rpc".into()];
            config.users.get_mut("default").unwrap().agent_model = Some("test/both".into());
            config.pi_rpc.command = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/fake_model_catalog.py"
            )
            .into();
            if fail {
                config.pi_rpc.env.insert("CATALOG_FAIL".into(), "1".into());
            }
        })
    };
    let h = start(false);
    save_pi_effort(&h, "", "persistent", StatusCode::NO_CONTENT).await;
    save_pi_effort(&h, "", "medium", StatusCode::BAD_REQUEST).await;
    drop(h);
    let h = start(true);
    save_pi_effort(&h, "", "persistent", StatusCode::NO_CONTENT).await;
    save_pi_effort(&h, "another/model", "persistent", StatusCode::BAD_REQUEST).await;
    save_pi_effort(&h, "another/model", "high", StatusCode::NO_CONTENT).await;
}

#[tokio::test]
async fn admin_model_discovery_handles_unsupported_and_failed_catalogs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/admin/agent-models")
            .header("authorization", "Bearer test-operator-token")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"user":"default"}"#))
            .unwrap()
    };
    let h = harness(dir.path());
    let response = h.app.oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"supported": false, "models": []})
    );

    let h = harness_with(dir.path(), |config| {
        config.users.get_mut("default").unwrap().agent = Some("codex".into());
        config.agents.overrides.insert(
            "codex".into(),
            AgentConfig {
                command: Some(format!(
                    "{}/tests/fixtures/fake_model_catalog.py",
                    env!("CARGO_MANIFEST_DIR")
                )),
                env: [("CATALOG_FAIL".into(), "1".into())].into(),
                ..Default::default()
            },
        );
    });
    let response = h.app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(h.agents.unavailable_reason("codex").is_none());
    let response = h
        .app
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(html.to_vec()).unwrap();
    assert!(html.contains("Custom model…"));
    assert!(html.contains("value=\"\" selected>Agent default"));
    assert!(h.sessions.user_settings("default").is_empty());
}

async fn pi_login(h: &Harness, content_type: &str, body: Value, expected: StatusCode) -> String {
    pi_post(h, "/admin/pi-login", content_type, body, expected).await
}

async fn pi_post(
    h: &Harness,
    path: &str,
    content_type: &str,
    body: Value,
    expected: StatusCode,
) -> String {
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", content_type)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let text = body_text(response).await;
    assert!(!text.contains("sk-test"));
    text
}

#[tokio::test]
async fn admin_pi_login_updates_only_openai_for_every_agent_account() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        with_human(config);
        config.users.get_mut("alice").unwrap().host_user = "planner".into();
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        reviewer.agent = Some("custom".into());
        config.users.insert("reviewer".into(), reviewer.clone());
        config.users.insert("second".into(), reviewer);
    });
    let home = dir.path().join("home");
    for user in ["agent", "reviewer", "planner"] {
        std::fs::create_dir_all(home.join(user)).unwrap();
    }
    let auth = home.join("agent/.pi/agent/auth.json");
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    let other = json!({"type":"oauth","access":"dummy","refresh":"private","expires":123});
    let env_only = json!({"type":"api_key","env":{"ACCOUNT":"example"}});
    std::fs::write(
        &auth,
        json!({"openai":{"type":"api_key","key":"old"},"openai-codex":other,"another":env_only})
            .to_string(),
    )
    .unwrap();
    let body = pi_login(
        &h,
        "application/json",
        json!({"api_key":" sk-test_proj-123 "}),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"updated":["default","reviewer","second"],"failed":[]})
    );
    let credential = json!({"type":"api_key","key":"sk-test_proj-123"});
    for (path, expected) in [
        (
            auth,
            json!({"openai":credential,"openai-codex":other,"another":env_only}),
        ),
        (
            home.join("reviewer/.pi/agent/auth.json"),
            json!({"openai":credential}),
        ),
    ] {
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
            expected
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(!home.join("planner/.pi").exists());
    for uri in ["/admin", "/admin/snapshot"] {
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let text = body_text(response).await;
        assert!(!text.contains("sk-test"));
        if uri == "/admin" {
            assert!(text.contains("/admin/pi-login"));
            assert!(text.contains("/admin/pi-install"));
        }
    }
}

#[tokio::test]
async fn admin_pi_login_rejects_invalid_input_and_respects_unsafe_or_busy_stores() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("reviewer".into(), reviewer);
    });
    let home = dir.path().join("home/agent");
    let reviewer = dir.path().join("home/reviewer");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir(&reviewer).unwrap();
    let key = json!({"api_key":"sk-test"});
    for body in [
        json!({"api_key":"  "}),
        json!({"api_key":"!command"}),
        json!({"api_key":"sk-test\nother"}),
        json!({"sk-test":true}),
        json!({"api_key":"sk-test","user":"reviewer"}),
    ] {
        pi_login(&h, "application/json", body, StatusCode::BAD_REQUEST).await;
    }
    pi_login(&h, "text/plain", key.clone(), StatusCode::BAD_REQUEST).await;
    assert!(!home.join(".pi").exists());
    assert!(!reviewer.join(".pi").exists());
    let store = home.join(".pi/agent");
    std::fs::create_dir_all(&store).unwrap();
    let auth = store.join("auth.json");
    let partial = || async {
        let response = pi_login(
            &h,
            "application/json",
            key.clone(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&response).unwrap(),
            json!({"updated":["reviewer"],"failed":["default"]})
        );
    };
    for invalid in [
        r#"{"another":null}"#,
        "broken",
        r#"{"another":{"type":"unknown"}}"#,
        r#"{"another":{"type":"api_key","key":null}}"#,
        r#"{"another":{"type":"api_key","env":{"ACCOUNT":123}}}"#,
        r#"{"another":{"type":"oauth","refresh":"dummy","expires":123}}"#,
        r#"{"another":{"type":"oauth","access":"dummy","refresh":"dummy","expires":true}}"#,
    ] {
        std::fs::write(&auth, invalid).unwrap();
        partial().await;
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), invalid);
        let updated = std::fs::read(reviewer.join(".pi/agent/auth.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&updated).unwrap(),
            json!({"openai":{"type":"api_key","key":"sk-test"}})
        );
    }
    std::fs::remove_file(&auth).unwrap();
    let target = dir.path().join("outside");
    std::fs::write(&target, "{}").unwrap();
    std::os::unix::fs::symlink(&target, &auth).unwrap();
    partial().await;
    assert!(auth.is_symlink());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    std::fs::remove_file(&auth).unwrap();
    std::fs::create_dir(store.join("auth.json.lock")).unwrap();
    partial().await;
    assert!(!auth.exists());
    assert!(reviewer.join(".pi/agent/auth.json").exists());
}

#[tokio::test]
async fn admin_pi_login_rejects_an_overridden_agent_directory_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home/agent");
    std::fs::create_dir_all(&home).unwrap();
    let h = harness_with(dir.path(), |config| {
        config.pi_rpc.args = vec!["--agent-dir=other".into()];
    });
    pi_login(
        &h,
        "application/json",
        json!({"api_key":"sk-test"}),
        StatusCode::CONFLICT,
    )
    .await;
    assert!(!home.join(".pi").exists());
}

#[tokio::test]
async fn admin_pi_install_runs_once_per_agent_home_and_reports_partial_failures() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    for user in ["agent", "reviewer", "planner"] {
        std::fs::create_dir_all(home.join(user)).unwrap();
    }
    let script = dir.path().join("pi");
    std::fs::write(
        &script,
        r#"#!/bin/sh
set -eu
test "$PWD" = "$HOME"
test "$#" = 2
test "$1" = install
test "$TEST_PI_ENV" = configured
printf '%s\n' "$2" >> installs
echo sk-test >&2
test ! -e fail
mkdir -p .pi/agent
printf '{"packages":["%s"]}\n' "$2" > .pi/agent/settings.json
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        with_human(config);
        config.users.get_mut("alice").unwrap().host_user = "planner".into();
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        reviewer.agent = Some("custom".into());
        config.users.insert("reviewer".into(), reviewer.clone());
        config.users.insert("second".into(), reviewer);
        config.pi_rpc.command = script.display().to_string();
        config
            .pi_rpc
            .env
            .insert("TEST_PI_ENV".into(), "configured".into());
        config.pi_rpc.args = vec!["--model".into(), "configured-model".into()];
    });
    h.dispatcher
        .set_user_agent("reviewer", Some("custom".into()));
    let install = async |source: &str, status| {
        let body = pi_post(
            &h,
            "/admin/pi-install",
            "application/json",
            json!({"source":source}),
            status,
        )
        .await;
        serde_json::from_str::<Value>(&body).unwrap()
    };
    // A failed first account must not prevent a successful later install.
    std::fs::write(home.join("agent/fail"), "").unwrap();
    assert_eq!(
        install(
            " npm:@example/pi-tools@1.0.0 ",
            StatusCode::INTERNAL_SERVER_ERROR
        )
        .await,
        json!({"updated":["reviewer","second"],"failed":["default"]})
    );
    std::fs::remove_file(home.join("agent/fail")).unwrap();
    assert_eq!(
        install("git:example.org/team/tools@v1", StatusCode::OK).await,
        json!({"updated":["default","reviewer","second"],"failed":[]})
    );
    for user in ["agent", "reviewer"] {
        assert_eq!(
            std::fs::read_to_string(home.join(user).join("installs")).unwrap(),
            "npm:@example/pi-tools@1.0.0\ngit:example.org/team/tools@v1\n"
        );
    }
    assert!(!home.join("planner/installs").exists());
    assert!(h.sessions.user_settings("default").is_empty());
    assert_eq!(
        h.dispatcher.user_agent("reviewer").as_deref(),
        Some("custom")
    );
}

#[tokio::test]
async fn admin_pi_install_and_update_without_credentials_when_auth_is_off() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("pi");
    std::fs::write(
        &script,
        r#"#!/bin/sh
set -eu
test "$PWD" = "$HOME"
test "$#" = 2
printf '%s %s\n' "$1" "$2" >> calls
case "$1" in
    install)
        mkdir -p .pi/agent
        printf '{"packages":["%s"]}\n' "$2" > .pi/agent/settings.json ;;
    update)
        test ! -e fail
        if test -e unregister; then echo '{}' > .pi/agent/settings.json; fi ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        config.auth = false;
        config.admin_token = None;
        config.pi_rpc.command = script.display().to_string();
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("reviewer".into(), reviewer.clone());
        config.users.insert("second".into(), reviewer);
    });
    let agent = dir.path().join("home/agent");
    let reviewer = dir.path().join("home/reviewer");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(reviewer.join(".pi/agent")).unwrap();
    let settings = reviewer.join(".pi/agent/settings.json");
    let source = "npm:@example/tools";
    let filtered = json!({"packages":["npm:other", {"source":source, "skills":[]}]}).to_string();
    std::fs::write(&settings, &filtered).unwrap();
    let submit = async |source: &str, status| {
        let request = Request::post("/admin/pi-install")
            .header("content-type", "application/json")
            .body(Body::from(json!({"source":source}).to_string()))
            .unwrap();
        let response = h.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
        serde_json::from_str::<Value>(&body_text(response).await).unwrap()
    };
    let success = json!({"updated":["default","reviewer","second"],"failed":[]});
    let partial = json!({"updated":["default"],"failed":["reviewer","second"]});
    assert_eq!(submit(source, StatusCode::OK).await, success);
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), filtered);
    // Neither a failed update nor lost registration should fall back to install.
    for marker in ["fail", "unregister"] {
        std::fs::write(reviewer.join(marker), "").unwrap();
        assert_eq!(
            submit(source, StatusCode::INTERNAL_SERVER_ERROR).await,
            partial
        );
        std::fs::remove_file(reviewer.join(marker)).unwrap();
    }
    // A failed settings check must not be mistaken for a missing package.
    std::fs::write(&settings, "broken").unwrap();
    assert_eq!(
        submit(source, StatusCode::INTERNAL_SERVER_ERROR).await,
        partial
    );
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "broken");
    // A new pin must be registered with install. Updating would keep the old pin.
    std::fs::write(&settings, r#"{"packages":["npm:@example/tools@1.0.0"]}"#).unwrap();
    assert_eq!(
        submit("npm:@example/tools@2.0.0", StatusCode::OK).await,
        success
    );
    // Pass Pi's unscoped npm source unchanged on both install and update.
    let unscoped = "npm:pi-shylock-distro";
    assert_eq!(submit(unscoped, StatusCode::OK).await, success);
    assert_eq!(submit(unscoped, StatusCode::OK).await, success);
    for (home, first) in [(&agent, "install"), (&reviewer, "update")] {
        let updates = if home == &agent { 3 } else { 2 };
        let expected = format!("{first} {source}\n")
            + &format!("update {source}\n").repeat(updates)
            + &format!("install {source}@2.0.0\n")
            + &format!("install {unscoped}\nupdate {unscoped}\n");
        assert_eq!(
            std::fs::read_to_string(home.join("calls")).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn admin_pi_install_repairs_missing_and_mismatched_registered_npm_pins() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("pi");
    // Like Pi, update silently skips exact npm versions. Install restores them.
    std::fs::write(
        &script,
        r#"#!/bin/sh
set -eu
test "$#" = 2
if test "$1" = install; then printf '%s' "$2" > installed; fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        config.pi_rpc.command = script.display().to_string();
    });
    let home = dir.path().join("home/agent");
    std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
    let settings = home.join(".pi/agent/settings.json");
    let installed = home.join("installed");
    for source in ["npm:tools@1.0.0", "npm:@example/tools@v1.2.3-beta.1"] {
        let original = json!({
            "defaultModel":"unchanged",
            "packages":["npm:other", {"source":source, "skills":[]}]
        })
        .to_string();
        std::fs::write(&settings, &original).unwrap();
        for wrong_version in [false, true] {
            if wrong_version {
                std::fs::write(&installed, "2.0.0").unwrap();
            }
            pi_post(
                &h,
                "/admin/pi-install",
                "application/json",
                json!({"source":source}),
                StatusCode::OK,
            )
            .await;
            assert_eq!(std::fs::read_to_string(&installed).unwrap(), source);
            assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);
            std::fs::remove_file(&installed).unwrap();
        }
    }
}

#[tokio::test]
async fn admin_pi_install_reports_offline_updates_for_all_users_sharing_an_account() {
    for (flag, offline) in [("1", true), ("True", true), ("yES", true), ("false", false)] {
        let dir = tempfile::tempdir().unwrap();
        let h = harness_with(dir.path(), |config| {
            // Pi exits successfully even when it skips an offline update.
            config.pi_rpc.command = "/bin/true".into();
            config.pi_rpc.env.insert("PI_OFFLINE".into(), flag.into());
            let mut reviewer = config.users["default"].clone();
            reviewer.role = UserRole::Reviewer;
            config.users.insert("reviewer".into(), reviewer);
        });
        let agent = dir.path().join("home/agent/.pi/agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("settings.json"), r#"{"packages":["npm:tools"]}"#).unwrap();
        let (status, expected) = if offline {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"updated":[],"failed":["default","reviewer"]}),
            )
        } else {
            (
                StatusCode::OK,
                json!({"updated":["default","reviewer"],"failed":[]}),
            )
        };
        let body = pi_post(
            &h,
            "/admin/pi-install",
            "application/json",
            json!({"source":"npm:tools"}),
            status,
        )
        .await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
    }
}

#[tokio::test]
async fn admin_pi_install_skips_accounts_with_any_malformed_package_entry() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("pi");
    std::fs::write(&script, "#!/bin/sh\ntouch called\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        config.pi_rpc.command = script.display().to_string();
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("reviewer".into(), reviewer.clone());
        config.users.insert("second".into(), reviewer);
    });
    let agent = dir.path().join("home/agent");
    let reviewer = dir.path().join("home/reviewer");
    for home in [&agent, &reviewer] {
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
    }
    let npm = "npm:tools@1.0.0";
    let git = "git:example.org/team/tools@v2";
    let healthy = json!({"packages":[npm, {"source":git, "skills":[]}]});
    std::fs::write(agent.join(".pi/agent/settings.json"), healthy.to_string()).unwrap();
    for (source, packages) in [
        (npm, json!([npm, null])),
        (npm, json!([{}, {"source":npm}])),
        (npm, json!([npm, {"source":42}])),
        (git, json!(["git:example.org/team/tools@v1", {}])),
        (git, json!([null])),
    ] {
        std::fs::write(
            reviewer.join(".pi/agent/settings.json"),
            json!({"packages":packages}).to_string(),
        )
        .unwrap();
        let body = pi_post(
            &h,
            "/admin/pi-install",
            "application/json",
            json!({"source":source}),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"updated":["default"],"failed":["reviewer","second"]})
        );
        assert!(!reviewer.join("called").exists());
        // Require a fresh invocation for the healthy account on every request.
        std::fs::remove_file(agent.join("called")).unwrap();
    }
}

#[tokio::test]
async fn admin_pi_install_checks_registration_for_each_account_even_on_zero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        // Simulate Pi exiting successfully without updating settings.
        config.pi_rpc.command = "/bin/true".into();
        let mut reviewer = config.users["default"].clone();
        reviewer.role = UserRole::Reviewer;
        reviewer.host_user = "reviewer".into();
        config.users.insert("reviewer".into(), reviewer.clone());
        config.users.insert("second".into(), reviewer);
    });
    let agent = dir.path().join("home/agent/.pi/agent");
    let reviewer = dir.path().join("home/reviewer/.pi/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::create_dir_all(&reviewer).unwrap();
    let source = "npm:tools@2.0.0";
    // Pi also supports package entries with resource filters.
    let registered = json!({"packages":["npm:other", {"source":source, "skills":[]}]}).to_string();
    std::fs::write(agent.join("settings.json"), &registered).unwrap();
    let install = async |status| {
        let body = pi_post(
            &h,
            "/admin/pi-install",
            "application/json",
            json!({"source":source}),
            status,
        )
        .await;
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let settings = reviewer.join("settings.json");
    for contents in [
        None,
        Some("broken"),
        Some(r#"{"defaultModel":"unchanged"}"#),
        Some(r#"{"packages":["npm:tools@1.0.0"]}"#),
        Some(r#"{"packages":{"npm:tools@2.0.0":true}}"#),
    ] {
        if let Some(contents) = contents {
            std::fs::write(&settings, contents).unwrap();
        }
        assert_eq!(
            install(StatusCode::INTERNAL_SERVER_ERROR).await,
            json!({"updated":["default"],"failed":["reviewer","second"]})
        );
    }
    std::fs::remove_file(&settings).unwrap();
    std::fs::create_dir(&settings).unwrap();
    assert_eq!(
        install(StatusCode::INTERNAL_SERVER_ERROR).await,
        json!({"updated":["default"],"failed":["reviewer","second"]})
    );
    std::fs::remove_dir(&settings).unwrap();
    std::fs::write(&settings, &registered).unwrap();
    assert_eq!(
        install(StatusCode::OK).await,
        json!({"updated":["default","reviewer","second"],"failed":[]})
    );
}

#[tokio::test(start_paused = true)]
async fn admin_pi_install_blocks_overlapping_changes_and_times_out() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    let script = dir.path().join("pi");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 300\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = harness_with(dir.path(), |config| {
        config.pi_rpc.command = script.display().to_string();
    });
    let install = |status| {
        pi_post(
            &h,
            "/admin/pi-install",
            "application/json",
            json!({"source":"npm:tools"}),
            status,
        )
    };
    let start = tokio::time::Instant::now();
    let (result, _, _) = tokio::join!(
        biased;
        install(StatusCode::INTERNAL_SERVER_ERROR),
        install(StatusCode::CONFLICT),
        pi_login(&h, "application/json", json!({"api_key":"sk-test"}), StatusCode::CONFLICT)
    );
    assert_eq!(start.elapsed(), Duration::from_secs(120));
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!({"updated":[],"failed":["default"]})
    );
}

#[tokio::test]
async fn admin_pi_install_requires_one_remote_source_and_default_agent_directory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home/agent");
    std::fs::create_dir_all(&home).unwrap();
    let h = harness_with(dir.path(), |config| {
        // The first argument would leave an "install" marker if validation ran too late.
        config.pi_rpc.command = "/usr/bin/touch".into()
    });
    let path = "/admin/pi-install";
    for source in [
        "",
        "   ",
        "--local",
        "./extension",
        "file:/tmp/extension",
        "pi-shylock-distro",
        "npm:",
        "npm:--help",
        "npm:pkg --local",
        "npm:foo@file:bar",
        "npm:bundle.tgz",
        "npm:bundle.TaR.Gz",
        "npm:bundle.TAR",
        "npm:tools@bundle.tgz",
        "npm:tools@bundle.TGZ",
        "npm:tools@bundle.tar.gz",
        "npm:@example/tools@bundle.tAr",
        "npm:@example/tools@bundle.TaR.GZ",
        "npm:foo\nbar",
        "npm:foo;echo",
        "git:../org/repo",
        "https://example.org/org/../repo",
        "https://sk-test@example.org/org/repo",
        &format!("npm:{}", "x".repeat(509)),
    ] {
        let message = pi_post(
            &h,
            path,
            "application/json",
            json!({"source":source}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(message.contains("npm:pi-shylock-distro"));
    }
    pi_post(
        &h,
        path,
        "application/json",
        json!({"source":"npm:tools","user":"default"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    pi_post(
        &h,
        path,
        "text/plain",
        json!({"source":"npm:tools"}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(!home.join("install").exists());
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        config
            .pi_rpc
            .env
            .insert("PI_CODING_AGENT_DIR".into(), "/shared".into());
    });
    pi_post(
        &h,
        path,
        "application/json",
        json!({"source":"https://example.org/org/repo"}),
        StatusCode::CONFLICT,
    )
    .await;
}

#[tokio::test]
async fn admin_rejects_anonymous_invalid_and_disabled_credentials_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        let user = config.users.get_mut("default").unwrap();
        user.agent = Some("codex".into());
        user.agent_model = Some("configured-model".into());
    });
    h.agents
        .mark_unavailable("custom", Duration::from_secs(3600));
    let before = state_fingerprint(dir.path());
    let ranking = h.agents.ordered_names();
    for credential in [
        None,
        Some("Bearer wrong"),
        Some("Basic b3BlcmF0b3I6d3Jvbmc="),
    ] {
        for (path, body) in [
            ("/admin/reset-cooldown", json!({"agent":"custom"})),
            ("/admin/agent-ranking", json!({"agents":["codex","custom"]})),
            ("/admin/terminate-thread", json!({"key":"thread"})),
            (
                "/admin/agent-settings",
                json!({"user":"default","model":"attacker"}),
            ),
            ("/admin/agent-models", json!({"user":"default"})),
            ("/admin/users", json!({})),
            ("/admin/pi-login", json!({"api_key":"sk-test"})),
            ("/admin/pi-install", json!({"source":"npm:tools"})),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json");
            if let Some(credential) = credential {
                request = request.header("authorization", credential);
            }
            let response = h
                .app
                .clone()
                .oneshot(request.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }
    assert_eq!(state_fingerprint(dir.path()), before);
    assert_eq!(h.agents.ordered_names(), ranking);
    assert!(!h.agents.is_available("custom"));
    for path in ["/admin", "/admin/snapshot"] {
        let response = h
            .app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(response.headers().contains_key("www-authenticate"));
    }
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/snapshot")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let snapshot: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(snapshot["repository"], "");
    assert_eq!(snapshot["agents"][0]["priority"], 1);
    assert_eq!(snapshot["users"][0]["id"], "default");
    assert_eq!(snapshot["users"][0]["configured_agent"], "codex");
    assert_eq!(snapshot["users"][0]["configured_model"], "configured-model");
    assert!(snapshot["users"][0].get("token").is_none());
    assert!(snapshot["users"][0].get("host_user").is_none());

    use base64::Engine;
    let basic = base64::engine::general_purpose::STANDARD.encode("operator:test-operator-token");
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/reset-cooldown")
                .header("authorization", format!("Basic {basic}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"agent":"custom"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(h.agents.is_available("custom"));

    for token in [None, Some(String::new())] {
        let disabled_dir = tempfile::tempdir().unwrap();
        let disabled = harness_with(disabled_dir.path(), |config| config.admin_token = token);
        let response = disabled
            .app
            .oneshot(
                Request::builder()
                    .uri("/admin")
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn routing_extracts_options_from_the_eligible_mention_and_preserves_task_code() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    for prefix in [
        "",
        "`@shylock-bot --model=quoted-model example`",
        "```text\n@shylock-bot --model=quoted-model example\n```",
        "    @shylock-bot --model=quoted-model example\n",
        "@shylock-bot-other unrelated",
        "@shylock-bot.other unrelated",
        "user@shylock-bot unrelated",
    ] {
        let mut payload: Value = serde_json::from_str(PAYLOAD).unwrap();
        payload["comment"]["body"] = json!(format!(
            "{prefix}\n\n@shylock-bot --agent=custom --model=requested-model --effort=high fix `@shylock-bot --model=example`\n```\ncode\n```"
        ));
        use forge_bot::forge::ForgeAdapter;
        let adapter =
            forge_bot::forge::forgejo::ForgejoAdapter::new(&forge_bot::config::ForgejoConfig {
                bot_username: Some("shylock-bot".into()),
                ..Default::default()
            });
        let message = adapter
            .parse(
                &{
                    let mut headers = axum::http::HeaderMap::new();
                    headers.insert("x-forgejo-event", "issue_comment".parse().unwrap());
                    headers
                },
                &serde_json::to_vec(&payload).unwrap(),
            )
            .unwrap()
            .remove(0);
        let routed = h.dispatcher.route(&message).unwrap();
        if !prefix.is_empty() {
            assert!(routed.is_none(), "{prefix}");
            continue;
        }
        let (mention, agent) = routed.unwrap();
        assert_eq!(agent, "custom");
        assert_eq!(
            mention.model.as_deref(),
            Some("requested-model"),
            "{prefix}"
        );
        assert_eq!(mention.effort.as_deref(), Some("high"));
        assert_eq!(
            mention.message,
            "fix `@shylock-bot --model=example`\n```\ncode\n```"
        );
    }
}

#[tokio::test]
async fn admin_auth_false_allows_access_and_mutation_without_credentials() {
    for token in [None, Some(String::new()), Some("operator-token".into())] {
        let dir = tempfile::tempdir().unwrap();
        let h = harness_with(dir.path(), |config| {
            config.auth = false;
            config.admin_token = token;
        });
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/users")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"login":"new","email":"new@example.org","host_user":"new"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let error = body_text(response).await;
        assert!(!error.contains("operator-token"));
        // The fixture passwd file blocks only requests for a Linux account.
        let enabled = std::env::var("FORGE_BOT_FORGEJO_ADMIN_TOKEN")
            .is_ok_and(|token| !token.trim().is_empty());
        let setup_error = if enabled {
            assert!(error.contains("default /etc/passwd"));
            ""
        } else {
            assert!(error.contains("FORGE_BOT_FORGEJO_ADMIN_TOKEN"));
            error.as_str()
        };
        let snapshot = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let data: Value = serde_json::from_str(&body_text(snapshot).await).unwrap();
        assert_eq!(data["provisioning"], enabled);
        assert_eq!(
            data["provisioning_error"],
            json!((!enabled).then_some(setup_error))
        );
        h.agents
            .mark_unavailable("custom", Duration::from_secs(3600));
        for credential in [None, Some("Bearer wrong")] {
            let mut request = Request::builder().uri("/admin");
            if let Some(credential) = credential {
                request = request.header("authorization", credential);
            }
            let response = h
                .app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key("www-authenticate"));
            let html = body_text(response).await;
            assert!(html.contains("<section>\n<h2>Create agent user</h2>"));
            assert!(html.contains("<button>Install or update for all agents</button>"));
            assert!(html.contains(r#"<p id="pi-install-result" role="status"></p>"#));
            assert!(html.contains(&format!("data-setup-error=\"{setup_error}\"")));
        }
        let response = h
            .app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/reset-cooldown")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"agent":"custom"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(h.agents.is_available("custom"));
    }
}

#[tokio::test]
async fn admin_clears_all_users_only_in_the_selected_repository() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    for repo in ["owner/project", "owner/project-two"] {
        for user in ["default", "reviewer"] {
            h.dispatcher
                .set_repository_settings(repo, user, Some(Default::default()))
                .unwrap();
        }
    }
    for (repository, expected) in [
        ("", StatusCode::BAD_REQUEST),
        ("owner", StatusCode::BAD_REQUEST),
        ("owner/project", StatusCode::NO_CONTENT),
    ] {
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/clear-repository-settings")
                    .header("authorization", "Bearer test-operator-token")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "repository": repository }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let reopened = SessionStore::open(dir.path()).unwrap();
        for user in ["default", "reviewer"] {
            let retained = expected != StatusCode::NO_CONTENT;
            assert_eq!(
                h.dispatcher
                    .repository_settings("owner/project", user)
                    .is_some(),
                retained
            );
            assert_eq!(
                reopened
                    .repository_settings("owner/project", user)
                    .is_some(),
                retained
            );
            assert!(
                reopened
                    .repository_settings("owner/project-two", user)
                    .is_some()
            );
        }
    }
}

#[tokio::test]
async fn admin_repository_settings_are_isolated_persisted_and_resettable() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path());
    let post = |app: axum::Router, value: serde_json::Value| async move {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/agent-settings")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    };
    let response = post(h.app.clone(), serde_json::json!({
        "user": "default", "repository": "owner/project", "agent": "custom", "model": "repo-model"
    })).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let saved = h
        .dispatcher
        .repository_settings("owner/project", "default")
        .unwrap();
    assert_eq!(saved.model.as_deref(), Some("repo-model"));
    assert!(
        h.dispatcher
            .repository_settings("other/project", "default")
            .is_none()
    );
    assert!(
        h.dispatcher
            .repository_settings("owner/project", "reviewer")
            .is_none()
    );
    assert!(h.dispatcher.user_settings("default").is_empty());
    let reopened = SessionStore::open(dir.path()).unwrap();
    assert_eq!(
        reopened.repository_settings("owner/project", "default"),
        Some(saved)
    );
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin?repository=owner%2Fproject")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_text(response).await;
    assert!(html.contains("value=\"owner/project\""));
    assert!(html.contains("value=\"repo-model\" selected"));
    for repository in ["../project", "owner/project/extra", "invalid"] {
        assert_eq!(
            post(
                h.app.clone(),
                serde_json::json!({"user":"default", "repository":repository})
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        post(
            h.app.clone(),
            serde_json::json!({"user":"default", "repository":"owner/project", "reset":true})
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert!(
        SessionStore::open(dir.path())
            .unwrap()
            .repository_settings("owner/project", "default")
            .is_none()
    );
    // Agent-only overrides must also survive a restart.
    assert_eq!(
        post(
            h.app.clone(),
            serde_json::json!({"user":"default", "repository":"owner/project", "agent":"custom"})
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        SessionStore::open(dir.path())
            .unwrap()
            .repository_settings("owner/project", "default")
            .unwrap()
            .agent
            .as_deref(),
        Some("custom")
    );
}

#[tokio::test]
async fn signed_inline_agent_handoff_on_older_review_without_polling_is_deduplicated() {
    let api = Router::new()
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/32/reviews",
            get(|| async { Json(json!([{"id":1140}, {"id":1141}])) }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/32/reviews/1141/comments",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/32/reviews/1140/comments",
            get(|| async { Json(json!([{"id":21044, "path":"src/lib.rs", "position":42}])) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, api).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        config.poller.enabled = false;
        let forge = config.forges.forgejo.as_mut().unwrap();
        forge.base_url = base;
        forge.token = Some("test-token".into());
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: None,
                agent_model: None,
                token: None,
            },
        );
    });
    let payload = json!({
        "action":"created",
        "issue":{"number":32, "pull_request":{}, "html_url":"http://forge.local/shylock/forge-bot/pulls/32"},
        "repository":{"full_name":"shylock/forge-bot"},
        "comment":{"id":21044, "body":"@reviewer --agent=custom review this head",
            "user":{"login":"shylock-bot"},
            "html_url":"http://forge.local/shylock/forge-bot/pulls/32#issuecomment-21044"}
    }).to_string();
    let mut accepted = Vec::new();
    for _ in 0..2 {
        let response = harness
            .app
            .clone()
            .oneshot(signed_request("issue_comment", &payload))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        accepted.push(serde_json::from_slice::<Value>(&body).unwrap()["accepted"].clone());
    }
    assert_eq!(accepted, vec![json!(1), json!(0)]);
    for _ in 0..200 {
        if harness
            .sessions
            .get("user:reviewer:forgejo:shylock/forge-bot:pr:32")
            .is_some_and(|s| s.runs.len() == 1 && s.runs[0].success == Some(true))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let session = harness
        .sessions
        .get("user:reviewer:forgejo:shylock/forge-bot:pr:32")
        .unwrap();
    assert_eq!(session.runs.len(), 1);
    assert_eq!(session.runs[0].success, Some(true));
    let prompt = session.runs[0].summary.as_deref().unwrap();
    snapshot_prompt("inline_handoff", &dir, prompt);
    server.abort();
}

#[tokio::test]
async fn admin_rejects_unknown_repository_scopes_without_saving() {
    struct RepositoryApi;
    #[async_trait::async_trait]
    impl forge_bot::forge_api::ForgeApi for RepositoryApi {
        async fn repository_exists(&self, repository: &str) -> forge_bot::error::Result<bool> {
            match repository {
                "owner/project" => Ok(true),
                "owner/unavailable" => Err(forge_bot::error::BotError::ForgeApi("offline".into())),
                _ => Ok(false),
            }
        }
        async fn post_comment(&self, _: &url::Url, _: &str) -> forge_bot::error::Result<()> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with_api(dir.path(), |_| {}, Arc::new(RepositoryApi));
    for (repository, expected) in [
        ("owner/projct", StatusCode::NOT_FOUND),
        ("owner/unavailable", StatusCode::BAD_GATEWAY),
        ("owner/project", StatusCode::OK),
    ] {
        let page = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/admin?repository={repository}"))
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), expected);
        if expected == StatusCode::NOT_FOUND {
            assert!(body_text(page).await.contains("Check the repository name"));
        }
        let saved = h.app.clone().oneshot(Request::builder()
            .method("POST").uri("/admin/agent-settings")
            .header("authorization", "Bearer test-operator-token")
            .header("content-type", "application/json")
            .body(Body::from(json!({"repository":repository, "user":"default", "agent":"codex", "effort":"low"}).to_string())).unwrap()).await.unwrap();
        assert_eq!(
            saved.status(),
            if expected == StatusCode::OK {
                StatusCode::NO_CONTENT
            } else {
                expected
            }
        );
        assert_eq!(
            SessionStore::open(dir.path())
                .unwrap()
                .repository_settings(repository, "default")
                .is_some(),
            expected == StatusCode::OK
        );
    }
    // An old typo can still be removed even if the repository no longer exists.
    h.dispatcher
        .set_repository_settings("owner/projct", "default", Some(Default::default()))
        .unwrap();
    let page = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin?repository=owner/projct")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let html = body_text(page).await;
    assert!(html.contains("Repository settings recovery"));
    assert!(html.contains("Check the repository name"));
    assert!(html.contains("data-repository=\"owner/projct\""));
    assert!(html.contains("data-reset-user=\"default\""));
    assert!(!html.contains("Save settings"));
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/snapshot?repository=owner/projct")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(snapshot["recovery_users"], json!(["default"]));
    assert!(
        snapshot["scope_error"]
            .as_str()
            .unwrap()
            .contains("Check the repository name")
    );
    assert!(snapshot.get("users").is_none());

    // Follow the reset-only page's action and verify its persisted result.
    let reset = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/agent-settings")
                .header("authorization", "Bearer test-operator-token")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"repository":"owner/projct", "user":"default", "reset":true})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::NO_CONTENT);
    assert!(
        h.dispatcher
            .repository_settings("owner/projct", "default")
            .is_none()
    );
}

#[tokio::test]
async fn admin_scope_uses_all_agent_credentials_but_saves_use_selected_user() {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let api = Router::new().route(
        "/api/v1/repos/owner/private",
        get(move |headers: axum::http::HeaderMap| {
            let recorded = recorded.clone();
            async move {
                let auth = headers
                    .get("authorization")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                recorded.lock().unwrap().push(auth.clone());
                if auth == "token reviewer-token" {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, api).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        // Use production construction of separate HTTP clients per user;
        // no agent process needs to be started by these admin requests.
        let passwd = config.executor.passwd_file.clone();
        config.executor = Default::default();
        config.executor.passwd_file = passwd;
        config.users.get_mut("default").unwrap().token = Some("default-token".into());
        config.users.insert(
            "reviewer".into(),
            UserConfig {
                role: UserRole::Reviewer,
                host_user: "reviewer".into(),
                agent: None,
                agent_model: None,
                token: Some("reviewer-token".into()),
            },
        );
        config.forges.forgejo.as_mut().unwrap().base_url = base;
    });
    let page = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin?repository=owner/private")
                .header("authorization", "Bearer test-operator-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(body_text(page).await.contains("Save settings"));
    assert_eq!(
        *calls.lock().unwrap(),
        ["token default-token", "token reviewer-token"]
    );
    for (user, expected) in [
        ("reviewer", StatusCode::NO_CONTENT),
        ("default", StatusCode::NOT_FOUND),
    ] {
        calls.lock().unwrap().clear();
        let response = h.app.clone().oneshot(Request::builder()
            .method("POST").uri("/admin/agent-settings")
            .header("authorization", "Bearer test-operator-token")
            .header("content-type", "application/json")
            .body(Body::from(json!({"repository":"owner/private", "user":user, "agent":"codex", "effort":"low"}).to_string())).unwrap()).await.unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(*calls.lock().unwrap(), [format!("token {user}-token")]);
        assert_eq!(
            h.dispatcher
                .repository_settings("owner/private", user)
                .is_some(),
            user == "reviewer"
        );
    }
    server.abort();
}

fn navigator_harness(
    dir: &std::path::Path,
    api: Arc<dyn forge_bot::forge_api::ForgeApi>,
    mode: &str,
) -> Harness {
    harness_with_api(
        dir,
        |config| {
            config.session.queue_capacity = 1;
            config.poller.enabled = false;
            config.policy.allow_all = false;
            config.policy.allowed_users = vec!["shylock".into()];
            config.policy.allowed_repos = vec!["shylock/forge-bot".into()];
            config.users.insert(
                "nav".into(),
                UserConfig {
                    role: UserRole::Navigator,
                    host_user: "planner".into(),
                    agent: Some("custom".into()),
                    agent_model: Some("configured".into()),
                    token: Some("nav-token".into()),
                },
            );
            if matches!(mode, "planner" | "orchestrator" | "fallback" | "game") {
                add_planner(config, "plan-bot");
                if mode == "orchestrator" {
                    add_planner(config, "forgejo-event");
                }
                if mode != "fallback" {
                    add_planner(config, "lead-bot");
                    config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
                }
            }
            for (id, user) in &mut config.users {
                if id != "nav" {
                    user.agent_model = Some("recipient".into());
                    if id != "default" {
                        user.token = Some("worker-token".into());
                    }
                }
            }
            let agent = config.agents.overrides.get_mut("custom").unwrap();
            agent.command = Some("sh".into());
            agent.env.insert("TRACE".into(), dir.display().to_string());
            agent.env.insert("MODE".into(), mode.into());
            agent.args = Some(vec!["-c".into(), r#"
            set -eu
            n=$FORGE_BOT_ISSUE_NUMBER
            prompt="$TRACE/$n"
            cat > "$prompt"
            echo "$n ${FORGEJO_TOKEN:-no-token} $* $FIXTURE_HOST_USER $FIXTURE_CONVERSATION" >> "$TRACE/sequence"
            if [ "$MODE" = long ]; then
                detail=$(printf '@shylock-bot --agent=custom %07000d end of evidence' 1)
            fi
            if grep -q '^Verify the delivery for round' "$prompt"; then
                while [ -e "$TRACE/hold-verification" ]; do sleep 0.02; done
                result=$MODE
                case $MODE in
                    game|round-eight) result=changed;;
                    steps|three-actions|early-*|final-continue)
                        result=satisfied
                        if [ -e "$TRACE/change-102" ] && grep -q 'Delegated work #102' "$prompt"; then result=changed; fi
                        if [ -e "$TRACE/change-104" ] && grep -q 'Delegated work #104' "$prompt"; then result=changed; fi
                        if [ -e "$TRACE/block-102" ] && grep -q 'Delegated work #102' "$prompt"; then result=blocked; fi
                        case $MODE in early-change|early-continue|early-research) result=changed;; esac
                        if [ "$MODE" = early-block ]; then result=blocked; fi
                        ;;
                    shared*)
                        if grep -q 'Delegated work #104' "$prompt"; then
                            cp "$prompt" "$TRACE/verify-104"
                            result=changed
                            if [ "$MODE" = shared-blocked ]; then result=blocked; fi
                        else
                            cp "$prompt" "$TRACE/verify-108"
                            result=satisfied
                        fi;;
                esac
                if [ "$result" = twice ]; then result=changed; fi
                if [ "$result" = malformed ]; then echo invalid; exit; fi
                if [ "$result" = long ]; then
                    printf '{"result":"satisfied","findings":"verified","evidence":"%s"}' "$detail"
                    exit
                fi
                if [ "$result" = blank ]; then
                    echo '{"result":"satisfied","findings":"ok","evidence":" "}'
                    exit
                fi
                printf '{"result":"%s","findings":"verified delivery","evidence":"tested shorter route and optional early combat"}' "$result"
                exit
            fi
            case "$FIXTURE_CONVERSATION" in
                *:navigator:*) ;;
                *) echo "Checked the implementation."; exit;;
            esac
            case $MODE in
                cancel) exec sleep 30;;
                delayed_failure) while [ ! -f "$TRACE/fail" ]; do sleep 0.02; done; exit 1;;
                fail) exit 1;;
                retry) if [ "$n" = 101 ]; then exit 1; fi; MODE=none;;
            esac
            decision=''
            scope=none
            next_action="action from $n"
            case $MODE:$n in
                game:101)
                    scope=lead-bot
                    next_action='Reduce mandatory mini-games. Add enemies and battles. Verify progression.';;
                steps:101|steps:103|three-actions:*|early-*:101|round-eight:123) scope=shylock-bot;;
            esac
            if grep -q 'Include "decision"' "$prompt" && [ "$MODE" != missing ]; then
                scope=shylock-bot
                case $MODE in
                    changed|final-continue) if [ "$n" -gt 103 ]; then scope=none; fi;;
                    two-rounds|continue-twice) if [ "$n" = 103 ]; then scope=none; fi;;
                    steps|early-*|game|round-eight|conflict|research) scope=none;;
                    twice|shared*) if [ "$n" -gt 107 ]; then scope=none; fi;;
                    planner|fallback) scope=plan-bot;;
                    orchestrator) scope=lead-bot;;
                    none|invalid) scope=$MODE;;
                esac
                case $MODE in
                    orchestrator|fallback|bare)
                        next_action='1. Keep the companion visible during reversals. 2. Fix NPC spacing near the seller.';;
                esac
                decision=',"decision":"enough"'
                case $MODE:$n in
                    continue:103|continue-twice:103|final-continue:103|early-continue:104) decision=',"decision":"continue"';;
                esac
            fi
            status=unmet
            if [ "$scope" = none ]; then status=satisfied; fi
            case $MODE:$n in
                research:*|early-research:104) status=research_only;;
                conflict:103) status=unmet; next_action='Reduce mandatory mini-games. Add enemies and battles.';;
            esac
            decision=$decision',"scope":"'$scope'","goal_status":"'$status'"'
            if [ "$MODE" = long ]; then
                printf '{"findings":"Outcome verified. %s","next_action":"Check setup. %s","evidence":"%s","limitations":"local"%s}' "$detail" "$detail" "$detail" "$decision"
                exit
            fi
            printf '{"findings":"finding %s","next_action":"%s","evidence":"source","limitations":"small sample"%s}' "$n" "$next_action" "$decision"
        "#.into(),"script".into()]);
        },
        api,
    )
}

fn nav_payload(options: &str) -> String {
    PAYLOAD.replace(
        "@shylock-bot --agent=custom please do the thing",
        &format!("@nav --model=chosen {options} --agent=custom improve setup"),
    )
}

async fn navigator_request(h: &Harness, db: &Workflow, id: u64, goal: &str, options: &str) {
    navigator_command(
        h,
        db,
        id,
        &format!("@nav --model=chosen {options} --agent=custom {goal}"),
    )
    .await;
}

async fn navigator_command(h: &Harness, db: &Workflow, id: u64, body: &str) {
    let mut event: Value = serde_json::from_str(&nav_payload("")).unwrap();
    event["comment"]["id"] = json!(id);
    event["comment"]["html_url"] = json!(format!(
        "http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-{id}"
    ));
    event["comment"]["body"] = json!(body);
    {
        let mut s = db.0.lock().unwrap();
        if let Some(title) = s["issues"]["1"]["title"].as_str() {
            event["issue"]["title"] = json!(title);
        }
        if s["navigator"] != true {
            s["issues"]["1"]["assignees"] = json!([]);
            s["deps"]["1"] = json!([]);
            s["deps"]["3"] = json!([]);
            s["navigator"] = json!(true);
        }
        s["comments"]["1"]
            .as_array_mut()
            .unwrap()
            .push(event["comment"].clone());
    }
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    assert_idle(h).await;
}

async fn lose_verdict_response(h: &Harness, db: &Workflow, work: u64) {
    db.0.lock().unwrap()["lose_acceptance"] = json!(true);
    let event = json!({"action":"closed","issue":{"number":work},"repository":{"full_name":"shylock/forge-bot"}});
    accepted(&h.app, "issues", &event.to_string()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            // The worker can be idle while an obsolete sibling is still queued.
            let capacity = h.dispatcher.capacity();
            if db.0.lock().unwrap()["lose_acceptance"] == false
                && capacity.busy == 0
                && capacity.queued == 0
                && let [job] = h.sessions.pending_jobs().unwrap().as_slice()
            {
                let checkpoint = serde_json::to_value(&job.navigator).unwrap();
                assert_eq!(checkpoint["work"], work);
                assert!(checkpoint["phase"]["Verified"].is_object());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected only the lost verdict checkpoint after the queue drained");
}

#[tokio::test]
async fn navigator_hands_off_unmet_parent_goal_at_first_assessment() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "game");
    let title = "Avoid repetitive mini-games, add more enemies and more battles";
    db.0.lock().unwrap()["issues"]["1"]["title"] = json!(title);
    navigator_command(&h, &db, 77, "@nav do it").await;
    let prompt = std::fs::read_to_string(dir.path().join("101")).unwrap();
    assert!(prompt.contains(title) && prompt.contains("Requested work:\ndo it"));
    assert!(prompt.contains(r#""lead-bot" for long or multi-task work"#));
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(s["deps"]["1"], json!([102]));
        assert_eq!(s["issues"]["101"]["state"], "closed");
        assert!(
            s["comments"]["101"]
                .to_string()
                .contains("Unmet. Implementation required.")
        );
        assert_eq!(
            s["issues"]["102"]["assignees"],
            json!([{"login":"lead-bot"}])
        );
        assert!(
            s["issues"]["102"]["body"].as_str().unwrap().contains(
                "Reduce mandatory mini-games. Add enemies and battles. Verify progression."
            )
        );
        let posts = s["comments"]["102"].as_array().unwrap();
        assert_eq!(posts.len(), 1);
        assert!(
            posts[0]["body"]
                .as_str()
                .unwrap()
                .starts_with("@lead-bot Coordinate")
        );
        assert!(s["issues"]["103"].is_null());
    }
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert_eq!(
        trace
            .lines()
            .map(|line| line.split_once(' ').unwrap().0)
            .collect::<Vec<_>>(),
        ["101", "1", "103", "104"]
    );
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["1"]["state"], "closed");
    assert_eq!(s["deps"]["1"], json!([102]));
    server.abort();
}

#[tokio::test]
async fn navigator_finishes_round_eight_after_verified_step_two_across_restart() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "round-eight");
    let h = start();
    navigator_request(&h, &db, 77, "Improve combat", "--min_round=8").await;
    // Seven full rounds, then step two delegates #124. Lose the response
    // after Navigator posts the changed verdict, before it starts step three.
    assert_eq!(db.0.lock().unwrap()["deps"]["1"], json!([124]));
    set_navigator_work(&db, 124, Some(20));
    lose_verdict_response(&h, &db, 124).await;
    drop(h);
    let restarted = start();
    assert_idle(&restarted).await;
    closed_event(&restarted, 124).await;
    let s = db.0.lock().unwrap();
    assert!(
        s["issues"]["125"]["title"]
            .as_str()
            .unwrap()
            .contains("round 8, step 3")
    );
    assert_eq!(s["issues"]["125"]["state"], "closed");
    assert!(s["issues"]["126"].is_null());
    let notes = s["comments"]["1"].to_string();
    assert_eq!(notes.matches("Work #124 —").count(), 1);
    assert_eq!(
        notes.matches("Navigator finished after 8 round(s)").count(),
        1
    );
    assert_eq!(s["issues"]["1"]["state"], "closed");
    assert_eq!(
        s["closed"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|id| **id == "1")
            .count(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn navigator_requires_a_consistent_no_handoff_reason_before_closing() {
    for (mode, goal, options, closed) in [
        ("conflict", "Add enemies and battles", "", false),
        (
            "conflict",
            "Add enemies and battles",
            "--max_round=1",
            false,
        ),
        ("none", "Ensure the game has battles", "", true),
        ("research", "Research only: assess combat variety", "", true),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), mode);
        navigator_request(&h, &db, 77, goal, options).await;
        let s = db.0.lock().unwrap();
        assert_eq!(s["deps"]["1"], json!([]));
        assert!(s["issues"]["104"].is_null());
        assert_eq!(
            s["issues"]["1"]["state"],
            if closed { "closed" } else { "open" }
        );
        let notes = s["comments"]["1"].to_string();
        assert_eq!(notes.contains("Navigator finished"), closed);
        if closed {
            let status = if mode == "research" {
                "Research only."
            } else {
                "Already satisfied."
            };
            assert!(s["comments"]["103"].to_string().contains(status));
        } else {
            for issue in ["1", "103"] {
                let notes = s["comments"][issue].to_string();
                assert_eq!(
                    notes
                        .matches("goal_status is unmet but scope is none")
                        .count(),
                    1
                );
                assert!(notes.contains("A handoff is required. The goal remains open"));
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn navigator_waits_for_each_step_and_resumes_once_without_prior_context() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "steps");
    let h = start();
    let goal = "Improve onboarding";
    navigator_request(&h, &db, 77, goal, "--ascension=-2").await;
    for (step, work) in [(1, 102), (2, 104)] {
        {
            let mut s = db.0.lock().unwrap();
            let report = (work - 1).to_string();
            let key = work.to_string();
            assert_eq!(s["issues"]["1"]["state"], "open");
            assert_eq!(s["issues"]["1"]["assignees"], json!([{"login":"nav"}]));
            assert_eq!(s["issues"][&report]["state"], "closed");
            assert_eq!(s["issues"][&key]["state"], "open");
            assert_eq!(
                s["issues"][&key]["assignees"],
                json!([{"login":"shylock-bot"}])
            );
            assert_eq!(s["deps"]["1"], json!(&[102, 104][..step]));
            assert!(s["issues"][(work + 1).to_string()].is_null());
            let body = s["issues"][&key]["body"].as_str().unwrap();
            assert!(body.contains(&format!("step report #{report}")));
            assert!(body.contains(&format!("action from {report}")));
            assert_eq!(body.contains("#101"), step == 1);
            let posts = s["comments"][&key].as_array().unwrap();
            assert_eq!(posts.len(), 1);
            assert!(
                posts[0]["body"]
                    .as_str()
                    .unwrap()
                    .starts_with("@shylock-bot --ascension=-2 ")
            );
            s["issues"][&key]["state"] = json!("closed");
            s["issues"][&key]["closed_at"] = json!("2026-12-20T00:00:00Z");
        }
        // Simulate losing the first response after the verdict was published.
        if step == 1 {
            lose_verdict_response(&h, &db, work).await;
        }
        let restarted = start();
        assert_idle(&restarted).await;
        closed_event(&restarted, work).await;
        closed_event(&restarted, work).await;
        let verify = std::fs::read_to_string(dir.path().join("1")).unwrap();
        assert!(verify.contains(&format!("round 1, step {step}")));
        assert!(verify.contains(&format!("finding {}", work - 1)));
        assert_eq!(verify.contains("finding 101"), step == 1);
        let n = (work + 1).to_string();
        let prompt = std::fs::read_to_string(dir.path().join(&n)).unwrap();
        assert!(prompt.contains(goal) && prompt.contains(&format!("Round 1, step {}", step + 1)));
        let s = db.0.lock().unwrap();
        for text in [prompt.as_str(), s["issues"][&n]["body"].as_str().unwrap()] {
            for prior in [
                "finding ",
                "action from ",
                "Delegated work",
                "verified delivery",
                "optional early combat",
                "#101",
                "#102",
            ] {
                assert!(!text.contains(prior), "{text}");
            }
        }
    }
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert_eq!(
        trace
            .lines()
            .map(|line| line.split_once(' ').unwrap().0)
            .collect::<Vec<_>>(),
        ["101", "1", "103", "1", "105"]
    );
    assert!(trace.lines().all(|line| line.contains("--model chosen")));
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["1"]["state"], "closed");
    assert_eq!(s["deps"]["1"], json!([102, 104]));
    server.abort();
}

#[tokio::test]
async fn navigator_respects_blockers_and_round_bounds_across_step_handoffs() {
    for (mode, options, work, last, closed) in [
        ("early-block", "", 102, 102, false),
        ("early-change", "--max_round=1", 102, 104, false),
        ("early-change", "", 102, 104, true),
        ("early-change", "--min_round=2", 102, 107, true),
        ("early-continue", "", 102, 107, true),
        ("early-research", "", 102, 107, true),
        ("early-satisfied", "--max_round=1", 102, 104, true),
        ("final-continue", "", 104, 107, true),
        ("final-continue", "--max_round=1", 104, 104, true),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), mode);
        navigator_request(&h, &db, 77, "Check setup", options).await;
        {
            let mut s = db.0.lock().unwrap();
            assert_eq!(s["deps"]["1"], json!([work]));
            assert!(s["issues"][(work + 1).to_string()].is_null());
            s["issues"][work.to_string()]["state"] = json!("closed");
        }
        closed_event(&h, work).await;
        closed_event(&h, work).await;
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["1"]["state"],
            if closed { "closed" } else { "open" },
            "{mode} {options}"
        );
        assert_eq!(s["issues"][last.to_string()]["state"], "closed", "{mode}");
        assert!(s["issues"][(last + 1).to_string()].is_null());
        if !closed {
            let notice = if mode == "early-block" {
                "Acceptance is blocked"
            } else {
                "limit prevents reassessment"
            };
            assert!(
                s["comments"]["1"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["body"].as_str().unwrap().contains(notice))
            );
        }
        server.abort();
    }
}

fn set_navigator_work(db: &Workflow, work: u64, day: Option<u8>) {
    let mut s = db.0.lock().unwrap();
    let issue = &mut s["issues"][work.to_string()];
    issue["state"] = json!(if day.is_some() { "closed" } else { "open" });
    issue["closed_at"] = json!(day.map(|d| format!("2026-12-{d:02}T00:00:00Z")));
}

async fn reclose_navigator_predecessor(blocked: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    let h = start();
    navigator_request(&h, &db, 77, "Improve onboarding", "").await;
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    assert_eq!(db.0.lock().unwrap()["deps"]["1"], json!([102, 104]));
    set_navigator_work(&db, 102, None);
    if blocked {
        std::fs::write(dir.path().join("block-102"), "").unwrap();
    }
    set_navigator_work(&db, 102, Some(21));
    closed_event(&h, 102).await;
    set_navigator_work(&db, 104, Some(22));
    closed_event(&h, 104).await;
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        let verdicts = s["comments"]["1"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["body"].as_str())
            .filter(|body| body.starts_with("Work #102 "))
            .collect::<Vec<_>>();
        assert_eq!(verdicts.len(), 2);
        assert_eq!(verdicts[1].contains("Acceptance is blocked"), blocked);
        assert_eq!(
            s["issues"]["105"].is_null(),
            blocked,
            "unexpected step three"
        );
    }
    if blocked {
        std::fs::remove_file(dir.path().join("block-102")).unwrap();
        set_navigator_work(&db, 102, None);
        set_navigator_work(&db, 102, Some(23));
        closed_event(&h, 102).await;
    }
    let restarted = start();
    closed_event(&restarted, 104).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["deps"]["1"], json!([102, 104, 106]));
    assert!(
        s["issues"]["105"]["title"]
            .as_str()
            .unwrap()
            .contains("step 3")
    );
    assert_eq!(s["comments"]["106"].as_array().unwrap().len(), 1);
    assert!(s["issues"]["107"].is_null());
    server.abort();
}

#[tokio::test]
async fn navigator_reclosed_predecessor_blocks_later_delivery() {
    reclose_navigator_predecessor(true).await;
}

#[tokio::test]
async fn navigator_reclosed_predecessor_cannot_duplicate_a_later_step() {
    reclose_navigator_predecessor(false).await;
}

#[tokio::test]
async fn navigator_selection_failure_during_admission_keeps_both_locks_usable() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    let payload = nav_payload("--follow-up");
    db.0.lock().unwrap()["hide_selections_after_history"] = json!(dir.path());
    // The first lookup succeeds. Fetching the history makes the recheck
    // fail with both admission locks held.
    let response = h
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(db.0.lock().unwrap()["hide_selections_after_history"].is_null());
    let plain = PAYLOAD.replace("--agent=custom ", "");
    let response = h
        .app
        .clone()
        .oneshot(signed_request("issue_comment", &plain))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    database(dir.path())
        .execute_batch("ALTER TABLE offline RENAME TO conversation_selections")
        .unwrap();
    assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
    assert_idle(&h).await;
    let mut other: Value = serde_json::from_str(PAYLOAD).unwrap();
    other["issue"]["number"] = json!(3);
    other["issue"]["html_url"] = json!("http://forge.local:3000/shylock/forge-bot/issues/3");
    other["comment"]["id"] = json!(78);
    other["comment"]["html_url"] =
        json!("http://forge.local:3000/shylock/forge-bot/issues/3#issuecomment-78");
    assert_eq!(
        accepted(&h.app, "issue_comment", &other.to_string()).await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(h.sessions.list().len(), 2);
    server.abort();
}

#[tokio::test]
async fn navigator_discussion_cannot_authorize_acceptance_via_a_plain_reply() {
    for linked_pr in [false, true] {
        check_navigator_discussion_authority(linked_pr).await;
    }
}

async fn check_navigator_discussion_authority(linked_pr: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    let discussion = "@nav --follow-up What's pending?";
    if linked_pr {
        let pr = review_event(77, 7, "shylock", discussion);
        assert_eq!(accepted(&h.app, "issue_comment", &pr).await, 1);
        assert_idle(&h).await;
    } else {
        navigator_command(&h, &db, 77, discussion).await;
    }
    navigator_command(&h, &db, 78, "@nav Tell me more").await;
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["assignees"] = json!([{"login":"nav"}]);
        s["deps"]["1"] = json!([2]);
        s["issues"]["2"]["state"] = json!("closed");
    }
    closed_event(&h, 2).await;
    let session = h
        .sessions
        .get("user:nav:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(session.runs.len(), 2);
    assert_eq!(session.runs[1].message.as_deref(), Some("Tell me more"));
    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), "steps");
    closed_event(&restarted, 2).await;
    assert!(restarted.sessions.list().is_empty());
    server.abort();
}

#[tokio::test]
async fn navigator_plain_request_requires_its_own_research_report_for_acceptance() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "none");
    navigator_command(&h, &db, 77, "@nav Check setup").await;
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["1"]["state"] = json!("open");
        s["issues"]["1"]["assignees"] = json!([{"login":"nav"}]);
        s["deps"]["1"] = json!([2]);
        s["issues"]["2"]["state"] = json!("closed");
        s["comments"]["1"][0]["id"] = json!(78);
    }
    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), "none");
    closed_event(&restarted, 2).await;
    assert!(restarted.sessions.list().is_empty());
    db.0.lock().unwrap()["comments"]["1"][0]["id"] = json!(77);
    closed_event(&restarted, 2).await;
    let session = restarted
        .sessions
        .get("user:nav:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(
        session.runs[0].message.as_deref(),
        Some("Closed dependencies [2].")
    );
    server.abort();
}

#[tokio::test]
async fn navigator_plain_comment_after_blocked_verification_continues_the_goal() {
    for prior_discussion in [false, true] {
        check_blocked_follow_up(prior_discussion).await;
    }
}

async fn check_blocked_follow_up(prior_discussion: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "early-block");
    let h = start();
    navigator_command(&h, &db, 77, "@nav --model=chosen Improve onboarding").await;
    if prior_discussion {
        navigator_command(&h, &db, 78, "@nav --follow-up What's pending?").await;
    }
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    assert!(
        db.0.lock().unwrap()["comments"]["1"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["body"]
            .as_str()
            .unwrap()
            .contains("Acceptance is blocked")
    );
    drop(h);

    let h = start();
    navigator_command(&h, &db, 79, "@nav What's blocked?").await;
    let session = h
        .sessions
        .get("user:nav:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert_eq!(session.runs.len(), 2 + usize::from(prior_discussion));
    let prompt = std::fs::read_to_string(dir.path().join("1")).unwrap();
    assert_eq!(
        session.runs.last().unwrap().prompt.as_deref(),
        Some(prompt.as_str())
    );
    assert_eq!(
        prompt,
        "Follow-up comment from http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-79:\nWhat's blocked?\n"
    );
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    let goal = "user:nav:forgejo:shylock/forge-bot:1";
    let conversations: Vec<_> = trace
        .lines()
        .map(|line| line.split_whitespace().last().unwrap())
        .collect();
    assert!(conversations[0].contains(":navigator:"));
    assert_eq!(&conversations[1..], vec![goal; session.runs.len()]);
    assert!(trace.lines().last().unwrap().contains("--model chosen "));
    {
        let s = db.0.lock().unwrap();
        assert!(s["issues"]["103"].is_null());
        assert_eq!(s["deps"]["1"], json!([102]));
        assert_eq!(s["issues"]["1"]["state"], "open");
    }

    navigator_command(&h, &db, 80, "@nav --min_round=1 Reassess onboarding").await;
    let research = std::fs::read_to_string(dir.path().join("103")).unwrap();
    assert!(!research.contains("verified delivery"));
    assert!(!research.contains("What's blocked?"));
    server.abort();
}

#[tokio::test]
async fn navigator_follow_up_discusses_the_goal_without_restarting_or_advancing_research() {
    check_navigator_discussion(false, "", "chosen").await;
    check_navigator_discussion(true, "", "chosen").await;
    check_navigator_discussion(true, "--model=newer", "newer").await;
}

async fn check_navigator_discussion(fresh: bool, options: &str, expected: &str) {
    let (db, base, server) = Workflow::start().await;
    let original = tempfile::tempdir().unwrap();
    let h = navigator_harness(original.path(), workflow_api(&base), "steps");
    navigator_command(&h, &db, 77, "@nav --model=chosen Improve onboarding").await;
    drop(h);
    let dir = if fresh {
        tempfile::tempdir().unwrap()
    } else {
        original
    };
    let start = || navigator_harness(dir.path(), workflow_api(&base), "steps");
    let h = start();
    let key = "user:nav:forgejo:shylock/forge-bot:issue:1";
    assert!(h.sessions.get(key).is_none());
    for (id, options) in [(78, options), (79, "")] {
        navigator_command(
            &h,
            &db,
            id,
            &format!("@nav --follow-up {options} Why is #102 pending?"),
        )
        .await;
        let session = h.sessions.get(key).unwrap();
        let saved = session.runs.last().unwrap().prompt.as_deref().unwrap();
        assert_eq!(
            saved,
            std::fs::read_to_string(dir.path().join("1")).unwrap()
        );
        assert_eq!(
            saved,
            format!(
                "Follow-up comment from http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-{id}:\nWhy is #102 pending?\n"
            )
        );
        let s = db.0.lock().unwrap();
        assert_eq!(s["deps"]["1"], json!([102]));
        assert!(s["issues"]["103"].is_null());
        assert_eq!(s["issues"]["1"]["state"], "open");
    }
    drop(h);
    let h = start();
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    let session = h.sessions.get(key).unwrap();
    assert_eq!(session.runs.len(), 3);
    let verification = session.runs[2].prompt.as_deref().unwrap();
    assert!(verification.starts_with("Verify the delivery for round 1, step 1"));
    assert!(verification.contains("Do not change issue dependencies."));
    assert_eq!(db.0.lock().unwrap()["deps"]["1"], json!([102, 104]));
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    let goal_runs: Vec<_> = trace
        .lines()
        .filter(|line| line.starts_with("1 "))
        .collect();
    assert_eq!(
        goal_runs.len(),
        3,
        "two discussions and verification: {trace}"
    );
    assert!(
        goal_runs
            .iter()
            .all(|line| line.contains(&format!("--model {expected} "))),
        "{trace}"
    );
    server.abort();
}

#[test]
fn recovered_navigator_discussion_cannot_run_as_a_planner() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    runtime().block_on(async {
        let h = harness_with_sampler(
            dir.path(),
            |config| {
                add_planner(config, "nav");
                config.users.get_mut("nav").unwrap().role = UserRole::Navigator;
            },
            Arc::new(NoopForgeApi),
            || forge_bot::load::Readings {
                memory_available: Some(5.),
                ..Default::default()
            },
        );
        assert_eq!(
            accepted(&h.app, "issue_comment", &nav_payload("--follow-up")).await,
            1
        );
        let pending = h.sessions.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].navigator_follow_up);
        assert!(h.sessions.list().is_empty());
    });
    runtime().block_on(async {
        let h = harness_with(dir.path(), |config| add_planner(config, "nav"));
        assert_eq!(h.dispatcher.capacity().queued, 1);
        assert_idle(&h).await;
        assert!(
            h.sessions.list().is_empty(),
            "discussion must not launch a planner"
        );
    });
}

#[tokio::test]
async fn navigator_recovery_does_not_link_work_from_another_request() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "steps");
    let h = start();
    let request = "@nav --min_round=1 Improve onboarding";
    navigator_command(&h, &db, 77, request).await;

    // Interrupt the second request just before its work becomes a dependency.
    db.0.lock().unwrap()["dependency_fault"] = json!("write");
    let event = sequential_event(&db, 1, 78, request);
    let count = db.0.lock().unwrap()["comments"]["1"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    db.wait_for_comments("1", count + 1).await;
    drop(h);
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["dependency_posts"], json!([["1", 102], ["1", 104]]));
        // Same author, goal, round and step, but the first request's marker.
        s["issues"]["104"]["body"] = s["issues"]["102"]["body"].clone();
        s["dependency_fault"] = Value::Null;
        s["dependency_posts"] = json!([]);
    }
    let restarted = start();
    db.wait_for_comments("1", count + 2).await;
    let s = db.0.lock().unwrap();
    assert!(
        s["comments"]["1"][count + 1]["body"]
            .as_str()
            .unwrap()
            .contains("Could not confirm Navigator handoff")
    );
    assert_eq!(s["dependency_posts"], json!([]));
    assert_eq!(s["deps"]["1"], json!([102]));
    assert!(s["issues"]["104"]["assignees"][0].is_null());
    assert_eq!(restarted.sessions.pending_jobs().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn navigator_identical_requests_on_one_goal_advance_independently() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    for id in [77, 78] {
        navigator_request(&h, &db, id, "Improve onboarding", "").await;
    }
    std::fs::write(dir.path().join("block-102"), "").unwrap();
    set_navigator_work(&db, 102, Some(20));
    set_navigator_work(&db, 104, Some(20));
    closed_event(&h, 104).await;
    closed_event(&h, 102).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["deps"]["1"], json!([102, 104, 106]));
    assert!(
        s["issues"]["105"]["title"]
            .as_str()
            .unwrap()
            .contains("step 2")
    );
    let goal = s["comments"]["1"].as_array().unwrap();
    let summaries = goal
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect::<Vec<_>>();
    assert!(
        summaries
            .iter()
            .any(|body| body.starts_with("Work #102 ") && body.contains("Acceptance is blocked"))
    );
    assert!(
        summaries
            .iter()
            .any(|body| body.contains("work issue #106") && body.contains(r#""previous":104"#))
    );
    assert_eq!(s["issues"]["1"]["state"], "open");
    server.abort();
}

async fn changed_navigator_predecessor(capped: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    let options = if capped { "--max_round=1" } else { "" };
    navigator_request(&h, &db, 77, "Improve onboarding", options).await;
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    set_navigator_work(&db, 102, None);
    std::fs::write(dir.path().join("change-102"), "").unwrap();
    set_navigator_work(&db, 102, Some(21));
    closed_event(&h, 102).await;
    set_navigator_work(&db, 104, Some(22));
    closed_event(&h, 104).await;
    closed_event(&h, 102).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["deps"]["1"], json!([102, 104]));
    assert_eq!(s["issues"]["105"]["state"], "closed");
    if capped {
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(s["issues"]["106"].is_null());
        assert!(s["comments"]["1"].as_array().unwrap().iter().any(|c| {
            c["body"]
                .as_str()
                .unwrap()
                .contains("limit prevents reassessment")
        }));
    } else {
        assert!(s["issues"]["106"].is_null());
        assert_eq!(s["issues"]["1"]["state"], "closed");
    }
    server.abort();
}

#[tokio::test]
async fn navigator_final_assessment_covers_previously_changed_predecessor() {
    changed_navigator_predecessor(false).await;
}

#[tokio::test]
async fn navigator_changed_predecessor_respects_round_limit() {
    changed_navigator_predecessor(true).await;
}

async fn changed_after_blocked_final_step(capped: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    let options = if capped { "--max_round=1" } else { "" };
    navigator_request(&h, &db, 77, "Improve onboarding", options).await;
    for work in [102, 104] {
        set_navigator_work(&db, work, Some(20));
        closed_event(&h, work).await;
    }
    set_navigator_work(&db, 102, None);
    let block = dir.path().join("block-102");
    std::fs::write(&block, "").unwrap();
    set_navigator_work(&db, 102, Some(21));
    set_navigator_work(&db, 106, Some(22));
    closed_event(&h, 106).await;
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(s["issues"]["107"].is_null());
        let comments = s["comments"]["1"].to_string();
        assert!(comments.contains("Acceptance is blocked"));
        assert!(!comments.contains("Goal satisfied"));
    }
    std::fs::remove_file(block).unwrap();
    std::fs::write(dir.path().join("change-102"), "").unwrap();
    set_navigator_work(&db, 102, None);
    set_navigator_work(&db, 102, Some(23));
    closed_event(&h, 102).await;
    closed_event(&h, 106).await;
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["1"]["state"], "open");
    if capped {
        assert!(s["issues"]["107"].is_null());
        assert_eq!(
            s["comments"]["1"]
                .to_string()
                .matches("limit (1) prevents reassessment")
                .count(),
            1
        );
    } else {
        assert!(
            s["issues"]["107"]["title"]
                .as_str()
                .unwrap()
                .contains("round 2, step 1")
        );
        assert_eq!(s["comments"]["108"].as_array().unwrap().len(), 1);
        assert!(s["issues"]["109"].is_null());
    }
    server.abort();
}

#[tokio::test]
async fn navigator_defers_final_decision_until_changed_predecessor_passes() {
    changed_after_blocked_final_step(false).await;
}

#[tokio::test]
async fn navigator_defers_final_decision_with_round_limit() {
    changed_after_blocked_final_step(true).await;
}

async fn reopen_during_final_report(changed: bool, capped: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    let options = if capped { "--max_round=1" } else { "" };
    navigator_request(&h, &db, 77, "Improve onboarding", options).await;
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    if !capped {
        // The final report covers #104's changes, not a later change to #102.
        std::fs::write(dir.path().join("change-104"), "").unwrap();
    }
    db.0.lock().unwrap()["reopen_on_final"] = json!(true);
    set_navigator_work(&db, 104, Some(21));
    closed_event(&h, 104).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["issues"]["105"]["state"], "closed");
        assert_eq!(s["issues"]["1"]["state"], "open");
        let comments = s["comments"]["1"].to_string();
        assert!(!comments.contains("Navigator finished"));
        assert!(comments.contains("paused after report #105"));
        assert!(comments.contains("finding 105"));
        assert!(s["issues"]["106"].is_null());
    }
    let fresh = tempfile::tempdir().unwrap();
    let start = || navigator_harness(fresh.path(), workflow_api(&base), "steps");
    if changed {
        std::fs::write(fresh.path().join("change-102"), "").unwrap();
    }
    let restarted = start();
    set_navigator_work(&db, 102, Some(22));
    closed_event(&restarted, 102).await;
    let replay = start();
    closed_event(&replay, 102).await;
    closed_event(&replay, 104).await;
    let s = db.0.lock().unwrap();
    let comments = s["comments"]["1"].to_string();
    assert_eq!(s["comments"]["105"].as_array().unwrap().len(), 1);
    if capped {
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(comments.matches("limit prevents reassessment").count(), 1);
    } else {
        assert_eq!(s["issues"]["1"]["state"], "closed");
        assert_eq!(
            s["closed"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|id| **id == "1")
                .count(),
            1
        );
    }
    if changed && !capped {
        assert!(
            s["issues"]["106"]["title"]
                .as_str()
                .unwrap()
                .contains("round 2, step 1")
        );
        assert_eq!(s["issues"]["108"]["state"], "closed");
        assert!(s["issues"]["109"].is_null());
    } else {
        assert!(s["issues"]["106"].is_null());
    }
    assert_eq!(comments.matches("Navigator finished").count(), 1);
    server.abort();
}

#[tokio::test]
async fn navigator_pending_final_report_closes_after_reverification() {
    reopen_during_final_report(false, false).await;
}

#[tokio::test]
async fn navigator_pending_final_report_starts_one_reassessment() {
    reopen_during_final_report(true, false).await;
}

#[tokio::test]
async fn navigator_pending_final_report_respects_limit() {
    reopen_during_final_report(true, true).await;
}

async fn reclose_after_unassessed_change(published: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    navigator_request(&h, &db, 77, "Improve onboarding", "").await;
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    std::fs::write(dir.path().join("change-104"), "").unwrap();
    if published {
        db.0.lock().unwrap()["reopen_on_decision"] = json!("Navigator finished");
    } else {
        db.0.lock().unwrap()["reopen_on_final"] = json!(true);
    }
    set_navigator_work(&db, 104, Some(21));
    closed_event(&h, 104).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["issues"]["105"]["state"], "closed");
        let notes = s["comments"]["1"].to_string();
        assert_eq!(notes.contains("Navigator finished"), published);
        assert_eq!(notes.contains("paused after report #105"), !published);
    }

    // Reopen again after the change receipt but before #104 can resume.
    std::fs::write(dir.path().join("change-102"), "").unwrap();
    db.0.lock().unwrap()["reopen_on_decision"] = json!("Work #102 —");
    set_navigator_work(&db, 102, Some(22));
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(s["comments"]["1"].to_string().contains(":changed -->"));
        assert!(s["issues"]["106"].is_null());
    }
    drop(h);

    // Only the goal comments survive. The new closure has no further changes.
    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), "steps");
    set_navigator_work(&db, 102, Some(23));
    for work in [102, 104, 102] {
        closed_event(&restarted, work).await;
    }
    let s = db.0.lock().unwrap();
    assert_eq!(
        s["comments"]["1"]
            .to_string()
            .matches("Work #102 —")
            .count(),
        3
    );
    assert_eq!(s["comments"]["105"].as_array().unwrap().len(), 1);
    assert!(
        s["issues"]["106"]["title"]
            .as_str()
            .is_some_and(|t| t.contains("round 2, step 1"))
    );
    assert!(s["closed"].as_array().unwrap().ends_with(&[
        json!("106"),
        json!("107"),
        json!("108"),
        json!("1")
    ]));
    assert!(s["issues"]["109"].is_null());
    server.abort();
}

#[tokio::test]
async fn navigator_pending_report_remembers_change_across_second_reclosure() {
    reclose_after_unassessed_change(false).await;
}

#[tokio::test]
async fn navigator_published_decision_remembers_change_across_second_reclosure() {
    reclose_after_unassessed_change(true).await;
}

async fn publish_interrupted_decision(
    h: &Harness,
    db: &Workflow,
    mode: &str,
    options: &str,
) -> (u64, &'static str) {
    navigator_request(h, db, 77, "Improve onboarding", options).await;
    let work = mode == "three-actions";
    let decision = if work {
        "Goal satisfied"
    } else {
        "Navigator finished"
    };
    db.0.lock().unwrap()["reopen_on_decision"] = json!(decision);
    let last = if work { 106 } else { 104 };
    for n in (102..=last).step_by(2) {
        set_navigator_work(db, n, Some(20));
        closed_event(h, n).await;
    }
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(s["comments"]["1"].to_string().matches(decision).count(), 1);
    }
    (last, decision)
}

async fn reopen_during_final_decision(mode: &str, changed: bool, capped: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), mode);
    let options = if capped { "--max_round=1" } else { "" };
    let work = mode == "three-actions";
    let change = dir.path().join("change-102");
    if !work {
        // Step two inherits the change from step one. Rechecking the final
        // assessment must distinguish it from changes on the new closure.
        std::fs::write(&change, "").unwrap();
    }
    let (last, decision) = publish_interrupted_decision(&h, &db, mode, options).await;
    if changed {
        std::fs::write(&change, "").unwrap();
    } else if !work {
        std::fs::remove_file(change).unwrap();
    }
    set_navigator_work(&db, 102, Some(21));
    closed_event(&h, 102).await;
    closed_event(&h, last).await;
    let fresh = tempfile::tempdir().unwrap();
    let replay = navigator_harness(fresh.path(), workflow_api(&base), mode);
    closed_event(&replay, 102).await;
    closed_event(&replay, last).await;
    let s = db.0.lock().unwrap();
    let comments = s["comments"]["1"].to_string();
    assert_eq!(comments.matches(&format!("Work #{last} —")).count(), 1);
    assert_eq!(comments.matches("Work #102 —").count(), 2);
    assert_eq!(s["comments"]["105"].as_array().unwrap().len(), 1);
    let next = if work { "107" } else { "106" };
    if capped {
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert_eq!(comments.matches("prevents reassessment").count(), 1);
        assert!(s["issues"][next].is_null());
    } else if changed {
        assert!(
            s["issues"][next]["title"]
                .as_str()
                .unwrap()
                .contains("round 2, step 1")
        );
        if work {
            assert_eq!(s["comments"]["108"].as_array().unwrap().len(), 1);
            assert_eq!(s["issues"]["1"]["state"], "open");
        } else {
            assert_eq!(s["issues"]["108"]["state"], "closed");
            assert_eq!(s["issues"]["1"]["state"], "closed");
        }
        assert!(s["issues"]["109"].is_null());
    } else {
        assert_eq!(s["issues"]["1"]["state"], "closed");
        assert_eq!(comments.matches(decision).count(), 1);
        assert!(s["issues"][next].is_null());
    }
    server.abort();
}

#[tokio::test]
async fn navigator_rechecks_published_work_satisfaction() {
    reopen_during_final_decision("three-actions", false, false).await;
}

#[tokio::test]
async fn navigator_reassesses_published_work_satisfaction() {
    reopen_during_final_decision("three-actions", true, false).await;
}

#[tokio::test]
async fn navigator_caps_reassessment_after_published_work_satisfaction() {
    reopen_during_final_decision("three-actions", true, true).await;
}

#[tokio::test]
async fn navigator_rechecks_published_research_conclusion() {
    reopen_during_final_decision("steps", false, false).await;
}

#[tokio::test]
async fn navigator_reassesses_published_research_conclusion() {
    reopen_during_final_decision("steps", true, false).await;
}

async fn pause_revised_round(actionable: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    publish_interrupted_decision(&h, &db, "three-actions", "").await;
    drop(h);

    let (mode, creating) = if actionable {
        ("three-actions", 108)
    } else {
        ("steps", 107)
    };
    let h = navigator_harness(dir.path(), workflow_api(&base), mode);
    db.0.lock().unwrap()["reopen_on_creation"] = json!({"creating":creating,"work":104});
    std::fs::write(dir.path().join("change-102"), "").unwrap();
    set_navigator_work(&db, 102, Some(21));
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["104"]["state"], "open");
        assert_eq!(s["issues"]["107"]["state"], "closed");
        let notes = s["comments"]["1"].to_string();
        assert_eq!(
            notes.matches("Navigator paused after report #107").count(),
            1
        );
        if actionable {
            assert!(notes.contains("Work issue #108 awaits assignment"));
            assert!(s["issues"]["108"]["assignees"][0].is_null());
            assert!(s["comments"]["108"][0].is_null());
        } else {
            assert!(s["issues"]["108"].is_null());
        }
    }
    drop(h);

    set_navigator_work(&db, 104, Some(22));
    for _ in 0..2 {
        let fresh = tempfile::tempdir().unwrap();
        let replay = navigator_harness(fresh.path(), workflow_api(&base), mode);
        for n in [104, 106, 102, 104] {
            closed_event(&replay, n).await;
        }
    }
    let s = db.0.lock().unwrap();
    let notes = s["comments"]["1"].to_string();
    assert_eq!(notes.matches("Work #104 —").count(), 2);
    assert_eq!(notes.matches("Work #106 —").count(), 1);
    assert_eq!(s["comments"]["107"].as_array().unwrap().len(), 1);
    if actionable {
        assert_eq!(s["deps"]["1"], json!([102, 104, 106, 108]));
        let assigned = s["assigned"].as_array().unwrap();
        assert_eq!(assigned.iter().filter(|n| **n == "108").count(), 1);
        assert_eq!(
            s["issues"]["108"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["108"].as_array().unwrap().len(), 1);
        assert!(s["issues"]["109"].is_null());
        assert_eq!(s["issues"]["1"]["state"], "open");
    } else {
        for (n, step) in [("108", 2), ("109", 3)] {
            assert!(
                s["issues"][n]["title"]
                    .as_str()
                    .is_some_and(|title| title.contains(&format!("round 2, step {step}")))
            );
            assert_eq!(s["issues"][n]["state"], "closed");
        }
        assert!(s["issues"]["110"].is_null());
        assert_eq!(s["issues"]["1"]["state"], "closed");
    }
    server.abort();
}

#[tokio::test]
async fn navigator_resumes_revised_round_with_existing_assignment_target() {
    pause_revised_round(true).await;
}

#[tokio::test]
async fn navigator_resumes_revised_round_after_completed_research() {
    pause_revised_round(false).await;
}

#[tokio::test]
async fn navigator_shared_goal_requires_current_final_decisions() {
    for changed in [false, true] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), "three-actions");
        navigator_request(&h, &db, 77, "Improve onboarding", "").await;
        navigator_request(&h, &db, 78, "Improve combat", "--max_round=1").await;
        let block = dir.path().join("block-102");
        std::fs::write(&block, "").unwrap();
        set_navigator_work(&db, 102, Some(20));
        for n in [104, 106, 108] {
            set_navigator_work(&db, n, Some(20));
            closed_event(&h, n).await;
        }
        assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "open");
        if changed {
            std::fs::write(dir.path().join("change-104"), "").unwrap();
            set_navigator_work(&db, 104, None);
            set_navigator_work(&db, 104, Some(21));
            closed_event(&h, 104).await;
            assert!(
                db.0.lock().unwrap()["comments"]["1"]
                    .to_string()
                    .contains(":changed -->")
            );
        }
        std::fs::remove_file(block).unwrap();
        set_navigator_work(&db, 102, None);
        for n in [102, 110, 112] {
            set_navigator_work(&db, n, Some(22));
            closed_event(&h, n).await;
        }
        closed_event(&h, 104).await;
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["1"]["state"],
            if changed { "open" } else { "closed" }
        );
        assert_eq!(
            s["comments"]["1"]
                .to_string()
                .matches("prevents reassessment")
                .count(),
            usize::from(changed)
        );
        assert!(s["issues"]["113"].is_null());
        server.abort();
    }
}

async fn interrupt_navigator_link(failure: &str, reopen: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "steps");
    let h = start();
    navigator_request(&h, &db, 77, "Improve onboarding", "").await;
    let assignment = failure == "assignment";
    if assignment {
        db.0.lock().unwrap()["fail_assignment"] = json!(true);
    } else {
        db.0.lock().unwrap()["fail_link"] = json!(failure);
    }
    set_navigator_work(&db, 102, Some(20));
    let event = json!({"action":"closed","issue":{"number":102},"repository":{"full_name":"shylock/forge-bot"}});
    accepted(&h.app, "issues", &event.to_string()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let failed = if assignment {
                db.0.lock().unwrap()["fail_assignment"] == false
            } else {
                db.0.lock().unwrap()["fail_link"].is_null()
            };
            if failed && h.dispatcher.capacity().busy == 0 {
                let pending = h.sessions.pending_jobs().unwrap();
                assert_eq!(pending.len(), 1);
                let nav = serde_json::to_value(&pending[0].navigator).unwrap();
                assert!(nav["phase"]["PostingResearch"].is_object());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(h);
    if reopen {
        set_navigator_work(&db, 102, None);
    }
    let restarted = start();
    assert_idle(&restarted).await;
    if reopen {
        {
            let s = db.0.lock().unwrap();
            assert!(s["comments"]["104"][0].is_null());
            let comments = s["comments"]["1"].to_string();
            assert_eq!(s["deps"]["1"], json!([102, 104]));
            assert_eq!(
                comments.contains("Dispatch of work #104 paused"),
                !assignment
            );
            assert_eq!(comments.contains("awaits assignment"), assignment);
        }
        set_navigator_work(&db, 102, Some(21));
        if assignment {
            // A number alone cannot authorize the exception. Restore the
            // work marker and replay the same closure after checking this.
            let body = db.0.lock().unwrap()["issues"]["104"]["body"].take();
            closed_event(&restarted, 102).await;
            let mut s = db.0.lock().unwrap();
            assert!(s["comments"]["104"][0].is_null());
            assert!(s["issues"]["104"]["assignees"][0].is_null());
            assert_eq!(
                s["comments"]["1"]
                    .to_string()
                    .matches("Work #102 —")
                    .count(),
                1
            );
            s["issues"]["104"]["body"] = body;
        }
        closed_event(&restarted, 102).await;
    }
    let replay = start();
    closed_event(&replay, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["deps"]["1"], json!([102, 104]));
        assert_eq!(
            s["issues"]["104"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(
            s["assigned"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|n| **n == "104")
                .count(),
            1
        );
        assert_eq!(s["comments"]["104"].as_array().unwrap().len(), 1);
        assert_eq!(
            s["comments"]["1"]
                .to_string()
                .matches("work issue #104")
                .count(),
            1
        );
        assert!(s["issues"]["105"].is_null());
    }
    set_navigator_work(&db, 104, Some(22));
    closed_event(&replay, 104).await;
    assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "closed");
    server.abort();
}

#[tokio::test]
async fn navigator_recovers_linked_unassigned_work() {
    interrupt_navigator_link("assignment", false).await;
    interrupt_navigator_link("assignment", true).await;
}

#[tokio::test]
async fn navigator_recovers_saved_link_after_assignment() {
    interrupt_navigator_link("save", false).await;
    interrupt_navigator_link("save", true).await;
}

#[tokio::test]
async fn navigator_recovers_rejected_link_after_assignment() {
    interrupt_navigator_link("reject", false).await;
    interrupt_navigator_link("reject", true).await;
}

#[tokio::test]
async fn navigator_replay_preserves_model_when_naming_active_adapter() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    navigator_command(&h, &db, 77, "@nav --model=chosen Improve combat").await;
    navigator_command(&h, &db, 78, "@nav --agent=custom Improve onboarding").await;
    let check = |path: &std::path::Path, count| {
        let trace = std::fs::read_to_string(path.join("sequence")).unwrap();
        assert_eq!(trace.lines().count(), count, "{trace}");
        assert!(
            trace.lines().all(|line| line.contains("--model chosen ")),
            "{trace}"
        );
    };
    check(dir.path(), 2);
    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), "steps");
    set_navigator_work(&db, 102, Some(20));
    set_navigator_work(&db, 104, Some(20));
    closed_event(&restarted, 104).await;
    closed_event(&restarted, 102).await;
    check(fresh.path(), 6);
    server.abort();
}

async fn reopen_during_navigator_handoff(trigger: &str, blocked: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "steps");
    navigator_request(&h, &db, 77, "Improve onboarding", "--ascension=-2").await;
    db.0.lock().unwrap()[trigger] = if trigger == "reopen_on_creation" {
        json!({"creating":104,"work":102})
    } else {
        json!(true)
    };
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["issues"]["103"]["state"], "closed");
        assert_eq!(s["issues"]["104"]["state"], "open");
        if trigger == "reopen_on_creation" {
            assert_eq!(s["deps"]["1"], json!([102]));
            assert!(s["issues"]["104"]["assignees"][0].is_null());
            assert!(s["comments"]["1"].as_array().unwrap().iter().any(|c| {
                let note = c["body"].as_str().unwrap();
                note.contains("#103") && note.contains("#104")
            }));
        } else {
            assert_eq!(s["deps"]["1"], json!([102, 104]));
            assert_eq!(
                s["issues"]["104"]["assignees"],
                json!([{"login":"shylock-bot"}])
            );
        }
        assert!(s["comments"]["104"][0].is_null());
    }
    let fresh = tempfile::tempdir().unwrap();
    let start = || navigator_harness(fresh.path(), workflow_api(&base), "steps");
    let restarted = start();
    let block = fresh.path().join("block-102");
    if blocked {
        std::fs::write(&block, "").unwrap();
    }
    set_navigator_work(&db, 102, Some(21));
    closed_event(&restarted, 102).await;
    closed_event(&restarted, 102).await;
    if blocked {
        {
            let s = db.0.lock().unwrap();
            assert!(s["comments"]["104"][0].is_null());
            assert!(s["comments"]["1"].as_array().unwrap().iter().any(|c| {
                c["body"]
                    .as_str()
                    .unwrap()
                    .contains("Acceptance is blocked")
            }));
        }
        std::fs::remove_file(block).unwrap();
        set_navigator_work(&db, 102, None);
        set_navigator_work(&db, 102, Some(22));
        closed_event(&restarted, 102).await;
    }
    let replayed = start();
    closed_event(&replayed, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["104"]["assignees"],
            json!([{"login":"shylock-bot"}])
        );
        assert_eq!(s["comments"]["103"].as_array().unwrap().len(), 1);
        let comments = s["comments"]["104"].as_array().unwrap();
        assert_eq!(comments.len(), 1);
        assert!(
            comments[0]["body"]
                .as_str()
                .unwrap()
                .starts_with("@shylock-bot --ascension=-2 ")
        );
        assert_eq!(s["deps"]["1"], json!([102, 104]));
        assert!(s["issues"]["105"].is_null());
    }
    set_navigator_work(&db, 104, Some(23));
    closed_event(&replayed, 104).await;
    assert_eq!(db.0.lock().unwrap()["issues"]["1"]["state"], "closed");
    server.abort();
}

#[tokio::test]
async fn navigator_resumes_assignment_after_predecessor_reverified() {
    reopen_during_navigator_handoff("reopen_on_assignment", false).await;
}

#[tokio::test]
async fn navigator_reuses_created_work_before_assignment() {
    reopen_during_navigator_handoff("reopen_on_creation", false).await;
    reopen_during_navigator_handoff("reopen_on_creation", true).await;
}

#[tokio::test]
async fn navigator_pauses_assignment_until_predecessor_passes() {
    reopen_during_navigator_handoff("reopen_on_assignment", true).await;
}

async fn reopen_during_navigator_report(
    actionable: bool,
    replace_model: bool,
    ignored: Option<&str>,
) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mode = if actionable {
        "steps"
    } else {
        "early-satisfied"
    };
    let h = navigator_harness(dir.path(), workflow_api(&base), mode);
    navigator_request(&h, &db, 77, "Improve onboarding", "").await;
    db.0.lock().unwrap()["reopen_on_report"] = json!(true);
    set_navigator_work(&db, 102, Some(20));
    closed_event(&h, 102).await;
    {
        let s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["102"]["state"], "open");
        assert_eq!(s["deps"]["1"], json!([102]));
        assert!(s["issues"]["104"].is_null());
    }
    if replace_model {
        let mut s = db.0.lock().unwrap();
        let mut replacement = s["comments"]["1"][0].clone();
        replacement["id"] = json!(98);
        replacement["body"] = json!("@nav --model=later Check progress");
        let mut unauthorized = replacement.clone();
        unauthorized["id"] = json!(100);
        unauthorized["user"]["login"] = json!("outsider");
        unauthorized["body"] = json!("@nav --model=ignored Check progress");
        s["comments"]["1"]
            .as_array_mut()
            .unwrap()
            .extend([replacement, unauthorized]);
    }
    if let Some(body) = ignored {
        let event = review_event(101, 1, "shylock", body);
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
        let event: Value = serde_json::from_str(&event).unwrap();
        db.0.lock().unwrap()["comments"]["1"]
            .as_array_mut()
            .unwrap()
            .push(event["comment"].clone());
    }
    // All continuation information must survive on the forge.
    let fresh = tempfile::tempdir().unwrap();
    let restarted = navigator_harness(fresh.path(), workflow_api(&base), mode);
    set_navigator_work(&db, 102, Some(21));
    closed_event(&restarted, 102).await;
    closed_event(&restarted, 102).await;
    if actionable {
        {
            let s = db.0.lock().unwrap();
            assert_eq!(s["deps"]["1"], json!([102, 104]));
            assert_eq!(s["comments"]["104"].as_array().unwrap().len(), 1);
            assert!(
                s["issues"]["104"]["body"]
                    .as_str()
                    .unwrap()
                    .contains("action from 103")
            );
        }
        set_navigator_work(&db, 104, Some(22));
        closed_event(&restarted, 104).await;
    }
    let s = db.0.lock().unwrap();
    let sequence = std::fs::read_to_string(fresh.path().join("sequence")).unwrap();
    let expected = if replace_model { "later" } else { "chosen" };
    assert_eq!(sequence.lines().count(), if actionable { 3 } else { 2 });
    assert!(
        sequence
            .lines()
            .all(|run| run.contains(&format!("--model {expected} "))),
        "{sequence}"
    );
    let last = if actionable { "105" } else { "104" };
    assert!(
        s["issues"][last]["title"]
            .as_str()
            .unwrap()
            .contains("step 3")
    );
    assert_eq!(s["issues"]["1"]["state"], "closed");
    assert_eq!(s["comments"]["103"].as_array().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn navigator_rechecks_before_advancing_after_report() {
    reopen_during_navigator_report(false, false, None).await;
}

#[tokio::test]
async fn navigator_recovers_later_explicit_model_after_report() {
    reopen_during_navigator_report(false, true, None).await;
}

#[tokio::test]
async fn navigator_recovery_ignores_example_mention() {
    reopen_during_navigator_report(
        false,
        false,
        Some("Example syntax is @nav --model=sample Check progress"),
    )
    .await;
}

#[tokio::test]
async fn navigator_recovery_ignores_rejected_adapter() {
    reopen_during_navigator_report(
        false,
        false,
        Some("@nav --agent=missing --model=sample Check progress"),
    )
    .await;
}

#[tokio::test]
async fn navigator_rechecks_before_delegating_after_report() {
    reopen_during_navigator_report(true, false, None).await;
}

async fn verify_new_closure(first: &str) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), first);
    navigator_request(&h, &db, 77, "Improve the game", "").await;
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["104"]["state"] = json!("closed");
        s["issues"]["104"]["closed_at"] = json!("2026-12-20T00:00:00Z");
    }
    if first == "satisfied" {
        lose_verdict_response(&h, &db, 104).await;
    } else {
        closed_event(&h, 104).await;
        closed_event(&h, 104).await;
    }
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["1"]["state"], "open");
        s["issues"]["104"]["state"] = json!("open");
        s["comments"]["104"]
            .as_array_mut()
            .unwrap()
            .push(json!({"user":{"login":"shylock-bot"},"body":"Added optional early combat"}));
        s["issues"]["104"]["state"] = json!("closed");
        s["issues"]["104"]["closed_at"] = json!("2026-12-21T00:00:00Z");
    }
    let restarted = navigator_harness(dir.path(), workflow_api(&base), "changed");
    for _ in 0..2 {
        closed_event(&restarted, 104).await;
    }
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert_eq!(trace.lines().count(), 8, "{trace}");
    assert_eq!(trace.lines().filter(|l| l.starts_with("1 ")).count(), 2);
    let s = db.0.lock().unwrap();
    assert_eq!(s["closed"].as_array().unwrap().last(), Some(&json!("1")));
    assert_eq!(s["issues"]["107"]["state"], "closed");
    server.abort();
}

#[tokio::test]
async fn navigator_discards_saved_verdict_after_reclosure() {
    verify_new_closure("satisfied").await;
}

#[tokio::test]
async fn navigator_retries_blocked_work_only_after_reclosure() {
    verify_new_closure("blocked").await;
}

async fn replay_legacy_navigator_delivery(verdict: &str, fresh_session: bool) {
    use sha2::{Digest, Sha256};

    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "blocked");
    navigator_request(
        &h,
        &db,
        77,
        "Improve the game",
        "--max_round=1 --ascension=-2",
    )
    .await;
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["104"]["state"] = json!("closed");
        s["issues"]["104"]["closed_at"] = json!("2026-12-20T00:00:00Z");
    }
    closed_event(&h, 104).await;
    drop(h);
    // Recreate the pre-upgrade request and its corresponding delivery hash.
    let original = {
        let mut s = db.0.lock().unwrap();
        let comments = s["comments"]["1"].as_array_mut().unwrap();
        assert!(
            comments.last().unwrap()["body"]
                .as_str()
                .unwrap()
                .contains("Acceptance is blocked")
        );
        let command = comments[0]["body"].as_str().unwrap();
        let original = format!("Please {command}");
        let digest = |text: &str| hex::encode(Sha256::digest(text));
        let old_hash = digest(command);
        let summary = comments
            .iter_mut()
            .find(|c| c["body"].as_str().unwrap().contains(&old_hash))
            .unwrap();
        summary["body"] = json!(
            summary["body"]
                .as_str()
                .unwrap()
                .replace(&old_hash, &digest(&original))
        );
        comments[0]["body"] = json!(format!("{original} edited"));
        s["issues"]["104"]["state"] = json!("open");
        original
    };
    let dir = if fresh_session {
        tempfile::tempdir().unwrap()
    } else {
        dir
    };
    let restarted = navigator_harness(dir.path(), workflow_api(&base), verdict);
    let fresh = review_event(78, 1, "shylock", &original);
    assert_eq!(accepted(&restarted.app, "issue_comment", &fresh).await, 0);
    {
        let mut s = db.0.lock().unwrap();
        s["issues"]["104"]["state"] = json!("closed");
        s["issues"]["104"]["closed_at"] = json!("2026-12-21T00:00:00Z");
    }
    let verifications = || {
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("1 "))
            .count()
    };
    let initial = usize::from(!fresh_session);
    closed_event(&restarted, 104).await;
    assert_eq!(verifications(), initial, "edited request");
    {
        let mut s = db.0.lock().unwrap();
        s["comments"]["1"][0]["body"] = json!(original);
        s["comments"]["1"][0]["user"]["login"] = json!("stranger");
    }
    closed_event(&restarted, 104).await;
    assert_eq!(verifications(), initial, "unauthorized author");
    db.0.lock().unwrap()["comments"]["1"][0]["user"]["login"] = json!("shylock");
    closed_event(&restarted, 104).await;
    closed_event(&restarted, 104).await;
    assert_eq!(verifications(), initial + 1);
    let sequence = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert!(sequence.lines().last().unwrap().contains("--model chosen "));
    let prompt = std::fs::read_to_string(dir.path().join("1")).unwrap();
    assert!(prompt.contains("Original request\nImprove the game"));
    assert!(prompt.contains("finding 103 → action from 103"));
    assert!(!prompt.contains("--max_round"));
    let s = db.0.lock().unwrap();
    if verdict == "satisfied" {
        assert_eq!(s["issues"]["1"]["state"], "closed");
    } else {
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(
            s["comments"]["1"].as_array().unwrap().last().unwrap()["body"]
                .as_str()
                .unwrap()
                .contains("limit (1) prevents reassessment")
        );
        assert!(s["issues"]["105"].is_null());
    }
    assert_eq!(s["comments"]["104"].as_array().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn navigator_upgrade_rechecks_a_recorded_request_after_reclosure() {
    replay_legacy_navigator_delivery("satisfied", false).await;
    replay_legacy_navigator_delivery("changed", false).await;
}

#[tokio::test]
async fn navigator_restores_nonleading_choice_from_matching_handoff() {
    replay_legacy_navigator_delivery("satisfied", true).await;
}

#[tokio::test]
async fn navigator_rechecks_ownership_and_dependencies_after_posting_verdict() {
    for (mode, change) in [
        ("satisfied", "reassign"),
        ("changed", "reassign"),
        ("satisfied", "reopen"),
        ("changed", "reopen"),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), mode);
        navigator_request(&h, &db, 77, "Improve the game", "").await;
        {
            let mut s = db.0.lock().unwrap();
            s["issues"]["104"]["state"] = json!("closed");
            s["change_on_acceptance"] = json!(change);
        }
        closed_event(&h, 104).await;
        let s = db.0.lock().unwrap();
        if change == "reassign" {
            assert_eq!(s["issues"]["1"]["assignees"][0]["login"], "human");
        } else {
            assert_eq!(s["issues"]["104"]["state"], "open");
        }
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(s["issues"]["105"].is_null());
        server.abort();
    }
}

#[tokio::test]
async fn navigator_verifies_both_handoffs_before_closing_shared_goal() {
    for mode in ["shared", "shared-blocked"] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let h = navigator_harness(dir.path(), workflow_api(&base), mode);
        navigator_request(&h, &db, 77, "Improve combat", "").await;
        navigator_request(&h, &db, 78, "Improve the map", "").await;
        {
            let mut s = db.0.lock().unwrap();
            assert_eq!(s["deps"]["1"], json!([104, 108]));
            s["issues"]["104"]["state"] = json!("closed");
            s["issues"]["108"]["state"] = json!("closed");
        }
        closed_event(&h, 108).await;
        closed_event(&h, 104).await;
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        assert_eq!(
            trace.lines().filter(|l| l.starts_with("1 ")).count(),
            2,
            "{trace}"
        );
        for (work, goal) in [(104, "Improve combat"), (108, "Improve the map")] {
            let prompt =
                std::fs::read_to_string(dir.path().join(format!("verify-{work}"))).unwrap();
            assert!(prompt.contains(goal));
        }
        let s = db.0.lock().unwrap();
        if mode == "shared" {
            let prompt = std::fs::read_to_string(dir.path().join("109")).unwrap();
            assert!(prompt.contains("Improve combat") && prompt.contains("Round 2, step 1"));
            assert!(
                s["closed"]
                    .as_array()
                    .unwrap()
                    .ends_with(&[json!("111"), json!("1")])
            );
        } else {
            assert_eq!(s["issues"]["1"]["state"], "open");
        }
        server.abort();
    }
}

async fn resume_after_sibling_reopens(lost_response: bool) {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "shared");
    let h = start();
    navigator_request(&h, &db, 77, "Improve combat", "").await;
    navigator_request(&h, &db, 78, "Improve the map", "").await;
    {
        let mut s = db.0.lock().unwrap();
        for work in ["104", "108"] {
            s["issues"][work]["state"] = json!("closed");
            s["issues"][work]["closed_at"] = json!("2026-12-20T00:00:00Z");
        }
        s["change_on_acceptance"] = json!("reopen-sibling");
    }
    let h = if lost_response {
        lose_verdict_response(&h, &db, 104).await;
        let restarted = start();
        assert_idle(&restarted).await;
        restarted
    } else {
        closed_event(&h, 104).await;
        h
    };
    closed_event(&h, 104).await;
    {
        let mut s = db.0.lock().unwrap();
        assert_eq!(s["issues"]["108"]["state"], "open");
        assert_eq!(s["issues"]["1"]["state"], "open");
        assert!(s["issues"]["109"].is_null());
        s["issues"]["108"]["state"] = json!("closed");
        s["issues"]["108"]["closed_at"] = json!("2026-12-21T00:00:00Z");
    }
    // Deliver both events while the goal is eligible, then replay them
    // after the workers drain.
    tokio::join!(closed_event(&h, 108), closed_event(&h, 104));
    closed_event(&h, 108).await;
    closed_event(&h, 104).await;
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert_eq!(
        trace.lines().filter(|line| line.starts_with("1 ")).count(),
        2,
        "{trace}"
    );
    assert_eq!(trace.lines().count(), 11, "{trace}");
    let prompt = std::fs::read_to_string(dir.path().join("109")).unwrap();
    assert!(prompt.contains("Round 2, step 1") && prompt.contains("Improve combat"));
    assert!(!prompt.contains("Work #104") && !prompt.contains("optional early combat"));
    assert!(!prompt.contains("Improve the map"));
    assert!(!prompt.contains("finding ") && !prompt.contains("combined actions"));
    let s = db.0.lock().unwrap();
    let mut verdicts = s["comments"]["1"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|comment| comment["body"].as_str())
        .filter(|body| body.starts_with("Work #104 "));
    assert!(
        verdicts
            .next()
            .unwrap()
            .contains("tested shorter route and optional early combat")
    );
    assert!(verdicts.next().is_none());
    assert_eq!(s["issues"]["1"]["state"], "closed");
    assert!(
        s["closed"]
            .as_array()
            .unwrap()
            .ends_with(&[json!("111"), json!("1")])
    );
    server.abort();
}

#[tokio::test]
async fn navigator_resumes_reassessment_after_sibling_reopens() {
    resume_after_sibling_reopens(false).await;
}

#[tokio::test]
async fn navigator_recovers_lost_verdict_after_sibling_reopens() {
    resume_after_sibling_reopens(true).await;
}

#[tokio::test]
async fn navigator_recovers_parent_summaries_with_full_reports() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "long");
    let h = start();
    navigator_request(&h, &db, 77, "Check setup", "").await;
    let detail = format!("@shylock-bot --agent=custom {:07000} end of evidence", 1);
    {
        let mut s = db.0.lock().unwrap();
        for child in ["101", "102", "103"] {
            let report = s["comments"][child][0]["body"].as_str().unwrap();
            assert!(report.contains(&detail));
            assert!(h.dispatcher.identities().matching_users(report).is_empty());
        }
        assert!(
            s["issues"]["104"]["body"]
                .as_str()
                .unwrap()
                .contains(&detail)
        );
        assert_eq!(s["comments"]["104"].as_array().unwrap().len(), 1);
        let summaries = s["comments"]["1"].as_array_mut().unwrap();
        let mut count = 0;
        for comment in summaries {
            let body = comment["body"].as_str().unwrap();
            if !body.contains(" complete. ") {
                continue;
            }
            count += 1;
            assert!(body.contains("Outcome verified.") && body.contains("Check setup."));
            assert!(!body.contains("@shylock-bot") && !body.contains('…'));
        }
        assert_eq!(count, 3);
        s["issues"]["104"]["state"] = json!("closed");
    }
    drop(h);
    let restarted = start();
    closed_event(&restarted, 104).await;
    closed_event(&restarted, 104).await;
    let prompt = std::fs::read_to_string(dir.path().join("1")).unwrap();
    assert!(prompt.contains("Outcome verified. → Check setup."));
    assert!(!prompt.contains("Research stopped") && !prompt.contains("forge-bot:delivery"));
    let s = db.0.lock().unwrap();
    assert_eq!(s["issues"]["1"]["state"], "closed");
    let comments = s["comments"]["1"].as_array().unwrap();
    assert_eq!(
        comments
            .iter()
            .filter(|c| c["body"].as_str().unwrap().contains(&detail))
            .count(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn navigator_reassesses_fanren_only_after_verified_changes() {
    for (mode, options, rounds, closed, notice) in [
        ("changed", "", 2, true, "Starting round 2"),
        ("twice", "", 3, true, "Starting round 3"),
        (
            "changed",
            "--max_round=1",
            1,
            false,
            "limit (1) prevents reassessment",
        ),
        ("blocked", "", 1, false, "Acceptance is blocked"),
        ("satisfied", "", 1, true, "Goal satisfied without changes"),
        ("malformed", "", 1, false, "Invalid Navigator"),
        ("blank", "", 1, false, "evidence must not be blank"),
    ] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let goal = "Make the game more fun";
        let start = || navigator_harness(dir.path(), workflow_api(&base), mode);
        let h = start();
        navigator_request(&h, &db, 77, goal, options).await;
        let deliveries = if mode == "twice" { 2 } else { 1 };
        for i in 0..deliveries {
            let work = 104 + i * 4;
            let key = work.to_string();
            {
                let mut s = db.0.lock().unwrap();
                assert_eq!(s["issues"]["1"]["state"], "open");
                assert_eq!(s["deps"]["1"][i], work);
                assert_eq!(s["comments"][&key].as_array().unwrap().len(), 1);
                assert!(
                    s["comments"][&key][0]["body"]
                        .as_str()
                        .unwrap()
                        .starts_with("@shylock-bot ")
                );
                s["issues"][&key]["state"] = json!("closed");
                s["comments"][&key].as_array_mut().unwrap().push(json!({"user":{"login":"shylock-bot"},"body":"Shorter route and optional early combat"}));
            }
            if mode == "changed" && options.is_empty() {
                // An unconfirmed dispatch cannot trigger verification.
                db.0.lock().unwrap()["comments"][&key][0]["user"]["login"] = json!("stranger");
                closed_event(&h, work as u64).await;
                assert_eq!(h.sessions.list().len(), 3);
                db.0.lock().unwrap()["comments"][&key][0]["user"]["login"] = json!("nav");
                // Lose the response after the forge accepted the verdict.
                lose_verdict_response(&h, &db, work as u64).await;
            }
            // A restart can discover the same closed work as the webhook.
            let restarted = start();
            for _ in 0..2 {
                closed_event(&restarted, work as u64).await;
            }
            let acceptance = std::fs::read_to_string(dir.path().join("1")).unwrap();
            assert!(acceptance.contains(&format!("Delegated work #{work}.")));
            assert!(acceptance.contains(goal) && acceptance.contains("unrelated commits"));
            if i + 1 < rounds {
                assert!(acceptance.contains(&format!("finding {}", work - 1)));
                assert!(!acceptance.contains(&format!("finding {}", work - 2)));
                for step in 1..=3 {
                    let prompt =
                        std::fs::read_to_string(dir.path().join((work + step).to_string()))
                            .unwrap();
                    assert!(prompt.contains(&format!("Round {}, step {step} of 3", i + 2)));
                    assert!(prompt.contains(goal));
                    for prior in [
                        "finding ",
                        "combined actions",
                        "Work #",
                        "verified delivery",
                        "optional early combat",
                    ] {
                        assert!(!prompt.contains(prior), "{prompt}");
                    }
                }
            }
        }
        let s = db.0.lock().unwrap();
        assert_eq!(
            s["issues"]["1"]["state"],
            if closed { "closed" } else { "open" },
            "{mode}"
        );
        assert_eq!(s["deps"]["1"].as_array().unwrap().len(), deliveries);
        assert_eq!(
            s["issues"].as_object().unwrap().len(),
            3 + rounds * 3 + deliveries,
            "{mode}"
        );
        assert_eq!(
            s["comments"]["1"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| c["body"].as_str().unwrap().contains(notice))
                .count(),
            1,
            "{mode}"
        );
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        assert_eq!(trace.lines().count(), rounds * 3 + deliveries, "{mode}");
        assert!(trace.lines().all(|line| line.contains("--model chosen")));
        server.abort();
    }
}

#[tokio::test]
async fn navigator_isolates_steps_and_applies_round_bounds() {
    for (bounds, mode, count, stop) in [
        ("--max_round=2", "two-rounds", 6, "maximum rounds reached"),
        (
            "--min_round=2",
            "two-rounds",
            6,
            "no further research recommended",
        ),
        ("", "enough", 3, "no further research recommended"),
        ("", "continue-twice", 6, "no further research recommended"),
        ("--max_round=1", "continue", 3, "maximum rounds reached"),
        ("", "none", 3, "no further research recommended"),
        ("", "invalid", 3, "scope must be a prompted login or none"),
        ("", "missing", 3, "missing decision"),
        ("", "fail", 1, "Agent failed"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = navigator_harness(dir.path(), api.clone(), mode);
        let payload = nav_payload(&format!("--ascension=-2 {bounds}"));
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 0);
        wait_for_jobs(&h.sessions).await;
        let issues = api.issues();
        let dispatch = matches!(
            mode,
            "enough" | "continue" | "continue-twice" | "two-rounds"
        );
        assert_eq!(
            issues.len(),
            count + usize::from(dispatch),
            "{mode} {:?}",
            api.comments()
        );
        assert_eq!(
            api.closed_issues(),
            (101..101 + count as u64 - u64::from(!dispatch && mode != "none"))
                .chain((mode == "none").then_some(1))
                .collect::<Vec<_>>()
        );
        assert_eq!(h.sessions.list().len(), count);
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        let runs = count;
        assert_eq!(trace.lines().count(), runs, "{trace}");
        let keys: std::collections::HashSet<_> = trace
            .lines()
            .map(|line| line.split_whitespace().last().unwrap())
            .collect();
        assert_eq!(keys.len(), runs);
        let mut calls = trace.lines();
        for (i, (title, body)) in issues[..count].iter().enumerate() {
            let n = i + 101;
            let prefix = format!(
                "{n} nav-token --model chosen planner user:nav:forgejo:shylock/forge-bot:navigator:"
            );
            let call = calls.next().unwrap();
            assert!(call.starts_with(&prefix));
            assert!(call.ends_with(&format!(":{}:{}", i / 3 + 1, i % 3 + 1)));
            assert!(body.contains("/issues/1#issuecomment-77"));
            assert!(body.contains("forge-bot:navigator:"));
            assert!(!body.contains('@'));
            let step = format!("{}, step {}", i / 3 + 1, i % 3 + 1);
            let topic = [
                "project status and competitive product analysis",
                "expert research",
                "user feedback and product exercise",
            ][i % 3];
            assert_eq!(title, &format!("Navigator round {step} · {topic}"));
            let prompt = std::fs::read_to_string(dir.path().join(n.to_string())).unwrap();
            assert!(!prompt.contains("finding ") && !prompt.contains("action from "));
            assert_eq!(prompt.contains("decision"), i % 3 == 2);
            assert!(
                prompt.contains(r#"call the implementing role by returning its login in "scope""#)
            );
            assert!(
                prompt.contains(
                    "Forge-bot creates the work issue, assigns it and dispatches the work"
                )
            );
            assert!(!prompt.contains("Your role is research only"));
            snapshot_prompt(&format!("navigator_{n}"), &dir, &prompt);
            let session = h
                .sessions
                .get(&format!("user:nav:forgejo:shylock/forge-bot:issue:{n}"))
                .unwrap();
            assert_eq!(session.runs.len(), 1);
            assert_eq!(
                session.runs.last().unwrap().success,
                Some(i + 1 != count || !matches!(mode, "fail" | "missing" | "invalid"))
            );
        }
        let comments = api.comments();
        assert!(
            comments[..comments.len() - usize::from(dispatch)]
                .iter()
                .all(|(_, text)| !text.contains('@'))
        );
        if !dispatch && mode != "none" {
            let (url, body) = comments.last().unwrap();
            assert!(url.path().ends_with(&format!("/issues/{}", 100 + count)));
            assert!(body.contains("halted") && body.contains(stop));
            assert!(!body.contains("complete"));
        }
        if dispatch || mode == "none" {
            assert_eq!(comments.len(), 2 * count + usize::from(dispatch));
            for (i, posts) in comments[..2 * count].as_chunks::<2>().0.iter().enumerate() {
                assert!(posts[0].0.path().ends_with(&format!("/issues/{}", 101 + i)));
                assert!(posts[0].1.contains(&format!("finding {}", 101 + i)));
                assert!(posts[1].0.path().ends_with("/issues/1"));
                assert!(posts[1].1.contains(&format!("/issues/{})", 101 + i)));
            }
            for (round, posts) in comments[..2 * count].as_chunks::<6>().0.iter().enumerate() {
                let recommendation = if mode.starts_with("continue") && round == 0 {
                    "Navigator recommends more research."
                } else {
                    "Navigator has enough evidence to recommend the next action."
                };
                assert!(posts[4].1.contains(recommendation));
                assert!(!posts[4].1.contains("synthesis"));
                assert!(
                    posts[4]
                        .1
                        .contains(&format!("action from {}", 103 + round * 3))
                );
                let summary = &posts[5].1;
                assert!(summary.contains(&format!(
                    " complete. #{} — finding {}",
                    103 + round * 3,
                    103 + round * 3
                )));
                assert!(summary.contains(recommendation));
                if (round + 1) * 3 < count {
                    assert!(!summary.contains("Navigator finished"));
                    assert!(!summary.contains("hand off"));
                }
            }
            let final_summary = &comments[2 * count - 1].1;
            assert!(final_summary.contains(stop));
            let next = if dispatch {
                "Waiting for the default agent on"
            } else {
                "No implementation handoff is planned."
            };
            assert!(final_summary.contains(next));
        }
        if dispatch {
            let (url, body) = comments.last().unwrap();
            assert!(url.path().ends_with(&format!("/issues/{}", 101 + count)));
            assert!(body.starts_with("@shylock-bot --ascension=-2 Implement"));
            assert!(body.contains("prioritized list"));
            let body = &issues[count].1;
            assert!(body.contains(&format!("action from {}", 100 + count)));
            for i in 0..count {
                assert_eq!(body.contains(&format!("#{}", 101 + i)), i == count - 1);
            }
        }
        assert!(
            comments
                .iter()
                .any(|(url, text)| url.path().ends_with("/issues/1") && text.contains(stop)),
            "{comments:?}"
        );
        let restart = navigator_harness(dir.path(), api.clone(), mode);
        assert_eq!(accepted(&restart.app, "issue_comment", &payload).await, 0);
        assert!(restart.sessions.pending_jobs().unwrap().is_empty());
        if bounds == "--max_round=2" {
            for n in [101, 106] {
                let url = format!("http://forge.local:3000/shylock/forge-bot/issues/{n}");
                let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
                event["issue"]["number"] = json!(n);
                event["issue"]["html_url"] = json!(url);
                event["comment"]["id"] = json!(n);
                event["comment"]["html_url"] = json!(format!("{url}#issuecomment-{n}"));
                assert_eq!(
                    accepted(&restart.app, "issue_comment", &event.to_string()).await,
                    1
                );
                wait_for_jobs(&restart.sessions).await;
                assert!(
                    std::fs::read_to_string(dir.path().join(n.to_string()))
                        .unwrap()
                        .contains("--ascension=-2")
                );
            }
        }
    }
}

fn work_event(number: u64) -> Value {
    let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
    event["issue"]["number"] = json!(number);
    event["issue"]["html_url"] = json!(format!(
        "http://forge.local:3000/shylock/forge-bot/issues/{number}"
    ));
    event
}

async fn deliver_navigator_handoff_twice(h: &Harness, event: Value, body: &str) {
    let event = thread_comment(event, 78, "nav", body);
    for expected in [1, 0] {
        assert_eq!(
            accepted(&h.app, "issue_comment", &event.to_string()).await,
            expected
        );
    }
    wait_for_jobs(&h.sessions).await;
}

#[tokio::test]
async fn navigator_preserves_prioritized_fixes_in_one_issue_handoff() {
    for (mode, login) in [
        ("orchestrator", Some("lead-bot")),
        ("fallback", Some("plan-bot")),
        ("bare", Some("shylock-bot")),
        ("none", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = navigator_harness(dir.path(), api.clone(), mode);
        let goal = if mode == "none" {
            "research only"
        } else {
            "investigate and fix the movement bugs"
        };
        let payload = nav_payload("").replace("improve setup", goal);
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        wait_for_jobs(&h.sessions).await;
        let step = std::fs::read_to_string(dir.path().join("103")).unwrap();
        assert!(
            step.contains(
                r#"only required changes and checks in "next_action", in priority order"#
            )
        );
        let lead = login.unwrap_or("shylock-bot");
        let planner = match mode {
            "orchestrator" => "forgejo-event",
            "fallback" => "plan-bot",
            _ => "shylock-bot",
        };
        assert!(step.contains(&format!(r#""{lead}" for long or multi-task work"#)));
        assert!(step.contains(&format!(r#""{planner}" for one change"#)));
        assert!(step.contains(r#""shylock-bot" for a straightforward change"#));

        let comments = api.comments();
        assert_eq!(comments.len(), 6 + usize::from(login.is_some()));
        let (parent, summary) = &comments[5];
        assert!(parent.path().ends_with("/issues/1"));
        assert_eq!(summary.contains("Navigator finished"), login.is_none());
        assert!(comments[..6].iter().all(|(_, body)| !body.contains('@')));
        let Some(login) = login else {
            assert_eq!(h.sessions.list().len(), 3);
            continue;
        };
        let (url, body) = &comments[6];
        assert!(url.path().ends_with("/issues/104"));
        assert!(summary.contains("Waiting") && summary.contains(url.as_str()));
        let work = &api.issues()[3].1;
        assert!(!work.contains('@'));
        assert!(work.contains("/issues/1#issuecomment-77") && work.contains("step report #103"));
        assert!(work.contains(
            "1. Keep the companion visible during reversals. 2. Fix NPC spacing near the seller."
        ));
        assert!(body.starts_with(&format!("@{login} ")));
        assert_eq!(body.matches('@').count(), 1);
        deliver_navigator_handoff_twice(&h, work_event(104), body).await;

        let prompt = std::fs::read_to_string(dir.path().join("104")).unwrap();
        snapshot_prompt(&format!("navigator_fixes_{mode}"), &dir, &prompt);
        assert!(!body.contains("Fix NPC spacing"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sequence"))
                .unwrap()
                .lines()
                .count(),
            4
        );
        assert_eq!(api.issues().len(), 4);
        assert_eq!(api.comments().len(), 7);
        assert!(!body.contains("resume ") && !body.contains("forge-bot:parent:"));
    }
}

#[tokio::test]
async fn navigator_handoff_routes_once_on_the_work_issue_with_recipient_settings() {
    for (mode, login, id, action) in [
        ("orchestrator", "lead-bot", "lead-bot", "Coordinate"),
        ("planner", "plan-bot", "plan-bot", "Plan"),
        ("enough", "shylock-bot", "default", "Implement"),
        ("fallback", "plan-bot", "plan-bot", "Plan"),
        ("bare", "shylock-bot", "default", "Implement"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = navigator_harness(dir.path(), api.clone(), mode);
        let mut event: Value =
            serde_json::from_str(&nav_payload("--ascension=+1").replace("/issues/", "/pulls/"))
                .unwrap();
        event["issue"]["pull_request"] = json!({"url":"x"});
        assert_eq!(
            accepted(&h.app, "issue_comment", &event.to_string()).await,
            1
        );
        wait_for_jobs(&h.sessions).await;
        let comments = api.comments();
        assert_eq!(comments.len(), 7);
        assert!(comments[..6].iter().all(|(_, body)| !body.contains('@')));
        let role = match id {
            "lead-bot" => "orchestrator",
            "plan-bot" => "planner",
            _ => "default agent",
        };
        assert!(
            comments[5]
                .1
                .contains(&format!("Waiting for the {role} on"))
        );
        assert!(!comments[5].1.contains(login));
        let (url, body) = &comments[6];
        assert!(url.path().ends_with("/issues/104"));
        assert!(comments[5].0.path().ends_with("/pulls/1"));
        let event = work_event(104);
        assert_eq!(api.closed_issues(), [101, 102, 103]);
        let work = &api.issues()[3].1;
        assert!(work.contains("finished and validated"));
        assert!(body.starts_with(&format!("@{login} --ascension=+1 {action}")));
        assert_eq!(body.matches('@').count(), 1);
        assert!(body.contains("/pulls/1#issuecomment-77"));
        assert!(work.contains("step report #103"));
        deliver_navigator_handoff_twice(&h, event.clone(), body).await;
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        assert_eq!(trace.lines().count(), 4);
        let worker = trace.lines().last().unwrap();
        assert!(worker.contains(" --model recipient "), "{worker}");
        assert!(worker.contains(&format!("user:{id}:forgejo:")));
        let prompt = std::fs::read_to_string(dir.path().join("104")).unwrap();
        snapshot_prompt(&format!("navigator_handoff_{mode}"), &dir, &prompt);
        assert_eq!(api.issues().len(), 4);
    }
}

#[tokio::test]
async fn navigator_invalid_bounds_are_reported_once_and_cancel_halts() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let h = navigator_harness(dir.path(), api.clone(), "cancel");
    let invalid = nav_payload("--min_round=3 --max_round=2");
    for _ in 0..2 {
        assert_eq!(accepted(&h.app, "issue_comment", &invalid).await, 0);
    }
    assert_eq!(api.comments().len(), 1);
    let conflicting = nav_payload("--follow-up --max_round=1").replace("77", "79");
    assert_eq!(accepted(&h.app, "issue_comment", &conflicting).await, 0);
    assert!(api.comments()[1].1.contains("Supply --follow-up once"));
    assert!(api.issues().is_empty());
    assert_eq!(
        accepted(
            &h.app,
            "issue_comment",
            &nav_payload("").replace("77", "78")
        )
        .await,
        1
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("sequence").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        h.dispatcher
            .terminate("user:nav:forgejo:shylock/forge-bot:issue:101")
    );
    wait_for_jobs(&h.sessions).await;
    assert_eq!(api.issues().len(), 1);
    assert!(api.closed_issues().is_empty());
    assert!(
        api.comments()
            .iter()
            .any(|(url, body)| url.path().ends_with("/issues/101")
                && body.contains("halted")
                && body.contains("cancelled"))
    );
    assert!(api.comments().iter().all(|(_, body)| !body.contains('@')));
    assert!(
        api.comments()
            .iter()
            .any(|(_, body)| body.contains("cancelled"))
    );
}

fn block_navigation_writes(dir: &std::path::Path, block_halt: bool) {
    let condition = if block_halt {
        "1"
    } else {
        "old.state='pending'"
    };
    database(dir)
        .execute_batch(&format!(
            "CREATE TRIGGER fail BEFORE UPDATE OF payload ON jobs WHEN {condition}
         BEGIN SELECT RAISE(ABORT,'cursor write failure'); END"
        ))
        .unwrap();
}

fn restore_navigation_writes(dir: &std::path::Path) {
    database(dir).execute_batch("DROP TRIGGER fail").unwrap();
}

#[tokio::test]
async fn navigator_recovers_created_child_from_quarantine_without_starting_research() {
    use forge_bot::error::Result;
    use forge_bot::forge::ForgeMessage;
    use forge_bot::forge_api::{ForgeApi, RecordingForgeApi};

    struct Interrupted {
        dir: std::path::PathBuf,
        forge: Arc<RecordingForgeApi>,
        lookup: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl ForgeApi for Interrupted {
        async fn create_issue(
            &self,
            parent: &ForgeMessage,
            title: &str,
            body: &str,
        ) -> Result<u64> {
            let number = self.forge.create_issue(parent, title, body).await?;
            block_navigation_writes(&self.dir, true);
            Ok(number)
        }

        async fn has_issue_comment(
            &self,
            message: &ForgeMessage,
            _: &str,
            _: &str,
        ) -> Result<bool> {
            assert_eq!(message.number, Some(1));
            self.lookup.notify_one();
            std::future::pending().await
        }

        async fn post_comment(&self, location: &url::Url, body: &str) -> Result<()> {
            self.forge.post_comment(location, body).await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(RecordingForgeApi::new());
    let interrupted = Arc::new(Interrupted {
        dir: dir.path().to_owned(),
        forge: api.clone(),
        lookup: tokio::sync::Notify::new(),
    });
    let h = navigator_harness(dir.path(), interrupted.clone(), "enough");
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    tokio::time::timeout(Duration::from_secs(5), interrupted.lookup.notified())
        .await
        .unwrap();
    let cursor: String = database(dir.path())
        .query_row("SELECT payload FROM jobs WHERE state='halt'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let raw: Value = serde_json::from_str(&cursor).unwrap();
    assert_eq!(raw["navigator"]["phase"], "Creating");
    assert_eq!(raw["message"]["number"], 1);

    // The original quarantine is sufficient even with writes still blocked.
    let restarted = navigator_harness(dir.path(), api.clone(), "enough");
    wait_for_jobs(&restarted.sessions).await;
    restore_navigation_writes(dir.path());
    assert!(!dir.path().join("sequence").exists());
    assert_eq!(api.issues().len(), 1);
    assert!(api.closed_issues().is_empty());
    let comments = api.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[0].0.path().ends_with("/issues/1"));
    assert!(comments[0].1.contains("/issues/101"));
    assert!(comments[1].0.path().ends_with("/issues/101"));
    assert!(
        comments
            .iter()
            .all(|(_, body)| body.contains("halted") && !body.contains('@'))
    );
}

fn verification_calls(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join("sequence"))
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("1 "))
        .count()
}

async fn hold_verification(
    h: &Harness,
    db: &Workflow,
    dir: &std::path::Path,
) -> std::path::PathBuf {
    navigator_request(h, db, 77, "Improve onboarding", "").await;
    set_navigator_work(db, 102, Some(20));
    let gate = dir.join("hold-verification");
    std::fs::write(&gate, "").unwrap();
    wake_issue(h, 102).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while verification_calls(dir) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    gate
}

#[tokio::test]
async fn poller_retries_navigator_verification_after_ascensions_recover() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let h = navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    navigator_request(&h, &db, 77, "Improve onboarding", "").await;
    let poller = workflow_poller(&h, dir.path(), &base);
    let conn = database(dir.path());
    conn.execute_batch("ALTER TABLE ascensions RENAME TO offline")
        .unwrap();
    set_navigator_work(&db, 102, Some(20));
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    assert_eq!(verification_calls(dir.path()), 0);

    conn.execute_batch("ALTER TABLE offline RENAME TO ascensions")
        .unwrap();
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    assert_eq!(verification_calls(dir.path()), 1);
    poller.tick().await.unwrap();
    assert_idle(&h).await;
    assert_eq!(verification_calls(dir.path()), 1);
    server.abort();
}

#[tokio::test]
async fn cancelling_live_verification_retires_the_refreshed_cursor_before_restart() {
    let (db, base, server) = Workflow::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || navigator_harness(dir.path(), workflow_api(&base), "three-actions");
    let h = start();
    let gate = hold_verification(&h, &db, dir.path()).await;
    assert!(
        h.dispatcher
            .terminate("user:nav:forgejo:shylock/forge-bot:issue:1")
    );
    assert_idle(&h).await;
    let halts = || {
        db.0.lock().unwrap()["comments"]["1"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|comment| comment["body"].as_str().unwrap().contains("halted"))
            .count()
    };
    assert_eq!(halts(), 1);
    drop(h);
    std::fs::remove_file(gate).unwrap();
    let restarted = start();
    assert_idle(&restarted).await;
    closed_event(&restarted, 102).await;
    assert_eq!(verification_calls(dir.path()), 1);
    assert_eq!(halts(), 1);
    server.abort();
}

#[tokio::test]
async fn navigator_verification_recovers_a_terminal_closure_without_replaying() {
    for (block_all, legacy) in [(true, false), (false, false), (true, true), (false, true)] {
        let (db, base, server) = Workflow::start().await;
        let dir = tempfile::tempdir().unwrap();
        let start = || navigator_harness(dir.path(), workflow_api(&base), "three-actions");
        let h = start();
        let gate = hold_verification(&h, &db, dir.path()).await;
        let conn = database(dir.path());
        if block_all {
            conn.execute_batch(
                "CREATE TRIGGER fail BEFORE UPDATE ON jobs
                BEGIN SELECT RAISE(ABORT, 'cursor unavailable'); END;
                CREATE TRIGGER fail_result BEFORE UPDATE ON runs
                BEGIN SELECT RAISE(ABORT, 'result unavailable'); END",
            )
            .unwrap();
        } else {
            block_navigation_writes(dir.path(), true);
            // Keep the exact state left by a crash before archival.
            conn.execute_batch(
                "CREATE TRIGGER fail_archive BEFORE UPDATE OF state ON jobs
                WHEN NEW.state = 'done' BEGIN SELECT RAISE(ABORT, 'archive unavailable'); END",
            )
            .unwrap();
        }
        std::fs::remove_file(gate).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while h.dispatcher.capacity().busy > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let state: String = conn
            .query_row("SELECT state FROM jobs WHERE state != 'done'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(state, if block_all { "pending" } else { "halt" });
        conn.execute_batch("DROP TRIGGER fail; DROP TRIGGER IF EXISTS fail_archive; DROP TRIGGER IF EXISTS fail_result;").unwrap();
        if legacy {
            // Before the cursor was checkpointed at start, the same failure
            // left a plain dependency delivery in either state.
            conn.execute(
                "UPDATE jobs SET payload=json_remove(payload, '$.navigator') WHERE state != 'done'",
                [],
            )
            .unwrap();
        }
        drop(h);
        let restarted = start();
        assert_idle(&restarted).await;
        closed_event(&restarted, 102).await;
        assert_eq!(verification_calls(dir.path()), 1);
        assert!(restarted.sessions.pending_jobs().unwrap().is_empty());
        server.abort();
    }
}

#[tokio::test]
async fn navigator_terminal_attempt_prevents_replay_when_all_cursor_updates_fail() {
    for (mode, block_result) in [
        ("cancel", false),
        ("delayed_failure", false),
        ("cancel", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = navigator_harness(dir.path(), api.clone(), mode);
        assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
        let trace = dir.path().join("sequence");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !trace.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        database(dir.path())
            .execute_batch(
                "CREATE TRIGGER fail BEFORE UPDATE ON jobs
             BEGIN SELECT RAISE(ABORT, 'cursor and quarantine unavailable'); END",
            )
            .unwrap();
        if block_result {
            database(dir.path())
                .execute_batch(
                    "CREATE TRIGGER fail_result BEFORE UPDATE ON runs
                 BEGIN SELECT RAISE(ABORT, 'result unavailable'); END",
                )
                .unwrap();
        }
        if mode == "cancel" {
            assert!(
                h.dispatcher
                    .terminate("user:nav:forgejo:shylock/forge-bot:issue:101")
            );
        } else {
            std::fs::write(dir.path().join("fail"), "").unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while h.dispatcher.capacity().busy > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(h.sessions.list()[0].runs[0].success, Some(false));
        assert!(
            api.comments()
                .iter()
                .any(|(url, body)| url.path().ends_with("/issues/101")
                    && body.contains("Reconcile the cursor"))
        );
        assert_eq!(
            database(dir.path())
                .query_row(
                    "SELECT payload ->> '$.navigator.phase' FROM jobs WHERE state='pending'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "Active"
        );
        if block_result {
            database(dir.path())
                .execute_batch("DROP TRIGGER fail_result")
                .unwrap();
        }
        restore_navigation_writes(dir.path());
        let restarted = navigator_harness(dir.path(), api.clone(), "enough");
        wait_for_jobs(&restarted.sessions).await;
        assert_eq!(std::fs::read_to_string(trace).unwrap().lines().count(), 1);
        assert_eq!(restarted.sessions.list()[0].runs.len(), 1);
        assert_eq!(
            api.comments()
                .iter()
                .filter(|(_, body)| body.contains("halted"))
                .count(),
            2
        );
        assert!(api.closed_issues().is_empty());
    }
}

#[tokio::test]
async fn navigator_cancel_with_failed_checkpoint_cannot_restart_research() {
    for block_halt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = navigator_harness(dir.path(), api.clone(), "cancel");
        assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join("sequence").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        block_navigation_writes(dir.path(), block_halt);
        assert!(
            h.dispatcher
                .terminate("user:nav:forgejo:shylock/forge-bot:issue:101")
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while h.dispatcher.capacity().busy > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            database(dir.path())
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM jobs WHERE state='halt')",
                    [],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap(),
            block_halt
        );
        assert!(api.closed_issues().is_empty());
        let before = api.comments();
        assert_eq!(before.len(), 2);
        assert!(before[0].0.path().ends_with("/issues/1"));
        assert!(before[1].0.path().ends_with("/issues/101"));
        restore_navigation_writes(dir.path());
        let restarted = navigator_harness(dir.path(), api.clone(), "enough");
        wait_for_jobs(&restarted.sessions).await;
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        assert_eq!(trace.lines().count(), 1, "{trace}");
        assert_eq!(api.issues().len(), 1);
        assert!(api.closed_issues().is_empty());
        let comments = api.comments();
        assert_eq!(comments, before);
        assert!(
            comments
                .iter()
                .all(|(_, body)| body.contains("cancelled") && !body.contains('@'))
        );
    }
}

#[tokio::test]
async fn navigator_reconciles_parent_halt_before_and_after_post_acceptance() {
    use axum::extract::Path;
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;

    for accepted_notice in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let reports = NavigatorIssues::default();
        let created = reports.clone();
        let create = post(move |Json(data): Json<Value>| async move {
            created.create(101, &data);
            Json(json!({"number":101}))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let visible = posts.clone();
        let written = posts.clone();
        let copied = Arc::new(Mutex::new(String::new()));
        let spoof = copied.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let first = Arc::new(Mutex::new(Some(tx)));
        let comments = post(
            move |Path(n): Path<u64>, Json(data): Json<Value>| async move {
                let body = data["body"].as_str().unwrap().to_owned();
                let interrupt = first.lock().unwrap().take();
                if interrupt.is_none() || accepted_notice {
                    written.lock().unwrap().push((n, body.clone()));
                }
                if let Some(tx) = interrupt {
                    assert_eq!(n, 1);
                    tx.send(body).unwrap();
                    std::future::pending::<()>().await;
                }
            },
        )
        .get(move |Path(n): Path<u64>| async move {
            let mut comments =
                vec![json!({"user":{"login":"other"}, "body":spoof.lock().unwrap().clone()})];
            comments.extend(
                visible
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(number, _)| *number == n)
                    .map(|(_, body)| json!({"user":{"login":"NAV"},"body":body})),
            );
            Json(comments)
        });
        let mock = reports
            .routes("token nav-token")
            .route("/api/v1/repos/shylock/forge-bot/issues", create)
            .route(
                "/api/v1/repos/shylock/forge-bot/issues/{number}/comments",
                comments,
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = Config::default();
        cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        });
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let api =
            Arc::new(HttpForgeApi::with_forgejo_token(cfg, Some("nav-token".into())).unwrap());
        let h = navigator_harness(dir.path(), api.clone(), "fail");
        assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
        let notice = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap();
        *copied.lock().unwrap() = notice.clone();
        let resume = tempfile::tempdir().unwrap();
        SessionStore::open(resume.path())
            .unwrap()
            .save_job(&h.sessions.pending_jobs().unwrap()[0])
            .unwrap();
        let restarted = navigator_harness(resume.path(), api, "enough");
        wait_for_jobs(&restarted.sessions).await;
        assert!(!resume.path().join("sequence").exists());
        assert_eq!(reports.0.lock().unwrap()[&101]["state"], "open");
        let posts = posts.lock().unwrap();
        assert_eq!(posts.len(), 2, "{posts:?}");
        assert_eq!(posts[0], (1, notice));
        assert_eq!(posts[1].0, 101);
        assert!(
            posts
                .iter()
                .all(|(_, body)| body.contains("Agent failed") && !body.contains('@'))
        );
        server.abort();
    }
}

#[tokio::test]
async fn navigator_creation_denied_reports_on_parent_without_starting_an_agent() {
    #[derive(Default)]
    struct Denied(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl forge_bot::forge_api::ForgeApi for Denied {
        async fn create_issue(
            &self,
            _: &forge_bot::forge::ForgeMessage,
            _: &str,
            _: &str,
        ) -> forge_bot::error::Result<u64> {
            Err(forge_bot::error::BotError::ForgePermissionDenied(
                "issues disabled".into(),
            ))
        }
        async fn post_comment(&self, url: &url::Url, body: &str) -> forge_bot::error::Result<()> {
            assert!(url.path().ends_with("/issues/1"));
            self.0.lock().unwrap().push(body.into());
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(Denied::default());
    let h = navigator_harness(dir.path(), api.clone(), "enough");
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    wait_for_jobs(&h.sessions).await;
    assert!(h.sessions.list().is_empty());
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 0);
    let replies = api.0.lock().unwrap();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].contains("permission denied"));
}

fn navigator_codex_harness(
    dir: &std::path::Path,
    api: Arc<dyn forge_bot::forge_api::ForgeApi>,
    mode: &str,
) -> Harness {
    let mut agent = fake_codex_agent(dir);
    agent.env.insert("FAKE_CODEX_NAVIGATOR".into(), mode.into());
    navigator_with_codex_agent(dir, api, agent)
}

fn navigator_with_codex_agent(
    dir: &std::path::Path,
    api: Arc<dyn forge_bot::forge_api::ForgeApi>,
    agent: AgentConfig,
) -> Harness {
    harness_with_api(
        dir,
        |config| {
            config.users.insert(
                "nav".into(),
                UserConfig {
                    role: UserRole::Navigator,
                    host_user: "planner".into(),
                    agent: Some("codex".into()),
                    agent_model: None,
                    token: Some("navigator-token".into()),
                },
            );
            config.agents.overrides.insert("codex".into(), agent);
        },
        api,
    )
}

#[tokio::test]
async fn navigator_reports_codex_policy_stop_on_parent_and_child() {
    for tool in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let mut agent = fake_codex_agent(dir.path());
        agent.env.extend([
            ("FAKE_CODEX_STATUS".into(), "failed".into()),
            ("FAKE_CODEX_TOOL_STARTED".into(), u8::from(tool).to_string()),
            (
                "FAKE_CODEX_ERROR".into(),
                json!({
                    "codexErrorInfo": "cyberPolicy",
                    "message": "@someone private-text",
                    "additionalDetails": "private-details",
                })
                .to_string(),
            ),
        ]);
        let h = navigator_with_codex_agent(dir.path(), api.clone(), agent);
        let payload = nav_payload("").replace("--agent=custom", "--agent=codex");
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        wait_for_jobs(&h.sessions).await;
        let session = h
            .sessions
            .get("user:nav:forgejo:shylock/forge-bot:issue:101")
            .unwrap();
        let run = &session.runs[0];
        assert_eq!(run.success, Some(false));
        let comments = api.comments();
        assert_eq!(comments.len(), 2);
        for ((url, body), number) in comments.iter().zip([1, 101]) {
            assert!(url.path().ends_with(&format!("/issues/{number}")));
            assert!(
                body.contains("halted") && body.contains("cybersecurity policy"),
                "{body}"
            );
            assert!(body.contains(&run.job_id.to_string()), "{body}");
            assert_eq!(
                body.contains("Some actions may have completed"),
                tool,
                "{body}"
            );
            assert!(!body.contains('@') && !body.contains("private-"), "{body}");
        }
    }
}

#[test]
fn navigator_codex_isolates_steps_across_restart() {
    use forge_bot::error::Result;
    use forge_bot::forge::ForgeMessage;
    use forge_bot::forge_api::{ForgeApi, RecordingForgeApi};

    // Lose the response to the third creation after the forge accepts it.
    struct Interrupted(Arc<RecordingForgeApi>);
    #[async_trait::async_trait]
    impl ForgeApi for Interrupted {
        async fn create_issue(
            &self,
            parent: &ForgeMessage,
            title: &str,
            body: &str,
        ) -> Result<u64> {
            let n = self.0.create_issue(parent, title, body).await?;
            if n == 103 {
                std::future::pending().await
            } else {
                Ok(n)
            }
        }
        async fn close_issue(
            &self,
            parent: &ForgeMessage,
            child: &ForgeMessage,
            login: &str,
            marker: &str,
            halt: Option<&str>,
        ) -> Result<()> {
            self.0.close_issue(parent, child, login, marker, halt).await
        }
        async fn post_comment(&self, location: &url::Url, body: &str) -> Result<()> {
            self.0.post_comment(location, body).await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(RecordingForgeApi::new());
    let payload = nav_payload("--max_round=2").replace("--agent=custom", "--agent=codex");
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    runtime().block_on(async {
        let h =
            navigator_codex_harness(dir.path(), Arc::new(Interrupted(api.clone())), "two-rounds");
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while api.issues().len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(api.comments().len(), 4);
    });
    runtime().block_on(async {
        let h = navigator_codex_harness(dir.path(), api.clone(), "two-rounds");
        wait_for_jobs(&h.sessions).await;
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 0);
        assert_eq!(h.sessions.list().len(), 6);
    });
    assert_eq!(api.issues().len(), 7);
    let posts = api.comments();
    assert_eq!(posts.len(), 13);
    for (i, pair) in posts.as_chunks::<2>().0.iter().enumerate() {
        assert!(pair[0].0.path().ends_with(&format!("/issues/{}", 101 + i)));
        assert!(
            pair[1]
                .1
                .contains(&format!(":{}:{}:parent -->", i / 3 + 1, i % 3 + 1))
        );
    }
    assert!(posts[12].1.contains(":2:3:handoff -->"));

    let threads: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.path().join("threads.json")).unwrap()).unwrap();
    assert_eq!(threads.len(), 6);
    assert_eq!(
        threads
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        6
    );
    let calls: Vec<Value> = std::fs::read_to_string(dir.path().join("rpc.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|call| {
            matches!(
                call["method"].as_str(),
                Some("thread/start" | "thread/resume" | "turn/start")
            )
        })
        .collect();
    assert_eq!(calls.len(), 12);
    let (steps, _) = calls.as_chunks::<2>();
    let mut checkouts = std::collections::HashSet::new();
    for (i, [thread, turn]) in steps.iter().enumerate() {
        let id = &threads[i];
        assert_eq!(thread["method"], "thread/start");
        assert!(checkouts.insert(thread["params"]["cwd"].as_str().unwrap()));
        assert_eq!(turn["method"], "turn/start");
        assert_eq!(turn["params"]["threadId"], *id);
    }
}

#[derive(Clone, Default)]
struct NavigatorIssues(Arc<std::sync::Mutex<std::collections::HashMap<u64, Value>>>);

impl NavigatorIssues {
    fn create(&self, number: u64, data: &Value) {
        self.0.lock().unwrap().insert(
            number,
            json!({
                "number":number, "repository":{"full_name":"shylock/forge-bot"},
                "user":{"login":"nav"}, "state":"open", "body":data["body"]
            }),
        );
    }

    fn routes(&self, token: &'static str) -> Router {
        self.routes_with_fault(token, None)
    }

    fn routes_with_fault(&self, token: &'static str, fault: Option<(u64, bool)>) -> Router {
        use axum::{extract::Path, http::HeaderMap};
        let fault = Arc::new(std::sync::Mutex::new(fault));
        let read = self.clone();
        let write = self.clone();
        let goal = Arc::new(std::sync::Mutex::new(
            json!({"number":1,"repository":{"full_name":"shylock/forge-bot"},"state":"open"}),
        ));
        let original = goal.clone();
        let links = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let read_links = links.clone();
        Router::new().route(
            "/api/v1/repos/shylock/forge-bot/issues/104/dependencies",
            get(|| async { Json(json!([])) }),
        ).route("/api/v1/repos/shylock/forge-bot/issues/1/dependencies",
            get(move || async move { Json(read_links.lock().unwrap().clone()) })
            .post(move |Json(body):Json<Value>| async move {
                assert_eq!(body,json!({"owner":"shylock","repo":"forge-bot","index":104}));
                links.lock().unwrap().push(json!({"number":104,"repository":{"full_name":"shylock/forge-bot"},"state":"open"}));
                StatusCode::CREATED
            })
        ).route(
            "/api/v1/repos/shylock/forge-bot/issues/{number}",
            get(move |Path(n): Path<u64>, headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], token);
                if n == 1 {
                    return Json(original.lock().unwrap().clone());
                }
                Json(read.0.lock().unwrap()[&n].clone())
            })
            .patch(
                move |Path(n): Path<u64>, headers: HeaderMap, Json(data): Json<Value>| async move {
                    assert_eq!(headers["authorization"], token);
                    let mut issues = write.0.lock().unwrap();
                    let mut goal = goal.lock().unwrap();
                    let issue = if n == 1 {
                        &mut *goal
                    } else {
                        issues.get_mut(&n).unwrap()
                    };
                    if let Some(users) = data.get("assignees") {
                        issue["assignees"] = json!([{"login":users[0]}]);
                        return Ok(Json(issue.clone()));
                    }
                    assert_eq!(data, json!({"state":"closed"}));
                    assert!(
                        !issue["body"].as_str().unwrap_or("").ends_with(":work -->"),
                        "Navigator must never PATCH delegated work"
                    );
                    assert_eq!(issue["state"], "open");
                    let mut fault = fault.lock().unwrap();
                    if let Some((_, accepted)) = fault.take_if(|(number, _)| *number == n) {
                        if !accepted {
                            return Err(StatusCode::FORBIDDEN);
                        }
                        issue["state"] = json!("closed");
                        return Err(StatusCode::BAD_GATEWAY);
                    }
                    issue["state"] = json!("closed");
                    Ok(Json(issue.clone()))
                },
            ),
        )
    }
}

#[tokio::test]
async fn navigator_resumes_only_pending_closure_after_denial_or_lost_response() {
    use axum::extract::Path;
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;

    for interrupted in [101, 103] {
        for accepted_close in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let reports = NavigatorIssues::default();
            let created = reports.clone();
            let create = post(move |Json(data): Json<Value>| async move {
                let n = 101 + created.0.lock().unwrap().len() as u64;
                created.create(n, &data);
                Json(json!({"number":n}))
            });
            let posts = Arc::new(Mutex::new(Vec::new()));
            let visible = posts.clone();
            let written = posts.clone();
            let comments = post(
                move |Path(n): Path<u64>, Json(data): Json<Value>| async move {
                    written
                        .lock()
                        .unwrap()
                        .push((n, data["body"].as_str().unwrap().to_owned()));
                },
            )
            .get(move |Path(n): Path<u64>| async move {
                Json(
                    visible
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(number, _)| *number == n)
                        .map(|(_, body)| json!({"user":{"login":"nav"}, "body":body}))
                        .collect::<Vec<_>>(),
                )
            });
            let mock = reports
                .routes_with_fault("token nav-token", Some((interrupted, accepted_close)))
                .route("/api/v1/repos/shylock/forge-bot/issues", create)
                .route(
                    "/api/v1/repos/shylock/forge-bot/issues/{number}/comments",
                    comments,
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut cfg = Config::default();
            cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                ..Default::default()
            });
            let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
            let api =
                Arc::new(HttpForgeApi::with_forgejo_token(cfg, Some("nav-token".into())).unwrap());
            let h = navigator_harness(dir.path(), api.clone(), "enough");
            assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
            tokio::time::timeout(Duration::from_secs(5), async {
                while !posts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(n, body)| *n == 1 && body.contains("Could not confirm closure"))
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let diagnostic = posts.lock().unwrap().last().unwrap().1.clone();
            assert!(diagnostic.contains(&format!("/issues/{interrupted})")));
            assert_eq!(diagnostic.contains("permission denied"), !accepted_close);
            assert_eq!(h.sessions.pending_jobs().unwrap().len(), 1);
            assert_eq!(
                reports.0.lock().unwrap()[&interrupted]["state"] == "closed",
                accepted_close
            );
            let restarted = navigator_harness(dir.path(), api, "enough");
            wait_for_jobs(&restarted.sessions).await;
            let runs = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
            assert_eq!(runs.lines().count(), 3);
            assert!(
                reports
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(&n, issue)| issue["state"] == if n == 104 { "open" } else { "closed" })
            );
            let posts = posts.lock().unwrap();
            assert_eq!(posts.len(), 8);
            assert_eq!(
                posts.iter().filter(|(_, body)| body.contains('@')).count(),
                1
            );
            server.abort();
        }
    }
}

#[tokio::test]
async fn navigator_codex_reports_stay_on_the_signed_forge_despite_the_public_hostname() {
    use axum::http::{HeaderMap, Uri};
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;

    for mode in ["items", "deltas", "invalid"] {
        let dir = tempfile::tempdir().unwrap();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut cfg = Config::default();
        let mut servers = Vec::new();
        let reports = NavigatorIssues::default();
        for forge in ["github", "forgejo"] {
            let log = writes.clone();
            let create = reports.clone();
            let mock = reports.routes("token navigator-token").fallback(
                post(
                    move |uri: Uri, headers: HeaderMap, Json(data): Json<Value>| async move {
                        let mut log = log.lock().unwrap();
                        let number = 101 + create.0.lock().unwrap().len();
                        if uri.path().ends_with("/issues") {
                            create.create(number as u64, &data);
                        }
                        log.push((
                            forge,
                            uri.path().to_owned(),
                            headers["authorization"].to_str().unwrap().to_owned(),
                            data,
                        ));
                        Json(json!({"number":number}))
                    },
                )
                .get(|| async { Json(json!([])) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            if forge == "github" {
                cfg.forges.github = Some(forge_bot::config::GithubConfig {
                    base_url,
                    token: Some("github-token".into()),
                    ..Default::default()
                });
            } else {
                cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
                    base_url,
                    token: Some("global-token".into()),
                    ..Default::default()
                });
            }
            servers.push(tokio::spawn(async move {
                axum::serve(listener, mock).await.unwrap()
            }));
        }
        let api = HttpForgeApi::with_forgejo_token(cfg, Some("navigator-token".into())).unwrap();
        let h = navigator_codex_harness(dir.path(), Arc::new(api), mode);
        let payload = nav_payload("--max_round=1")
            .replace("--agent=custom", "--agent=codex")
            .replace("forge.local:3000", "github-mirror.internal.test");
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        wait_for_jobs(&h.sessions).await;
        for server in servers {
            server.abort();
        }
        let writes = writes.lock().unwrap();
        for (forge, _, auth, _) in writes.iter() {
            assert_eq!(*forge, "forgejo");
            assert_eq!(auth, "token navigator-token");
        }
        assert!(
            reports
                .0
                .lock()
                .unwrap()
                .iter()
                .all(|(&n, issue)| issue["state"]
                    == if n == 104 || mode == "invalid" {
                        "open"
                    } else {
                        "closed"
                    })
        );
        if mode == "invalid" {
            assert_eq!(writes.len(), 3, "{writes:?}");
            assert!(writes[2].3["body"].as_str().unwrap().contains("halted"));
            assert!(
                writes[1].3["body"]
                    .as_str()
                    .unwrap()
                    .contains("Invalid Navigator result")
            );
            continue;
        }
        assert_eq!(writes.len(), 11, "{mode}: {writes:?}");
        assert!(
            writes[10].3["body"]
                .as_str()
                .unwrap()
                .starts_with("@shylock-bot ")
        );
        assert!(writes[8].1.ends_with("/issues"));
        assert!(writes[9].1.ends_with("/issues/1/comments"));
        assert!(writes[10].1.ends_with("/issues/104/comments"));
        for (i, group) in writes[..8].chunks(3).enumerate() {
            let issues = "/api/v1/repos/shylock/forge-bot/issues";
            assert_eq!(group[0].1, issues);
            assert_eq!(group[1].1, format!("{issues}/{}/comments", 101 + i));
            if i < 2 {
                assert_eq!(group[2].1, format!("{issues}/1/comments"));
            }
            assert!(
                !group[1].3["body"]
                    .as_str()
                    .unwrap()
                    .contains("Checking setup.")
            );
        }
        assert!(h.sessions.list().iter().all(|session| {
            session.runs[0]
                .summary
                .as_ref()
                .unwrap()
                .contains("Checking setup.")
        }));
    }
}

#[tokio::test]
async fn navigator_reconciles_child_and_parent_posts_independently_after_restart() {
    use axum::{extract::Path, http::HeaderMap};
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Capture the durable job while the server has the comment but the
    // dispatcher hasn't received its response. Restore both sides of that
    // boundary for the final child report, parent summary and handoff.
    let dir = tempfile::tempdir().unwrap();
    let current = Arc::new(Mutex::new(SessionStore::open(dir.path()).unwrap()));
    let store = current.clone();
    let posts = Arc::new(Mutex::new(Vec::new()));
    let accepted_posts = posts.clone();
    let visible = posts.clone();
    let next = Arc::new(std::sync::atomic::AtomicU64::new(101));
    let counter = next.clone();
    let reports = NavigatorIssues::default();
    let created = reports.clone();
    let create = post(move |Json(data): Json<Value>| {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        created.create(n, &data);
        async move { Json(json!({"number": n})) }
    });
    let fail_handoff = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fail = fail_handoff.clone();
    let (ready, mut handoff) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let pending = release.clone();
    let publish = post(move |Path(number): Path<u64>, Json(data): Json<Value>| {
        let job = store.lock().unwrap().pending_jobs().unwrap().pop().unwrap();
        let body = data["body"].as_str().unwrap().to_owned();
        let ambiguous = body.contains(":handoff -->") && fail.load(Ordering::SeqCst);
        let wait = body.contains(":handoff -->") && ready.send(body.clone()).is_ok();
        let pending = pending.clone();
        accepted_posts.lock().unwrap().push((number, body, job));
        async move {
            if wait {
                pending.notified().await;
            }
            if ambiguous {
                StatusCode::BAD_GATEWAY
            } else {
                StatusCode::OK
            }
        }
    });
    // Forgejo returns every comment on this endpoint, ignoring any page
    // parameter. Even a missing report has a nonempty list with a copied marker.
    let copied = Arc::new(Mutex::new(String::new()));
    let spoof = copied.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let requests = reads.clone();
    let comments = publish.get(move |Path(number): Path<u64>, headers: HeaderMap| {
        assert_eq!(headers["authorization"], "token nav-token");
        requests.fetch_add(1, Ordering::SeqCst);
        let other = spoof.lock().unwrap().clone();
        let mut list = vec![json!({"id":1,"user":{"login":"other"},"body":other})];
        for (i, (n, body, _)) in visible.lock().unwrap().iter().enumerate() {
            if *n == number {
                list.push(json!({"id":i+2,"user":{"login":"NAV"},"body":body}));
            }
        }
        async move { Json(list) }
    });
    let mock = reports
        .routes("token nav-token")
        .route("/api/v1/repos/shylock/forge-bot/issues", create)
        .route(
            "/api/v1/repos/shylock/forge-bot/issues/{number}/comments",
            comments,
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = Config::default();
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        ..Default::default()
    });
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let api = Arc::new(HttpForgeApi::with_forgejo_token(cfg, Some("nav-token".into())).unwrap());
    let h = navigator_harness(dir.path(), api.clone(), "enough");
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    let body = tokio::time::timeout(Duration::from_secs(5), handoff.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!body.contains("resume "));
    drop(handoff);
    release.notify_one();
    assert_idle(&h).await;
    let original = posts.lock().unwrap().clone();
    assert_eq!(original.len(), 7);
    assert!(original[4].1.contains(":1:3:child -->"));
    assert!(original[5].1.contains(":1:3:parent -->"));
    assert!(original[6].1.contains(":1:3:handoff -->"));
    for index in [4, 5, 6] {
        *copied.lock().unwrap() = original[index].1.clone();
        for accepted_by_forge in [true, false] {
            let resume = tempfile::tempdir().unwrap();
            *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
            current
                .lock()
                .unwrap()
                .save_job(&original[index].2)
                .unwrap();
            *posts.lock().unwrap() = original[..index + usize::from(accepted_by_forge)].to_vec();
            reads.store(0, Ordering::SeqCst);
            if index == 4 {
                next.store(104, Ordering::SeqCst);
                reports.0.lock().unwrap().remove(&104);
            }
            let restarted = navigator_harness(resume.path(), api.clone(), "enough");
            tokio::time::timeout(Duration::from_secs(2), wait_for_jobs(&restarted.sessions))
                .await
                .expect("recovery stalled on an unpaginated comment list");
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert!(restarted.sessions.list().is_empty());
            assert_eq!(next.load(std::sync::atomic::Ordering::SeqCst), 105);
            assert_eq!(
                accepted(&restarted.app, "issue_comment", &nav_payload("")).await,
                0
            );
            let actual = posts.lock().unwrap();
            assert_eq!(actual.len(), 7);
            for ((number, body, _), (expected, report, _)) in actual.iter().zip(&original) {
                assert_eq!((number, body), (expected, report));
            }
        }
    }
    // The dispatch never reached the forge. The work marker has since
    // been removed, so a replay must retain the checkpoint without posting.
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current.lock().unwrap().save_job(&original[6].2).unwrap();
    *posts.lock().unwrap() = original[..6].to_vec();
    let work_body = reports.0.lock().unwrap().get_mut(&104).unwrap()["body"].take();
    let failed = navigator_harness(resume.path(), api.clone(), "enough");
    tokio::time::timeout(Duration::from_secs(5), async {
        while posts.lock().unwrap().len() < 7 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        posts.lock().unwrap()[6]
            .1
            .contains("Could not confirm Navigator handoff")
    );
    assert_eq!(failed.sessions.pending_jobs().unwrap().len(), 1);
    reports.0.lock().unwrap().get_mut(&104).unwrap()["body"] = work_body;
    let recovered = navigator_harness(resume.path(), api.clone(), "enough");
    assert_idle(&recovered).await;
    assert_eq!(posts.lock().unwrap()[7].1, original[6].1);

    // Reassignment after a lost handoff must block replay. Restore the
    // visible assignment and retry without repeating the research.
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current.lock().unwrap().save_job(&original[6].2).unwrap();
    *posts.lock().unwrap() = original[..6].to_vec();
    reports.0.lock().unwrap().get_mut(&104).unwrap()["assignees"] = json!([{"login":"other"}]);
    let failed = navigator_harness(resume.path(), api.clone(), "enough");
    tokio::time::timeout(Duration::from_secs(5), async {
        while posts.lock().unwrap().len() < 7 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(posts.lock().unwrap()[6].1.contains("assignment"));
    assert_eq!(failed.sessions.pending_jobs().unwrap().len(), 1);
    assert_eq!(reports.0.lock().unwrap()[&104]["state"], "open");
    reports.0.lock().unwrap().get_mut(&104).unwrap()["assignees"] =
        json!([{"login":"shylock-bot"}]);
    let recovered = navigator_harness(resume.path(), api.clone(), "enough");
    assert_idle(&recovered).await;
    assert_eq!(posts.lock().unwrap()[7].1, original[6].1);

    // Simulate a proxy error after acceptance. The dispatcher must leave
    // the checkpoint intact and report the uncertainty without another POST.
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current.lock().unwrap().save_job(&original[6].2).unwrap();
    *posts.lock().unwrap() = original[..6].to_vec();

    fail_handoff.store(true, Ordering::SeqCst);
    let failed = navigator_harness(resume.path(), api.clone(), "enough");
    tokio::time::timeout(Duration::from_secs(3), async {
        while posts.lock().unwrap().len() < 8 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        posts.lock().unwrap()[7]
            .1
            .contains("Could not confirm Navigator handoff")
    );
    assert_eq!(failed.sessions.pending_jobs().unwrap().len(), 1);
    assert_eq!(reports.0.lock().unwrap()[&104]["state"], "open");
    let restarted = navigator_harness(resume.path(), api, "enough");
    wait_for_jobs(&restarted.sessions).await;
    assert_eq!(posts.lock().unwrap().len(), 8);
    assert_eq!(reports.0.lock().unwrap()[&103]["state"], "closed");
    assert_eq!(next.load(Ordering::SeqCst), 105);
    server.abort();
}

fn pi_ascension_harness(dir: &std::path::Path, levels: &str) -> Harness {
    pi_effort_harness(dir, levels, None)
}

fn pi_effort_harness(dir: &std::path::Path, levels: &str, extension: Option<&str>) -> Harness {
    harness_with(dir, |config| {
        configure_pi_effort(config, dir, levels, extension)
    })
}

fn configure_pi_effort(
    config: &mut Config,
    dir: &std::path::Path,
    levels: &str,
    extension: Option<&str>,
) {
    if let Some(extension) = extension {
        config
            .pi_rpc
            .env
            .insert("FAKE_PI_PERSISTENT".into(), extension.into());
        config.pi_rpc.env.insert(
            "FAKE_PI_COMMAND_LOG".into(),
            dir.join("commands").display().to_string(),
        );
    }
    config.agent_sequence = vec!["pi-rpc".into()];
    config.pi_rpc.command =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into();
    let result = dir.join("pi-result");
    std::fs::write(&result, r#"{"status":"complete","summary":"verified"}"#).unwrap();
    config
        .pi_rpc
        .env
        .insert("FAKE_PI_RESULT".into(), result.display().to_string());
    config.pi_rpc.env.insert(
        "FAKE_PI_THINKING_LOG".into(),
        dir.join("thinking").display().to_string(),
    );
    config
        .pi_rpc
        .env
        .insert("FAKE_PI_LEVELS".into(), levels.into());
}

async fn pi_mention(h: &Harness, id: usize, options: &str) -> forge_bot::session::RunRecord {
    let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
    event["comment"]["id"] = json!(id);
    event["comment"]["body"] = json!(format!("@shylock-bot {options} run"));
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    wait_for_jobs(&h.sessions).await;
    h.sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:1")
        .unwrap()
        .runs
        .pop()
        .unwrap()
}

async fn pi_prompt(h: &Harness, dir: &std::path::Path, id: usize, options: &str, expected: &str) {
    let run = pi_mention(h, id, options).await;
    assert_eq!(run.success, Some(true), "{:?}", run.summary);
    let trace = std::fs::read_to_string(dir.join("thinking")).unwrap();
    let session_id = trace.split_whitespace().next().unwrap();
    assert_eq!(trace.lines().count(), id);
    assert_eq!(
        trace.lines().last().unwrap(),
        format!("{session_id} {expected}")
    );
    assert_eq!(run.effort.as_deref(), Some(expected));
    let settings = h.sessions.user_settings("default");
    assert_eq!(
        run.model.as_deref(),
        Some(settings.model.as_deref().unwrap_or("test/fake-pi"))
    );
}

#[tokio::test]
async fn pi_mention_rejected_before_dispatch_keeps_initial_review_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        configure_pi_effort(config, dir.path(), "medium max", None);
        add_reviewer(config);
        config.pi_rpc.env.insert(
            "FAKE_PI_TASK_LOG".into(),
            dir.path().join("tasks").display().to_string(),
        );
    });
    for (id, level) in [(101, "persistent"), (102, "max")] {
        let event = review_event(
            id,
            7,
            "shylock-bot",
            &format!("@review-bot --effort={level} review"),
        );
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        assert_idle(&h).await;
    }
    let sessions = h.sessions.list();
    let [failed, retry] = sessions[0].runs.as_slice() else {
        panic!("{sessions:?}")
    };
    assert_eq!(failed.success, Some(false));
    assert!(
        failed
            .summary
            .as_deref()
            .unwrap()
            .contains("`persistent` for the active model")
    );
    assert_eq!(failed.model.as_deref(), Some("test/fake-pi"));
    assert_eq!(failed.prompt, None);
    assert_eq!(failed.pr_review_job, None);
    assert_eq!(retry.success, Some(true));
    assert_eq!(retry.pr_review_job, Some(retry.job_id));
    let tasks = std::fs::read_to_string(dir.path().join("tasks")).unwrap();
    let prompt: String = serde_json::from_str(&tasks).unwrap();
    assert_eq!(retry.prompt.as_deref(), Some(prompt.as_str()));
    assert!(
        prompt.contains("You are acting as a reviewer. Inspect the PR diff")
            && prompt.contains("automatic CI build and test results for the current head"),
        "{prompt}"
    );
    assert!(prompt.contains("rebase onto the current base") && prompt.contains("formally approve"));
}

#[tokio::test]
async fn pi_mention_navigator_settles_the_original_parent_choice() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let h = harness_with_api(
        dir.path(),
        |config| {
            configure_pi_effort(config, dir.path(), "medium max", None);
            add_planner(config, "nav");
            config.users.get_mut("nav").unwrap().role = UserRole::Navigator;
        },
        api,
    );
    // The fixture returns no Navigator report, so each sequence stops after
    // its first research child, independently of Pi accepting the effort.
    for (id, option) in [
        (101, "--effort=max"),
        (102, "--effort=persistent"),
        (103, ""),
    ] {
        let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
        event["comment"]["id"] = json!(id);
        event["comment"]["body"] = json!(format!("@nav {option} research"));
        assert_eq!(
            accepted(&h.app, "issue_comment", &event.to_string()).await,
            1
        );
        assert_idle(&h).await;
        let child = h
            .sessions
            .get(&format!("user:nav:forgejo:shylock/forge-bot:issue:{id}"))
            .unwrap();
        let run = &child.runs[0];
        if id == 102 {
            assert!(
                run.summary
                    .as_deref()
                    .unwrap()
                    .contains("`persistent` for the active model")
            );
        } else {
            assert_eq!(run.effort.as_deref(), Some("max"), "{run:?}");
        }
    }
    let raw: String = database(dir.path())
        .query_row(
            "SELECT payload FROM conversation_selections WHERE key=?1",
            ["user:nav:forgejo:shylock/forge-bot:issue:1"],
            |r| r.get(0),
        )
        .unwrap();
    let parent: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parent["effort"], "max");
    assert!(parent.get("pending_pi_efforts").is_none());
}

#[tokio::test]
async fn pi_mention_cancelled_during_validation_keeps_confirmed_choice_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_effort_harness(dir.path(), "medium max", None);
    let h = start();
    pi_prompt(&h, dir.path(), 1, "--effort=max", "max").await;
    drop(h);
    let gate = dir.path().join("gate");
    let h = harness_with(dir.path(), |config| {
        configure_pi_effort(config, dir.path(), "medium max", None);
        config
            .pi_rpc
            .env
            .insert("FAKE_PI_STATE_GATE".into(), gate.display().to_string());
    });
    let event = PAYLOAD.replace("--agent=custom", "--effort=persistent");
    assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.with_extension("waiting").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let key = "user:default:forgejo:shylock/forge-bot:issue:1";
    assert!(h.dispatcher.terminate(key));
    assert_idle(&h).await;
    drop(h);
    let h = start();
    for id in [3, 4] {
        let run = pi_mention(&h, id, "").await;
        assert_eq!(run.success, Some(true), "{run:?}");
        assert_eq!(run.effort.as_deref(), Some("max"));
    }
    let cancelled = &h.sessions.get(key).unwrap().runs[1];
    assert!(cancelled.summary.as_deref().unwrap().contains("terminated"));
    assert_eq!(cancelled.prompt, None);
}

#[tokio::test]
async fn pi_confirms_the_baseline_at_dispatch_even_when_the_task_fails() {
    let dir = tempfile::tempdir().unwrap();
    let levels = "low medium high xhigh";
    let h = harness_with(dir.path(), |config| {
        configure_pi_effort(config, dir.path(), levels, None);
        config.pi_rpc.env.insert(
            "FAKE_PI_EVENTS".into(),
            json!([
                {"type": "message_end", "message": {
                    "role": "assistant", "stopReason": "error", "errorMessage": "task failed"
                }},
                {"type": "agent_settled"}
            ])
            .to_string(),
        );
    });
    let run = pi_mention(&h, 1, "--effort=medium --ascension=+1").await;
    assert_eq!(run.success, Some(false), "{run:?}");
    assert!(run.prompt.is_some());
    assert_eq!(run.effort.as_deref(), Some("high"));
    drop(h);

    let h = pi_ascension_harness(dir.path(), levels);
    // An admin change would win if the failed task had lost the preference.
    h.dispatcher
        .set_user_settings(
            "default",
            forge_bot::session::UserAgentSettings {
                agent: Some("pi-rpc".into()),
                effort: Some("low".into()),
                ..Default::default()
            },
        )
        .unwrap();
    pi_prompt(&h, dir.path(), 2, "", "high").await;
    pi_prompt(&h, dir.path(), 3, "--ascension=-0", "medium").await;
}

#[tokio::test]
async fn pi_mention_failed_ascension_never_dispatches_to_codex() {
    for (setting, value, reason) in [
        (
            "FAKE_PI_FAIL_LEVELS_ON",
            "2",
            "thinking level lookup failed",
        ),
        (
            "FAKE_PI_APPLIED_LEVEL",
            "medium",
            "Pi did not apply thinking level high",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = harness_with(dir.path(), |config| {
            configure_pi_effort(config, dir.path(), "medium high", None);
            config.agent_sequence.push("codex".into());
            config
                .agents
                .overrides
                .insert("codex".into(), fake_codex_agent(dir.path()));
            config.pi_rpc.env.insert(setting.into(), value.into());
        });
        let run = pi_mention(&h, 1, "--effort=medium --ascension=+1").await;
        assert_eq!(run.success, Some(false), "{run:?}");
        assert_eq!(run.agent, "pi-rpc");
        assert!(run.summary.as_deref().unwrap().contains(reason), "{run:?}");
        assert_eq!(run.prompt, None);
        assert!(!dir.path().join("thinking").exists());
        assert!(!dir.path().join("rpc.log").exists());
    }
}

#[tokio::test]
async fn pi_mention_confirms_persistent_on_default_astra_and_native_max_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_effort_harness(dir.path(), "medium high max", Some("installed"));
    let h = start();
    let run = pi_mention(&h, 1, "--effort=persistent").await;
    assert_eq!(run.success, Some(true), "{:?}", run.summary);
    assert_eq!(run.model.as_deref(), Some("openai-codex/gpt-6.3-astra"));
    assert_eq!(run.effort.as_deref(), Some("persistent"));
    assert_eq!(run.message.as_deref(), Some("run"));
    drop(h);
    let h = start();
    for (id, options, expected) in [
        (2, "", "persistent"),
        (3, "--effort=max", "max"),
        (4, "", "max"),
    ] {
        let run = pi_mention(&h, id, options).await;
        assert_eq!(run.success, Some(true), "{:?}", run.summary);
        assert_eq!(run.effort.as_deref(), Some(expected));
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("commands")).unwrap(),
        "/thinking persistent\n".repeat(2)
    );
    let trace = std::fs::read_to_string(dir.path().join("thinking")).unwrap();
    let id = trace.split_whitespace().next().unwrap();
    assert_eq!(
        trace,
        format!("{id} persistent\n{id} persistent\n{id} max\n{id} max\n")
    );
}

#[tokio::test]
async fn pi_mention_rejects_unavailable_or_unconfirmed_effort_before_the_task() {
    for (level, extension) in [
        ("max", None),
        ("persistent", None),
        ("persistent", Some("unrelated")),
        ("persistent", Some("unconfirmed")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = pi_effort_harness(dir.path(), "medium high", extension);
        let run = pi_mention(&h, 1, &format!("--effort={level}")).await;
        assert_eq!(run.success, Some(false), "{run:?}");
        assert_eq!(run.agent, "pi-rpc", "{run:?}");
        let reason = if extension == Some("unconfirmed") {
            "did not confirm persistent thinking".to_owned()
        } else {
            format!(
                "does not support the explicitly requested effort `{level}` for the active model"
            )
        };
        assert!(run.summary.as_deref().unwrap().contains(&reason), "{run:?}");
        assert!(!dir.path().join("thinking").exists());
        assert_eq!(
            dir.path().join("commands").exists(),
            extension == Some("unconfirmed")
        );
    }
}

#[tokio::test]
async fn pi_mention_does_not_prompt_or_fall_back_after_a_silent_downgrade() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("prompts");
    let h = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["pi-rpc".into(), "custom".into()];
        config.pi_rpc.command =
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_pi_rpc.py").into();
        config.pi_rpc.env.extend([
            ("FAKE_PI_LEVELS".into(), "medium high max".into()),
            ("FAKE_PI_APPLIED_LEVEL".into(), "high".into()),
            ("FAKE_PI_PROMPT_LOG".into(), log.display().to_string()),
        ]);
    });
    let run = pi_mention(&h, 1, "--effort=max").await;
    assert_eq!(run.success, Some(false), "{run:?}");
    assert_eq!(run.agent, "pi-rpc");
    assert!(
        run.summary
            .unwrap()
            .contains("Pi did not apply thinking level max")
    );
    assert!(!log.exists());

    let run = pi_mention(&h, 2, "--agent=claude --effort=max").await;
    assert_eq!(run.success, Some(false));
    assert!(
        run.summary
            .unwrap()
            .contains("agent `claude` does not support the explicitly requested effort `max`")
    );
}

#[tokio::test]
async fn pi_session_read_failure_retires_attempt_and_allows_repair_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let h = pi_effort_harness(dir.path(), "medium high", None);
    pi_prompt(&h, dir.path(), 1, "", "medium").await;
    let conn = database(dir.path());
    conn.execute_batch("ALTER TABLE agent_sessions RENAME TO offline")
        .unwrap();
    let failed = pi_mention(&h, 2, "").await;
    assert_idle(&h).await;
    assert_eq!(failed.success, Some(false));
    assert!(failed.summary.unwrap().contains("backend session"));
    assert!(failed.finished_at.is_some());
    assert!(failed.prompt.is_none());
    assert!(h.sessions.live_output(failed.job_id).is_none());
    assert!(
        !h.dispatcher
            .terminate("user:default:forgejo:shylock/forge-bot:issue:1")
    );
    conn.execute_batch("ALTER TABLE offline RENAME TO agent_sessions")
        .unwrap();
    let next = pi_mention(&h, 3, "").await;
    assert_eq!(next.success, Some(true));
    let trace = std::fs::read_to_string(dir.path().join("thinking")).unwrap();
    let calls = trace.lines().collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
}

#[tokio::test]
async fn pi_rejected_dispatch_recovers_the_native_thinking_level() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_effort_harness(dir.path(), "medium high", None);
    let h = start();
    pi_prompt(&h, dir.path(), 1, "", "medium").await;
    let conn = database(dir.path());
    conn.execute_batch(
        "CREATE TRIGGER fail BEFORE INSERT ON conversation_selections
         WHEN NEW.payload ->> 'effort' = 'high'
         BEGIN SELECT RAISE(ABORT, 'cannot confirm'); END",
    )
    .unwrap();
    let rejected = pi_mention(&h, 2, "--effort=high").await;
    assert_eq!(rejected.success, Some(false));
    assert!(rejected.summary.unwrap().contains("cannot confirm"));
    assert!(rejected.prompt.is_none());
    conn.execute_batch("DROP TRIGGER fail").unwrap();
    drop(h);
    let h = start();
    let next = pi_mention(&h, 3, "").await;
    assert_eq!(next.success, Some(true));
    assert_eq!(next.effort.as_deref(), Some("medium"));
    let trace = std::fs::read_to_string(dir.path().join("thinking")).unwrap();
    let calls = trace.lines().collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
}

#[tokio::test]
async fn pi_mention_rejection_preserves_the_previous_effort() {
    let dir = tempfile::tempdir().unwrap();
    let h = pi_effort_harness(dir.path(), "medium high max", None);
    pi_prompt(&h, dir.path(), 1, "--effort=max", "max").await;
    let failed = pi_mention(&h, 2, "--effort=persistent").await;
    assert_eq!(failed.success, Some(false));
    let run = pi_mention(&h, 3, "").await;
    assert_eq!(run.success, Some(true), "{run:?}");
    assert_eq!(run.effort.as_deref(), Some("max"));
    drop(h);

    // The session still reports max, but the active model no longer offers it.
    let h = pi_effort_harness(dir.path(), "medium high", None);
    let stale = pi_mention(&h, 4, "--effort=max").await;
    assert_eq!(stale.success, Some(false), "{stale:?}");
    assert!(
        stale
            .summary
            .unwrap()
            .contains("`max` for the active model")
    );
    let trace = std::fs::read_to_string(dir.path().join("thinking")).unwrap();
    assert_eq!(trace.lines().count(), 2);
}

fn pi_fast_harness(dir: &std::path::Path, mode: &str) -> Harness {
    harness_with(dir, |config| {
        configure_pi_effort(config, dir, "medium high", None);
        config.pi_rpc.env.insert("FAKE_PI_FAST".into(), mode.into());
        config.pi_rpc.env.insert(
            "FAKE_PI_COMMAND_LOG".into(),
            dir.join("commands").display().to_string(),
        );
    })
}

#[tokio::test]
async fn admin_pi_fast_mode_sets_the_session_preference_before_each_task() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_fast_harness(dir.path(), "installed");
    let h = start();
    save_agent_settings(
        &h,
        json!({"user":"default", "fast_mode":true}),
        StatusCode::NO_CONTENT,
    )
    .await;
    let run = pi_mention(&h, 1, "").await;
    assert_eq!(run.success, Some(true), "{run:?}");
    assert_eq!(run.model.as_deref(), Some("openai-codex/gpt-6.3-astra"));
    assert_eq!(run.effort.as_deref(), Some("medium"));
    drop(h);

    let h = start();
    let html = get_admin(h.app.clone()).await;
    assert!(html.contains(r#"aria-label="Fast mode for default" checked"#));
    let repo = "shylock/forge-bot";
    for (id, settings) in [
        (2, None),
        (
            3,
            Some(json!({"user":"default", "repository":repo, "fast_mode":false})),
        ),
        (
            4,
            Some(json!({"user":"default", "repository":repo, "reset":true})),
        ),
        (5, Some(json!({"user":"default", "agent":"pi-rpc"}))),
    ] {
        if let Some(body) = settings {
            save_agent_settings(&h, body, StatusCode::NO_CONTENT).await;
        }
        let run = pi_mention(&h, id, "").await;
        assert_eq!(run.success, Some(true), "{run:?}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("commands")).unwrap(),
        "/fast on\ntask\n/fast on\ntask\n/fast off\ntask\n/fast on\ntask\n/fast off\ntask\n"
    );
}

#[tokio::test]
async fn disabling_pi_fast_mode_stops_before_dispatch_when_session_state_is_unknown() {
    for (mode, reason) in [
        ("fail-second-state", "session state lookup failed"),
        (
            "incomplete-second-state",
            "did not confirm the active model transport",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = pi_fast_harness(dir.path(), mode);
        let commands = dir.path().join("commands");
        save_agent_settings(
            &h,
            json!({"user":"default", "fast_mode":true}),
            StatusCode::NO_CONTENT,
        )
        .await;
        assert_eq!(pi_mention(&h, 1, "").await.success, Some(true));

        save_agent_settings(
            &h,
            json!({"user":"default", "fast_mode":false}),
            StatusCode::NO_CONTENT,
        )
        .await;
        let failed = pi_mention(&h, 2, "").await;
        assert_eq!(
            std::fs::read_to_string(&commands).unwrap(),
            "/fast on\ntask\n"
        );
        assert_eq!(failed.success, Some(false));
        assert_eq!(failed.prompt, None);
        assert!(failed.summary.unwrap().contains(reason));

        // The saved branch can still have priority enabled on the next attempt.
        assert_eq!(pi_mention(&h, 3, "").await.success, Some(true));
        assert_eq!(
            std::fs::read_to_string(commands).unwrap(),
            "/fast on\ntask\n/fast off\ntask\n"
        );
    }
}

#[tokio::test]
async fn pi_fast_mode_requires_the_right_model_handler_and_local_confirmation() {
    for mode in [
        "missing",
        "unrelated",
        "other-api",
        "inactive",
        "unconfirmed",
        "started",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = pi_fast_harness(dir.path(), mode);
        save_agent_settings(
            &h,
            json!({"user":"default", "agent":"pi-rpc", "fast_mode":true}),
            StatusCode::NO_CONTENT,
        )
        .await;
        let run = pi_mention(&h, 1, "").await;
        assert_eq!(run.success, Some(false), "{mode}: {run:?}");
        assert_eq!(run.prompt, None, "{mode}");
        let log = std::fs::read_to_string(dir.path().join("commands")).unwrap_or_default();
        if matches!(mode, "missing" | "unrelated" | "other-api") {
            assert!(log.is_empty(), "{mode}: {log}");
            save_agent_settings(
                &h,
                json!({"user":"default", "fast_mode":false}),
                StatusCode::NO_CONTENT,
            )
            .await;
            assert_eq!(pi_mention(&h, 2, "").await.success, Some(true), "{mode}");
            assert_eq!(
                std::fs::read_to_string(dir.path().join("commands")).unwrap(),
                "task\n"
            );
        } else {
            assert_eq!(log, "/fast on\n", "{mode}");
        }
    }
}

#[tokio::test]
async fn admin_pi_persistent_extension_applies_on_astra_and_reactivates_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    let start = || {
        pi_effort_harness(
            dir.path(),
            "minimal low medium high xhigh max",
            Some("installed"),
        )
    };
    let astra = "openai-codex/gpt-6.3-astra";
    let commands = dir.path().join("commands");
    let h = start();
    save_pi_effort(&h, "", "persistent", StatusCode::NO_CONTENT).await;
    save_pi_effort(&h, astra, "persistent", StatusCode::NO_CONTENT).await;
    assert!(
        !commands.exists(),
        "discovery must not execute slash commands"
    );
    pi_prompt(&h, dir.path(), 1, "--ascension=+1", "persistent").await;
    drop(h);
    let h = start();
    pi_prompt(&h, dir.path(), 2, "", "persistent").await;
    assert_eq!(
        std::fs::read_to_string(&commands).unwrap(),
        "/thinking persistent\n".repeat(2)
    );
    save_pi_effort(&h, astra, "high", StatusCode::NO_CONTENT).await;
    pi_prompt(&h, dir.path(), 3, "--ascension=-0", "high").await;
}

#[tokio::test]
async fn stale_pi_persistent_settings_require_the_exact_handler_and_local_confirmation() {
    for mode in ["unrelated", "unconfirmed", "started"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
        let start = |extension| pi_effort_harness(dir.path(), "high max", Some(extension));
        let astra = "openai-codex/gpt-6.3-astra";
        let h = start("installed");
        save_pi_effort(&h, astra, "persistent", StatusCode::NO_CONTENT).await;
        drop(h);
        let h = start(mode);
        if mode == "unrelated" {
            save_pi_effort(&h, astra, "persistent", StatusCode::BAD_REQUEST).await;
        }
        let payload = PAYLOAD.replace("--agent=custom", "--agent=pi-rpc");
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        wait_for_jobs(&h.sessions).await;
        let session = h
            .sessions
            .get("user:default:forgejo:shylock/forge-bot:issue:1")
            .unwrap();
        assert_eq!(session.runs.last().unwrap().success, Some(false), "{mode}");
        assert_eq!(dir.path().join("commands").exists(), mode != "unrelated");
        assert!(!dir.path().join("thinking").exists(), "{mode}");
    }
}

#[tokio::test]
async fn admin_pi_extended_efforts_survive_reload_and_apply_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/agent")).unwrap();
    let start = || pi_ascension_harness(dir.path(), "low medium high xhigh max persistent");
    let mut h = start();
    save_pi_effort(&h, "test/fake-pi", "ultra", StatusCode::BAD_REQUEST).await;
    for (id, effort) in [(1, "max"), (2, "persistent"), (3, "high")] {
        save_pi_effort(&h, "test/fake-pi", effort, StatusCode::NO_CONTENT).await;
        drop(h);
        h = start();
        let response = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin")
                    .header("authorization", "Bearer test-operator-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = body_text(response).await;
        assert!(!html.contains("data-effort-levels=\"low medium high xhigh max persistent\""));
        assert!(html.contains(&format!(
            "<option value=\"{effort}\" selected>{effort}</option>"
        )));
        pi_prompt(&h, dir.path(), id, "", effort).await;
    }
}

#[tokio::test]
async fn pi_ascension_uses_the_session_default_once_and_resets_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_ascension_harness(dir.path(), "low medium high xhigh");
    let mut h = start();
    for (id, options, expected) in [
        (1, "--agent=pi-rpc --ascension=+1", "high"),
        (2, "", "high"),
        (3, "", "high"),
        (4, "--ascension=-0", "medium"),
    ] {
        if id == 3 {
            h = start();
        }
        pi_prompt(&h, dir.path(), id, options, expected).await;
    }
}

#[tokio::test]
async fn pi_ascension_clamps_to_model_levels_and_restores_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let h = pi_ascension_harness(dir.path(), "off minimal low medium high");
    pi_prompt(&h, dir.path(), 1, "--ascension=+2", "high").await;
    let trace = std::fs::read_to_string(dir.path().join("thinking")).unwrap();
    let id = trace.split_whitespace().next().unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join(format!("thinking.{id}"))).unwrap(),
        "medium"
    );
    pi_prompt(&h, dir.path(), 2, "--ascension=-99", "low").await;
}

#[tokio::test]
async fn pi_ascension_admin_effort_does_not_become_the_resumed_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let start = || pi_ascension_harness(dir.path(), "low medium high xhigh");
    let h = start();
    h.dispatcher
        .set_user_settings(
            "default",
            forge_bot::session::UserAgentSettings {
                agent: Some("pi-rpc".into()),
                effort: Some("medium".into()),
                ..Default::default()
            },
        )
        .unwrap();
    pi_prompt(&h, dir.path(), 1, "--ascension=+1", "high").await;
    h.dispatcher
        .set_user_settings("default", Default::default())
        .unwrap();
    drop(h);
    let h = start();
    pi_prompt(&h, dir.path(), 2, "", "high").await;
    pi_prompt(&h, dir.path(), 3, "--ascension=-0", "medium").await;
}
