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
use forge_bot::config::{AgentConfig, Config, UserConfig, UserRole};
use forge_bot::forge::hmac_sha256_hex;
use forge_bot::forge_api::NoopForgeApi;
use forge_bot::session::{Dispatcher, SessionStore};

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

#[allow(clippy::field_reassign_with_default)]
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
    config.policy.auto_allowed_repos = vec!["shylock/forge-bot".into()];
    config.policy.auto_allowed_pr_authors = vec!["shylock".into()];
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

    let state = forge_bot::webhook::AppState::new(
        config.clone(),
        adapters,
        agents.clone(),
        dispatcher.clone(),
    );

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

async fn mock_pr_api(mergeable: bool) -> (String, tokio::task::JoinHandle<()>) {
    mock_pr_api_sequence(vec![mergeable]).await
}

/// Serve the PR detail endpoint with a sequence of `mergeable` values (the
/// last one repeats) so tests can model Forgejo's asynchronous conflict check:
/// the first response can still report `false` while the real value settles.
async fn mock_pr_api_sequence(mergeables: Vec<bool>) -> (String, tokio::task::JoinHandle<()>) {
    assert!(!mergeables.is_empty(), "need at least one mergeable value");
    let list = pr_payload(mergeables[0]);
    let detail_mergeables = mergeables;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let detail_calls = calls.clone();
    let app = Router::new()
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7",
            get(move || {
                let mergeables = detail_mergeables.clone();
                let calls = detail_calls.clone();
                async move {
                    let index = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mergeable = mergeables[index.min(mergeables.len() - 1)];
                    Json(pr_payload(mergeable))
                }
            }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls",
            get(move || async move { Json(vec![list]) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

/// Like [`mock_pr_api_sequence`], but also answers Forgejo's branch-update
/// endpoint with `update_status` so tests can model a clean or conflicting
/// branch independently of the asynchronous `mergeable` flag.
async fn mock_pr_api_with_update(
    mergeable: bool,
    update_status: StatusCode,
) -> (String, tokio::task::JoinHandle<()>) {
    let list = pr_payload(mergeable);
    let app = Router::new()
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7",
            get(move || async move { Json(pr_payload(mergeable)) }),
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
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7/update",
            post(move || async move { update_status }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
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

#[tokio::test]
async fn auto_ci_failure_requires_secret_and_current_pr_and_dedupes() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api(true).await;
    let payload = json!({
        "action": "failure", "run": {
            "id": 88, "commit_sha": "merge123", "html_url": "https://forge.test/actions/runs/88",
            "repository": {"full_name": "shylock/forge-bot"},
            "event_payload": "{\"pull_request\":{\"number\":7,\"head\":{\"sha\":\"head123\"}}}"
        }
    })
    .to_string();
    let disabled = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url.clone();
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
        config.forges.forgejo.as_mut().unwrap().webhook_secret = None;
    });
    let response = disabled
        .app
        .clone()
        .oneshot(signed_request("action_run_failure", &payload))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let dir2 = tempfile::tempdir().unwrap();
    let configure = |config: &mut Config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url.clone();
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    };
    let unavailable = harness_with(dir2.path(), configure);
    std::fs::remove_dir(dir2.path().join("jobs")).unwrap();
    let failed = unavailable
        .app
        .oneshot(signed_request("action_run_failure", &payload))
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    let enabled = harness_with(dir2.path(), configure);
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &payload).await,
        1
    );
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &payload).await,
        0
    );
    let restarted = harness_with(dir2.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    assert_eq!(
        accepted(&restarted.app, "action_run_failure", &payload).await,
        0
    );
    let stale = payload.replace("head123", "oldhead");
    assert_eq!(
        accepted(&enabled.app, "action_run_failure", &stale).await,
        0
    );
    server.abort();
}

#[tokio::test]
async fn auto_conflict_handles_pr_and_base_push_once() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api(false).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let pr = json!({"action":"opened", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    let push = json!({"ref":"refs/heads/main", "repository":{"full_name":"shylock/forge-bot"}})
        .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 1);
    assert_eq!(accepted(&harness.app, "push", &push).await, 0);
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 0);
    server.abort();
}

#[tokio::test]
async fn auto_conflict_base_push_detects_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api(false).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let other = json!({"ref":"refs/heads/other", "repository":{"full_name":"shylock/forge-bot"}})
        .to_string();
    let push = json!({"ref":"refs/heads/main", "repository":{"full_name":"shylock/forge-bot"}})
        .to_string();
    assert_eq!(accepted(&harness.app, "push", &other).await, 0);
    assert_eq!(accepted(&harness.app, "push", &push).await, 1);
    server.abort();
}

#[tokio::test]
async fn auto_conflict_ignores_mergeable_pr() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api(true).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let pr = json!({"action":"opened", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 0);
    server.abort();
}

#[tokio::test]
async fn auto_conflict_ignores_pr_while_forgejo_is_still_checking() {
    let dir = tempfile::tempdir().unwrap();
    // Forgejo first reports `mergeable: false` while its conflict check is
    // queued, then settles to mergeable. The bot must not start an agent just
    // because the PR is behind the base branch.
    let (url, server) = mock_pr_api_sequence(vec![false, true]).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let pr = json!({"action":"synchronized", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 0);
    server.abort();
}

#[tokio::test]
async fn auto_conflict_update_of_a_clean_branch_skips_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    // Forgejo keeps reporting `mergeable: false` (e.g. its check is slow) but
    // the branch actually merges cleanly, so updating it succeeds. The bot
    // must not start an agent for a branch that is not conflicting.
    let (url, server) = mock_pr_api_with_update(false, StatusCode::OK).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let pr = json!({"action":"synchronized", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 0);
    // The pair is remembered so a re-delivery does not re-check it.
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 0);
    server.abort();
}

