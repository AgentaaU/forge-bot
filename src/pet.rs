//! Outbound alerts for the desktop pet at <https://forgejo.shylockhg.me/shylock/pet>.
//!
//! The pet exposes a small loopback HTTP API with `POST /v1/alerts`. forge-bot
//! uses it as an additional, best-effort notification transport: a human
//! request and a finished or failed agent run both become a speech bubble on
//! the desktop. Each alert links back to the forge comment that triggered it,
//! so clicking the bubble opens the source AT. The existing `/notifications` log
//! and Web Push delivery remain authoritative; a pet that is stopped or
//! unreachable must never block a job or a human notification.
//!
//! Configuration lives in [`crate::config::PetConfig`]. Delivery is queued and
//! performed in the background, with redirects disabled and a bounded timeout,
//! so the webhook path never waits for the pet.

use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::agent::AgentOutcome;
use crate::config::Config;
use crate::forge::ForgeMessage;
use crate::notify::Notification;

/// The pet truncates titles to 80 characters and bodies to 1000, and accepts
/// links only up to 2048 characters.
const MAX_TITLE: usize = 80;
const MAX_BODY: usize = 1_000;
const MAX_URL: usize = 2_048;

/// Bound the background queue; a flood of runs must not grow memory forever.
const QUEUE_CAPACITY: usize = 64;

/// Visual urgency understood by the pet alert API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PetSeverity {
    Info,
    Success,
    Warning,
    Error,
}

/// One alert posted to the pet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PetAlert {
    pub title: String,
    pub body: String,
    pub severity: PetSeverity,
    pub source: String,
    /// Source forge comment, opened when the alert bubble is clicked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub ttl_seconds: u64,
}

impl PetAlert {
    fn human(notification: &Notification, ttl_seconds: u64) -> Self {
        let title = truncate(&format!("{} needs you", notification.recipient), MAX_TITLE);
        let body = truncate(
            &format!("{}\n\n{}", notification.repository, notification.message),
            MAX_BODY,
        );
        Self {
            title,
            body,
            severity: PetSeverity::Warning,
            source: "forge-bot".into(),
            url: alert_url(&notification.location),
            ttl_seconds,
        }
    }

    fn run(message: &ForgeMessage, agent: &str, outcome: &AgentOutcome, ttl_seconds: u64) -> Self {
        let (title, severity) = if outcome.success {
            (
                format!("Finished: {}", message.repository),
                PetSeverity::Success,
            )
        } else {
            (
                format!("Failed: {}", message.repository),
                PetSeverity::Error,
            )
        };
        let status = if outcome.success {
            "finished"
        } else {
            "failed"
        };
        let summary = outcome.summary.trim();
        let mut body = format!("Agent {agent} {status} in {:?}.", outcome.duration);
        if !summary.is_empty() {
            body.push_str("\n\n");
            body.push_str(summary);
        }
        Self {
            title: truncate(&title, MAX_TITLE),
            body: truncate(&body, MAX_BODY),
            severity,
            source: "forge-bot".into(),
            url: alert_url(message.location.as_str()),
            ttl_seconds,
        }
    }
}

/// A configured, best-effort pet alert client with its background worker.
pub struct PetService {
    endpoint: String,
    forgejo_bases: Option<(String, String)>,
    token: Option<String>,
    ttl_seconds: u64,
    notify_runs: bool,
    notify_humans: bool,
    client: reqwest::Client,
    sender: mpsc::Sender<PetAlert>,
}

