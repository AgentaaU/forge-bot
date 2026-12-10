//! Posting comments back to a forge.
//!
//! The gateway uses this for acknowledgements and result summaries. Agents may
//! also post comments themselves using the credentials exported into their
//! environment.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde_json::Value;
use url::Url;

use crate::config::Config;
use crate::error::{BotError, Result};
use crate::forge::{ForgeMessage, ReplyTarget, ReviewCommentTarget};
use crate::location::{ForgeKind, ForgeLocation};

/// Minimal forge API used by the gateway.
#[async_trait]
pub trait ForgeApi: Send + Sync {
    /// Whether a repository is visible on a configured forge. Fail closed when
    /// validation is unavailable rather than persisting an unchecked scope.
    async fn repository_exists(&self, _repository: &str) -> Result<bool> {
        Err(BotError::ForgeApi(
            "repository validation is unavailable".into(),
        ))
    }

    /// Read the PR author's login when supported by the forge.
    async fn pull_request_author(&self, _message: &ForgeMessage) -> Result<Option<String>> {
        Ok(None)
    }

    /// Post `body` as a comment on the issue / pull request at `location`.
    async fn post_comment(&self, location: &Url, body: &str) -> Result<()>;

    /// Post `body` as a reply to the comment that triggered `message`.
    ///
    /// The default keeps every reply in the issue / pull-request
    /// conversation. Forges that can thread an inline review comment override
    /// this so the answer stays attached to the code line it discusses.
    async fn reply(&self, message: &ForgeMessage, body: &str) -> Result<()> {
        self.post_comment(&message.location, body).await
    }

    /// Post `body` as a reply and return the new comment's id when the forge
    /// supports editing it later.
    ///
    /// The default does nothing and returns `None`: a caller that cannot track
    /// the comment buffers its notices and posts them together instead.
    async fn reply_tracked(&self, message: &ForgeMessage, body: &str) -> Result<Option<String>> {
        let _ = (message, body);
        Ok(None)
    }

    /// Replace the body of the comment `comment_id` previously returned by
    /// [`Self::reply_tracked`]. The default posts `body` as a new reply so a
    /// forge without edit support still delivers the update.
    async fn update_reply(
        &self,
        message: &ForgeMessage,
        comment_id: &str,
        body: &str,
    ) -> Result<()> {
        let _ = comment_id;
        self.reply(message, body).await
    }
}

/// The Forgejo token store maintained by the `fj` CLI for one Linux account.
///
/// Agents use `fj` to rotate their credentials, so a long-running gateway must
/// be able to pick up the new token even though it read its configuration at
/// startup. The store contains no privilege the addressed user does not already
/// have: it is the same account's Forgejo token.
#[derive(Debug, Clone)]
pub struct ForgejoTokenFile {
    pub(crate) path: PathBuf,
    hosts: Vec<String>,
    /// A loopback API URL commonly differs from the public host stored by
    /// `fj`; only in that case is an otherwise-unmatched single host accepted.
    allow_single_host: bool,
}

impl ForgejoTokenFile {
    /// Locate the `fj` key store in `home` and remember which host names may
    /// identify this instance. API traffic often uses a loopback base URL while
    /// `fj` stores the public host, so all configured names are accepted.
    pub fn for_home(home: &Path, base_url: &str, web_url: Option<&str>) -> Self {
        let mut hosts = Vec::new();
        let mut allow_single_host = false;
        for url in std::iter::once(base_url).chain(web_url) {
            let Ok(url) = Url::parse(url) else {
                continue;
            };
            if let Some(host) = url.host_str() {
                hosts.push(host.to_owned());
                if let Some(port) = url.port() {
                    hosts.push(format!("{host}:{port}"));
                }
                allow_single_host |= host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback());
            }
        }
        Self {
            path: home.join(".local/share/forgejo-cli/keys.json"),
            hosts,
            allow_single_host,
        }
    }

    /// Read the token for the matching host, or the only configured host when
    /// the API URL does not name it.
    pub(crate) fn load(&self) -> Option<String> {
        let raw = std::fs::read(&self.path).ok()?;
        let store: Value = serde_json::from_slice(&raw).ok()?;
        let hosts = store.get("hosts")?.as_object()?;
        let token = |entry: &Value| {
            entry
                .get("token")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
        };
        for host in &self.hosts {
            if let Some(token) = hosts.get(host).and_then(token) {
                return Some(token);
            }
        }
        (self.allow_single_host && hosts.len() == 1)
            .then(|| hosts.values().next().and_then(token))
            .flatten()
    }
}

/// A [`ForgeApi`] that posts over HTTP to the supported forges.
pub struct HttpForgeApi {
    client: reqwest::Client,
    config: Config,
    /// Effective Forgejo/Gitea token for this client. It is set from the
    /// addressed user's own token, so one user never replies with another's
    /// credential. A successful authentication failure can refresh it from the
    /// account's `fj` store when one is configured.
    forgejo_token: Mutex<Option<String>>,
    forgejo_token_file: Option<ForgejoTokenFile>,
}