#[tokio::test]
async fn auto_conflict_update_of_a_conflicting_branch_starts_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api_with_update(false, StatusCode::CONFLICT).await;
    let harness = harness_with(dir.path(), |config| {
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let pr = json!({"action":"synchronized", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 1);
    server.abort();
}

/// Issue #137: a signed forge event has no mention to choose an adapter, so it
/// must continue the conversation with the agent the thread already used
/// instead of snapping back to the registry default.
#[tokio::test]
async fn auto_trigger_reuses_the_threads_previous_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api_with_update(false, StatusCode::CONFLICT).await;
    let harness = harness_with(dir.path(), |config| {
        config.agent_sequence = vec!["custom".into(), "other".into()];
        config.agents.overrides.insert(
            "other".into(),
            AgentConfig {
                command: Some("cat".into()),
                ..Default::default()
            },
        );
        config.forges.forgejo.as_mut().unwrap().base_url = url;
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
    });
    let key = "user:default:forgejo:shylock/forge-bot:pr:7";

    // A human mention explicitly selects the non-default `other` adapter.
    let mention = json!({
        "action": "created",
        "issue": {"number": 7, "title": "Fix it", "pull_request": {"url": "x"},
                  "html_url": "http://forge.local:3000/shylock/forge-bot/pulls/7"},
        "comment": {"id": 77, "body": "@shylock-bot --agent=other please do the thing",
                    "user": {"login": "shylock"}},
        "repository": {"full_name": "shylock/forge-bot"},
        "sender": {"login": "shylock"}
    })
    .to_string();
    assert_eq!(accepted(&harness.app, "issue_comment", &mention).await, 1);
    wait_for_jobs(&harness.sessions).await;
    assert_eq!(
        harness
            .sessions
            .get(key)
            .unwrap()
            .runs
            .last()
            .unwrap()
            .agent,
        "other"
    );

    // An admin choice for ordinary mentions must not replace the thread's
    // remembered adapter when an automatic follow-up is submitted.
    harness
        .dispatcher
        .set_user_agent("default", Some("custom".into()));

    // The automatic conflict trigger has no mention but must keep using
    // `other` for the same thread rather than falling back to `custom`.
    let pr = json!({"action":"synchronized", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 1);
    wait_for_jobs(&harness.sessions).await;
    let session = harness.sessions.get(key).unwrap();
    assert_eq!(session.agent, "other");
    assert_eq!(session.runs.last().unwrap().agent, "other");
    server.abort();
}

#[tokio::test]
async fn accepts_signed_mention_and_runs_agent() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness_with(dir.path(), |config| {
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent.args = Some(vec!["-c".into(), r#"grep -q 'please do the thing' && echo '{"status":"complete","summary":"please do the thing"}'"#.into()]);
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
    assert!(
        session.runs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("please do the thing")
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
            ("plan-bot", UserRole::Planner),
            ("lead-bot", UserRole::Orchestrator),
        ] {
            add_planner(config, login);
            config.users.get_mut(login).unwrap().role = role;
        }
    });
    for (id, login, task, destination) in [
        (
            77,
            "review-bot",
            "Review this proposal. No PR exists.",
            "post your assessment on the original issue",
        ),
        (
            78,
            "plan-bot",
            "Plan the change",
            "without mentions on this issue or PR",
        ),
        (
            79,
            "lead-bot",
            "Coordinate the work",
            "without mentions on the parent thread",
        ),
    ] {
        let mut event = work_event(1);
        event["issue"]["html_url"] = json!("https://github.com/shylock/forge-bot/issues/1");
        let payload = thread_comment(event, id, "shylock", &format!("@{login} {task}"));
        send_github_comment(&harness, payload.to_string()).await;
        let session = harness
            .sessions
            .get(&format!("user:{login}:github:shylock/forge-bot:issue:1"))
            .unwrap();
        let prompt = session.runs[0].prompt.as_deref().unwrap();
        assert!(prompt.contains(destination), "{prompt}");
        assert_eq!(prompt.contains("release the worker"), login != "review-bot");
        assert!(!prompt.contains("forge-bot:parent:"));
        assert!(!prompt.contains("JSON"));
    }
}

#[tokio::test]
async fn github_comment_with_forgejo_planner_login_keeps_caller_guidance() {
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
    assert!(!prompt.contains("Read the planner's linked plan"));
    assert!(prompt.contains("Reply to the caller (@plan-bot)"));
    assert!(prompt.contains("Explain the failing test. Do not make changes."));
}

#[tokio::test]
async fn automatic_conflict_with_planner_named_forgejo_event_keeps_event_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let (url, server) = mock_pr_api_with_update(false, StatusCode::CONFLICT).await;
    let harness = harness_with(dir.path(), |config| {
        add_planner(config, "forgejo-event");
        let forgejo = config.forges.forgejo.as_mut().unwrap();
        forgejo.base_url = url;
        forgejo.token = Some("test".into());
    });
    let pr = json!({"action":"opened", "repository":{"full_name":"shylock/forge-bot"},
        "pull_request":{"number":7,"body":""}})
    .to_string();
    assert_eq!(accepted(&harness.app, "pull_request", &pr).await, 1);
    wait_for_jobs(&harness.sessions).await;
    server.abort();
    let session = harness
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:pr:7")
        .unwrap();
    let prompt = session.runs[0].summary.as_ref().unwrap();
    assert!(!prompt.contains("Read the planner's linked plan"));
    assert!(prompt.contains("invoked by an automatic forge event"));
    assert!(prompt.contains("Resolve the merge conflict"));
    assert!(!prompt.contains("Reply to the caller"));
}

fn review_event(id: u64, n: u64, author: &str, body: &str) -> String {
    let mut event = work_event(n);
    if n == 7 {
        event["issue"]["pull_request"] = json!({"url":"x"});
        event["issue"]["body"] = json!("Fixes #1");
        event["issue"]["html_url"] = json!("http://forge.local:3000/shylock/forge-bot/pulls/7");
    }
    thread_comment(event, id, author, body).to_string()
}

#[tokio::test]
async fn review_wait_without_a_child_blocks_once_and_accepts_a_later_result() {
    review_wait(false, false).await;
    review_wait(false, true).await;
}

#[tokio::test]
async fn review_wait_accepts_a_child_delivered_during_grace() {
    review_wait(true, false).await;
    review_wait(true, true).await;
}

async fn review_wait(late_child: bool, restart: bool) {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let start = || {
        harness_with_api(
            dir.path(),
            |config| {
                config.reply.ack = true;
                add_planner(config, "review-bot");
                config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
                let agent = config.agents.overrides.get_mut("custom").unwrap();
                agent.command = Some("sh".into());
                agent
                    .env
                    .insert("STATE".into(), dir.path().display().to_string());
                agent.args = Some(vec!["-c".into(), r#"
            set -eu
            cd "$STATE"
            n=$FORGE_BOT_ISSUE_NUMBER
            cat > prompt
            echo "$n" >> runs
            grep '^<!-- forge-bot:parent:' prompt | tail -1 > "marker-$n"
            grep '^Call ID ' prompt | cut -d' ' -f3 | tr -d . > "id-$n"
            if grep -q '^Return from.*no child was registered' prompt; then
                echo '{"status":"blocked","summary":"Need review result"}'
            elif grep -q '^Return from.*child verified' prompt; then
                echo '{"status":"findings","summary":"review finished"}'
            elif grep -q '^Return from.*review finished' prompt; then
                echo '{"status":"complete","summary":"all done"}'
            elif [ "$n" = 7 ]; then
                echo '{"status":"waiting","pr":7,"summary":"Dispatched review. Diff inspection and validation checks are pending."}'
            else
                echo '{"status":"waiting","summary":"delegated"}'
            fi
        "#.into()]);
            },
            api.clone(),
        )
    };
    let read = |name: &str| {
        std::fs::read_to_string(dir.path().join(name))
            .unwrap()
            .trim()
            .to_owned()
    };
    let mut h = start();
    let root = review_event(77, 1, "shylock", "@shylock-bot implement");
    assert_eq!(accepted(&h.app, "issue_comment", &root).await, 1);
    assert_idle(&h).await;
    let review = review_event(
        78,
        7,
        "shylock-bot",
        &format!("@review-bot review\n{}", read("marker-1")),
    );
    assert_eq!(accepted(&h.app, "issue_comment", &review).await, 1);
    assert_idle(&h).await;
    let prompt = read("prompt");
    assert!(prompt.contains("without mentions and return findings"));
    assert!(prompt.contains(r#"A generic "complete" leaves a delegated review open"#));
    assert!(!prompt.contains("Requested review"));
    let reviewer = read("id-7");
    if restart {
        // Reopen in the same runtime while the original timers are pending.
        drop(h);
        h = start();
        assert_eq!(accepted(&h.app, "issue_comment", &review).await, 0);
        assert_idle(&h).await;
    }

    async fn advance(seconds: u64) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
    }
    advance(20).await;
    assert_idle(&h).await;
    assert_eq!(read("runs"), "1\n7");
    if late_child {
        let child = review_event(
            79,
            3,
            "review-bot",
            &format!("@shylock-bot check\n{}", read("marker-7")),
        );
        assert_eq!(accepted(&h.app, "issue_comment", &child).await, 1);
        assert_idle(&h).await;
    }
    advance(15).await;
    let (resolution, expected) = if late_child {
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n3");
        let body = format!(
            r#"@review-bot return {} {{"status":"complete","summary":"child verified"}}"#,
            read("id-3")
        );
        (review_event(80, 3, "shylock-bot", &body), "1\n7\n3\n7\n1")
    } else {
        tokio::time::timeout(Duration::from_secs(3), async {
            while read("runs") == "1\n7" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n1");
        let worker = h
            .sessions
            .get("user:default:forgejo:shylock/forge-bot:issue:1")
            .unwrap();
        let prompt = worker.runs[1].prompt.as_deref().unwrap();
        assert!(prompt.contains(&format!("pulls/7#issuecomment-78 (call {reviewer})")));
        assert!(prompt.contains(r#""status":"blocked""#));
        assert!(prompt.contains("no child was registered"));
        drop(h);
        h = start();
        assert_eq!(accepted(&h.app, "issue_comment", &review).await, 0);
        advance(60).await;
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n1");
        let body = format!(
            r#"@shylock-bot return {reviewer} {{"status":"findings","summary":"review finished"}}"#
        );
        (review_event(80, 7, "review-bot", &body), "1\n7\n1\n1")
    };
    assert_eq!(accepted(&h.app, "issue_comment", &resolution).await, 1);
    assert_idle(&h).await;
    assert_eq!(accepted(&h.app, "issue_comment", &resolution).await, 0);
    assert_eq!(read("runs"), expected);
    let posts = api.comments();
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains("Need review result"))
            .count(),
        usize::from(!late_child)
    );
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains("Resolve findings"))
            .count(),
        1
    );
}

#[derive(Default)]
struct ReviewDelivery {
    events: std::sync::Mutex<Vec<String>>,
    merged: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl forge_bot::forge_api::ForgeApi for ReviewDelivery {
    async fn post_comment(&self, location: &url::Url, body: &str) -> forge_bot::error::Result<()> {
        assert!(location.path().ends_with("/issues/1"));
        self.events
            .lock()
            .unwrap()
            .push(body.lines().next().unwrap().to_owned());
        Ok(())
    }
    async fn close_dispatch(
        &self,
        message: &forge_bot::forge::ForgeMessage,
        _: Option<(&str, &str)>,
    ) -> forge_bot::error::Result<()> {
        assert_eq!(message.number, Some(1));
        self.events
            .lock()
            .unwrap()
            .push(format!("close from {}", message.comment_id.unwrap()));
        Ok(())
    }
    async fn merged_head(&self, _: &str, number: u64) -> forge_bot::error::Result<Option<String>> {
        assert_eq!(number, 7);
        Ok(self
            .merged
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| "a".repeat(40)))
    }
}

#[tokio::test]
async fn planner_accepts_shared_issue_only_after_worker_review_and_matching_merge() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(ReviewDelivery::default());
    let h = harness_with_api(
        dir.path(),
        |config| {
            config.policy.auto_allowed_repos.clear();
            config.poller.enabled = false;
            add_planner(config, "plan-bot");
            add_planner(config, "review-bot");
            config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
            let agent = config.agents.overrides.get_mut("custom").unwrap();
            agent.command = Some("sh".into());
            agent
                .env
                .insert("STATE".into(), dir.path().display().to_string());
            agent.args = Some(vec!["-c".into(), r#"
            set -eu
            cd "$STATE"
            cat > prompt
            test "$(grep -c '^<!-- forge-bot:parent:' prompt)" = 1
            if grep -q 'Verify the worker' prompt; then
                grep -q 'worker verified' prompt
                echo '{"status":"complete","summary":"plan accepted"}'
            elif grep -q '^Confirmed merge' prompt; then
                echo '{"status":"complete","summary":"worker verified"}'
            elif grep -q 'acting as a reviewer' prompt; then
                grep -q 'enable fast-forward-only auto-merge, then approve' prompt
                if test -f fixed; then
                    echo '{"status":"approved","summary":"passed","pr":7,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}'
                else
                    echo '{"status":"findings","summary":"fix regression"}'
                fi
            elif grep -q '^Return from.*"approved"' prompt; then
                grep -q 'do not request review again' prompt
                grep -o '{"status":"wait_merge".*}' prompt
            else
                if grep -q 'fix regression' prompt; then
                    grep -q 'request re-review' prompt
                    touch fixed
                fi
                grep '^<!-- forge-bot:parent:' prompt > marker
                echo '{"status":"waiting","summary":"delegated"}'
            fi
        "#.into()]);
        },
        api.clone(),
    );
    for (id, n, author, task) in [
        (77, 1, "shylock", "@plan-bot plan"),
        (78, 1, "plan-bot", "@shylock-bot implement the plan"),
        (79, 7, "shylock-bot", "@review-bot review"),
        (80, 7, "shylock-bot", "@review-bot review new head"),
    ] {
        let marker = std::fs::read_to_string(dir.path().join("marker")).unwrap_or_default();
        let payload = review_event(id, n, author, &format!("{task}\n{marker}"))
            .replace("Fixes #1", "Closes #1");
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        assert_idle(&h).await;
        assert!(api.events.lock().unwrap().is_empty());
        if matches!(id, 78 | 79) {
            // Both the worker's initial assignment and the findings turn.
            let prompt = std::fs::read_to_string(dir.path().join("prompt")).unwrap();
            assert!(prompt.contains("Closes #1"), "{prompt}");
            assert!(!prompt.contains("Addresses #1"));
        }
    }
    assert!(dir.path().join("fixed").exists());
    let prompt = std::fs::read_to_string(dir.path().join("prompt")).unwrap();
    assert!(prompt.contains(r#""status":"wait_merge""#));
    assert!(!prompt.contains("@review-bot"));
    api.merged.store(true, std::sync::atomic::Ordering::SeqCst);
    let merged = json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},"pull_request":{"number":7,"merged":true}}).to_string();
    accepted(&h.app, "pull_request", &merged).await;
    assert_idle(&h).await;
    assert_eq!(
        *api.events.lock().unwrap(),
        ["plan accepted", "close from 77"]
    );
}

#[tokio::test]
async fn original_owner_waits_for_valid_review_and_merge_across_issue_reentry() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(ReviewDelivery::default());
    let start = || {
        harness_with_api(
            dir.path(),
            |config| {
                config.policy.auto_allowed_repos.clear();
                config.poller.enabled = false;
                add_planner(config, "review-bot");
                config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
                let agent = config.agents.overrides.get_mut("custom").unwrap();
                agent.command = Some("sh".into());
                agent
                    .env
                    .insert("STATE".into(), dir.path().display().to_string());
                agent.args = Some(vec![
                    "-c".into(),
                    r#"
            set -eu
            cd "$STATE"
            cat > prompt
            n=$FORGE_BOT_ISSUE_NUMBER
            echo "$n" >> runs
            if grep -q '^Confirmed merge' prompt; then
                echo '{"status":"complete","summary":"acceptance passed"}'
            elif grep -q '^Return from' prompt; then
                echo '{"status":"complete","summary":"premature"}'
            elif grep -q 'nested check' prompt; then
                grep -q 'Addresses #1' prompt
                echo '{"status":"complete","summary":"subtask"}'
            elif grep -q 'status request' prompt; then
                echo '{"status":"complete","summary":"progress"}'
            else
                grep '^<!-- forge-bot:parent:' prompt | tail -1 > "marker-$n"
                grep '^Call ID ' prompt | cut -d' ' -f3 | tr -d . > "id-$n"
                echo '{"status":"waiting","summary":"delegated"}'
            fi
        "#
                    .into(),
                ]);
            },
            api.clone(),
        )
    };
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    let events = || api.events.lock().unwrap().clone();
    let h = start();
    for (id, n, author, body, marker) in [
        (77, 1, "shylock", "@shylock-bot implement", None),
        (78, 7, "shylock-bot", "@review-bot review", Some("marker-1")),
        (
            79,
            1,
            "review-bot",
            "@shylock-bot nested check",
            Some("marker-7"),
        ),
    ] {
        let payload = review_event(
            id,
            n,
            author,
            &format!("{body}\n{}", marker.map(read).unwrap_or_default()),
        );
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
        assert_idle(&h).await;
        if id == 77 {
            assert!(read("prompt").contains("Closes #1"));
        }
    }
    // The nested issue task returned. Neither it nor a generic PR review
    // result authorizes an issue close, even if the worker claims success.
    assert_eq!(read("runs"), "1\n7\n1\n7\n1\n");
    assert_eq!(events(), ["**Blocked**"]);
    drop(h);
    let h = start();
    let approval = format!(
        r#"@shylock-bot return {} {{"status":"approved","summary":"reviewed","pr":7,"head":"{}"}}"#,
        read("id-7").trim(),
        "a".repeat(40)
    );
    let payload = review_event(80, 7, "review-bot", &approval);
    assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
    assert_idle(&h).await;
    assert_eq!(events(), ["**Blocked**"]);
    let status = review_event(81, 1, "shylock", "@shylock-bot status request");
    assert_eq!(accepted(&h.app, "issue_comment", &status).await, 1);
    assert_idle(&h).await;
    assert_eq!(events(), ["**Blocked**", "progress"]);
    api.merged.store(true, Ordering::SeqCst);
    let merged = json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},"pull_request":{"number":7,"merged":true}}).to_string();
    for _ in 0..2 {
        accepted(&h.app, "pull_request", &merged).await;
        assert_idle(&h).await;
    }
    assert_eq!(
        events(),
        [
            "**Blocked**",
            "progress",
            "acceptance passed",
            "close from 77"
        ]
    );
}

#[tokio::test]
async fn review_waits_for_its_last_child_before_returning() {
    for status in ["approved", "findings", "complete"] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let result =
            json!({"status":status,"summary":"review finished","pr":7,"head":"a".repeat(40)})
                .to_string();
        let h = harness_with_api(
            dir.path(),
            |config| {
                add_planner(config, "review-bot");
                config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
                let agent = config.agents.overrides.get_mut("custom").unwrap();
                agent.command = Some("sh".into());
                agent
                    .env
                    .insert("STATE".into(), dir.path().display().to_string());
                agent.env.insert("RESULT".into(), result.clone());
                agent.args = Some(vec![
                    "-c".into(),
                    r#"
                set -eu
                cd "$STATE"
                cat > prompt
                n=$FORGE_BOT_ISSUE_NUMBER
                echo "$n" >> runs
                grep '^<!-- forge-bot:parent:' prompt | tail -1 > "marker-$n"
                grep '^Call ID ' prompt | cut -d' ' -f3 | tr -d . > "id-$n"
                if [ "$n" = 7 ]; then
                    grep -q 'acting as a reviewer' prompt
                    if grep -q '^Return from' prompt; then
                        grep -q 'child verified' prompt
                    else
                        touch ready
                        while [ ! -f release ]; do sleep 0.01; done
                    fi
                    echo "$RESULT"
                elif [ "$n" = 1 ] && grep -q '^Return from' prompt; then
                    grep -Eq 'review finished|Delegated PR review requires' prompt
                    echo '{"status":"complete","summary":"all done"}'
                else
                    echo '{"status":"waiting","summary":"waiting"}'
                fi
            "#
                    .into(),
                ]);
            },
            api.clone(),
        );
        let read = |file: &str| {
            std::fs::read_to_string(dir.path().join(file))
                .unwrap()
                .trim()
                .to_owned()
        };
        let send = |payload: String| {
            let app = &h.app;
            async move { accepted(app, "issue_comment", &payload).await }
        };
        assert_eq!(
            send(review_event(77, 1, "shylock", "@shylock-bot implement")).await,
            1
        );
        assert_idle(&h).await;
        assert_eq!(
            send(review_event(
                78,
                7,
                "shylock-bot",
                &format!("@review-bot review\n{}", read("marker-1"))
            ))
            .await,
            1
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            send(review_event(
                79,
                3,
                "review-bot",
                &format!("@shylock-bot check\n{}", read("marker-7"))
            ))
            .await,
            1
        );
        std::fs::write(dir.path().join("release"), "").unwrap();
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n3", "{status}");
        assert!(api.comments().is_empty());
        let early = format!("@shylock-bot return {} {result}", read("id-7"));
        assert_eq!(send(review_event(80, 7, "review-bot", &early)).await, 0);
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n3");
        assert!(api.comments().is_empty());
        let child = format!(
            r#"@review-bot return {} {{"status":"complete","summary":"child verified"}}"#,
            read("id-3")
        );
        assert_eq!(send(review_event(81, 3, "shylock-bot", &child)).await, 1);
        assert_idle(&h).await;
        assert_eq!(read("runs"), "1\n7\n3\n7\n1");
        let posts = api.comments();
        if status == "approved" {
            assert!(posts.is_empty());
            assert_eq!(api.closed_issues(), [3]);
        } else {
            assert_eq!(posts.len(), 1);
            assert!(posts[0].0.path().ends_with("/issues/1"));
            if status == "findings" {
                assert!(posts[0].1.contains("Resolve findings"));
                assert_eq!(api.closed_issues(), [3]);
            } else {
                assert!(posts[0].1.contains("Delegated PR review requires"));
                assert_eq!(api.closed_issues(), [3]);
            }
        }
    }
}

struct InterruptedReply {
    api: Arc<forge_bot::forge_api::RecordingForgeApi>,
    accepted: bool,
}
#[async_trait::async_trait]
impl forge_bot::forge_api::ForgeApi for InterruptedReply {
    async fn post_comment(&self, location: &url::Url, body: &str) -> forge_bot::error::Result<()> {
        if self.accepted {
            self.api.post_comment(location, body).await?;
        }
        Err(forge_bot::error::BotError::ForgeApi("response lost".into()))
    }
    async fn has_issue_comment(
        &self,
        _: &forge_bot::forge::ForgeMessage,
        _: &str,
        _: &str,
    ) -> forge_bot::error::Result<bool> {
        Err(forge_bot::error::BotError::ForgeApi(
            "offline until restart".into(),
        ))
    }
}

#[tokio::test]
async fn root_reply_is_confirmed_once_even_after_a_lost_response() {
    use forge_bot::forge_api::{ForgeApi, RecordingForgeApi};

    for result in [false, true] {
        for delivery in ["confirmed", "response lost", "not sent"] {
            let dir = tempfile::tempdir().unwrap();
            let api = Arc::new(RecordingForgeApi::new());
            let configure = |config: &mut Config| {
                if result {
                    add_planner(config, "plan-bot");
                }
                config.reply.result = result;
                let agent = config.agents.overrides.get_mut("custom").unwrap();
                agent.command = Some("sh".into());
                agent.args = Some(vec![
                    "-c".into(),
                    r#"cat >/dev/null; echo '{"status":"complete","summary":"all done @someone"}'"#
                        .into(),
                ]);
            };
            let first: Arc<dyn ForgeApi> = if delivery == "confirmed" {
                api.clone()
            } else {
                Arc::new(InterruptedReply {
                    api: api.clone(),
                    accepted: delivery == "response lost",
                })
            };
            let h = harness_with_api(dir.path(), configure, first);
            let agent = if result { "plan-bot" } else { "shylock-bot" };
            let user = if result { "plan-bot" } else { "default" };
            let event =
                thread_comment(work_event(1), 77, "shylock", &format!("@{agent} plan")).to_string();
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
            assert_idle(&h).await;
            assert_eq!(api.comments().len(), usize::from(delivery != "not sent"));
            assert_eq!(
                api.closed_issues().len(),
                usize::from(delivery == "confirmed")
            );
            let path = std::fs::read_dir(dir.path().join("calls"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert_eq!(
                path.extension().unwrap(),
                if delivery == "confirmed" {
                    "done"
                } else {
                    "json"
                }
            );
            drop(h);
            let h = harness_with_api(dir.path(), configure, api.clone());
            tokio::time::timeout(Duration::from_secs(3), async {
                while !path.with_extension("done").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
            assert_idle(&h).await;
            assert_eq!(api.closed_issues(), [1]);
            let posts = api.comments();
            assert_eq!(posts.len(), 1);
            assert!(posts[0].0.path().ends_with("/issues/1"));
            assert!(posts[0].1.contains("all done"));
            assert!(!posts[0].1.contains('@'));
            assert_eq!(
                h.sessions
                    .get(&format!("user:{user}:forgejo:shylock/forge-bot:issue:1"))
                    .unwrap()
                    .runs
                    .len(),
                1
            );
        }
    }
}

#[tokio::test]
async fn human_retry_closes_after_a_failed_direct_request() {
    use forge_bot::error::Result;
    use forge_bot::forge::ForgeMessage;
    use forge_bot::forge_api::ForgeApi;

    #[derive(Default)]
    struct Delivery(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl ForgeApi for Delivery {
        async fn post_comment(&self, location: &url::Url, body: &str) -> Result<()> {
            assert!(location.path().ends_with("/issues/1"));
            if body.starts_with("verified") {
                assert!(body.ends_with(":final -->"));
            }
            self.0
                .lock()
                .unwrap()
                .push(body.lines().next().unwrap().into());
            Ok(())
        }
        async fn close_dispatch(
            &self,
            message: &ForgeMessage,
            _: Option<(&str, &str)>,
        ) -> Result<()> {
            assert_eq!(message.number, Some(1));
            self.0.lock().unwrap().push("closed".into());
            Ok(())
        }
    }

    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(Delivery::default());
        let start = || {
            harness_with_api(
                dir.path(),
                |config| {
                    let agent = config.agents.overrides.get_mut("custom").unwrap();
                    agent.command = Some("sh".into());
                    agent.args = Some(vec![
                        "-c".into(),
                        r#"
                if grep -q 'access restored' ; then
                    echo '{"status":"complete","summary":"verified"}'
                else
                    echo '{"status":"failed","summary":"permission denied"}'
                fi
            "#
                        .into(),
                    ]);
                },
                api.clone(),
            )
        };
        let mut h = start();
        assert_eq!(accepted(&h.app, "issue_comment", PAYLOAD).await, 1);
        assert_idle(&h).await;
        assert_eq!(*api.0.lock().unwrap(), ["**Failed**"]);
        if restart {
            drop(h);
            h = start();
        }
        let retry = thread_comment(
            work_event(1),
            78,
            "shylock",
            "@shylock-bot access restored, retry",
        )
        .to_string();
        assert_eq!(accepted(&h.app, "issue_comment", &retry).await, 1);
        assert_idle(&h).await;
        drop(h);
        let h = start();
        for event in [PAYLOAD, &retry] {
            assert_eq!(accepted(&h.app, "issue_comment", event).await, 0);
        }
        assert_idle(&h).await;
        assert_eq!(*api.0.lock().unwrap(), ["**Failed**", "verified", "closed"]);
    }
}

#[tokio::test]
async fn malformed_human_root_result_posts_one_blocker() {
    for result in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let h = harness_with_api(
            dir.path(),
            |config| {
                add_planner(config, "plan-bot");
                config.reply.result = result;
                let agent = config.agents.overrides.get_mut("custom").unwrap();
                agent.command = Some("sh".into());
                agent.args = Some(vec![
                    "-c".into(),
                    "cat >/dev/null; echo 'looks good'".into(),
                ]);
            },
            api.clone(),
        );
        let event = thread_comment(work_event(1), 77, "shylock", "@plan-bot plan").to_string();
        for expected in [1, 0] {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, expected);
            assert_idle(&h).await;
        }
        let session = h
            .sessions
            .get("user:plan-bot:forgejo:shylock/forge-bot:issue:1")
            .unwrap();
        assert_eq!(session.runs.len(), 1);
        assert_eq!(session.runs[0].success, Some(false));
        let posts = api.comments();
        assert_eq!(posts.len(), 1);
        assert!(posts[0].0.path().ends_with("/issues/1"));
        assert!(posts[0].1.contains("Missing or invalid agent result"));
        assert!(!posts[0].1.contains('@'));
    }
}

#[tokio::test]
async fn queued_sibling_returns_reach_the_parent_before_completion() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir.path(), |config| {
        add_planner(config, "lead-bot");
        config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent
            .env
            .insert("STATE".into(), dir.path().display().to_string());
        agent.args = Some(vec![
            "-c".into(),
            r#"
            set -eu
            cd "$STATE"
            cat > prompt
            n=$FORGE_BOT_ISSUE_NUMBER
            echo "$n" >> runs
            if [ "$n" = 1 ]; then
                if grep -q '^Return from' prompt; then
                    grep '^Return from' prompt >> returns
                    echo '{"status":"complete","summary":"verified"}'
                else
                    grep '^<!-- forge-bot:parent:' prompt > marker
                    echo '{"status":"waiting","summary":"delegated both"}'
                fi
            else
                if [ "$n" = 2 ]; then
                    touch started
                    while [ ! -f release ]; do sleep 0.01; done
                fi
                echo "{\"status\":\"complete\",\"summary\":\"result-$n\"}"
            fi
        "#
            .into(),
        ]);
    });
    let read = |file: &str| std::fs::read_to_string(dir.path().join(file)).unwrap();
    let root = thread_comment(work_event(1), 77, "shylock", "@lead-bot coordinate");
    assert_eq!(
        accepted(&h.app, "issue_comment", &root.to_string()).await,
        1
    );
    assert_idle(&h).await;
    queue_siblings(&h, dir.path(), &read("marker")).await;
    assert_eq!(read("runs"), "1\n2\n3\n1\n1\n");
    let returns = read("returns");
    for n in [2, 3] {
        assert_eq!(returns.matches(&format!("result-{n}")).count(), 1);
    }
}