impl PetService {
    /// Build the service when `[pet] url` is configured.
    ///
    /// An unset URL disables the integration without requiring an async
    /// runtime, which keeps existing configurations and unit tests unchanged.
    pub fn new(config: &Config) -> Result<Option<Arc<Self>>> {
        let options = &config.pet;
        let url = options.url.trim();
        if url.is_empty() {
            return Ok(None);
        }
        let endpoint = alert_endpoint(url)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(options.timeout_secs.max(1)))
            .build()?;
        let (sender, mut receiver) = mpsc::channel::<PetAlert>(QUEUE_CAPACITY);
        let service = Arc::new(Self {
            endpoint,
            forgejo_bases: config.forges.forgejo.as_ref().and_then(|forge| {
                // Match the URL serialization used by alert_url, including default ports.
                let api = url::Url::parse(&forge.base_url).ok()?;
                Some((api.into(), forge.web_url.clone()?))
            }),
            token: options
                .token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_owned),
            ttl_seconds: options.ttl_seconds.max(1),
            notify_runs: options.notify_runs,
            notify_humans: options.notify_humans,
            client,
            sender,
        });
        let worker: Weak<Self> = Arc::downgrade(&service);
        tokio::runtime::Handle::try_current()
            .context("pet alerts require an async runtime")?
            .spawn(async move {
                while let Some(alert) = receiver.recv().await {
                    let Some(service) = worker.upgrade() else {
                        break;
                    };
                    service.deliver(alert).await;
                }
            });
        Ok(Some(service))
    }

    /// Queue an alert for a configured human an agent mentioned.
    pub fn enqueue_human(&self, notification: &Notification) {
        if self.notify_humans {
            self.enqueue(PetAlert::human(notification, self.ttl_seconds));
        }
    }

    /// Queue an alert for a finished or failed agent run.
    pub fn enqueue_run(&self, message: &ForgeMessage, agent: &str, outcome: &AgentOutcome) {
        if self.notify_runs {
            self.enqueue(PetAlert::run(message, agent, outcome, self.ttl_seconds));
        }
    }

    fn enqueue(&self, mut alert: PetAlert) {
        // The browser may be on a different host from the bot's API endpoint.
        if let (Some((api, web)), Some(location)) = (&self.forgejo_bases, &alert.url) {
            alert.url = alert_url(&crate::session::status::public_location(location, api, web));
        }
        if self.sender.try_send(alert).is_err() {
            tracing::warn!("pet alert queue full or closed; dropping alert");
        }
    }

    async fn deliver(&self, alert: PetAlert) {
        let mut request = self.client.post(&self.endpoint).json(&alert);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                tracing::debug!(status = %response.status(), "pet alert delivered");
            }
            Ok(response) => {
                // Do not log the configured token or the full alert body.
                tracing::warn!(status = %response.status(), "pet alert rejected");
            }
            Err(error) => {
                tracing::warn!(%error, "pet alert delivery failed");
            }
        }
    }
}

/// Validate the configured URL and resolve the exact alert endpoint.
///
/// The base URL may be either the pet service root (`http://127.0.0.1:47831`)
/// or the full `.../v1/alerts` endpoint. Only HTTP(S) URLs without embedded
/// credentials or fragments are accepted; redirects are disabled separately.
pub fn alert_endpoint(value: &str) -> Result<String> {
    let url = url::Url::parse(value).context("invalid pet.url")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "pet.url must use http or https"
    );
    anyhow::ensure!(url.host_str().is_some(), "pet.url must include a host");
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "pet.url must not contain credentials"
    );
    anyhow::ensure!(
        url.fragment().is_none(),
        "pet.url must not contain a fragment"
    );
    anyhow::ensure!(
        url.query().is_none(),
        "pet.url must not contain a query string"
    );
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/v1/alerts") {
        path.to_owned()
    } else {
        format!("{path}/v1/alerts")
    };
    let mut url = url;
    url.set_path(&path);
    Ok(url.to_string())
}