impl HttpForgeApi {
    pub fn new(config: Config) -> Result<Self> {
        let token = config.forges.forgejo.as_ref().and_then(|c| c.token.clone());
        Self::with_forgejo_token(config, token)
    }

    /// Build a client that uses `token` for Forgejo/Gitea requests instead of
    /// the global token.
    pub fn with_forgejo_token(config: Config, token: Option<String>) -> Result<Self> {
        Self::with_forgejo_credentials(config, token, None)
    }

    /// Build a client that can refresh a rejected token from the addressed
    /// user's `fj` key store.
    pub fn with_forgejo_credentials(
        config: Config,
        token: Option<String>,
        token_file: Option<ForgejoTokenFile>,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("forge-bot/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            config,
            forgejo_token: Mutex::new(token),
            forgejo_token_file: token_file,
        })
    }

    fn forgejo_token(&self) -> Option<String> {
        self.forgejo_token
            .lock()
            .expect("forgejo token mutex poisoned")
            .clone()
    }

    /// Reload a rejected token from the account's CLI store. Returns the new
    /// token only when it differs from the one already in use, so a broken
    /// credential cannot cause an endless retry loop.
    fn refresh_forgejo_token(&self) -> Option<String> {
        let token_file = self.forgejo_token_file.as_ref()?;
        let token = token_file.load()?;
        let mut current = self
            .forgejo_token
            .lock()
            .expect("forgejo token mutex poisoned");
        if current.as_deref() == Some(token.as_str()) {
            return None;
        }
        tracing::warn!(
            path = %token_file.path.display(),
            "refreshed Forgejo token after an authentication failure"
        );
        *current = Some(token.clone());
        Some(token)
    }

    /// Send a Forgejo request with the current token, retrying once with the
    /// account's rotated `fj` token when the forge rejects the old one.
    async fn send_forgejo(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, String)> {
        let build = |token: Option<String>| {
            let mut request = self.client.request(method.clone(), url);
            if let Some(body) = &body {
                request = request.json(body);
            }
            if let Some(token) = token {
                request = request.header("Authorization", format!("token {token}"));
            }
            request
        };
        let mut response = build(self.forgejo_token()).send().await?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) && let Some(token) = self.refresh_forgejo_token()
        {
            response = build(Some(token)).send().await?;
        }
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Ok((status, text))
    }

    /// Replace the body of a Forgejo issue comment.
    async fn update_forgejo(
        &self,
        loc: &ForgeLocation,
        comment_id: &str,
        body: &str,
    ) -> Result<()> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/{}/issues/comments/{}",
            cfg.base_url.trim_end_matches('/'),
            loc.owner,
            loc.repo,
            comment_id
        );
        let (status, text) = self
            .send_forgejo(
                Method::PATCH,
                &url,
                Some(serde_json::json!({ "body": body })),
            )
            .await?;
        if !status.is_success() {
            return Err(forge_error(status, &text));
        }
        Ok(())
    }

    /// Post `body` as a Forgejo issue comment and return its id.
    async fn tracked_forgejo(&self, loc: &ForgeLocation, body: &str) -> Result<Option<String>> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let number = loc
            .number
            .ok_or_else(|| BotError::ForgeApi("location has no issue number".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/{}/issues/{}/comments",
            cfg.base_url.trim_end_matches('/'),
            loc.owner,
            loc.repo,
            number
        );
        let (status, text) = self
            .send_forgejo(
                Method::POST,
                &url,
                Some(serde_json::json!({ "body": body })),
            )
            .await?;
        if !status.is_success() {
            return Err(forge_error(status, &text));
        }
        Ok(serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|comment| comment.get("id").and_then(serde_json::Value::as_i64))
            .map(|id| id.to_string()))
    }

    /// Post `body` as a Forgejo issue comment.
    async fn post_forgejo(&self, loc: &ForgeLocation, body: &str) -> Result<()> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let number = loc
            .number
            .ok_or_else(|| BotError::ForgeApi("location has no issue number".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/{}/issues/{}/comments",
            cfg.base_url.trim_end_matches('/'),
            loc.owner,
            loc.repo,
            number
        );
        let (status, text) = self
            .send_forgejo(
                Method::POST,
                &url,
                Some(serde_json::json!({ "body": body })),
            )
            .await?;
        if !status.is_success() {
            return Err(forge_error(status, &text));
        }
        Ok(())
    }

    /// Post a reply inside the inline review thread `target` identifies.
    ///
    /// Forgejo groups review comments by review, file path and line, so the
    /// reply is created through the review comment endpoint with the same
    /// coordinates as the original mention.
    async fn post_forgejo_review(
        &self,
        loc: &ForgeLocation,
        target: &ReviewCommentTarget,
        body: &str,
    ) -> Result<()> {
        self.tracked_forgejo_review(loc, target, body)
            .await
            .map(|_| ())
    }

    /// Post a reply inside the inline review thread `target` identifies and
    /// return the new comment id.
    ///
    /// The review-comment route has no edit method, but Forgejo edits a review
    /// comment through the generic issue-comment endpoint, so the id is enough
    /// to update this reply in place later.
    async fn tracked_forgejo_review(
        &self,
        loc: &ForgeLocation,
        target: &ReviewCommentTarget,
        body: &str,
    ) -> Result<Option<String>> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let number = loc
            .number
            .ok_or_else(|| BotError::ForgeApi("location has no issue number".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/{}/pulls/{}/reviews/{}/comments",
            cfg.base_url.trim_end_matches('/'),
            loc.owner,
            loc.repo,
            number,
            target.review_id
        );
        let (new_position, old_position) = if target.line < 0 {
            (0, -target.line)
        } else {
            (target.line, 0)
        };
        let (status, text) = self
            .send_forgejo(
                Method::POST,
                &url,
                Some(serde_json::json!({
                    "body": body,
                    "path": target.path,
                    "new_position": new_position,
                    "old_position": old_position,
                    "extra_lines_count": target.extra_lines_count,
                })),
            )
            .await?;
        if !status.is_success() {
            return Err(forge_error(status, &text));
        }
        Ok(serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|comment| comment.get("id").and_then(serde_json::Value::as_i64))
            .map(|id| id.to_string()))
    }

    async fn post_github(&self, loc: &ForgeLocation, body: &str) -> Result<()> {
        let cfg = self.config.forges.github.as_ref();
        let base = cfg
            .map(|c| c.base_url.trim_end_matches('/').to_owned())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "https://api.github.com".to_owned());
        let number = loc
            .number
            .ok_or_else(|| BotError::ForgeApi("location has no issue number".into()))?;
        let url = format!(
            "{}/repos/{}/{}/issues/{}/comments",
            base, loc.owner, loc.repo, number
        );
        let mut req = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": body }));
        if let Some(token) = cfg.and_then(|c| c.token.as_ref()) {
            req = req
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/vnd.github+json");
        }
        send(req).await
    }

    async fn post_at(&self, loc: &ForgeLocation, body: &str) -> Result<()> {
        match loc.forge {
            ForgeKind::Forgejo | ForgeKind::Gitea => self.post_forgejo(loc, body).await,
            ForgeKind::GitHub => self.post_github(loc, body).await,
            ForgeKind::GitLab => {
                self.post_gitlab(
                    &loc.repository(),
                    loc.number,
                    loc.kind == crate::location::LocationKind::PullRequest,
                    body,
                )
                .await
            }
            ForgeKind::Unknown => Err(BotError::UnsupportedForge(loc.forge.to_string())),
        }
    }

    async fn post_gitlab(
        &self,
        repository: &str,
        number: Option<u64>,
        is_merge_request: bool,
        body: &str,
    ) -> Result<()> {
        let cfg = self
            .config
            .forges
            .gitlab
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("gitlab is not configured".into()))?;
        let base = if cfg.base_url.is_empty() {
            "https://gitlab.com".to_owned()
        } else {
            cfg.base_url.trim_end_matches('/').to_owned()
        };
        let number =
            number.ok_or_else(|| BotError::ForgeApi("location has no issue number".into()))?;
        let project = urlencoding(repository);
        let resource = if is_merge_request {
            "merge_requests"
        } else {
            "issues"
        };
        let url = format!("{base}/api/v4/projects/{project}/{resource}/{number}/notes");
        let mut req = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": body }));
        if let Some(token) = &cfg.token {
            req = req.header("PRIVATE-TOKEN", token);
        }
        send(req).await
    }
}