async fn queue_siblings(h: &Harness, dir: &std::path::Path, marker: &str) -> Vec<String> {
    let mut dispatches = Vec::new();
    for n in [2, 3] {
        let event = thread_comment(
            work_event(n),
            77 + n,
            "lead-bot",
            &format!("@shylock-bot implement\n{marker}"),
        )
        .to_string();
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 1);
        dispatches.push(event);
        if n == 2 {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !dir.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }
    std::fs::write(dir.join("release"), "").unwrap();
    assert_idle(h).await;
    dispatches
}

#[tokio::test]
async fn distinct_sibling_blockers_reach_the_requester_once() {
    for result in [false, true] {
        for upstream in [false, true] {
            sibling_blockers(result, upstream).await;
        }
    }
}

async fn sibling_blockers(result: bool, upstream: bool) {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let configure = |config: &mut Config| {
        config.reply.result = result;
        add_planner(config, "lead-bot");
        config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent
            .env
            .insert("STATE".into(), dir.path().display().to_string());
        agent.args = Some(vec![
            "-c".into(),
            r#"
            set -eu
            cd "$STATE"
            cat > prompt
            n=$FORGE_BOT_ISSUE_NUMBER
            echo "$n" >> runs
            case "$n" in
                2|3)
                    grep '^Call ID ' prompt | cut -d' ' -f3 | tr -d . > "id-$n"
                    if [ "$n" = 2 ]; then
                        touch started
                        while [ ! -f release ]; do sleep 0.01; done
                        echo '{"status":"blocked","summary":"Choose a target for child 2"}'
                    else
                        echo '{"status":"failed","summary":"Provide a fixture for child 3"}'
                    fi
                    ;;
                1|4)
                    if grep -q '^Return from' prompt; then
                        grep '^Return from' prompt >> "returns-$n"
                        if grep -q '^Return from .*"status":"complete"' prompt; then
                            echo '{"status":"complete","summary":"verified both children"}'
                        else
                            grep '^Return from' prompt | sed 's/^[^{]*//'
                        fi
                    else
                        grep '^<!-- forge-bot:parent:' prompt > "marker-$n"
                        echo '{"status":"waiting","summary":"delegated"}'
                    fi
                    ;;
            esac
        "#
            .into(),
        ]);
    };
    let start = || harness_with_api(dir.path(), configure, api.clone());
    let read = |file: &str| std::fs::read_to_string(dir.path().join(file)).unwrap();
    let h = start();
    let root = if upstream { 4 } else { 1 };
    let event = if upstream {
        thread_comment(work_event(4), 75, "shylock", "@shylock-bot delegate")
    } else {
        thread_comment(work_event(1), 75, "shylock", "@lead-bot coordinate")
    };
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    assert_idle(&h).await;
    if upstream {
        let body = format!("@lead-bot coordinate\n{}", read("marker-4"));
        let event = thread_comment(work_event(1), 76, "shylock-bot", &body);
        assert_eq!(
            accepted(&h.app, "issue_comment", &event.to_string()).await,
            1
        );
        assert_idle(&h).await;
    }
    let dispatches = queue_siblings(&h, dir.path(), &read("marker-1")).await;
    let runs = read("runs");
    // The upstream conversation can run between the two coordinator turns.
    assert_eq!(runs.replace("4\n", ""), "1\n2\n3\n1\n1\n");
    if upstream {
        assert_eq!(runs.lines().filter(|n| *n == "4").count(), 3);
    }
    let notices = api.comments();
    assert_eq!(
        notices.len(),
        2,
        "reply.result={result}, upstream={upstream}"
    );
    for (index, action) in [
        "Choose a target for child 2",
        "Provide a fixture for child 3",
    ]
    .iter()
    .enumerate()
    {
        let (url, body) = &notices[index];
        assert!(
            url.as_str()
                .ends_with(&format!("/issues/{root}#issuecomment-75"))
        );
        assert!(body.contains(action) && !body.contains('@'));
        assert_eq!(read("returns-1").matches(action).count(), 1);
        if upstream {
            assert_eq!(read("returns-4").matches(action).count(), 1);
        }
    }
    drop(h);
    let h = start();
    for event in dispatches {
        assert_eq!(accepted(&h.app, "issue_comment", &event).await, 0);
    }
    assert_idle(&h).await;
    assert_eq!(read("runs"), runs);
    assert_eq!(api.comments(), notices);
    // Resolve in both orders. The first completion must leave the other
    // request outstanding without sending it a second time.
    let order = if upstream { [3, 2] } else { [2, 3] };
    for n in order {
        let id = read(&format!("id-{n}"));
        let body = format!(
            r#"@lead-bot return {} {{"status":"complete","summary":"resolved {n}"}}"#,
            id.trim()
        );
        let event = thread_comment(work_event(n), 90 + n, "shylock-bot", &body).to_string();
        for expected in [1, 0] {
            assert_eq!(accepted(&h.app, "issue_comment", &event).await, expected);
            assert_idle(&h).await;
            if n == order[0] {
                assert_eq!(api.comments(), notices);
            }
        }
    }
    let posts = api.comments();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[..2], notices);
    assert_eq!(posts[2].0, notices[0].0);
    assert!(posts[2].1.contains("verified both children") && !posts[2].1.contains('@'));
}