/// Return a forge comment URL the pet can open, if it is a safe HTTP(S) link.
///
/// The source location is normally a valid HTTP(S) URL, but the notifier also
/// accepts arbitrary strings and old entries may predate that guarantee. Omit
/// unusable links instead of letting the pet reject the whole alert.
fn alert_url(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_URL || value.chars().any(char::is_whitespace)
    {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    (url.as_str().len() <= MAX_URL).then(|| url.into())
}

/// Truncate on a character boundary, matching the pet's own display limits.
fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(limit.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PetConfig;
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use chrono::Utc;
    use serde_json::Value;
    use std::sync::Mutex;

    fn config(url: &str) -> Config {
        Config {
            pet: PetConfig {
                url: url.into(),
                // Run alerts are opt-in, so enable them for the delivery test.
                notify_runs: true,
                ..PetConfig::default()
            },
            ..Config::default()
        }
    }

    fn notification() -> Notification {
        Notification {
            id: 7,
            generation: "generation".into(),
            recipient: "alice".into(),
            author: "bot".into(),
            repository: "owner/repo".into(),
            location: "https://forge.example/owner/repo/issues/3".into(),
            message: "I need a deployment token.".into(),
            created_at: Utc::now(),
        }
    }

    fn message() -> ForgeMessage {
        ForgeMessage {
            forge: crate::location::ForgeKind::Forgejo,
            location: url::Url::parse("https://forge.example/owner/repo/issues/3").unwrap(),
            body: "@agent fix it".into(),
            author: "alice".into(),
            repository: "owner/repo".into(),
            comment_id: Some(1),
            review_id: None,
            number: Some(3),
            is_pull_request: false,
            linked_issue: None,
            event: "issue_comment".into(),
            title: None,
            reply_target: Default::default(),
        }
    }

    #[test]
    fn validates_urls_and_accepts_both_service_and_alert_paths() {
        assert_eq!(
            alert_endpoint("http://127.0.0.1:47831").unwrap(),
            "http://127.0.0.1:47831/v1/alerts"
        );
        assert_eq!(
            alert_endpoint("https://pet.example/v1/alerts/").unwrap(),
            "https://pet.example/v1/alerts"
        );
        for invalid in [
            "ftp://127.0.0.1:47831",
            "http://user:pass@127.0.0.1:47831",
            "http://127.0.0.1:47831/#fragment",
            "http://127.0.0.1:47831/?token=secret",
            "not a url",
        ] {
            assert!(alert_endpoint(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn maps_human_and_run_events_to_bounded_alerts() {
        let human = PetAlert::human(&notification(), 30);
        assert_eq!(human.title, "alice needs you");
        assert_eq!(human.severity, PetSeverity::Warning);
        assert_eq!(human.source, "forge-bot");
        assert_eq!(
            human.url.as_deref(),
            Some("https://forge.example/owner/repo/issues/3")
        );
        assert!(human.body.contains("owner/repo"));
        assert!(!human.body.contains("https://forge.example"));
        assert!(human.body.contains("deployment token"));

        let success = AgentOutcome::success("all checks passed", Duration::from_secs(4));
        let alert = PetAlert::run(&message(), "codex", &success, 30);
        assert_eq!(alert.title, "Finished: owner/repo");
        assert_eq!(alert.severity, PetSeverity::Success);
        assert_eq!(
            alert.url.as_deref(),
            Some("https://forge.example/owner/repo/issues/3")
        );
        assert!(alert.body.contains("codex"));
        assert!(alert.body.contains("all checks passed"));

        let failure = AgentOutcome::failure("build broke", Duration::from_secs(2));
        let alert = PetAlert::run(&message(), "codex", &failure, 30);
        assert_eq!(alert.title, "Failed: owner/repo");
        assert_eq!(alert.severity, PetSeverity::Error);
        assert_eq!(
            alert.url.as_deref(),
            Some("https://forge.example/owner/repo/issues/3")
        );
        assert!(alert.body.contains("build broke"));

        assert_eq!(
            truncate(&"x".repeat(MAX_TITLE + 10), MAX_TITLE)
                .chars()
                .count(),
            MAX_TITLE
        );
        assert_eq!(
            truncate(&"y".repeat(MAX_BODY + 10), MAX_BODY)
                .chars()
                .count(),
            MAX_BODY
        );
        assert!(truncate(&"x".repeat(MAX_TITLE + 10), MAX_TITLE).ends_with('…'));
        assert!(truncate(&"y".repeat(MAX_BODY + 10), MAX_BODY).ends_with('…'));
    }

    #[test]
    fn includes_only_safe_http_source_urls() {
        assert_eq!(
            alert_url("  https://forge.example/o/r/issues/3#issuecomment-9  ").as_deref(),
            Some("https://forge.example/o/r/issues/3#issuecomment-9")
        );
        assert_eq!(
            alert_url("http://127.0.0.1:3000/o/r/pulls/2").as_deref(),
            Some("http://127.0.0.1:3000/o/r/pulls/2")
        );
        for invalid in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "example.com/o/r/issues/3",
            "https://example.com/has space",
        ] {
            assert_eq!(alert_url(invalid), None, "{invalid}");
        }
        let prefix = "https://forge.example/";
        let max = format!("{prefix}{}", "x".repeat(MAX_URL - prefix.len()));
        assert_eq!(alert_url(&max).as_deref(), Some(max.as_str()));
        let long = format!("{max}x");
        assert_eq!(alert_url(&long), None);
        // Percent encoding can push a short input past the delivery limit.
        let encoded = format!("{prefix}{}", "é".repeat(MAX_URL / 4));
        assert_eq!(alert_url(&encoded), None);
    }

    struct Received {
        auth: Option<String>,
        body: Value,
    }

    async fn capture(
        State(received): State<Arc<Mutex<Option<Received>>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> StatusCode {
        let auth = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        *received.lock().unwrap() = Some(Received { auth, body });
        StatusCode::CREATED
    }

    #[tokio::test]
    async fn delivers_human_and_run_alerts_with_the_api_token() {
        check_alert_delivery("http://localhost:3000").await;
    }

    #[tokio::test]
    async fn delivers_public_human_and_run_links_with_explicit_default_port() {
        check_alert_delivery("http://localhost:80").await;
    }

    async fn check_alert_delivery(api_base: &str) {
        let state: Arc<Mutex<Option<Received>>> = Arc::new(Mutex::new(None));
        let app = Router::new()
            .route("/v1/alerts", post(capture))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = config(&format!("http://{address}"));
        config.pet.token = Some("pet-token".into());
        config.forges.forgejo = Some(crate::config::ForgejoConfig {
            base_url: api_base.into(),
            web_url: Some("https://forge.example/".into()),
            ..Default::default()
        });
        let internal = format!("{api_base}/owner/repo/issues/3?a=1&b=2#issuecomment-42");
        let public = "https://forge.example/owner/repo/issues/3?a=1&b=2#issuecomment-42";
        let service = PetService::new(&config).unwrap().unwrap();
        service.enqueue_human(&Notification {
            location: internal.clone(),
            ..notification()
        });

        let received = loop {
            if let Some(received) = state.lock().unwrap().take() {
                break received;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(received.auth.as_deref(), Some("Bearer pet-token"));
        assert_eq!(received.body["title"], "alice needs you");
        assert_eq!(received.body["severity"], "warning");
        assert_eq!(received.body["source"], "forge-bot");
        assert_eq!(received.body["url"], public);
        assert!(!received.body["body"].as_str().unwrap().contains("http"));
        assert_eq!(received.body["ttl_seconds"], 30);

        service.enqueue_run(
            &ForgeMessage {
                location: internal.parse().unwrap(),
                ..message()
            },
            "codex",
            &AgentOutcome::success("done", Duration::from_secs(1)),
        );
        let received = loop {
            if let Some(received) = state.lock().unwrap().take() {
                break received;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(received.body["title"], "Finished: owner/repo");
        assert_eq!(received.body["severity"], "success");
        assert_eq!(received.body["url"], public);
        assert!(!received.body["body"].as_str().unwrap().contains("http"));

        let mut without_url = PetAlert::run(
            &message(),
            "codex",
            &AgentOutcome::success("done", Duration::from_secs(1)),
            30,
        );
        without_url.url = None;
        let value = serde_json::to_value(&without_url).unwrap();
        assert!(value.get("url").is_none());

        server.abort();
    }

    #[tokio::test]
    async fn filters_events_and_stays_disabled_without_a_url() {
        assert!(PetService::new(&Config::default()).unwrap().is_none());

        let mut config = Config::default();
        config.pet.url = "http://127.0.0.1:47831".into();
        config.pet.notify_humans = false;
        config.pet.notify_runs = false;
        let service = PetService::new(&config).unwrap().unwrap();
        // Both enqueue paths are disabled, so no worker request is attempted.
        service.enqueue_human(&notification());
        service.enqueue_run(
            &message(),
            "codex",
            &AgentOutcome::failure("boom", Duration::from_secs(1)),
        );
    }

    #[test]
    fn default_config_alerts_only_when_an_agent_calls_a_human() {
        let pet = PetConfig::default();
        assert!(pet.url.is_empty());
        assert!(pet.notify_humans);
        assert!(!pet.notify_runs);
    }
}