#[async_trait]
impl ForgeApi for HttpForgeApi {
    async fn repository_exists(&self, repository: &str) -> Result<bool> {
        let mut requests = Vec::new();
        if let Some(cfg) = &self.config.forges.forgejo {
            let mut request = self.client.get(format!(
                "{}/api/v1/repos/{repository}",
                cfg.base_url.trim_end_matches('/')
            ));
            if let Some(token) = self.forgejo_token() {
                request = request.header("Authorization", format!("token {token}"));
            }
            requests.push(request);
        }
        if let Some(cfg) = &self.config.forges.github {
            let base = if cfg.base_url.is_empty() {
                "https://api.github.com"
            } else {
                cfg.base_url.trim_end_matches('/')
            };
            let mut request = self.client.get(format!("{base}/repos/{repository}"));
            if let Some(token) = &cfg.token {
                request = request.bearer_auth(token);
            }
            requests.push(request);
        }
        if let Some(cfg) = &self.config.forges.gitlab {
            let base = if cfg.base_url.is_empty() {
                "https://gitlab.com"
            } else {
                cfg.base_url.trim_end_matches('/')
            };
            let mut request = self.client.get(format!(
                "{base}/api/v4/projects/{}",
                urlencoding(repository)
            ));
            if let Some(token) = &cfg.token {
                request = request.header("PRIVATE-TOKEN", token);
            }
            requests.push(request);
        }
        if requests.is_empty() {
            return Err(BotError::ForgeApi("no forge is configured".into()));
        }
        let mut failure = None;
        for request in requests {
            match request.send().await {
                Ok(response) if response.status().is_success() => return Ok(true),
                Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {}
                Ok(response) => {
                    failure = Some(forge_error(response.status(), "repository lookup failed"))
                }
                Err(error) => failure = Some(error.into()),
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(false),
        }
    }

    async fn pull_request_author(&self, message: &ForgeMessage) -> Result<Option<String>> {
        if !message.is_pull_request
            || !matches!(message.forge, ForgeKind::Forgejo | ForgeKind::Gitea)
        {
            return Ok(None);
        }
        let Some(number) = message.number else {
            return Ok(None);
        };
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/pulls/{number}",
            cfg.base_url.trim_end_matches('/'),
            message.repository
        );
        let (status, text) = self.send_forgejo(Method::GET, &url, None).await?;
        if !status.is_success() {
            return Err(forge_error(status, &text));
        }
        let pr: serde_json::Value = serde_json::from_str(&text)?;
        Ok(pr
            .pointer("/user/login")
            .and_then(serde_json::Value::as_str)
            .filter(|login| crate::config::is_valid_user_identifier(login))
            .map(str::to_owned))
    }