#[tokio::test]
async fn navigator_accepts_fresh_agent_evidence_only_after_pending_reconciliation() {
    for (mode, reporter, retry) in [
        ("verified", "shylock-bot", "return"),
        ("verified", "shylock-bot", "resume"),
        ("orchestrator", "lead-bot", "return"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let start = || navigator_harness(dir.path(), api.clone(), mode);
        let h = start();
        assert_eq!(
            accepted(&h.app, "issue_comment", &nav_payload("--max_round=1")).await,
            1
        );
        assert_idle(&h).await;
        let handoff = api.comments()[8].1.clone();
        let resume = raw_resume_command(&handoff);
        std::fs::write(
            dir.path().join("pending"),
            r#"{"status":"pending","summary":"evidence unavailable"}"#,
        )
        .unwrap();
        deliver_navigator_handoff_twice(&h, work_event(105), &handoff).await;
        let prompt = std::fs::read_to_string(dir.path().join("handoff-prompt")).unwrap();
        let id = prompt
            .lines()
            .find_map(|l| l.strip_prefix("Call ID "))
            .unwrap()
            .split('.')
            .next()
            .unwrap();
        let report = format!(r#"@nav return {id} {{"status":"complete","summary":"verified"}}"#);
        let manual = format!("@nav {resume} further evidence");
        let event = |n, num, author: &str, body: &str| {
            thread_comment(work_event(num), n, author, body).to_string()
        };
        let first = event(80, 105, reporter, &report);
        if mode != "verified" {
            assert_eq!(
                accepted(&h.app, "issue_comment", &event(79, 105, reporter, &manual)).await,
                0
            );
            assert_eq!(accepted(&h.app, "issue_comment", &first).await, 1);
        }
        assert_idle(&h).await;
        assert!(
            api.comments()
                .last()
                .unwrap()
                .1
                .contains("evidence unavailable")
        );
        drop(h);
        let h = start();
        if mode != "verified" {
            assert_eq!(accepted(&h.app, "issue_comment", &first).await, 0);
        }
        let body = if retry == "return" { &report } else { &manual };
        for (num, author) in [(106, reporter), (105, "plan-bot")] {
            assert_eq!(
                accepted(&h.app, "issue_comment", &event(81, num, author, body)).await,
                0
            );
        }
        let fresh = event(82, 105, reporter, body);
        assert_eq!(accepted(&h.app, "issue_comment", &fresh).await, 1);
        assert_idle(&h).await;
        drop(h);
        std::fs::remove_file(dir.path().join("pending")).unwrap();
        let h = start();
        // The sequence is still waiting, but a replay is not fresh evidence.
        assert_eq!(accepted(&h.app, "issue_comment", &fresh).await, 0);
        let resolved = event(83, 105, reporter, body);
        assert_eq!(accepted(&h.app, "issue_comment", &resolved).await, 1);
        assert_idle(&h).await;
        for body in [&report, &manual] {
            assert_eq!(
                accepted(&h.app, "issue_comment", &event(84, 105, reporter, body)).await,
                0
            );
        }
        assert_eq!(api.closed_issues(), [101, 102, 103, 104, 105, 1]);
        assert_eq!(
            api.comments()
                .iter()
                .filter(|(_, b)| b.contains("Navigator finished"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn planner_relays_worker_result_once_and_allows_blocker_resolution() {
    for (mode, result, lost_response) in [
        ("complete", false, false),
        ("missing", false, false),
        ("exit", false, false),
        ("cancelled", false, false),
        ("blocked", false, false),
        ("blocked", true, false),
        ("failed", false, false),
        ("failed", true, false),
        ("failed", true, true),
    ] {
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let dir = tempfile::tempdir().unwrap();
        let configure = |config: &mut Config| {
            config.reply.result = result;
            add_planner(config, "plan-bot");
            add_planner(config, "other-bot");
            let agent = config.agents.overrides.get_mut("custom").unwrap();
            agent.command = Some("sh".into());
            agent
                .env
                .insert("STATE".into(), dir.path().display().to_string());
            agent.env.insert("MODE".into(), mode.into());
            agent.args = Some(vec![
                "-c".into(),
                r#"
                set -eu
                cd "$STATE"
                cat > prompt
                if grep -q 'Verify the worker' prompt; then
                    grep -q 'human root' prompt
                    grep -q '/issues/1#issuecomment-77' prompt
                    ! grep -q '@shylock' prompt
                    if grep -q '"status":"complete"' prompt; then
                        echo verified >> summary
                        echo '{"status":"complete","summary":"verified"}'
                    else
                        grep -E '"status":"(failed|blocked)"' prompt >> blockers
                        if grep -q '"status":"failed"' prompt; then
                            echo '{"status":"failed","summary":"cannot verify @someone"}'
                        else
                            echo '{"status":"blocked","summary":"cannot verify @someone"}'
                        fi
                    fi
                elif grep -q 'acting as a planner' prompt; then
                    grep '^<!-- forge-bot:parent:' prompt >> plans
                    echo '{"status":"waiting","summary":"delegated"}'
                else
                    grep '^Call ID ' prompt | cut -d' ' -f3 | tr -d . > worker
                    case "$MODE" in
                        cancelled) exec sleep 30;;
                        exit) exit 1;;
                        missing) echo 'looks good';;
                        *) echo "{\"status\":\"$MODE\",\"summary\":\"checks\"}";;
                    esac
                fi
            "#
                .into(),
            ]);
        };
        let start = || harness_with_api(dir.path(), configure, api.clone());
        // In one case the notice reaches the forge, but neither its response
        // nor the marker lookup is available until after the worker resolves.
        let mut h = if lost_response {
            harness_with_api(
                dir.path(),
                configure,
                Arc::new(InterruptedReply {
                    api: api.clone(),
                    accepted: true,
                }),
            )
        } else {
            start()
        };
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        let event = |id, n, author: &str, body: &str| {
            thread_comment(work_event(n), id, author, body).to_string()
        };
        let root = event(77, 1, "shylock", "@plan-bot plan");
        assert_eq!(accepted(&h.app, "issue_comment", &root).await, 1);
        assert_idle(&h).await;
        assert!(api.comments().is_empty());
        let request = format!("@shylock-bot implement\n{}", read("plans"));
        for (n, author) in [(1, "other-bot"), (2, "plan-bot"), (1, "shylock")] {
            assert_eq!(
                accepted(&h.app, "issue_comment", &event(78, n, author, &request)).await,
                0
            );
        }
        let dispatch = event(79, 1, "plan-bot", &request);
        assert_eq!(accepted(&h.app, "issue_comment", &dispatch).await, 1);
        if mode == "cancelled" {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !dir.path().join("worker").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                h.dispatcher
                    .terminate("user:default:forgejo:shylock/forge-bot:issue:1")
            );
        }
        assert_idle(&h).await;
        let prior = api.comments();
        if matches!(mode, "blocked" | "failed") {
            assert_eq!(prior.len(), 1, "{mode}, reply.result={result}");
            let (url, notice) = &prior[0];
            assert!(url.as_str().ends_with("/issues/1#issuecomment-77"));
            assert!(notice.contains("cannot verify"));
            assert!(!notice.contains('@'));
            assert!(notice.contains(if mode == "blocked" {
                "Blocked"
            } else {
                "Failed"
            }));
        }
        if !lost_response {
            drop(h);
            h = start();
        }
        for replay in [&root, &dispatch] {
            assert_eq!(accepted(&h.app, "issue_comment", replay).await, 0);
        }
        assert_idle(&h).await;
        assert_eq!(api.comments(), prior);
        let id = read("worker");
        let id = id.trim();
        let report =
            format!(r#"@plan-bot return {id} {{"status":"complete","summary":"resolved"}}"#);
        if mode != "complete" {
            assert!(api.closed_issues().is_empty());
            let blockers = read("blockers");
            assert_eq!(blockers.lines().count(), 1);
            assert_eq!(blockers.contains("Missing or invalid"), mode == "missing");
            assert!(!dir.path().join("summary").exists());
            for (n, author) in [(1, "other-bot"), (2, "shylock-bot"), (1, "shylock")] {
                assert_eq!(
                    accepted(&h.app, "issue_comment", &event(80, n, author, &report)).await,
                    0
                );
            }
            assert_eq!(
                accepted(
                    &h.app,
                    "issue_comment",
                    &event(
                        81,
                        1,
                        "shylock-bot",
                        &report.replace("@plan-bot", "@other-bot")
                    )
                )
                .await,
                0
            );
            assert_eq!(
                accepted(
                    &h.app,
                    "issue_comment",
                    &event(82, 1, "shylock-bot", &report)
                )
                .await,
                1
            );
            assert_idle(&h).await;
        }
        drop(h);
        if lost_response {
            assert_eq!(api.comments(), prior);
            let recovered = start();
            tokio::time::timeout(Duration::from_secs(3), async {
                while api.comments().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_idle(&recovered).await;
        }
        let delivered = api.comments();
        assert_eq!(
            delivered.len(),
            prior.len() + usize::from(mode != "complete")
        );
        assert_eq!(&delivered[..prior.len()], prior);
        let (url, body) = delivered.last().unwrap();
        assert!(url.as_str().ends_with("/issues/1#issuecomment-77"));
        assert!(body.contains("verified"));
        assert!(!body.contains('@'));
        if matches!(mode, "blocked" | "failed") {
            assert_ne!(prior[0].1.lines().last(), body.lines().last());
        }
        let h = start();
        assert_eq!(accepted(&h.app, "issue_comment", &dispatch).await, 0);
        assert_eq!(
            accepted(
                &h.app,
                "issue_comment",
                &event(82, 1, "shylock-bot", &report)
            )
            .await,
            0
        );
        assert_eq!(
            accepted(
                &h.app,
                "issue_comment",
                &event(83, 1, "shylock-bot", &report)
            )
            .await,
            0
        );
        assert_idle(&h).await;
        assert_eq!(api.comments(), delivered);
        assert_eq!(read("plans").lines().count(), 1);
        assert_eq!(read("summary"), "verified\n");
        assert_eq!(api.closed_issues(), [1]);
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
    assert!(prompt.contains("post an actionable implementation plan"));
    assert!(prompt.contains("mentioning only @shylock-bot"));
    assert!(!prompt.contains("@review-bot"));
    assert!(!prompt.contains("commit/push"));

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
        assert!(prompt.contains("Read the planner's linked plan and implement it"));
        assert!(prompt.contains("mentioning only @review-bot"));
        assert!(!prompt.contains("@plan-bot"));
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
        config.users.insert(
            "lead-bot".into(),
            toml::from_str(
                r#"role = "orchestrator"
               host_user = "planner""#,
            )
            .unwrap(),
        );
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
        assert!(
            prompt.contains(
                body.split_once(' ')
                    .unwrap()
                    .1
                    .trim_start_matches("--ascension=+1 ")
            )
        );
        if user == "default" {
            assert!(prompt.contains("@review-bot --ascension=+1"));
            if id == 82 {
                continue;
            }
            assert!(prompt.contains(&format!("{url}#issuecomment-{id}")));
            assert!(prompt.contains("mentioning only @review-bot"));
            assert!(prompt.contains("You own this child issue"));
            assert!(prompt.contains("Keep detailed validation on the PR"));
            assert!(prompt.contains("The queue replies to your immediate caller"));
            assert!(!prompt.contains("@lead-bot"));
            assert!(!prompt.contains("request a review from the caller"));
        } else {
            assert!(prompt.contains("acting as an orchestrator"));
            assert!(prompt.contains("Verify prerequisites and required merges"));
            assert!(prompt.contains("assign each ready issue to shylock-bot and dispatch it once"));
            assert!(prompt.contains("Do not review individual results"));
            assert!(
                prompt.contains(
                    "verify the integrated result against the original acceptance checks"
                )
            );
            assert!(prompt.contains("@shylock-bot --ascension=+1"));
            assert!(prompt.contains("mentioning only @shylock-bot"));
            assert!(!prompt.contains("@review-bot"));
            assert!(!prompt.contains("commit/push"));
            if id == 79 {
                assert!(prompt.contains("follow its parent link"));
                assert!(prompt.contains("progress checklist on this parent"));
                let parent = harness
                    .sessions
                    .get("user:lead-bot:forgejo:shylock/forge-bot:issue:1")
                    .unwrap();
                assert_eq!(parent.runs.len(), 1);
            }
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

#[tokio::test]
async fn news_parent_waits_for_reviewed_children_acceptance_and_confirmed_reply() {
    use forge_bot::error::{BotError, Result};
    use forge_bot::forge::ForgeMessage;
    use forge_bot::forge_api::ForgeApi;
    use std::sync::Mutex;

    #[derive(Default)]
    struct News {
        merged: Mutex<Vec<u64>>,
        events: Mutex<Vec<String>>,
        wrong_head: bool,
    }
    #[async_trait::async_trait]
    impl ForgeApi for News {
        async fn merged_head(&self, _: &str, number: u64) -> Result<Option<String>> {
            Ok(self
                .merged
                .lock()
                .unwrap()
                .contains(&number)
                .then(|| if self.wrong_head { "b" } else { "a" }.repeat(40)))
        }
        async fn post_comment(&self, location: &url::Url, body: &str) -> Result<()> {
            assert!(location.path().ends_with("/issues/20"));
            assert!(!body.contains('@'));
            if self.wrong_head {
                assert!(body.contains("different head"));
                self.events.lock().unwrap().push("blocked".into());
            } else {
                assert!(body.contains("integrated") && body.ends_with(":final -->"));
                self.events.lock().unwrap().push("reply".into());
            }
            Ok(())
        }
        async fn close_dispatch(&self, msg: &ForgeMessage, _: Option<(&str, &str)>) -> Result<()> {
            assert!(!msg.is_pull_request);
            let n = msg.number.unwrap();
            let mut events = self.events.lock().unwrap();
            if n == 21 && events.is_empty() {
                events.push("denied".into());
                return Err(BotError::ForgePermissionDenied("denied".into()));
            }
            if n == 20 && events.last().unwrap() == "reply" {
                events.push("closed 20".into());
                return Err(BotError::ForgeApi("response lost".into()));
            }
            events.push(format!("confirmed {n}"));
            Ok(())
        }
    }

    for wrong_head in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(News {
            wrong_head,
            ..Default::default()
        });
        let start = || {
            harness_with_api(
                dir.path(),
                |config| {
                    config.poller.enabled = false;
                    config.policy.auto_allowed_repos.clear();
                    add_planner(config, "lead-bot");
                    config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
                    add_planner(config, "review-bot");
                    config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
                    let agent = config.agents.overrides.get_mut("custom").unwrap();
                    agent.command = Some("sh".into());
                    agent
                        .env
                        .insert("STATE".into(), dir.path().display().to_string());
                    agent.args = Some(vec!["-c".into(), r#"
                set -eu
                cd "$STATE"
                n=$FORGE_BOT_ISSUE_NUMBER
                cat > prompt
                echo "$n" >> runs
                grep '^<!-- forge-bot:parent:' prompt | tail -1 > "marker-$n"
                if [ "$n" = 20 ]; then
                    if grep -q '^Return from' prompt; then
                        grep '^Return from' prompt >> results
                        if grep -q 'different head' prompt; then
                            echo '{"status":"blocked","summary":"different head"}'
                            exit
                        fi
                        if [ "$(wc -l < results)" = 3 ]; then
                            grep -q 'verify the integrated result' prompt
                            echo passed >> acceptance
                            echo '{"status":"complete","summary":"integrated"}'
                            exit
                        fi
                    fi
                elif [ "$n" -ge 24 ]; then
                    printf '{"status":"approved","summary":"passed","pr":%s,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}\n' "$n"
                    exit
                elif grep -q '^Blocked.*different head' prompt; then
                    echo '{"status":"complete","summary":"premature"}'
                    exit
                elif grep -q '^Confirmed merge' prompt; then
                    echo '{"status":"complete","summary":"verified"}'
                    exit
                elif grep -q '^Return from' prompt; then
                    echo '{"status":"complete","summary":"premature"}'
                    exit
                fi
                echo '{"status":"waiting","summary":"delegated"}'
            "#.into()]);
                },
                api.clone(),
            )
        };
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        let events = || api.events.lock().unwrap().clone();
        let mut h = start();
        for n in 20..=26 {
            let mut event = work_event(n);
            let (author, body) = match n {
                20 => ("shylock", "@lead-bot coordinate".into()),
                21..=23 => (
                    "lead-bot",
                    format!("@shylock-bot implement\n{}", read("marker-20")),
                ),
                _ => {
                    event["issue"]["pull_request"] = json!({"url":"x"});
                    event["issue"]["html_url"] = json!(format!(
                        "http://forge.local:3000/shylock/forge-bot/pulls/{n}"
                    ));
                    (
                        "shylock-bot",
                        format!("@review-bot review\n{}", read(&format!("marker-{}", n - 3))),
                    )
                }
            };
            let payload = thread_comment(event, 100 + n, author, &body).to_string();
            assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
            assert_idle(&h).await;
        }
        assert!(events().is_empty());
        for pr in 24..=26 {
            api.merged.lock().unwrap().push(pr);
            let payload = json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},"pull_request":{"number":pr}}).to_string();
            for _ in 0..2 {
                accepted(&h.app, "pull_request", &payload).await;
            }
            assert_idle(&h).await;
            if wrong_head {
                assert_eq!(events(), ["blocked"]);
                break;
            }
            if pr == 24 {
                assert_eq!(events(), ["denied"]);
                assert!(!dir.path().join("results").exists());
                drop(h);
                h = start();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !dir.path().join("results").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                assert_idle(&h).await;
            }
            if pr < 26 {
                assert!(!dir.path().join("acceptance").exists());
                assert!(!events().contains(&"reply".into()));
            }
        }
        let runs = read("runs");
        drop(h);
        let h = start();
        if !wrong_head {
            tokio::time::timeout(Duration::from_secs(5), async {
                while events().len() < 7 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                events(),
                [
                    "denied",
                    "confirmed 21",
                    "confirmed 22",
                    "confirmed 23",
                    "reply",
                    "closed 20",
                    "confirmed 20"
                ]
            );
            assert_eq!(read("acceptance"), "passed\n");
            assert_eq!(read("results").lines().count(), 3);
        } else {
            assert_eq!(events(), ["blocked"]);
        }
        assert_idle(&h).await;
        assert_eq!(read("runs"), runs);
    }
}

#[tokio::test]
async fn one_worker_orchestrator_sleeps_between_dispatch_waves() {
    for delivery in ["webhook", "poll", "already merged", "restart"] {
        review_and_merge(delivery).await;
    }
}

async fn review_and_merge(delivery: &str) {
    use forge_bot::forge_api::HttpForgeApi;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_owned();
    let app = Router::new()
        .route("/api/v1/repos/shylock/forge-bot/issues/{n}", get(|axum::extract::Path(n): axum::extract::Path<u64>| async move {
            if n == 3 {
                // The child job is gone while closure is verified, before the parent wakes.
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Json(json!({"number":n,"state":"closed","repository":{"full_name":"shylock/forge-bot"}}))
        }))
        .route(
            "/api/v1/repos/shylock/forge-bot/issues/comments",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/issues",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7/reviews",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v1/repos/shylock/forge-bot/pulls/7",
            get(move || {
                let merged = state.join("merged").exists();
                async move {
                    Json(
                        json!({"number":7,"state":"closed","merged":merged,"auto_merge":true,
            "head":{"sha":"a".repeat(40)}}),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = Config::default();
    cfg.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        token: Some("test".into()),
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        ..Default::default()
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = cfg.forges.forgejo.as_ref().unwrap().base_url.clone();
    cfg.session.dir = dir.path().to_owned();
    cfg.poller.repositories = vec!["shylock/forge-bot".into()];
    let api = Arc::new(HttpForgeApi::new(cfg.clone()).unwrap());
    let configure = |config: &mut Config| {
        config.forges.forgejo.as_mut().unwrap().base_url = base.clone();
        config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
        add_planner(config, "lead-bot");
        config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
        add_planner(config, "review-bot");
        config.users.get_mut("review-bot").unwrap().role = UserRole::Reviewer;
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent
            .env
            .insert("STATE".into(), dir.path().display().to_string());
        agent.args=Some(vec!["-c".into(),r#"
            set -eu
            cd "$STATE"
            n=$FORGE_BOT_ISSUE_NUMBER
            cat > prompt
            echo "$n" >> runs
            marker=$(grep '^<!-- forge-bot:parent:' prompt | tail -1)
            waiting() { echo '{"status":"waiting","summary":"delegated"}'; }
            if grep -q 'acting as an orchestrator' prompt; then
                test "$n" = 1
                grep -q 'assign each ready issue to shylock-bot and dispatch it once' prompt
                if grep -q '^Return from' prompt; then
                    for child in 2 3 4; do
                        if grep -q "done-$child" prompt; then touch "reported-$child"; fi
                    done
                fi
                for child in 2 3 4; do
                    if [ "$child" = 4 ] && [ ! -f reported-2 ]; then continue; fi
                    if [ ! -f sent-$child ]; then
                        echo "$child" >> dispatches
                        printf '@shylock-bot implement for #1 and merge\n%s\n' "$marker" > "sent-$child"
                    fi
                done
                if [ -f reported-3 ] && [ -f reported-4 ]; then
                    grep -q 'verify the integrated result' prompt
                    echo validated >> acceptance
                    echo '{"status":"complete","summary":"integrated"}'
                else waiting; fi
            elif [ "$n" = 7 ]; then
                grep -q 'acting as a reviewer' prompt
                if [ -f fixed ]; then
                    echo '{"status":"approved","summary":"passed","pr":7,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}'
                else
                    echo '{"status":"findings","summary":"fix regression"}'
                fi
            elif [ "$n" = 2 ] && ! grep -q '^Confirmed merge' prompt; then
                if grep -q 'fix regression' prompt; then
                    grep -q 'request re-review' prompt
                    touch fixed
                elif grep -q '"approved"' prompt; then
                    grep -q 'do not request review again' prompt
                    echo '{"status":"wait_merge","summary":"waiting","pr":7,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}'
                    exit
                fi
                printf '@review-bot review current head\n%s\n' "$marker" > review
                waiting
            else
                echo "{\"status\":\"complete\",\"summary\":\"done-$n\"}"
            fi
        "#.into()]);
    };
    let h = harness_with_api(dir.path(), configure, api.clone());
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    let send = |id, n, author: &'static str, body: String| {
        let mut event = work_event(n);
        if n == 7 {
            event["issue"]["pull_request"] = json!({"url":"x"});
            event["issue"]["html_url"] = json!("http://forge.local:3000/shylock/forge-bot/pulls/7");
        }
        let payload = thread_comment(event, id, author, &body).to_string();
        let h = &h;
        async move {
            assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 1);
            assert_idle(h).await;
            assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 0);
        }
    };
    send(77, 1, "shylock", "@lead-bot coordinate".into()).await;
    send(78, 3, "lead-bot", read("sent-3")).await;
    send(79, 2, "lead-bot", read("sent-2")).await;
    send(80, 7, "shylock-bot", read("review")).await;
    assert!(dir.path().join("fixed").exists());
    let merge = || std::fs::write(dir.path().join("merged"), "").unwrap();
    if delivery == "already merged" {
        merge();
    }
    send(81, 7, "shylock-bot", read("review")).await;
    let event=json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},"pull_request":{"number":7,"merged":true}}).to_string();
    if delivery != "already merged" {
        assert_eq!(read("runs"), "1\n3\n1\n2\n7\n2\n7\n2\n");
        accepted(&h.app, "pull_request", &event).await;
        assert_idle(&h).await;
        assert_eq!(read("dispatches"), "2\n3\n");
        merge();
    }
    let h = match delivery {
        "restart" => harness_with_api(dir.path(), configure, api),
        "poll" => {
            let poller =
                forge_bot::poller::Poller::new(Arc::new(cfg), h.dispatcher.clone()).unwrap();
            poller.tick().await.unwrap();
            poller.tick().await.unwrap();
            h
        }
        "webhook" => {
            for _ in 0..2 {
                accepted(&h.app, "pull_request", &event).await;
            }
            h
        }
        _ => h,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("sent-4").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_idle(&h).await;
    assert_eq!(read("runs"), "1\n3\n1\n2\n7\n2\n7\n2\n2\n1\n");
    assert_eq!(read("dispatches"), "2\n3\n4\n");
    let last = thread_comment(work_event(4), 84, "lead-bot", &read("sent-4"));
    assert_eq!(
        accepted(&h.app, "issue_comment", &last.to_string()).await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(read("acceptance"), "validated\n");
    assert_eq!(read("dispatches"), "2\n3\n4\n");
    server.abort();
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
    hold: Option<i64>,
    events: std::sync::Mutex<Vec<String>>,
    answered: tokio::sync::Notify,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl forge_bot::forge_api::ForgeApi for DelayedAck {
    async fn post_comment(&self, _: &url::Url, body: &str) -> forge_bot::error::Result<()> {
        if body.ends_with(":final -->") {
            self.events
                .lock()
                .unwrap()
                .push(body.lines().next().unwrap().into());
            self.answered.notify_one();
        }
        Ok(())
    }

    async fn close_dispatch(
        &self,
        message: &forge_bot::forge::ForgeMessage,
        _: Option<(&str, &str)>,
    ) -> forge_bot::error::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("close from {}", message.comment_id.unwrap()));
        Ok(())
    }

    async fn reply_tracked(
        &self,
        message: &forge_bot::forge::ForgeMessage,
        _: &str,
    ) -> forge_bot::error::Result<Option<String>> {
        if self.hold.is_none() || self.hold == message.comment_id {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(None)
    }
}

#[tokio::test]
async fn first_accepted_issue_call_owns_closure_even_when_another_user_runs_first() {
    let dir = tempfile::tempdir().unwrap();
    let ack = Arc::new(DelayedAck {
        hold: Some(77),
        ..Default::default()
    });
    let h = harness_with_api(
        dir.path(),
        |config| {
            config.reply.ack = true;
            add_planner(config, "lead-bot");
            config.users.get_mut("lead-bot").unwrap().role = UserRole::Orchestrator;
            let agent = config.agents.overrides.get_mut("custom").unwrap();
            agent.command = Some("sh".into());
            agent.args = Some(vec![
                "-c".into(),
                r#"
            if grep -q 'status request'; then
                echo '{"status":"complete","summary":"progress"}'
            else
                echo '{"status":"complete","summary":"accepted"}'
            fi
        "#
                .into(),
            ]);
        },
        ack.clone(),
    );

    // The first job is durable but has not reached a worker. A second
    // account on the same issue has its own queue and can answer immediately.
    let app = h.app.clone();
    let owner = tokio::spawn(async move {
        let payload = review_event(77, 1, "shylock", "@lead-bot coordinate");
        accepted(&app, "issue_comment", &payload).await
    });
    tokio::time::timeout(Duration::from_secs(3), ack.started.notified())
        .await
        .unwrap();
    let status = review_event(78, 1, "shylock", "@shylock-bot status request");
    assert_eq!(accepted(&h.app, "issue_comment", &status).await, 1);
    tokio::time::timeout(Duration::from_secs(3), ack.answered.notified())
        .await
        .unwrap();
    ack.release.notify_one();
    assert_eq!(owner.await.unwrap(), 1);
    assert_idle(&h).await;
    assert_eq!(
        *ack.events.lock().unwrap(),
        ["progress", "accepted", "close from 77"]
    );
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
        std::fs::write(
            dir.path().join("jobs").join(format!("{}.json", job.id)),
            serde_json::to_vec(&raw).unwrap(),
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
    let jobs = dir.path().join("jobs");
    assert!(std::fs::read_dir(&jobs).unwrap().next().is_none());
    runtime().block_on(async {
        let h = start(true);
        assert_eq!(h.dispatcher.capacity().queued, 0);
        assert!(std::fs::read_dir(jobs).unwrap().next().is_none());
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
    assert!(
        submitter.runs[0]
            .summary
            .as_ref()
            .unwrap()
            .contains("mentioning only @shylock-reviewer")
    );
    let reviewer = harness
        .sessions
        .get("user:shylock-reviewer:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    assert!(
        reviewer.runs[0]
            .summary
            .as_ref()
            .unwrap()
            .contains("approve the final head")
    );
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

/// A backtick fence's info string cannot contain backticks and top-level
/// fences are indented at most three spaces; otherwise the rest of the
/// comment must still be routed.
#[tokio::test]
async fn invalid_fence_openers_do_not_drop_the_request() {
    for (id, body) in [
        (213, r"```@shylock-bot```\n@shylock-reviewer review"),
        (214, r"    ```\n@shylock-reviewer review"),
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
        agent.args = Some(vec!["-c".into(), r#"grep -q 'please do the thing' && echo '{"status":"complete","summary":"please do the thing"}'"#.into()]);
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
    assert!(
        session.runs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("review this please")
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
    for expected in ["review this please", "check the last line"] {
        assert!(
            session.runs.iter().any(|run| run.success == Some(true)
                && run.summary.as_deref().unwrap().contains(expected))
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
    assert!(
        session.runs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("fix the review finding")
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
    assert!(
        session.runs[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("fix the review finding")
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
    assert!(default.contains("Reply to the caller (@{caller})"));
    assert!(default.contains("mentioning only @{reviewer}"));
    assert!(!default.contains("acting as a reviewer"));
    assert!(reviewer.contains("You are acting as a reviewer"));
    assert!(!reviewer.contains("Reply to the caller"));
    assert_eq!(planner.matches("mentioning only @{default}").count(), 2);
    assert!(!planner.contains("Reply to the caller"));
    assert!(!planner.contains("@{reviewer}"));
    for instruction in [
        "linked child issues",
        "acceptance checks and progress checklist",
        "Update the existing parent checklist",
    ] {
        assert_eq!(orchestrator.matches(instruction).count(), 1);
    }
    for instruction in [
        "use native dependencies",
        "mentioning only @{default}",
        "Verify prerequisites and required merges",
        "assign each ready issue to {default} and dispatch it once",
        "Do not review individual results",
        "verify the integrated result",
        "original acceptance checks",
    ] {
        assert_eq!(orchestrator.matches(instruction).count(), 2);
    }
    assert!(!orchestrator.contains("forge-bot load"));
    assert!(!orchestrator.contains("host_load"));
    assert!(!orchestrator.contains("Reply to the caller"));
    assert!(!orchestrator.contains("@{reviewer}"));
    for role in [default, reviewer, planner, orchestrator] {
        assert!(role.contains("Requested work:\n{message}"));
        assert!(role.contains("mentioning only @{human}"));
        assert!(role.contains("A follow-up comment arrived"));
    }
    assert_eq!(navigator.matches("acting as a Navigator").count(), 2);
    assert!(!navigator.contains('@'));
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
        let poller =
            forge_bot::poller::Poller::new(poll_config.unwrap(), harness.dispatcher.clone())
                .unwrap();
        if poll_first {
            poller.tick().await.unwrap();
            assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 0);
        } else {
            assert_eq!(accepted(&harness.app, "issue_comment", &payload).await, 1);
            poller.tick().await.unwrap();
        }
        wait_for_jobs(&harness.sessions).await;
        let sessions = harness.sessions.list();
        assert_eq!(sessions.len(), if peer { 2 } else { 1 });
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
async fn failed_webhook_persistence_allows_concurrent_redelivery() {
    let dir = tempfile::tempdir().unwrap();
    let harness = harness(dir.path());
    let jobs = dir.path().join("jobs");
    std::fs::remove_dir(&jobs).unwrap();
    let first = harness
        .app
        .clone()
        .oneshot(signed_request("issue_comment", PAYLOAD))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::INTERNAL_SERVER_ERROR);
    std::fs::create_dir(jobs).unwrap();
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
async fn statistics_page_totals_tokens_by_model_thread_and_repository() {
    let dir = tempfile::tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    // Recent timestamps: sessions idle past the retention window are evicted
    // when the dispatcher starts.
    let now = chrono::Utc::now().to_rfc3339();
    let run = |job: &str, model: Option<&str>, cache: Option<(u64, u64)>| {
        json!({
            "job_id": job,
            "agent": "custom",
            "started_at": now,
            "finished_at": now,
            "success": true,
            "summary": "done",
            "model": model,
            "cache": cache.map(|(prompt_tokens, cached_tokens)| {
                json!({"prompt_tokens": prompt_tokens, "cached_tokens": cached_tokens})
            }),
        })
    };
    let session = |key: &str, number: u64, runs: Vec<Value>| {
        json!({
            "key": key,
            "repository": "shylock/forge-bot",
            "location": format!("http://forge.local:3000/shylock/forge-bot/issues/{number}"),
            "agent": "custom",
            "created_at": now,
            "updated_at": now,
            "runs": runs,
        })
    };
    std::fs::write(
        sessions_dir.join("one.json"),
        session(
            "forgejo:shylock/forge-bot:issue:1",
            1,
            vec![
                run(
                    "00000000-0000-4000-8000-000000000001",
                    Some("model-<x>"),
                    Some((1_234_567, 1_000_000)),
                ),
                run("00000000-0000-4000-8000-000000000002", None, None),
            ],
        )
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        sessions_dir.join("two.json"),
        session(
            "forgejo:shylock/forge-bot:pr:2",
            2,
            vec![run(
                "00000000-0000-4000-8000-000000000003",
                Some("model-<x>"),
                Some((100, 0)),
            )],
        )
        .to_string(),
    )
    .unwrap();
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
    assert!(html.contains("<dt>Cache hit</dt><dd>—</dd>"), "{html}");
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
    assert!(input.contains("Title: initial plan"));
    assert!(input.contains("Requested work:\nplease do the thing"));
    assert!(html.contains("<h3>Final prompt</h3>"));
    assert!(html.contains("Title: initial plan"));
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
async fn status_json_lists_a_finished_thread() {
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
fn state_fingerprint(dir: &std::path::Path) -> std::collections::BTreeMap<String, String> {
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
                files.insert(relative, std::fs::read_to_string(&path).unwrap());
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
    std::fs::remove_dir(dir.path().join("jobs")).unwrap();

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
async fn automatic_policy_denies_before_api_access() {
    for mode in ["empty", "excluded", "scope"] {
        let dir = tempfile::tempdir().unwrap();
        let harness = harness_with(dir.path(), |config| {
            // No token and an unreachable API: denied scope must return before either is used.
            config.forges.forgejo.as_mut().unwrap().base_url = "http://127.0.0.1:1".into();
            match mode {
                "empty" => config.policy.auto_allowed_repos.clear(),
                "excluded" => config.policy.allowed_repos = vec!["other/repo".into()],
                _ => config.policy.auto_allowed_repos = vec!["other/repo".into()],
            }
        });
        for (event, payload) in [
            (
                "action_run_failure",
                json!({"run": {"repository": {"full_name": "shylock/forge-bot"}}}),
            ),
            (
                "push",
                json!({"repository": {"full_name": "shylock/forge-bot"}, "ref": "refs/heads/main"}),
            ),
            (
                "pull_request",
                json!({"action": "synchronized", "repository": {"full_name": "shylock/forge-bot"}, "pull_request": {"number": 7}}),
            ),
        ] {
            assert_eq!(accepted(&harness.app, event, &payload.to_string()).await, 0);
        }
        assert!(harness.sessions.pending_jobs().unwrap().is_empty());
    }
}

#[tokio::test]
async fn automatic_work_rejects_untrusted_or_missing_pr_author_before_mutation() {
    for author in [Some("untrusted"), None] {
        let dir = tempfile::tempdir().unwrap();
        let mut pr = pr_payload(false);
        pr["user"] = author.map(|a| json!({"login": a})).unwrap_or(Value::Null);
        let mutations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = mutations.clone();
        let api = Router::new()
            .route(
                "/api/v1/repos/shylock/forge-bot/pulls/7",
                get(move || {
                    let pr = pr.clone();
                    async move { Json(pr) }
                }),
            )
            .route(
                "/api/v1/repos/shylock/forge-bot/pulls/7/update",
                post(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::CONFLICT
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        let harness = harness_with(dir.path(), |config| {
            config.forges.forgejo.as_mut().unwrap().base_url = url;
            config.forges.forgejo.as_mut().unwrap().token = Some("test".into());
        });
        let conflict = json!({"action": "synchronized", "repository": {"full_name": "shylock/forge-bot"}, "pull_request": {"number": 7}});
        let ci = json!({"run": {"id": 88, "commit_sha": "head123", "repository": {"full_name": "shylock/forge-bot"}, "event_payload": "{\"pull_request\":{\"number\":7}}"}});
        for (event, payload) in [("pull_request", conflict), ("action_run_failure", ci)] {
            assert_eq!(accepted(&harness.app, event, &payload.to_string()).await, 0);
        }
        assert_eq!(mutations.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(harness.sessions.pending_jobs().unwrap().is_empty());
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
    assert!(html.contains("Running threads"));
    assert!(html.contains("No active runs."));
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
        call: None,
        navigator: None,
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

    let get_admin = |app: axum::Router| async move {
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
    };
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
        let body = json!({"user": "reviewer", "agent": "codex", "effort": effort});
        let response = post(h.app.clone(), Body::from(body.to_string()), true).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{body}");
        assert_eq!(
            h.dispatcher.user_settings("reviewer").effort.as_deref(),
            Some(effort)
        );
        let html = get_admin(h.app.clone()).await;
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
    let saved = std::fs::read_to_string(dir.path().join("agent-settings.json")).unwrap();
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
        std::fs::read_to_string(dir.path().join("agent-settings.json"))
            .unwrap()
            .contains("claude")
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
    let tmp = dir.path().join("agent-settings.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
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
    std::fs::remove_dir(&tmp).unwrap();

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
    let pi_catalog = json!({"supported": true, "models": ["test/pi-model"]});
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
        let (mention, agent) = h.dispatcher.route(&message).unwrap().unwrap();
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
    assert!(prompt.contains("review id 1140, file `src/lib.rs`, line 42"));
    assert!(prompt.contains("top-level PR conversation comment"));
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
            if matches!(mode, "planner" | "orchestrator" | "fallback") {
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
            agent.args=Some(vec!["-c".into(),r#"
            set -eu
            n=$FORGE_BOT_ISSUE_NUMBER
            cat > "$TRACE/$n"
            echo "$n ${FORGEJO_TOKEN:-no-token} $* $FIXTURE_HOST_USER $FIXTURE_CONVERSATION" >> "$TRACE/sequence"
            if grep -q 'resuming a Navigator handoff' "$TRACE/$n"; then
                if [ -f "$TRACE/pending" ]; then
                    cat "$TRACE/pending"
                elif grep -q 'blocked on merge' "$TRACE/$n"; then
                    echo '{"status":"pending","summary":"Required merge outstanding."}'
                else
                    echo '{"status":"complete","summary":"Goal verified. No further action. @shylock-bot"}'
                fi
                exit 0
            fi
            if grep -q '^Call ID ' "$TRACE/$n"; then
                cp "$TRACE/$n" "$TRACE/handoff-prompt"
                if [ "$MODE" = verified ]; then
                    echo '{"status":"complete","summary":"verified"}'
                elif grep -q "Verify the worker" "$TRACE/$n"; then
                    cp "$TRACE/$n" "$TRACE/relay"
                    echo '{"status":"complete","summary":"implemented and checked"}'
                elif grep -q "Read the planner" "$TRACE/$n"; then
                    echo '{"status":"complete","summary":"worker validated"}'
                else
                    echo '{"status":"waiting","summary":"delegated"}'
                fi
                exit
            fi
            case $MODE in
                cancel) exec sleep 30;;
                fail) exit 1;;
                retry) if [ "$n" = 101 ]; then exit 1; fi; MODE=none;;
            esac
            decision=''
            next_action="try $n"
            if grep -q "step 4 of 4" "$TRACE/$n" && [ "$MODE" != missing ]; then
                scope=default
                case $MODE in
                    planner|orchestrator|none|invalid) scope=$MODE;;
                    fallback|bare) scope=orchestrator;;
                esac
                if [ "$scope" = orchestrator ] || [ "$scope" = none ]; then
                    next_action='1. Keep the companion visible during reversals. 2. Fix NPC spacing near the seller.'
                fi
                decision=',"decision":"enough"'
                if [ "$MODE" = continue ] && [ "$n" = 104 ]; then decision=',"decision":"continue"'; fi
                decision=$decision',"scope":"'$scope'"'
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

#[tokio::test]
async fn navigator_shares_each_round_across_independent_issues_until_the_bound_or_decision() {
    for (bounds, mode, count, stop) in [
        ("--max_round=2", "enough", 8, "maximum rounds reached"),
        (
            "--min_round=2",
            "enough",
            8,
            "no further research recommended",
        ),
        ("", "enough", 4, "no further research recommended"),
        ("", "continue", 8, "no further research recommended"),
        ("--max_round=1", "continue", 4, "maximum rounds reached"),
        ("", "none", 4, "no further research recommended"),
        ("", "invalid", 4, "Invalid Navigator result"),
        ("", "missing", 4, "missing decision"),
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
        let dispatch = matches!(mode, "enough" | "continue");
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
        assert_eq!(trace.lines().count(), count);
        let keys: Vec<_> = trace
            .lines()
            .map(|line| line.split_whitespace().last().unwrap())
            .collect();
        if count == 8 {
            assert_ne!(keys[0], keys[4]);
        }
        for (i, (title, body)) in issues[..count].iter().enumerate() {
            let n = i + 101;
            let key = keys[i / 4 * 4];
            assert!(key.starts_with("user:nav:forgejo:shylock/forge-bot:navigator:"));
            assert_eq!(
                trace.lines().nth(i).unwrap(),
                format!("{n} nav-token --model chosen planner {key}")
            );
            assert!(body.contains("/issues/1#issuecomment-77"));
            assert!(body.contains("forge-bot:navigator:"));
            assert!(!body.contains('@'));
            let step = format!("{}, step {}", i / 4 + 1, i % 4 + 1);
            assert!(title.contains(&step));
            let prompt = std::fs::read_to_string(dir.path().join(n.to_string())).unwrap();
            assert!(prompt.contains(&step));
            assert!(prompt.contains(&format!(
                "Current issue: http://forge.local:3000/shylock/forge-bot/issues/{n}\n"
            )));
            assert!(!prompt.contains(key));
            assert!(prompt.contains("improve setup"));
            assert!(prompt.contains("why no implementation handoff is planned"));
            assert!(prompt.contains("initial plan"));
            assert!(!prompt.contains("request a review"));
            if i > 0 {
                assert!(prompt.contains(&format!("try {}", n - 1)));
            }
            let session = h
                .sessions
                .get(&format!("user:nav:forgejo:shylock/forge-bot:issue:{n}"))
                .unwrap();
            assert_eq!(session.runs.len(), 1);
            assert_eq!(
                session.runs[0].success,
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
            for (round, posts) in comments[..2 * count].as_chunks::<8>().0.iter().enumerate() {
                let recommendation = if mode == "continue" && round == 0 {
                    "Navigator recommends more research."
                } else {
                    "Navigator has enough evidence to recommend the next action."
                };
                assert!(posts[6].1.contains(recommendation));
                let summary = &posts[7].1;
                assert!(summary.contains(recommendation));
                if (round + 1) * 4 < count {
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
            assert!(body.contains(&format!("try {}", 100 + count)));
            for i in 0..count {
                assert_eq!(body.contains(&format!("#{}", 101 + i)), i >= count - 4);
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
            for n in [101, 108] {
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

// Copy the raw Markdown exactly as a worker reading the forge API would.
fn raw_resume_command(handoff: &str) -> &str {
    let start = handoff.find("`resume ").unwrap();
    let end = start + 1 + handoff[start + 1..].find('`').unwrap();
    let sequence = &handoff[start + "`resume ".len()..end];
    assert!(handoff.contains(&format!(":{sequence}:")));
    &handoff[start..=end]
}

fn work_event(number: u64) -> Value {
    let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
    event["issue"]["number"] = json!(number);
    event["issue"]["html_url"] = json!(format!(
        "http://forge.local:3000/shylock/forge-bot/issues/{number}"
    ));
    event
}

async fn check_navigator_report(
    h: &Harness,
    dir: &std::path::Path,
    api: &forge_bot::forge_api::RecordingForgeApi,
    event: Value,
    login: &str,
    body: &str,
) {
    let url = event["issue"]["html_url"].as_str().unwrap();
    let link = format!("{url}#issuecomment-78");
    let command = raw_resume_command(body);
    let prompt = std::fs::read_to_string(dir.join("105")).unwrap();
    let marker = prompt
        .lines()
        .rev()
        .find(|l| l.starts_with("<!-- forge-bot:parent:"))
        .unwrap();
    if login == "plan-bot" {
        let spoof = thread_comment(
            event.clone(),
            89,
            "shylock-bot",
            &format!("@nav {command} bypass"),
        );
        assert_eq!(
            accepted(&h.app, "issue_comment", &spoof.to_string()).await,
            0
        );
        let dispatch = thread_comment(
            event.clone(),
            79,
            login,
            &format!("@shylock-bot implement the plan {link}\n{marker}"),
        );
        assert_eq!(
            accepted(&h.app, "issue_comment", &dispatch.to_string()).await,
            1
        );
        assert_idle(h).await;
        let relay = std::fs::read_to_string(dir.join("relay")).unwrap();
        assert!(
            relay.contains("worker validated")
                && !relay.contains("post an actionable implementation plan")
        );
        let sequence = std::fs::read_to_string(dir.join("sequence")).unwrap();
        assert_eq!(sequence.lines().count(), 8);
        assert!(sequence.lines().nth(6).unwrap().contains("user:plan-bot:"));
    } else {
        let id = marker
            .split(':')
            .next_back()
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap();
        let report = thread_comment(
            event,
            80,
            login,
            &format!(
                r#"@nav return {id} {{"status":"complete","summary":"implemented and checked"}}"#
            ),
        )
        .to_string();
        for expected in [1, 0] {
            assert_eq!(accepted(&h.app, "issue_comment", &report).await, expected);
        }
        assert_idle(h).await;
    }
    assert_eq!(api.issues().len(), 5);
    let prompt = std::fs::read_to_string(dir.join("105")).unwrap();
    assert!(prompt.contains("resuming a Navigator handoff"));
    assert!(prompt.contains("finding 101") && prompt.contains("finding 104"));
    assert!(prompt.contains("implemented and checked") && prompt.contains(&link));
    assert!(prompt.contains(&format!("to {login}")));
    assert!(!prompt.contains("Perform only the current step"));
    let comments = api.comments();
    assert_eq!(comments.len(), 10);
    assert!(comments[9].1.contains("Goal verified"));
    assert!(!comments[9].1.contains('@'));
    assert_eq!(
        comments
            .iter()
            .filter(|(_, body)| body.contains(":handoff -->"))
            .count(),
        1
    );
    let mut closed = vec![101, 102, 103, 104, 105];
    if comments[9].0.path().ends_with("/issues/1") {
        closed.push(1);
    }
    assert_eq!(api.closed_issues(), closed);
    assert!(comments[9].1.contains("Navigator finished"));
    assert_eq!(comments[9].0, comments[7].0);
}

#[tokio::test]
async fn human_retry_closes_a_halted_navigator_goal_but_preserves_a_pending_handoff() {
    for (mode, restart) in [("retry", false), ("retry", true), ("enough", true)] {
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
        let mut h = navigator_harness(dir.path(), api.clone(), mode);
        let goal = nav_payload("");
        assert_eq!(accepted(&h.app, "issue_comment", &goal).await, 1);
        assert_idle(&h).await;
        let pending = mode == "enough";
        if pending {
            let resume = raw_resume_command(&api.comments()[8].1).to_owned();
            let update = thread_comment(
                work_event(105),
                78,
                "shylock-bot",
                &format!("@nav {resume} blocked on merge"),
            )
            .to_string();
            assert_eq!(accepted(&h.app, "issue_comment", &update).await, 1);
            assert_idle(&h).await;
            assert!(
                api.comments()
                    .last()
                    .unwrap()
                    .1
                    .contains("Required merge outstanding")
            );
        } else {
            assert!(api.closed_issues().is_empty());
            assert!(api.comments().last().unwrap().1.contains("halted"));
        }
        if restart {
            drop(h);
            h = navigator_harness(dir.path(), api.clone(), "none");
        }
        let retry =
            thread_comment(work_event(1), 79, "shylock", "@nav repeat the goal").to_string();
        assert_eq!(accepted(&h.app, "issue_comment", &retry).await, 1);
        assert_idle(&h).await;
        drop(h);
        let h = navigator_harness(dir.path(), api.clone(), "none");
        for event in [&goal, &retry] {
            assert_eq!(accepted(&h.app, "issue_comment", event).await, 0);
        }
        assert_idle(&h).await;
        assert_eq!(
            api.comments()
                .iter()
                .filter(|(url, body)| url.path().ends_with("/issues/1")
                    && body.contains("No implementation handoff is planned."))
                .count(),
            1
        );
        if pending {
            assert_eq!(
                api.closed_issues(),
                [101, 102, 103, 104, 106, 107, 108, 109]
            );
        } else {
            assert_eq!(api.closed_issues(), [102, 103, 104, 105, 1]);
        }
    }
}

#[tokio::test]
async fn navigator_one_worker_waits_through_blocker_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let h = navigator_harness(dir.path(), api.clone(), "enough");
    assert_eq!(
        accepted(&h.app, "issue_comment", &nav_payload("--max_round=1")).await,
        1
    );
    assert_idle(&h).await;
    let posts = api.comments();
    assert_eq!(posts.len(), 9);
    assert_eq!(posts[8].0.path(), "/shylock/forge-bot/issues/105");
    let command = raw_resume_command(&posts[8].1);
    let wake = |id, result| {
        thread_comment(
            work_event(105),
            id,
            "shylock-bot",
            &format!("@nav {command} {result}"),
        )
        .to_string()
    };
    let waiting = || {
        assert_eq!(api.issues().len(), 5);
        assert_eq!(api.closed_issues(), [101, 102, 103, 104]);
        assert!(
            !api.comments()
                .iter()
                .any(|(_, text)| text.contains("Navigator finished"))
        );
    };
    waiting();
    assert_eq!(
        accepted(&h.app, "issue_comment", &wake(79, "blocked on merge")).await,
        1
    );
    assert_idle(&h).await;
    waiting();
    drop(h);
    let h = navigator_harness(dir.path(), api.clone(), "enough");
    assert_idle(&h).await;
    waiting();
    api.mark_closed(105);
    for expected in [1, 0] {
        assert_eq!(
            accepted(&h.app, "issue_comment", &wake(80, "merged and verified")).await,
            expected
        );
    }
    assert_idle(&h).await;
    assert_eq!(api.closed_issues(), [101, 102, 103, 104, 105, 1]);
    let posts = api.comments();
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains(":handoff -->"))
            .count(),
        1
    );
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains("Navigator finished"))
            .count(),
        1
    );
    let (url, body) = posts.last().unwrap();
    assert!(
        url.path().ends_with("/issues/1") && body.contains("Goal verified") && !body.contains('@')
    );
}

#[tokio::test]
async fn navigator_idle_restart_and_polled_report_select_one_of_two_handoffs() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(forge_bot::forge_api::RecordingForgeApi::new());
    let event: Value = serde_json::from_str(&nav_payload("")).unwrap();
    let h = navigator_harness(dir.path(), api.clone(), "orchestrator");
    for (id, goal) in [(77, "first goal"), (78, "fresh research")] {
        let request = thread_comment(
            event.clone(),
            id,
            "shylock",
            &format!("@nav --model=chosen {goal}"),
        );
        assert_eq!(
            accepted(&h.app, "issue_comment", &request.to_string()).await,
            1
        );
        assert_idle(&h).await;
    }
    drop(h);
    let h = navigator_harness(dir.path(), api.clone(), "orchestrator");
    assert_idle(&h).await;
    let comments = api.comments();
    assert_eq!(comments.len(), 18);
    let command = raw_resume_command(&comments[8].1).trim_matches('`');
    assert_ne!(
        command,
        raw_resume_command(&comments[17].1).trim_matches('`')
    );
    let body = format!("@nav {command} blocked on merge");
    let wrong = thread_comment(event, 81, "lead-bot", &body);
    let event = work_event(105);
    for ignored in [
        wrong,
        thread_comment(work_event(110), 94, "lead-bot", &body),
        thread_comment(event.clone(), 82, "plan-bot", &body),
        thread_comment(event.clone(), 89, "forgejo-event", &body),
        thread_comment(event.clone(), 88, "outsider", &body),
        thread_comment(event.clone(), 83, "lead-bot", "@nav resume bad-id"),
        thread_comment(event.clone(), 90, "lead-bot", "@nav `resume bad-id`"),
        thread_comment(event.clone(), 91, "lead-bot", "@nav `resume`"),
        thread_comment(event.clone(), 92, "lead-bot", &format!("@nav `{command}")),
        thread_comment(
            event.clone(),
            93,
            "lead-bot",
            "@nav `resume 00000000-0000-0000-0000-000000000000`",
        ),
        thread_comment(event.clone(), 84, "shylock", "ordinary comment"),
        thread_comment(
            event.clone(),
            85,
            "shylock",
            "@nav resume 00000000-0000-0000-0000-000000000000",
        ),
    ] {
        assert_eq!(
            accepted(&h.app, "issue_comment", &ignored.to_string()).await,
            0
        );
    }
    let report = thread_comment(event.clone(), 86, "lead-bot", &body);
    let mut comment = report["comment"].clone();
    comment["issue_url"] = event["issue"]["html_url"].clone();
    comment["created_at"] = json!(chrono::Utc::now().to_rfc3339());
    let mock = Router::new().route(
        "/api/v1/repos/shylock/forge-bot/issues/comments",
        get(move || async move { Json(json!([comment])) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::default();
    config.session.dir = dir.path().to_owned();
    config.forges.forgejo = Some(forge_bot::config::ForgejoConfig {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        ..Default::default()
    });
    config.poller.repositories = vec!["shylock/forge-bot".into()];
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let poller = forge_bot::poller::Poller::new(Arc::new(config), h.dispatcher.clone()).unwrap();
    poller.tick().await.unwrap();
    server.abort();
    assert_eq!(
        accepted(&h.app, "issue_comment", &report.to_string()).await,
        0
    );
    assert_idle(&h).await;
    let prompt = std::fs::read_to_string(dir.path().join("105")).unwrap();
    assert!(prompt.contains("first goal") && prompt.contains("blocked on merge"));
    assert!(!prompt.contains("fresh research"));
    assert!(api.comments()[18].1.contains("Required merge outstanding"));
    assert!(
        !api.comments()
            .iter()
            .any(|(_, body)| body.contains("Navigator finished"))
    );
    assert_eq!(
        api.closed_issues(),
        [101, 102, 103, 104, 106, 107, 108, 109]
    );
    drop(h);
    let h = navigator_harness(dir.path(), api.clone(), "orchestrator");
    assert_eq!(
        accepted(&h.app, "issue_comment", &report.to_string()).await,
        0
    );
    let manual = thread_comment(
        event.clone(),
        87,
        "shylock",
        &format!("@nav {command} now merged"),
    );
    assert_eq!(
        accepted(&h.app, "issue_comment", &manual.to_string()).await,
        1
    );
    assert_idle(&h).await;
    assert!(
        api.comments()[19]
            .1
            .contains("Waiting for successful completion")
    );
    api.mark_closed(105);
    let final_report = thread_comment(event, 96, "lead-bot", &format!("@nav {command} now merged"));
    assert_eq!(
        accepted(&h.app, "issue_comment", &final_report.to_string()).await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(api.issues().len(), 10);
    assert_eq!(
        api.closed_issues(),
        [101, 102, 103, 104, 106, 107, 108, 109, 105, 1]
    );
    assert!(api.comments()[20].1.contains("Navigator finished"));
    let late = thread_comment(work_event(105), 95, "lead-bot", &body);
    assert_eq!(
        accepted(&h.app, "issue_comment", &late.to_string()).await,
        0
    );
    assert_eq!(api.comments().len(), 21);
    let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
    assert_eq!(trace.lines().count(), 11);
    assert!(trace.lines().all(|line| line.contains("--model chosen")));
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
        let step_four = std::fs::read_to_string(dir.path().join("104")).unwrap();
        assert!(step_four.contains(r#""next_action" (all actions in priority order)"#));

        let comments = api.comments();
        assert_eq!(comments.len(), 8 + usize::from(login.is_some()));
        let (parent, summary) = &comments[7];
        assert!(parent.path().ends_with("/issues/1"));
        assert_eq!(summary.contains("Navigator finished"), login.is_none());
        assert!(comments[..8].iter().all(|(_, body)| !body.contains('@')));
        let Some(login) = login else {
            assert_eq!(h.sessions.list().len(), 4);
            continue;
        };
        let (url, body) = &comments[8];
        assert!(url.path().ends_with("/issues/105"));
        assert!(summary.contains("Waiting") && summary.contains(url.as_str()));
        let work = &api.issues()[4].1;
        assert!(!work.contains('@'));
        assert!(
            work.contains("/issues/1#issuecomment-77") && work.contains("#101, #102, #103, #104")
        );
        assert!(work.contains(
            "1. Keep the companion visible during reversals. 2. Fix NPC spacing near the seller."
        ));
        assert!(body.starts_with(&format!("@{login} ")));
        assert_eq!(body.matches('@').count(), 1);
        deliver_navigator_handoff_twice(&h, work_event(105), body).await;

        let prompt = std::fs::read_to_string(dir.path().join("105")).unwrap();
        assert!(prompt.contains("/issues/1#issuecomment-77"));
        assert!(prompt.contains("#101, #102, #103, #104"));
        assert!(prompt.contains(
            "1. Keep the companion visible during reversals. 2. Fix NPC spacing near the seller."
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sequence"))
                .unwrap()
                .lines()
                .count(),
            5
        );
        assert_eq!(api.issues().len(), 5);
        assert_eq!(api.comments().len(), 9);
        check_navigator_report(&h, dir.path(), &api, work_event(105), login, body).await;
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
        assert_eq!(comments.len(), 9);
        assert!(comments[..8].iter().all(|(_, body)| !body.contains('@')));
        let role = match id {
            "lead-bot" => "orchestrator",
            "plan-bot" => "planner",
            _ => "default agent",
        };
        assert!(
            comments[7]
                .1
                .contains(&format!("Waiting for the {role} on"))
        );
        assert!(!comments[7].1.contains(login));
        let (url, body) = &comments[8];
        assert!(url.path().ends_with("/issues/105"));
        assert!(comments[7].0.path().ends_with("/pulls/1"));
        let event = work_event(105);
        assert_eq!(api.closed_issues(), [101, 102, 103, 104]);
        assert!(body.contains("finished and validated"));
        assert!(body.starts_with(&format!("@{login} --ascension=+1 {action}")));
        assert_eq!(body.matches('@').count(), 1);
        assert!(body.contains("/pulls/1#issuecomment-77"));
        assert!(body.contains("#101, #102, #103, #104"));
        if id == "plan-bot" {
            assert!(body.contains("Return the verified result or blocker through the queue"));
            assert!(!body.contains("send a brief completion"));
        }
        deliver_navigator_handoff_twice(&h, event.clone(), body).await;
        let trace = std::fs::read_to_string(dir.path().join("sequence")).unwrap();
        assert_eq!(trace.lines().count(), 5);
        let worker = trace.lines().last().unwrap();
        assert!(worker.contains(" --model recipient "), "{worker}");
        assert!(worker.contains(&format!("user:{id}:forgejo:")));
        let prompt = std::fs::read_to_string(dir.path().join("105")).unwrap();
        assert!(!prompt.contains("@nav"));
        assert!(prompt.contains(raw_resume_command(body)));
        check_navigator_report(&h, dir.path(), &api, event, login, body).await;
        assert_eq!(api.issues().len(), 5);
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

fn block_navigation_writes(dir: &std::path::Path, block_halt: bool) -> std::path::PathBuf {
    let cursor = std::fs::read_dir(dir.join("jobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    std::fs::create_dir(cursor.with_extension("json.tmp")).unwrap();
    if block_halt {
        std::fs::create_dir(cursor.with_extension("halt.tmp")).unwrap();
    }
    cursor.with_extension("halt")
}

fn restore_navigation_writes(cursor: &std::path::Path) {
    std::fs::remove_dir(cursor.with_extension("json.tmp")).unwrap();
    let halt = cursor.with_extension("halt.tmp");
    if halt.exists() {
        std::fs::remove_dir(halt).unwrap();
    }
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
    let cursor = std::fs::read_dir(dir.path().join("jobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "halt"))
        .unwrap();
    let raw: Value = serde_json::from_slice(&std::fs::read(&cursor).unwrap()).unwrap();
    assert_eq!(raw["navigator"]["phase"], "Creating");
    assert_eq!(raw["message"]["number"], 1);

    // The original quarantine is sufficient even with writes still blocked.
    let restarted = navigator_harness(dir.path(), api.clone(), "enough");
    wait_for_jobs(&restarted.sessions).await;
    restore_navigation_writes(&cursor);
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
        let cursor = block_navigation_writes(dir.path(), block_halt);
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
        assert_eq!(cursor.exists(), block_halt);
        assert!(api.closed_issues().is_empty());
        let before = api.comments();
        assert_eq!(before.len(), 2);
        assert!(before[0].0.path().ends_with("/issues/1"));
        assert!(before[1].0.path().ends_with("/issues/101"));
        restore_navigation_writes(&cursor);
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
            config.agents.overrides.insert(
                "codex".into(),
                AgentConfig {
                    command: Some(
                        concat!(
                            env!("CARGO_MANIFEST_DIR"),
                            "/tests/fixtures/fake_codex_app_server.py"
                        )
                        .into(),
                    ),
                    env: [
                        ("FAKE_CODEX_NAVIGATOR".into(), mode.into()),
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
                },
            );
        },
        api,
    )
}

#[test]
fn navigator_codex_resumes_each_round_across_restart() {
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
        let h = navigator_codex_harness(dir.path(), Arc::new(Interrupted(api.clone())), "items");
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
        let h = navigator_codex_harness(dir.path(), api.clone(), "items");
        wait_for_jobs(&h.sessions).await;
        assert_eq!(accepted(&h.app, "issue_comment", &payload).await, 0);
        assert_eq!(h.sessions.list().len(), 8);
    });
    assert_eq!(api.issues().len(), 9);
    let posts = api.comments();
    assert_eq!(posts.len(), 17);
    for (i, pair) in posts.as_chunks::<2>().0.iter().enumerate() {
        assert!(pair[0].0.path().ends_with(&format!("/issues/{}", 101 + i)));
        assert!(
            pair[1]
                .1
                .contains(&format!(":{}:{}:parent -->", i / 4 + 1, i % 4 + 1))
        );
    }
    assert!(posts[16].1.contains(":2:4:handoff -->"));

    let threads: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.path().join("threads.json")).unwrap()).unwrap();
    assert_eq!(threads.len(), 2);
    assert_ne!(threads[0], threads[1]);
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
    assert_eq!(calls.len(), 16);
    let (steps, _) = calls.as_chunks::<2>();
    assert_ne!(steps[0][0]["params"]["cwd"], steps[4][0]["params"]["cwd"]);
    for (i, [thread, turn]) in steps.iter().enumerate() {
        let id = &threads[i / 4];
        if i % 4 == 0 {
            assert_eq!(thread["method"], "thread/start");
        } else {
            assert_eq!(thread["method"], "thread/resume");
            assert_eq!(thread["params"]["threadId"], *id);
            assert_eq!(thread["params"]["cwd"], steps[i - 1][0]["params"]["cwd"]);
        }
        assert_eq!(turn["method"], "turn/start");
        assert_eq!(turn["params"]["threadId"], *id);
    }
}

#[derive(Clone, Default)]
struct NavigatorIssues(
    Arc<std::sync::Mutex<std::collections::HashMap<u64, Value>>>,
    // Set only when the mock serves the assigned role as well as Navigator.
    Option<Arc<std::sync::Mutex<Vec<u64>>>>,
);

impl NavigatorIssues {
    fn mark_closed(&self, number: u64) {
        self.0.lock().unwrap().get_mut(&number).unwrap()["state"] = json!("closed");
    }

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
        Router::new().route(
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
                    assert_eq!(data, json!({"state":"closed"}));
                    let mut issues = write.0.lock().unwrap();
                    let mut goal = goal.lock().unwrap();
                    let issue = if n == 1 {
                        &mut *goal
                    } else {
                        issues.get_mut(&n).unwrap()
                    };
                    assert!(
                        write.1.is_some()
                            || !issue["body"].as_str().unwrap_or("").ends_with(":work -->"),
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
                    if let Some(closes) = &write.1 {
                        closes.lock().unwrap().push(n);
                    }
                    Ok(Json(issue.clone()))
                },
            ),
        )
    }
}

type NavigatorPosts = Arc<std::sync::Mutex<Vec<(u64, String)>>>;

enum CommentFault {
    None,
    LoseFinal,
    FailParentLookup(Arc<std::sync::atomic::AtomicBool>),
}

async fn navigator_recovery_api(
    reports: &NavigatorIssues,
    fault: Option<(u64, bool)>,
    comment_fault: CommentFault,
) -> (
    Arc<forge_bot::forge_api::HttpForgeApi>,
    NavigatorPosts,
    tokio::task::JoinHandle<()>,
) {
    use axum::extract::{Path, Query};
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;

    let created = reports.clone();
    let listed = reports.clone();
    // Accept work creation but lose the response. Recovery must find the
    // unique author and marker even with a copied marker from another user.
    let issues = post(move |Json(data): Json<Value>| async move {
        let n = 101 + created.0.lock().unwrap().len() as u64;
        created.create(n, &data);
        if n == 109 {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(Json(json!({"number":n})))
    })
    .get(
        move |Query(params): Query<std::collections::HashMap<String, String>>| async move {
            let mut page = Vec::new();
            if params["page"] == "1" {
                let issues = listed.0.lock().unwrap();
                let mut copy = issues[&109].clone();
                copy["user"]["login"] = json!("other");
                copy["number"] = json!(110);
                page.push(copy);
                page.extend(issues.values().cloned());
            }
            Json(page)
        },
    );
    let posts = Arc::new(Mutex::new(Vec::new()));
    let visible = posts.clone();
    let written = posts.clone();
    let lose_final = matches!(comment_fault, CommentFault::LoseFinal);
    let fail_lookup = match comment_fault {
        CommentFault::FailParentLookup(flag) => flag,
        _ => Arc::default(),
    };
    let comments = post(
        move |Path(n): Path<u64>, Json(data): Json<Value>| async move {
            let body = data["body"].as_str().unwrap();
            written.lock().unwrap().push((n, body.to_owned()));
            if lose_final && body.ends_with(":final -->") {
                StatusCode::BAD_GATEWAY
            } else {
                StatusCode::OK
            }
        },
    )
    .get(move |Path(n): Path<u64>| async move {
        if n == 1 && fail_lookup.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(Json(
            visible
                .lock()
                .unwrap()
                .iter()
                .filter(|(number, _)| *number == n)
                .map(|(_, body)| json!({"user":{"login":"nav"},"body":body}))
                .collect::<Vec<_>>(),
        ))
    });
    let mock = reports
        .routes_with_fault("token nav-token", fault)
        .route("/api/v1/repos/shylock/forge-bot/issues", issues)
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
    (api, posts, server)
}

fn work_report(posts: &NavigatorPosts, id: u64, text: &str) -> String {
    let posts = posts.lock().unwrap();
    let (n, dispatch) = posts
        .iter()
        .find(|(_, body)| body.ends_with(":handoff -->"))
        .unwrap();
    thread_comment(
        work_event(*n),
        id,
        "shylock-bot",
        &format!("@nav {} {text}", raw_resume_command(dispatch)),
    )
    .to_string()
}

async fn wait_for_callback_checkpoint(h: &Harness) -> forge_bot::session::Job {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let [job] = h.sessions.pending_jobs().unwrap().as_slice()
                && serde_json::to_value(job).unwrap()["navigator"]["phase"]["Completing"]
                    .is_object()
                && h.dispatcher.capacity().busy == 0
                && h.dispatcher.capacity().queued == 0
            {
                return job.clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn navigator_receives_delayed_role_success_after_intervening_human_check() {
    for restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let closes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reports = NavigatorIssues(Default::default(), Some(closes.clone()));
        let (api, posts, server) =
            navigator_recovery_api(&reports, Some((105, false)), CommentFault::None).await;
        let start = || navigator_harness(dir.path(), api.clone(), "verified");
        let mut h = start();
        assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
        assert_idle(&h).await;
        let dispatch = posts.lock().unwrap()[8].1.clone();
        deliver_navigator_handoff_twice(&h, work_event(105), &dispatch).await;
        assert_idle(&h).await;
        assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
        let check = thread_comment(
            work_event(105),
            82,
            "shylock",
            &format!("@nav {} check delivery", raw_resume_command(&dispatch)),
        )
        .to_string();
        assert_eq!(accepted(&h.app, "issue_comment", &check).await, 1);
        assert_idle(&h).await;
        assert!(
            posts.lock().unwrap()[9]
                .1
                .contains("Waiting for successful completion")
        );
        assert_eq!(*closes.lock().unwrap(), [101, 102, 103, 104]);
        if restart {
            drop(h);
            h = start();
        } else {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
            tokio::time::resume();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while reports.0.lock().unwrap()[&105]["state"] != "closed" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let closed = json!({"action":"closed","repository":{"full_name":"shylock/forge-bot"},"issue":{"number":105,"state":"closed"}}).to_string();
        accepted(&h.app, "issues", &closed).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !closes.lock().unwrap().contains(&1) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_idle(&h).await;
        drop(h);
        let h = start();
        accepted(&h.app, "issues", &closed).await;
        assert_idle(&h).await;
        assert_eq!(*closes.lock().unwrap(), [101, 102, 103, 104, 105, 1]);
        let posts = posts.lock().unwrap();
        assert_eq!(posts.len(), 11);
        assert!(posts[10].1.contains("Navigator finished"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sequence"))
                .unwrap()
                .lines()
                .count(),
            7
        );
        server.abort();
    }
}

#[tokio::test]
async fn navigator_waits_for_verified_work_close_event_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) =
        navigator_recovery_api(&reports, Some((1, false)), CommentFault::None).await;
    let start = || navigator_harness(dir.path(), api.clone(), "enough");
    let h = start();
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    let report = work_report(&posts, 79, "merged");
    assert_eq!(accepted(&h.app, "issue_comment", &report).await, 1);
    wait_for_callback_checkpoint(&h).await;
    drop(h);
    let h = start();
    wait_for_callback_checkpoint(&h).await;
    let closed = |repo: &str, n| {
        json!({"action":"closed","repository":{"full_name":repo},"issue":{"number":n,"state":"closed"}}).to_string()
    };
    let payload = closed("shylock/forge-bot", 105);
    for event in [
        closed("other/repo", 105),
        closed("shylock/forge-bot", 104),
        payload.clone(),
    ] {
        accepted(&h.app, "issues", &event).await;
        wait_for_callback_checkpoint(&h).await;
        assert_eq!(posts.lock().unwrap().len(), 9);
    }
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    reports.mark_closed(105);
    for _ in 0..2 {
        accepted(&h.app, "issues", &payload).await;
    }
    wait_for_callback_checkpoint(&h).await;
    assert_eq!(posts.lock().unwrap().len(), 10);
    drop(h);
    // The goal close was denied after publishing. Only closure remains.
    let h = start();
    assert_idle(&h).await;
    accepted(&h.app, "issues", &payload).await;
    assert_eq!(accepted(&h.app, "issue_comment", &report).await, 0);
    assert_eq!(posts.lock().unwrap().len(), 10);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    server.abort();
}

#[tokio::test]
async fn navigator_blocker_supersedes_denied_completion_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) =
        navigator_recovery_api(&reports, Some((105, false)), CommentFault::None).await;
    let start = || navigator_harness(dir.path(), api.clone(), "enough");
    let h = start();
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    assert_eq!(
        accepted(&h.app, "issue_comment", &work_report(&posts, 79, "merged")).await,
        1
    );
    let stale = wait_for_callback_checkpoint(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    assert_eq!(
        accepted(
            &h.app,
            "issue_comment",
            &work_report(&posts, 80, "blocked on merge")
        )
        .await,
        1
    );
    assert_idle(&h).await;
    assert!(
        posts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("Required merge outstanding")
    );
    // Also cover a crash before cleanup of the superseded cursor.
    h.sessions.save_job(&stale).unwrap();
    drop(h);
    let h = start();
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    // A failed lookup can also leave the earlier callback in Resume.
    // Replaying it must not supersede the later reconciliation.
    let mut before_lookup = serde_json::to_value(&stale).unwrap();
    let sequence = before_lookup["navigator"]["phase"]["Completing"]["sequence"].clone();
    before_lookup["navigator"]["phase"] =
        json!({"Resume":{"sequence":sequence,"recipient":"shylock-bot"}});
    h.sessions
        .save_job(&serde_json::from_value(before_lookup).unwrap())
        .unwrap();
    drop(h);
    let h = start();
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    assert_eq!(posts.lock().unwrap().len(), 10);
    reports.mark_closed(105);
    assert_eq!(
        accepted(
            &h.app,
            "issue_comment",
            &work_report(&posts, 81, "merged again")
        )
        .await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "closed");
    assert!(
        posts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("Navigator finished")
    );
    server.abort();
}

#[tokio::test]
async fn navigator_failed_final_lookup_preserves_newer_blocker_on_restart() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let fail_lookup = Arc::new(AtomicBool::new(false));
    let (api, posts, server) = navigator_recovery_api(
        &reports,
        Some((105, false)),
        CommentFault::FailParentLookup(fail_lookup.clone()),
    )
    .await;
    let start = || navigator_harness(dir.path(), api.clone(), "enough");
    let runs = || {
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap()
            .lines()
            .count()
    };
    let h = start();
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    let merged = work_report(&posts, 79, "merged");
    assert_eq!(accepted(&h.app, "issue_comment", &merged).await, 1);
    wait_for_callback_checkpoint(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");

    fail_lookup.store(true, Ordering::SeqCst);
    let blocker = work_report(&posts, 80, "reverted, blocked on merge");
    assert_eq!(accepted(&h.app, "issue_comment", &blocker).await, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fail_lookup.load(Ordering::SeqCst) || h.dispatcher.capacity().busy != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(runs(), 5);
    let pending = h.sessions.pending_jobs().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message.comment_id, Some(80));
    drop(h);

    let h = start();
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    assert_eq!(runs(), 6);
    {
        let posts = posts.lock().unwrap();
        assert_eq!(posts.len(), 10);
        assert!(posts[9].1.contains("Required merge outstanding"));
        assert!(posts[9].1.contains("#issuecomment-80"));
    }
    assert_eq!(accepted(&h.app, "issue_comment", &merged).await, 0);
    reports.mark_closed(105);
    let fresh = work_report(&posts, 81, "merged again");
    assert_eq!(accepted(&h.app, "issue_comment", &fresh).await, 1);
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "closed");
    assert_eq!(runs(), 7);
    let posts = posts.lock().unwrap();
    assert_eq!(posts.len(), 11);
    assert!(posts[10].1.contains("Navigator finished"));
    assert!(posts[10].1.contains("#issuecomment-81"));
    server.abort();
}

#[tokio::test]
async fn navigator_lost_final_suppresses_later_blocker_before_restart() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) =
        navigator_recovery_api(&reports, None, CommentFault::LoseFinal).await;
    let start = || navigator_harness(dir.path(), api.clone(), "enough");
    let h = start();
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    reports.mark_closed(105);
    assert_eq!(
        accepted(&h.app, "issue_comment", &work_report(&posts, 79, "merged")).await,
        1
    );
    wait_for_callback_checkpoint(&h).await;
    assert!(
        posts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("Navigator finished")
    );
    assert_eq!(
        accepted(
            &h.app,
            "issue_comment",
            &work_report(&posts, 80, "blocked on merge")
        )
        .await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(posts.lock().unwrap().len(), 10);
    drop(h);
    let h = start();
    assert_idle(&h).await;
    assert_eq!(
        accepted(
            &h.app,
            "issue_comment",
            &work_report(&posts, 81, "blocked on merge")
        )
        .await,
        0
    );
    assert_eq!(posts.lock().unwrap().len(), 10);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    server.abort();
}

#[tokio::test]
async fn navigator_replayed_pending_update_recognizes_confirmed_final() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) =
        navigator_recovery_api(&reports, None, CommentFault::LoseFinal).await;
    let h = navigator_harness(dir.path(), api.clone(), "enough");
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    reports.mark_closed(105);
    let merged = work_report(&posts, 79, "merged");
    assert_eq!(accepted(&h.app, "issue_comment", &merged).await, 1);
    let mut checkpoint = serde_json::to_value(wait_for_callback_checkpoint(&h).await).unwrap();
    // Restore a pending summary against a wait whose final POST was accepted.
    checkpoint["navigator"]["phase"] = json!({"PostingSummary":"Obsolete blocker"});
    h.sessions
        .save_job(&serde_json::from_value(checkpoint).unwrap())
        .unwrap();
    drop(h);
    let h = navigator_harness(dir.path(), api, "enough");
    assert_idle(&h).await;
    assert_eq!(posts.lock().unwrap().len(), 10);
    let late = work_report(&posts, 80, "blocked on merge");
    assert_eq!(accepted(&h.app, "issue_comment", &late).await, 0);
    server.abort();
}

#[tokio::test]
async fn navigator_copied_final_marker_in_pending_summary_cannot_retire_wait() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) = navigator_recovery_api(&reports, None, CommentFault::None).await;
    let h = navigator_harness(dir.path(), api, "enough");
    assert_eq!(accepted(&h.app, "issue_comment", &nav_payload("")).await, 1);
    assert_idle(&h).await;
    let command = work_report(&posts, 79, "blocked on merge");
    let marker = {
        let posts = posts.lock().unwrap();
        let id = raw_resume_command(&posts[8].1)
            .trim_matches('`')
            .strip_prefix("resume ")
            .unwrap();
        format!("<!-- forge-bot:navigator:{id}:final -->")
    };
    let pending = dir.path().join("pending");
    std::fs::write(
        &pending,
        json!({"status":"pending","summary":format!("Blocked.\n{marker}")}).to_string(),
    )
    .unwrap();
    assert_eq!(accepted(&h.app, "issue_comment", &command).await, 1);
    assert_idle(&h).await;
    assert!(posts.lock().unwrap()[9].1.contains(&marker));
    reports.mark_closed(105);
    std::fs::remove_file(pending).unwrap();
    assert_eq!(
        accepted(&h.app, "issue_comment", &work_report(&posts, 80, "merged")).await,
        1
    );
    assert_idle(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "closed");
    assert!(posts.lock().unwrap().last().unwrap().1.ends_with(&marker));
    server.abort();
}

#[tokio::test]
async fn navigator_one_worker_waits_across_rounds_and_recovers_lost_work_writes() {
    let dir = tempfile::tempdir().unwrap();
    let reports = NavigatorIssues::default();
    let (api, posts, server) =
        navigator_recovery_api(&reports, Some((109, true)), CommentFault::LoseFinal).await;
    let start = || navigator_harness(dir.path(), api.clone(), "enough");
    let h = start();
    assert_eq!(
        accepted(&h.app, "issue_comment", &nav_payload("--max_round=2")).await,
        1
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !posts
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body.contains("Could not confirm Navigator handoff"))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(h);
    let h = start();
    assert_idle(&h).await;
    let report = |id, text| work_report(&posts, id, text);
    assert_eq!(
        accepted(&h.app, "issue_comment", &report(80, "blocked on merge")).await,
        1
    );
    assert_idle(&h).await;
    assert!(
        posts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains("Required merge outstanding")
    );
    drop(h);

    let h = start();
    // A verified merge is insufficient while a first-round issue is open
    // or its ownership cannot be verified.
    for (id, state, login) in [(81, "open", "nav"), (82, "closed", "other")] {
        {
            let mut issues = reports.0.lock().unwrap();
            issues.get_mut(&101).unwrap()["state"] = json!(state);
            issues.get_mut(&101).unwrap()["user"]["login"] = json!(login);
        }
        assert_eq!(
            accepted(&h.app, "issue_comment", &report(id, "merged")).await,
            1
        );
        assert_idle(&h).await;
        let issues = reports.0.lock().unwrap();
        assert_eq!(issues[&101]["state"], state);
        assert_eq!(issues[&109]["state"], "open");
        assert!(
            !posts
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body.contains("Navigator finished"))
        );
    }
    reports.0.lock().unwrap().get_mut(&101).unwrap()["user"]["login"] = json!("nav");
    assert_eq!(
        accepted(&h.app, "issue_comment", &report(83, "merged")).await,
        1
    );
    wait_for_callback_checkpoint(&h).await;
    assert_eq!(reports.0.lock().unwrap()[&109]["state"], "open");
    // Recovery observes an external close. The final POST succeeds but returns 502.
    reports.mark_closed(109);
    drop(h);
    let recovered = start();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !posts
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body.contains(":final -->"))
            || recovered.dispatcher.capacity().busy != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(recovered.sessions.pending_jobs().unwrap().len(), 1);
    drop(recovered);
    let h = start();
    assert_idle(&h).await;
    assert_eq!(
        accepted(&h.app, "issue_comment", &report(84, "merged")).await,
        0
    );
    let issues = reports.0.lock().unwrap();
    assert_eq!(issues.len(), 9);
    assert!(issues.values().all(|issue| issue["state"] == "closed"));
    let posts = posts.lock().unwrap();
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains(":handoff -->"))
            .count(),
        1
    );
    assert_eq!(
        posts
            .iter()
            .filter(|(_, body)| body.contains("Navigator finished"))
            .count(),
        1
    );
    let (number, body) = posts.last().unwrap();
    assert_eq!(*number, 1);
    assert!(body.contains("Goal verified") && !body.contains('@'));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap()
            .lines()
            .count(),
        12
    );
    server.abort();
}

#[tokio::test]
async fn navigator_resumes_only_pending_closure_after_denial_or_lost_response() {
    use axum::extract::Path;
    use forge_bot::forge_api::HttpForgeApi;
    use std::sync::Mutex;

    for interrupted in [101, 104] {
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
            assert_eq!(runs.lines().count(), 4);
            assert!(
                reports
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(&n, issue)| issue["state"] == if n == 105 { "open" } else { "closed" })
            );
            let posts = posts.lock().unwrap();
            assert_eq!(posts.len(), 10);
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
                    == if n == 105 || mode == "invalid" {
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
        assert_eq!(writes.len(), 14, "{mode}: {writes:?}");
        assert!(
            writes[13].3["body"]
                .as_str()
                .unwrap()
                .starts_with("@shylock-bot ")
        );
        assert!(writes[11].1.ends_with("/issues"));
        assert!(writes[12].1.ends_with("/issues/1/comments"));
        assert!(writes[13].1.ends_with("/issues/105/comments"));
        for (i, group) in writes[..11].chunks(3).enumerate() {
            let issues = "/api/v1/repos/shylock/forge-bot/issues";
            assert_eq!(group[0].1, issues);
            assert_eq!(group[1].1, format!("{issues}/{}/comments", 101 + i));
            if i < 3 {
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
    // Deliver a report before the forge has even acknowledged the handoff.
    let body = tokio::time::timeout(Duration::from_secs(5), handoff.recv())
        .await
        .unwrap()
        .unwrap();
    drop(handoff);
    let report = thread_comment(
        work_event(105),
        79,
        "shylock-bot",
        &format!("@nav {} done", raw_resume_command(&body)),
    );
    assert_eq!(
        accepted(&h.app, "issue_comment", &report.to_string()).await,
        1
    );
    assert_eq!(h.sessions.pending_jobs().unwrap().len(), 2);
    reports.mark_closed(105);
    release.notify_one();
    assert_idle(&h).await;
    let mut original = posts.lock().unwrap().clone();
    let (_, update, checkpoint) = original.pop().unwrap();
    assert!(update.contains("Goal verified"));
    assert_eq!(original.len(), 9);
    // A restart after the update was accepted only confirms publication.
    current.lock().unwrap().save_job(&checkpoint).unwrap();
    let recovered = navigator_harness(dir.path(), api.clone(), "enough");
    assert_idle(&recovered).await;
    assert_eq!(posts.lock().unwrap().len(), 10);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sequence"))
            .unwrap()
            .lines()
            .count(),
        5
    );
    assert!(original[6].1.contains(":1:4:child -->"));
    assert!(original[7].1.contains(":1:4:parent -->"));
    assert!(original[8].1.contains(":1:4:handoff -->"));
    for index in [6, 7, 8] {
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
            if index == 6 {
                next.store(105, Ordering::SeqCst);
                reports.0.lock().unwrap().remove(&105);
            }
            let restarted = navigator_harness(resume.path(), api.clone(), "enough");
            tokio::time::timeout(Duration::from_secs(2), wait_for_jobs(&restarted.sessions))
                .await
                .expect("recovery stalled on an unpaginated comment list");
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert!(restarted.sessions.list().is_empty());
            assert_eq!(next.load(std::sync::atomic::Ordering::SeqCst), 106);
            assert_eq!(
                accepted(&restarted.app, "issue_comment", &nav_payload("")).await,
                0
            );
            let actual = posts.lock().unwrap();
            assert_eq!(actual.len(), 9);
            for ((number, body, _), (expected, report, _)) in actual.iter().zip(&original) {
                assert_eq!((number, body), (expected, report));
            }
        }
    }
    // A checkpoint from before scope was introduced cannot authorize a handoff.
    let mut legacy = serde_json::to_value(&original[6].2).unwrap();
    legacy["navigator"]["phase"] =
        json!({"PostingParent":legacy["navigator"]["phase"]["PostingChild"]});
    legacy["navigator"]["phase"]["PostingParent"]
        .as_object_mut()
        .unwrap()
        .remove("scope")
        .unwrap();
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current
        .lock()
        .unwrap()
        .save_job(&serde_json::from_value(legacy).unwrap())
        .unwrap();
    *posts.lock().unwrap() = original[..7].to_vec();
    let recovered = navigator_harness(resume.path(), api.clone(), "enough");
    wait_for_jobs(&recovered.sessions).await;
    {
        let actual = posts.lock().unwrap();
        assert_eq!(actual.len(), 8);
        assert!(actual[7].1.contains("No handoff decision was recorded."));
        assert!(!actual[7].1.contains('@'));
    }

    // The dispatch never reached the forge. The work marker has since
    // been removed, so a replay must retain the checkpoint without posting.
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current.lock().unwrap().save_job(&original[8].2).unwrap();
    *posts.lock().unwrap() = original[..8].to_vec();
    let work_body = reports.0.lock().unwrap().get_mut(&105).unwrap()["body"].take();
    let failed = navigator_harness(resume.path(), api.clone(), "enough");
    tokio::time::timeout(Duration::from_secs(5), async {
        while posts.lock().unwrap().len() < 9 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        posts.lock().unwrap()[8]
            .1
            .contains("Could not confirm Navigator handoff")
    );
    assert_eq!(failed.sessions.pending_jobs().unwrap().len(), 1);
    reports.0.lock().unwrap().get_mut(&105).unwrap()["body"] = work_body;
    let recovered = navigator_harness(resume.path(), api.clone(), "enough");
    assert_idle(&recovered).await;
    assert_eq!(posts.lock().unwrap()[9].1, original[8].1);

    // Simulate a proxy error after acceptance. The dispatcher must leave
    // the checkpoint intact and report the uncertainty without another POST.
    let resume = tempfile::tempdir().unwrap();
    *current.lock().unwrap() = SessionStore::open(resume.path()).unwrap();
    current.lock().unwrap().save_job(&original[8].2).unwrap();
    *posts.lock().unwrap() = original[..8].to_vec();

    fail_handoff.store(true, Ordering::SeqCst);
    let failed = navigator_harness(resume.path(), api.clone(), "enough");
    tokio::time::timeout(Duration::from_secs(3), async {
        while posts.lock().unwrap().len() < 10 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        posts.lock().unwrap()[9]
            .1
            .contains("Could not confirm Navigator handoff")
    );
    assert_eq!(failed.sessions.pending_jobs().unwrap().len(), 1);
    assert_eq!(reports.0.lock().unwrap()[&105]["state"], "open");
    let restarted = navigator_harness(resume.path(), api, "enough");
    wait_for_jobs(&restarted.sessions).await;
    assert_eq!(posts.lock().unwrap().len(), 10);
    assert_eq!(reports.0.lock().unwrap()[&104]["state"], "closed");
    assert_eq!(next.load(Ordering::SeqCst), 106);
    server.abort();
}

fn pi_ascension_harness(dir: &std::path::Path, levels: &str) -> Harness {
    harness_with(dir, |config| {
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
    })
}

async fn pi_prompt(h: &Harness, dir: &std::path::Path, id: usize, options: &str, expected: &str) {
    let mut event: Value = serde_json::from_str(PAYLOAD).unwrap();
    event["comment"]["id"] = json!(id);
    event["comment"]["body"] = json!(format!("@shylock-bot {options} run"));
    assert_eq!(
        accepted(&h.app, "issue_comment", &event.to_string()).await,
        1
    );
    wait_for_jobs(&h.sessions).await;
    let session = h
        .sessions
        .get("user:default:forgejo:shylock/forge-bot:issue:1")
        .unwrap();
    let run = session.runs.last().unwrap();
    assert_eq!(run.success, Some(true), "{:?}", run.summary);
    let trace = std::fs::read_to_string(dir.join("thinking")).unwrap();
    let session_id = trace.split_whitespace().next().unwrap();
    assert_eq!(trace.lines().count(), id);
    assert_eq!(
        trace.lines().last().unwrap(),
        format!("{session_id} {expected}")
    );
    assert_eq!(run.effort.as_deref(), Some(expected));
    assert_eq!(run.model.as_deref(), Some("test/fake-pi"));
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