    async fn post_comment(&self, location: &Url, body: &str) -> Result<()> {
        let loc = ForgeLocation::parse(location)?;
        self.post_at(&loc, body).await
    }

    async fn reply(&self, message: &ForgeMessage, body: &str) -> Result<()> {
        if message.forge == ForgeKind::GitLab {
            return self
                .post_gitlab(
                    &message.repository,
                    message.number,
                    message.is_pull_request,
                    body,
                )
                .await;
        }
        let loc = ForgeLocation::parse_for(&message.location, message.forge)?;
        if let ReplyTarget::ReviewComment(target) = &message.reply_target {
            // Without a line the review endpoint cannot anchor the comment, so
            // fall back to a normal conversation reply.
            if target.line != 0 && matches!(loc.forge, ForgeKind::Forgejo | ForgeKind::Gitea) {
                return self.post_forgejo_review(&loc, target, body).await;
            }
        }
        self.post_at(&loc, body).await
    }

    async fn reply_tracked(&self, message: &ForgeMessage, body: &str) -> Result<Option<String>> {
        let loc = ForgeLocation::parse_for(&message.location, message.forge)?;
        if let ReplyTarget::ReviewComment(target) = &message.reply_target
            && target.line != 0
            && matches!(loc.forge, ForgeKind::Forgejo | ForgeKind::Gitea)
        {
            // The review-comment route has no edit method, but Forgejo edits
            // review comments through the generic issue-comment endpoint, so
            // track the new id and update it in place later.
            return self.tracked_forgejo_review(&loc, target, body).await;
        }
        match loc.forge {
            ForgeKind::Forgejo | ForgeKind::Gitea => self.tracked_forgejo(&loc, body).await,
            _ => Ok(None),
        }
    }

    async fn update_reply(
        &self,
        message: &ForgeMessage,
        comment_id: &str,
        body: &str,
    ) -> Result<()> {
        let loc = ForgeLocation::parse_for(&message.location, message.forge)?;
        match loc.forge {
            ForgeKind::Forgejo | ForgeKind::Gitea => {
                self.update_forgejo(&loc, comment_id, body).await
            }
            _ => self.reply(message, body).await,
        }
    }
}

async fn send(request: reqwest::RequestBuilder) -> Result<()> {
    let response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let text = response.text().await.unwrap_or_default();
    Err(forge_error(status, &text))
}

/// Turn a non-success forge response into a [`BotError`].
fn forge_error(status: reqwest::StatusCode, body: &str) -> BotError {
    let detail = format!("forge returned {status}: {}", body.trim());
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        BotError::ForgePermissionDenied(detail)
    } else {
        BotError::ForgeApi(detail)
    }
}

/// A [`ForgeApi`] that drops comments, useful for tests and dry runs.
#[derive(Debug, Default, Clone)]
pub struct NoopForgeApi;

#[async_trait]
impl ForgeApi for NoopForgeApi {
    async fn repository_exists(&self, _repository: &str) -> Result<bool> {
        Ok(true)
    }

    async fn post_comment(&self, location: &Url, body: &str) -> Result<()> {
        tracing::debug!(%location, %body, "noop forge api: dropping comment");
        Ok(())
    }
}

/// A [`ForgeApi`] that records every posted comment, for tests.
#[derive(Debug, Default)]
pub struct RecordingForgeApi {
    comments: std::sync::Mutex<Vec<(Url, String)>>,
}

impl RecordingForgeApi {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of the comments posted so far, oldest first.
    pub fn comments(&self) -> Vec<(Url, String)> {
        self.comments
            .lock()
            .expect("recording forge api mutex poisoned")
            .clone()
    }
}

#[async_trait]
impl ForgeApi for RecordingForgeApi {
    async fn post_comment(&self, location: &Url, body: &str) -> Result<()> {
        self.comments
            .lock()
            .expect("recording forge api mutex poisoned")
            .push((location.clone(), body.to_owned()));
        Ok(())
    }
}

/// Percent-encode a string for use inside a URL path segment.
fn urlencoding(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ForgejoConfig};
    use crate::forge::{ForgeMessage, ReplyTarget, ReviewCommentTarget};

    #[test]
    fn encodes_project_path() {
        assert_eq!(urlencoding("group/proj"), "group%2Fproj");
        assert_eq!(urlencoding("a.b-c_d"), "a.b-c_d");
    }

    fn review_message() -> ForgeMessage {
        ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: Url::parse("http://forge.local/a/b/pulls/22#issuecomment-9039").unwrap(),
            body: "@agent how long does this live?".into(),
            author: "shylock".into(),
            repository: "a/b".into(),
            comment_id: Some(9039),
            review_id: None,
            number: Some(22),
            is_pull_request: true,
            linked_issue: None,
            event: "pull_request_comment".into(),
            title: None,
            reply_target: ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 103,
                path: "src/agent/registry.rs".into(),
                line: 30,
                extra_lines_count: 0,
            }),
        }
    }

    #[tokio::test]
    async fn reads_pr_author_with_addressed_users_token() {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route(
            "/api/v1/repos/a/b/pulls/22",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "token reviewer-token");
                Json(serde_json::json!({"user": {"login": "submitter-bot"}}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: Some("global-token".into()),
            ..Default::default()
        });
        let api = HttpForgeApi::with_forgejo_token(config, Some("reviewer-token".into())).unwrap();
        assert_eq!(
            api.pull_request_author(&review_message())
                .await
                .unwrap()
                .as_deref(),
            Some("submitter-bot")
        );
        let mut issue = review_message();
        issue.is_pull_request = false;
        assert!(api.pull_request_author(&issue).await.unwrap().is_none());
        server.abort();
    }

    #[tokio::test]
    async fn replies_inline_review_comments_on_forgejo() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let read = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = socket.write_all(response.as_bytes()).await;
            request
        });

        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: Some("secret".into()),
            ..Default::default()
        });
        let api = HttpForgeApi::new(config).unwrap();
        api.reply(&review_message(), "It lives for one hour.")
            .await
            .unwrap();

        let request = server.await.unwrap();
        assert!(
            request.starts_with("POST /api/v1/repos/a/b/pulls/22/reviews/103/comments "),
            "unexpected request line: {request}"
        );
        let lower = request.to_lowercase();
        assert!(lower.contains("authorization: token secret"));
        assert!(request.contains("\"path\":\"src/agent/registry.rs\""));
        assert!(request.contains("\"new_position\":30"));
        assert!(request.contains("\"old_position\":0"));
        assert!(request.contains("It lives for one hour."));
    }

    #[tokio::test]
    async fn old_side_review_replies_use_the_old_position() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let read = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = socket.write_all(response.as_bytes()).await;
            request
        });

        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: None,
            ..Default::default()
        });
        let api = HttpForgeApi::new(config).unwrap();
        let mut message = review_message();
        message.location = Url::parse("http://forge.local/a/b/pulls/22#issuecomment-8992").unwrap();
        message.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
            review_id: 103,
            path: "src/agent/registry.rs".into(),
            line: -12,
            extra_lines_count: 0,
        });
        api.reply(&message, "reply").await.unwrap();

        let request = server.await.unwrap();
        assert!(request.contains("\"new_position\":0"));
        assert!(request.contains("\"old_position\":12"));
    }

    /// Start a one-request HTTP server that answers with `status` and returns
    /// the raw request it received.
    async fn one_shot(status: u16) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 16384];
            let read = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let payload = if status == 200 { "{}" } else { "denied" };
            let response = format!(
                "HTTP/1.1 {status} STATUS\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            request
        });
        (format!("http://{addr}"), handle)
    }

    fn config_with(
        forgejo: Option<ForgejoConfig>,
        github: Option<crate::config::GithubConfig>,
        gitlab: Option<crate::config::GitlabConfig>,
    ) -> Config {
        let mut config = Config::default();
        config.forges.forgejo = forgejo;
        config.forges.github = github;
        config.forges.gitlab = gitlab;
        config
    }

    #[tokio::test]
    async fn validates_repository_with_forge_endpoints_and_credentials() {
        for kind in ["forgejo", "github", "gitlab"] {
            for status in [200, 404, 403, 500] {
                let (base, request) = one_shot(status).await;
                let mut config = Config {
                    forges: Default::default(),
                    ..Default::default()
                };
                let path = match kind {
                    "forgejo" => {
                        config.forges.forgejo = Some(ForgejoConfig {
                            base_url: base,
                            token: Some("global".into()),
                            ..Default::default()
                        });
                        "/api/v1/repos/owner/project"
                    }
                    "github" => {
                        config.forges.github = Some(crate::config::GithubConfig {
                            base_url: base,
                            token: Some("github-token".into()),
                            ..Default::default()
                        });
                        "/repos/owner/project"
                    }
                    _ => {
                        config.forges.gitlab = Some(crate::config::GitlabConfig {
                            base_url: base,
                            token: Some("gitlab-token".into()),
                            ..Default::default()
                        });
                        "/api/v4/projects/owner%2Fproject"
                    }
                };
                let api =
                    HttpForgeApi::with_forgejo_token(config, Some("user-token".into())).unwrap();
                let result = api.repository_exists("owner/project").await;
                match status {
                    200 => assert!(result.unwrap()),
                    404 => assert!(!result.unwrap()),
                    _ => assert!(result.is_err()),
                }
                let request = request.await.unwrap();
                assert!(request.starts_with(&format!("GET {path} ")), "{request}");
                let credential = match kind {
                    "forgejo" => "authorization: token user-token",
                    "github" => "authorization: Bearer github-token",
                    _ => "private-token: gitlab-token",
                };
                assert!(request.contains(credential), "{request}");
            }
        }
    }

    #[tokio::test]
    async fn posts_issue_comments_to_forgejo() {
        let (base, server) = one_shot(200).await;
        let config = config_with(
            Some(ForgejoConfig {
                base_url: base,
                token: Some("secret".into()),
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("http://forge.local/a/b/issues/7#issuecomment-1").unwrap();
        api.post_comment(&location, "hello there").await.unwrap();

        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v1/repos/a/b/issues/7/comments "));
        assert!(
            request
                .to_lowercase()
                .contains("authorization: token secret")
        );
        assert!(request.contains("hello there"));
    }

    #[tokio::test]
    async fn posts_issue_comments_to_github() {
        let (base, server) = one_shot(200).await;
        let config = config_with(
            None,
            Some(crate::config::GithubConfig {
                base_url: base,
                token: Some("gh".into()),
                ..Default::default()
            }),
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("https://github.com/a/b/issues/7#issuecomment-1").unwrap();
        api.post_comment(&location, "hello there").await.unwrap();

        let request = server.await.unwrap();
        assert!(request.starts_with("POST /repos/a/b/issues/7/comments "));
        assert!(request.to_lowercase().contains("authorization: bearer gh"));
        assert!(request.contains("accept: application/vnd.github+json"));
    }

    #[tokio::test]
    async fn posts_issue_notes_to_gitlab() {
        let (base, server) = one_shot(200).await;
        let config = config_with(
            None,
            None,
            Some(crate::config::GitlabConfig {
                base_url: base,
                token: Some("gl".into()),
                ..Default::default()
            }),
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("https://gitlab.com/a/b/issues/7#note_1").unwrap();
        api.post_comment(&location, "hello there").await.unwrap();

        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v4/projects/a%2Fb/issues/7/notes "));
        assert!(request.to_lowercase().contains("private-token: gl"));
    }

    #[tokio::test]
    async fn posts_merge_request_notes_to_gitlab() {
        let (base, server) = one_shot(200).await;
        let config = config_with(
            None,
            None,
            Some(crate::config::GitlabConfig {
                base_url: format!("{base}/gitlab"),
                ..Default::default()
            }),
        );
        let api = HttpForgeApi::new(config).unwrap();
        let mut message = review_message();
        message.forge = ForgeKind::GitLab;
        message.repository = "a/b/c/d".into();
        message.number = Some(7);
        message.location =
            Url::parse("https://code.example/gitlab/a/b/c/d/-/merge_requests/7#note_5").unwrap();
        message.reply_target = ReplyTarget::Conversation;
        api.reply(&message, "hello").await.unwrap();

        let request = server.await.unwrap();
        assert!(
            request
                .starts_with("POST /gitlab/api/v4/projects/a%2Fb%2Fc%2Fd/merge_requests/7/notes ")
        );
    }

    #[tokio::test]
    async fn unknown_forge_cannot_post() {
        let api = HttpForgeApi::new(Config::default()).unwrap();
        let location = Url::parse("https://example.com/a/b/issues/7").unwrap();
        // `example.com` defaults to Forgejo, which is not configured here.
        let error = api.post_comment(&location, "hi").await.unwrap_err();
        assert!(error.to_string().contains("forgejo is not configured"));
    }

    #[tokio::test]
    async fn forgejo_requires_an_issue_number() {
        let api =
            HttpForgeApi::new(config_with(Some(ForgejoConfig::default()), None, None)).unwrap();
        let location = Url::parse("http://forge.local/a/b").unwrap();
        let error = api.post_comment(&location, "hi").await.unwrap_err();
        assert!(error.to_string().contains("no issue number"));
    }

    #[tokio::test]
    async fn forbidden_responses_are_permission_errors() {
        let (base, server) = one_shot(403).await;
        let config = config_with(
            Some(ForgejoConfig {
                base_url: base,
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("http://forge.local/a/b/issues/7").unwrap();
        let error = api.post_comment(&location, "hi").await.unwrap_err();
        assert!(matches!(error, BotError::ForgePermissionDenied(_)));
        assert!(server.await.unwrap().starts_with("POST "));
    }

    #[tokio::test]
    async fn server_errors_are_forge_api_errors() {
        let (base, server) = one_shot(500).await;
        let config = config_with(
            Some(ForgejoConfig {
                base_url: base,
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("http://forge.local/a/b/issues/7").unwrap();
        let error = api.post_comment(&location, "hi").await.unwrap_err();
        assert!(matches!(error, BotError::ForgeApi(_)));
        assert!(error.to_string().contains("denied"));
        assert!(server.await.unwrap().starts_with("POST "));
    }

    #[tokio::test]
    async fn unauthorized_responses_are_permission_errors() {
        let (base, server) = one_shot(401).await;
        let config = config_with(
            Some(ForgejoConfig {
                base_url: base,
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();
        let location = Url::parse("http://forge.local/a/b/issues/7").unwrap();
        let error = api.post_comment(&location, "hi").await.unwrap_err();
        assert!(matches!(error, BotError::ForgePermissionDenied(_)));
        assert!(server.await.unwrap().starts_with("POST "));
    }
    fn issue_message() -> ForgeMessage {
        ForgeMessage {
            forge: ForgeKind::Forgejo,
            location: Url::parse("http://forge.local/a/b/issues/22#issuecomment-9039").unwrap(),
            body: "@agent go".into(),
            author: "shylock".into(),
            repository: "a/b".into(),
            comment_id: Some(9039),
            review_id: None,
            number: Some(22),
            is_pull_request: false,
            linked_issue: None,
            event: "issue_comment".into(),
            title: None,
            reply_target: ReplyTarget::default(),
        }
    }

    #[tokio::test]
    async fn tracks_and_edits_forgejo_issue_comments() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response_body in ["{\"id\":42}", "{}"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            requests
        });

        let config = config_with(
            Some(ForgejoConfig {
                base_url: format!("http://{addr}"),
                token: Some("secret".into()),
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();

        let id = api.reply_tracked(&issue_message(), "On it.").await.unwrap();
        assert_eq!(id.as_deref(), Some("42"));

        api.update_reply(&issue_message(), "42", "On it. Switching.")
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert!(
            requests[0].starts_with("POST /api/v1/repos/a/b/issues/22/comments "),
            "unexpected request: {}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("PATCH /api/v1/repos/a/b/issues/comments/42 "),
            "unexpected request: {}",
            requests[1]
        );
        assert!(requests[1].contains("On it. Switching."));
    }

    #[tokio::test]
    async fn tracks_and_edits_forgejo_review_comments() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response_body in ["{\"id\":42}", "{}"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            requests
        });

        let config = config_with(
            Some(ForgejoConfig {
                base_url: format!("http://{addr}"),
                token: Some("secret".into()),
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::new(config).unwrap();

        let id = api
            .reply_tracked(&review_message(), "On it.")
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("42"));

        // The review endpoint has no edit route, but the generic issue-comment
        // endpoint updates the review comment in place.
        api.update_reply(&review_message(), "42", "On it. Switching.")
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert!(
            requests[0].starts_with("POST /api/v1/repos/a/b/pulls/22/reviews/103/comments "),
            "unexpected request: {}",
            requests[0]
        );
        assert!(
            requests[0].contains("\"path\":\"src/agent/registry.rs\""),
            "unexpected request: {}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("PATCH /api/v1/repos/a/b/issues/comments/42 "),
            "unexpected request: {}",
            requests[1]
        );
        assert!(requests[1].contains("On it. Switching."));
    }

    fn write_token_store(home: &Path, value: serde_json::Value) {
        let store = home.join(".local/share/forgejo-cli/keys.json");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(store, value.to_string()).unwrap();
    }

    #[test]
    fn token_store_uses_the_configured_or_only_host() {
        let home = tempfile::tempdir().unwrap();
        let file = ForgejoTokenFile::for_home(
            home.path(),
            "http://127.0.0.1:3000",
            Some("https://forge.example"),
        );
        assert!(file.load().is_none(), "missing store must not be an error");

        write_token_store(
            home.path(),
            serde_json::json!({
                "hosts": {
                    "127.0.0.1:3000": {"token": "loopback"},
                    "forge.example": {"token": "public"},
                }
            }),
        );
        assert_eq!(file.load().as_deref(), Some("loopback"));

        let public = ForgejoTokenFile::for_home(
            home.path(),
            "http://other.invalid",
            Some("https://forge.example"),
        );
        assert_eq!(public.load().as_deref(), Some("public"));

        let single = ForgejoTokenFile::for_home(home.path(), "http://127.0.0.1:3000", None);
        write_token_store(
            home.path(),
            serde_json::json!({"hosts": {
                "elsewhere": {"token": "one"},
                "another": {"token": "two"},
            }}),
        );
        assert_eq!(single.load(), None, "two hosts need a matching name");

        write_token_store(
            home.path(),
            serde_json::json!({"hosts": {"elsewhere": {"token": "only"}}}),
        );
        assert_eq!(single.load().as_deref(), Some("only"));

        let public = ForgejoTokenFile::for_home(home.path(), "https://unknown.invalid", None);
        assert_eq!(
            public.load(),
            None,
            "a public API URL must not borrow an unrelated host's token"
        );

        write_token_store(
            home.path(),
            serde_json::json!({"hosts": {"elsewhere": {"token": ""}}}),
        );
        assert!(single.load().is_none());

        std::fs::write(&file.path, "not json").unwrap();
        assert!(single.load().is_none());
    }

    #[test]
    fn refresh_only_replaces_a_changed_token() {
        let home = tempfile::tempdir().unwrap();
        let config = config_with(Some(ForgejoConfig::default()), None, None);
        let without_store =
            HttpForgeApi::with_forgejo_credentials(config.clone(), Some("old".into()), None)
                .unwrap();
        assert!(without_store.refresh_forgejo_token().is_none());

        let file = ForgejoTokenFile::for_home(home.path(), "http://forge.example", None);
        let api =
            HttpForgeApi::with_forgejo_credentials(config, Some("old".into()), Some(file.clone()))
                .unwrap();
        assert!(
            api.refresh_forgejo_token().is_none(),
            "a missing store is not a rotation"
        );

        write_token_store(
            home.path(),
            serde_json::json!({"hosts": {"forge.example": {"token": "old"}}}),
        );
        assert!(api.refresh_forgejo_token().is_none());

        write_token_store(
            home.path(),
            serde_json::json!({"hosts": {"forge.example": {"token": "new"}}}),
        );
        assert_eq!(api.refresh_forgejo_token().as_deref(), Some("new"));
        assert_eq!(api.forgejo_token().as_deref(), Some("new"));
        assert!(api.refresh_forgejo_token().is_none());
    }

    #[tokio::test]
    async fn retries_with_a_rotated_fj_token_after_an_auth_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for status in [401u16, 200u16] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
                let body = if status == 200 {
                    "{\"id\":42}"
                } else {
                    "stale"
                };
                let response = format!(
                    "HTTP/1.1 {status} STATUS\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            requests
        });

        let home = tempfile::tempdir().unwrap();
        let store = home.path().join(".local/share/forgejo-cli/keys.json");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(
            &store,
            serde_json::json!({
                "hosts": {
                    "forgejo.example": {
                        "type": "Application",
                        "token": "fresh-token"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let base = format!("http://{addr}");
        let config = config_with(
            Some(ForgejoConfig {
                base_url: base.clone(),
                token: Some("stale-token".into()),
                ..Default::default()
            }),
            None,
            None,
        );
        let api = HttpForgeApi::with_forgejo_credentials(
            config,
            Some("stale-token".into()),
            Some(ForgejoTokenFile::for_home(home.path(), &base, None)),
        )
        .unwrap();

        let id = api.reply_tracked(&issue_message(), "On it.").await.unwrap();
        assert_eq!(id.as_deref(), Some("42"));

        let requests = server.await.unwrap();
        assert!(
            requests[0]
                .to_lowercase()
                .contains("authorization: token stale-token"),
            "unexpected first request: {}",
            requests[0]
        );
        assert!(
            requests[1]
                .to_lowercase()
                .contains("authorization: token fresh-token"),
            "unexpected retry: {}",
            requests[1]
        );
        assert!(requests[1].contains("On it."));
    }

    #[tokio::test]
    async fn tracked_post_surfaces_permission_errors() {
        let (base, server) = one_shot(401).await;
        let api = HttpForgeApi::new(config_with(
            Some(ForgejoConfig {
                base_url: base,
                token: Some("secret".into()),
                ..Default::default()
            }),
            None,
            None,
        ))
        .unwrap();
        let err = api
            .reply_tracked(&issue_message(), "On it.")
            .await
            .unwrap_err();
        assert!(matches!(err, BotError::ForgePermissionDenied(_)));
        assert!(server.await.unwrap().starts_with("POST "));
    }
}
