//! Forgejo / Gitea webhook adapter.

use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::Value;
use url::Url;

use crate::config::ForgejoConfig;
use crate::error::{BotError, Result};
use crate::forge::{
    ForgeAdapter, ForgeMessage, ReplyTarget, ReviewCommentTarget, linked_issue_ref,
    parse_comment_payload, parse_description_payload, verify_hmac_sha256,
};
use crate::forge_api::ForgejoTokenFile;
use crate::location::ForgeKind;

/// The `X-Forgejo-Event` values that carry a submitted pull-request review.
///
/// Forgejo folds an approving, rejecting and plain review into three distinct
/// event names. All three put the review body in `review.content` and its
/// inline comments behind the review API.
const REVIEW_EVENTS: [&str; 3] = [
    "pull_request_comment",
    "pull_request_approved",
    "pull_request_rejected",
];

/// The `review.type` values that accompany [`REVIEW_EVENTS`].
const REVIEW_TYPES: [&str; 3] = [
    "pull_request_review_comment",
    "pull_request_review_approved",
    "pull_request_review_rejected",
];

/// Forgejo webhook adapter.
#[derive(Debug, Clone)]
pub struct ForgejoAdapter {
    base_url: String,
    secret: Option<Vec<u8>>,
    bot_username: Option<String>,
    /// Token snapshot from configuration. Kept public for compatibility with
    /// callers that override it while constructing the adapter.
    pub token: Option<String>,
    /// Token picked up from the account's `fj` store after an authentication
    /// failure. It takes precedence over the configured snapshot.
    refreshed_token: Arc<Mutex<Option<String>>>,
    /// The addressed account's `fj` key store. A long-running adapter can pick
    /// up a token rotated after startup instead of rejecting every delivery
    /// whose enrichment needs the review API.
    token_file: Option<ForgejoTokenFile>,
}

impl ForgejoAdapter {
    pub fn new(config: &ForgejoConfig) -> Self {
        Self::with_token_file(config, None)
    }

    /// Build an adapter that can refresh a rejected token from `token_file`.
    pub fn with_token_file(config: &ForgejoConfig, token_file: Option<ForgejoTokenFile>) -> Self {
        Self {
            base_url: config.base_url.trim_end_matches('/').to_owned(),
            secret: config
                .webhook_secret
                .as_ref()
                .map(|s| s.as_bytes().to_vec()),
            bot_username: config.bot_username.clone(),
            token: config.token.clone(),
            refreshed_token: Arc::new(Mutex::new(None)),
            token_file,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn bot_username(&self) -> Option<&str> {
        self.bot_username.as_deref()
    }

    /// Replace the token used for webhook enrichment. Build-time callers use
    /// the default user's token when it differs from the global config.
    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
        *self
            .refreshed_token
            .lock()
            .expect("forgejo token mutex poisoned") = None;
    }

    fn token(&self) -> Option<String> {
        self.refreshed_token
            .lock()
            .expect("forgejo token mutex poisoned")
            .clone()
            .or_else(|| self.token.clone())
    }

    /// Reload a rejected token from the account's CLI store. Returns the new
    /// token only when it differs from the one already in use, so a broken
    /// credential cannot cause an endless retry loop.
    fn refresh_token(&self) -> Option<String> {
        let token_file = self.token_file.as_ref()?;
        let token = token_file.load()?;
        let current = self.token();
        if current.as_deref() == Some(token.as_str()) {
            return None;
        }
        tracing::warn!(
            path = %token_file.path.display(),
            "refreshed Forgejo webhook token after an authentication failure"
        );
        *self
            .refreshed_token
            .lock()
            .expect("forgejo token mutex poisoned") = Some(token.clone());
        Some(token)
    }

    /// Send a Forgejo API request, retrying once with the account's rotated
    /// `fj` token when the forge rejects the one cached at startup.
    async fn send(&self, build: impl Fn(Option<String>) -> RequestBuilder) -> Result<Response> {
        let mut response = build(self.token()).send().await?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) && let Some(token) = self.refresh_token()
        {
            response = build(Some(token)).send().await?;
        }
        Ok(response)
    }

    async fn fetch_review_comments(
        &self,
        client: &reqwest::Client,
        reviews_url: &str,
        review_id: i64,
    ) -> Result<Vec<Value>> {
        let url = format!("{reviews_url}/{review_id}/comments");
        Ok(self
            .send(|token| {
                let mut request = client.get(&url);
                if let Some(token) = token {
                    request = request.header("Authorization", format!("token {token}"));
                }
                request
            })
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}

#[async_trait::async_trait]
impl ForgeAdapter for ForgejoAdapter {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Forgejo
    }

    fn slug(&self) -> &'static str {
        "forgejo"
    }

    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Result<()> {
        let Some(secret) = self.secret.as_ref().filter(|secret| !secret.is_empty()) else {
            return Err(BotError::Verification(
                "webhook secret is absent or empty".into(),
            ));
        };

        let signature = headers
            .get("x-forgejo-signature")
            .or_else(|| headers.get("x-gitea-signature"))
            .and_then(|v| v.to_str().ok());

        let Some(signature) = signature else {
            return Err(BotError::Verification(
                "missing X-Forgejo-Signature header".into(),
            ));
        };

        if verify_hmac_sha256(secret, body, signature) {
            Ok(())
        } else {
            Err(BotError::Verification("signature mismatch".into()))
        }
    }

    fn event(&self, headers: &HeaderMap) -> String {
        headers
            .get("x-forgejo-event")
            .or_else(|| headers.get("x-gitea-event"))
            .or_else(|| headers.get("x-github-event"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    fn parse(&self, headers: &HeaderMap, body: &[u8]) -> Result<Vec<ForgeMessage>> {
        let event = self.event(headers);

        match event.as_str() {
            // Gitea/Forgejo signal conversation comments with `issue_comment`
            // plus a `pull_request` object; older versions inline inline review
            // comments in `pull_request_review_comment` events.
            "issue_comment" | "pull_request_review_comment" | "" => {
                let mut messages =
                    parse_comment_payload(ForgeKind::Forgejo, &self.base_url, body, &event)?;
                // The shared parser cannot tell a review-comment reply from a
                // conversation comment, so recover the thread coordinates when
                // the payload happens to carry them.
                apply_review_reply_target(&mut messages, body);
                Ok(messages)
            }
            // Forgejo signals a submitted review with one of three event names
            // but does not inline the comments; `enrich` reads the review body
            // and fetches the inline comments from the API.
            "pull_request_comment" | "pull_request_approved" | "pull_request_rejected" => {
                Ok(Vec::new())
            }
            // Mentions in an issue or pull-request description.
            "issues" | "pull_request" => {
                parse_description_payload(ForgeKind::Forgejo, &self.base_url, body, &event)
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn enrich(
        &self,
        messages: &mut Vec<ForgeMessage>,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<()> {
        if !REVIEW_EVENTS.contains(&self.event(headers).as_str()) {
            // Forgejo sends replies to inline review comments as issue_comment
            // events, often without the review id, path, or position. Resolve
            // the comment id through the review API before dispatching it.
            // Include bot-authored comments: explicit users can hand work to
            // another agent, and that recipient needs the same thread context.
            for message in messages.iter_mut().filter(|message| {
                message.is_pull_request
                    && message.comment_id.is_some()
                    && matches!(message.reply_target, ReplyTarget::Conversation)
            }) {
                match self.find_review_reply_target(message).await {
                    Ok(Some(target)) => message.reply_target = target,
                    Ok(None) => {}
                    // Resolving the inline thread is context, not a
                    // precondition for handling the mention. If the review
                    // API is temporarily unavailable (for example while a
                    // rotated token is being picked up), still dispatch the
                    // comment as a normal PR conversation reply instead of
                    // failing the whole webhook delivery.
                    Err(error) => tracing::warn!(
                        %error,
                        repository = %message.repository,
                        number = ?message.number,
                        comment_id = ?message.comment_id,
                        "could not resolve review reply target; using the PR conversation"
                    ),
                }
            }
            return Ok(());
        }

        let payload: Value = serde_json::from_slice(body)?;
        let Some(review) = payload.get("review") else {
            tracing::warn!(
                reason = "missing_review",
                "review webhook produced no review body"
            );
            return Ok(());
        };
        if !review
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| REVIEW_TYPES.contains(&kind))
        {
            tracing::warn!(review_type = ?review.get("type").and_then(|value| value.as_str()), reason = "unsupported_review_type", "review webhook produced no review body");
            return Ok(());
        }

        let Some(repository) = payload
            .pointer("/repository/full_name")
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(number) = payload
            .pointer("/pull_request/number")
            .and_then(Value::as_u64)
        else {
            return Ok(());
        };
        let Some(author) = payload.pointer("/sender/login").and_then(Value::as_str) else {
            return Ok(());
        };
        let content = review["content"].as_str().unwrap_or_default();
        let event = self.event(headers);
        let url = format!(
            "{}/api/v1/repos/{repository}/pulls/{number}/reviews",
            self.base_url
        );
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        let reviews = if let Some(id) = review["id"].as_i64() {
            vec![(id, None, self.token().is_some())]
        } else {
            let rows = self.review_pages(&client, &url).await?;
            let snapshot = payload
                .pointer("/pull_request/updated_at")
                .and_then(review_time);
            let candidates = matching_reviews(&rows, author, content, &event, snapshot);
            if candidates.is_empty() {
                return Err(BotError::ForgeApi(format!(
                    "cannot identify submitted review for {repository}#{number} from the review API"
                )));
            }
            candidates
                .into_iter()
                .map(|(id, row)| {
                    (
                        id,
                        row["html_url"]
                            .as_str()
                            .and_then(|url| Url::parse(url).ok()),
                        row["comments_count"].as_u64() != Some(0),
                    )
                })
                .collect()
        };
        for (id, location, has_comments) in reviews {
            if !content.trim().is_empty()
                && let Some(mut message) = review_message(&payload, None, content)
            {
                message.review_id = Some(id);
                message.event.clone_from(&event);
                if let Some(location) = location {
                    message.location = location;
                }
                messages.push(message);
            }
            if has_comments {
                for comment in self.fetch_review_comments(&client, &url, id).await? {
                    if let Some(body) = comment["body"].as_str()
                        && let Some(message) = review_message(&payload, Some(&comment), body)
                    {
                        messages.push(message);
                    }
                }
            }
        }
        Ok(())
    }
}

impl ForgejoAdapter {
    async fn find_review_reply_target(
        &self,
        message: &ForgeMessage,
    ) -> Result<Option<ReplyTarget>> {
        let (Some(number), Some(comment_id)) = (message.number, message.comment_id) else {
            return Ok(None);
        };
        if self.token().is_none() {
            return Ok(None);
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        let base = format!(
            "{}/api/v1/repos/{}/pulls/{number}/reviews",
            self.base_url, message.repository
        );

        for page in 1.. {
            let reviews: Vec<Value> = self
                .send(|token| {
                    let mut request = client.get(&base).query(&[("limit", 100), ("page", page)]);
                    if let Some(token) = token {
                        request = request.header("Authorization", format!("token {token}"));
                    }
                    request
                })
                .await?
                .error_for_status()?
                .json()
                .await?;
            for review in reviews.iter().rev() {
                let Some(review_id) = review.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let comments = self
                    .fetch_review_comments(&client, &base, review_id)
                    .await?;
                if let Some(comment) = comments
                    .iter()
                    .find(|comment| comment.get("id").and_then(Value::as_i64) == Some(comment_id))
                {
                    return Ok(review_reply_target_with_id(comment, Some(review_id)));
                }
            }
            if reviews.len() < 100 {
                break;
            }
        }
        Ok(None)
    }

    async fn review_pages(&self, client: &reqwest::Client, url: &str) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for page in 1.. {
            let response = self
                .send(|token| {
                    let mut request = client.get(url).query(&[("limit", 50), ("page", page)]);
                    if let Some(token) = token {
                        request = request.header("Authorization", format!("token {token}"));
                    }
                    request
                })
                .await?
                .error_for_status()?;
            let next = response
                .headers()
                .get("link")
                .and_then(|link| link.to_str().ok())
                .is_some_and(|link| link.contains("rel=\"next\""));
            let batch: Vec<Value> = response.json().await?;
            let done = batch.is_empty() || (!next && batch.len() < 50);
            items.extend(batch);
            if done {
                break;
            }
        }
        Ok(items)
    }
}

pub(crate) async fn fetch_review_comments(
    client: &reqwest::Client,
    reviews_url: &str,
    review_id: i64,
    token: Option<&str>,
) -> Result<Vec<Value>> {
    let mut request = client.get(format!("{reviews_url}/{review_id}/comments"));
    if let Some(token) = token {
        request = request.header("Authorization", format!("token {token}"));
    }
    Ok(request.send().await?.error_for_status()?.json().await?)
}

fn review_time(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.timestamp())
}

fn matching_reviews<'a>(
    rows: &'a [Value],
    author: &str,
    content: &str,
    event: &str,
    snapshot: Option<i64>,
) -> Vec<(i64, &'a Value)> {
    let mut candidates: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.pointer("/user/login").and_then(Value::as_str) == Some(author)
                && row["body"].as_str() == Some(content)
                && review_event(&row["state"]) == Some(event)
        })
        .filter_map(|row| {
            let id = row["id"].as_i64()?;
            let time =
                review_time(&row["updated_at"]).or_else(|| review_time(&row["submitted_at"]));
            if matches!((snapshot, time), (Some(end), Some(time)) if time > end) {
                return None;
            }
            Some((time, (id, row)))
        })
        .collect();
    if candidates.len() > 1 {
        let newest = candidates.iter().filter_map(|(time, _)| *time).max();
        if newest.is_none()
            || (snapshot.is_none() && candidates.iter().any(|(time, _)| *time != newest))
        {
            return Vec::new();
        }
        candidates.retain(|(time, _)| *time == newest);
    }
    candidates.into_iter().map(|(_, review)| review).collect()
}

pub(crate) fn review_event(state: &Value) -> Option<&'static str> {
    match state.as_str()? {
        "APPROVED" => Some("pull_request_approved"),
        "REQUEST_CHANGES" => Some("pull_request_rejected"),
        "COMMENT" => Some("pull_request_comment"),
        _ => None,
    }
}

/// Convert a review body or an inline review comment into a [`ForgeMessage`].
fn review_message(payload: &Value, comment: Option<&Value>, body: &str) -> Option<ForgeMessage> {
    let repository = payload
        .pointer("/repository/full_name")
        .and_then(Value::as_str)?;
    let pull_request = payload.get("pull_request")?;
    let number = pull_request.get("number").and_then(Value::as_u64);
    let author = comment
        .and_then(|comment| comment.pointer("/user/login"))
        .or_else(|| payload.pointer("/sender/login"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let comment_id = comment
        .and_then(|comment| comment.get("id"))
        .and_then(Value::as_i64);
    let location = comment
        .and_then(|comment| comment.get("html_url"))
        .and_then(Value::as_str)
        .and_then(|url| Url::parse(url).ok())
        .or_else(|| {
            pull_request
                .get("html_url")
                .and_then(Value::as_str)
                .and_then(|url| Url::parse(url).ok())
        })?;
    let title = pull_request
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let linked_issue = pull_request
        .get("body")
        .and_then(Value::as_str)
        .and_then(linked_issue_ref);

    // A review body has no code line to anchor to, so only inline comments get
    // a review-thread reply target.
    let reply_target = comment.and_then(review_reply_target).unwrap_or_default();

    Some(ForgeMessage {
        forge: ForgeKind::Forgejo,
        location,
        body: body.to_owned(),
        author,
        repository: repository.to_owned(),
        comment_id,
        review_id: None,
        number,
        is_pull_request: true,
        linked_issue,
        event: "pull_request_comment".into(),
        title,
        reply_target,
    })
}

/// Build the reply target for an inline review comment.
///
/// Forgejo exposes the new-side line as `position` and the old-side line as
/// `original_position`; exactly one of them is non-zero. It maps them onto a
/// signed line where the new side is positive and the old side is negative.
fn review_reply_target(comment: &Value) -> Option<ReplyTarget> {
    let review_id = comment
        .get("pull_request_review_id")
        .and_then(Value::as_i64);
    review_reply_target_with_id(comment, review_id)
}

/// Like [`review_reply_target`], but with an explicit review id so a caller can
/// fall back to the enclosing review when the comment omits it.
pub(crate) fn review_reply_target_with_id(
    comment: &Value,
    review_id: Option<i64>,
) -> Option<ReplyTarget> {
    let review_id = review_id?;
    let path = comment.get("path")?.as_str()?.to_owned();
    let new_position = comment.get("position").and_then(Value::as_i64).unwrap_or(0);
    let old_position = comment
        .get("original_position")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let line = if new_position > 0 {
        new_position
    } else if old_position > 0 {
        -old_position
    } else {
        0
    };
    let extra_lines_count = comment
        .get("extra_lines_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    Some(ReplyTarget::ReviewComment(ReviewCommentTarget {
        review_id,
        path,
        line,
        extra_lines_count,
    }))
}

/// Patch parsed messages with the review thread they belong to.
///
/// Forgejo can inline an inline-review comment in the webhook payload (the
/// `pull_request_review_comment` event, or a reply delivered as an
/// `issue_comment`). The generic parser defaults those to the conversation,
/// which detaches the answer from the line under discussion; when the comment
/// carries review coordinates, re-target the message at that thread.
fn apply_review_reply_target(messages: &mut [ForgeMessage], body: &[u8]) {
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return;
    };
    let Some(comment) = payload.get("comment") else {
        return;
    };
    // Older payloads omit the review id on the comment but still carry the
    // review object; fall back to it rather than dropping the thread.
    let review_id = comment
        .get("pull_request_review_id")
        .and_then(Value::as_i64)
        .or_else(|| payload.pointer("/review/id").and_then(Value::as_i64));
    let Some(target) = review_reply_target_with_id(comment, review_id) else {
        return;
    };
    let comment_id = comment.get("id").and_then(Value::as_i64);
    for message in messages.iter_mut() {
        if message.comment_id == comment_id {
            message.reply_target = target.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::{IssueRef, hmac_sha256_hex};

    fn adapter() -> ForgejoAdapter {
        ForgejoAdapter::new(&ForgejoConfig {
            base_url: "http://forge.local:3000".into(),
            webhook_secret: Some("hush".into()),
            token: None,
            bot_username: Some("botty".into()),
            ..Default::default()
        })
    }

    fn headers(event: &str, sig: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forgejo-event", event.parse().unwrap());
        if let Some(sig) = sig {
            h.insert("x-forgejo-signature", sig.parse().unwrap());
        }
        h
    }

    #[test]
    fn empty_secret_rejects_even_an_empty_key_signature() {
        let adapter = ForgejoAdapter::new(&ForgejoConfig {
            webhook_secret: Some(String::new()),
            ..Default::default()
        });
        let mut headers = HeaderMap::new();
        let signature = crate::forge::hmac_sha256_hex(b"", b"body");
        headers.insert("x-forgejo-signature", signature.parse().unwrap());
        headers.insert(
            "x-hub-signature-256",
            format!("sha256={signature}").parse().unwrap(),
        );
        headers.insert("x-gitlab-token", "".parse().unwrap());
        assert!(adapter.verify(&headers, b"body").is_err());
    }

    #[test]
    fn metadata_and_signature_handling() {
        let with_secret = adapter();
        assert_eq!(with_secret.base_url(), "http://forge.local:3000");
        assert_eq!(with_secret.bot_username(), Some("botty"));
        assert_eq!(with_secret.kind(), ForgeKind::Forgejo);
        assert_eq!(with_secret.slug(), "forgejo");

        // A missing signature is rejected.
        assert!(matches!(
            with_secret.verify(&HeaderMap::new(), b"body").unwrap_err(),
            BotError::Verification(_)
        ));
        let sig = hmac_sha256_hex(b"hush", b"body");
        // The Gitea header name is accepted as an alias.
        let mut gitea = HeaderMap::new();
        gitea.insert("x-gitea-signature", sig.parse().unwrap());
        assert!(with_secret.verify(&gitea, b"body").is_ok());
        // A wrong signature is rejected, a correct one accepted.
        let mut bad = headers("issue_comment", Some("deadbeef"));
        assert!(with_secret.verify(&bad, b"body").is_err());
        bad.insert("x-forgejo-signature", sig.parse().unwrap());
        assert!(with_secret.verify(&bad, b"body").is_ok());

        // No configured secret rejects verification.
        let no_secret = ForgejoAdapter::new(&ForgejoConfig {
            base_url: "http://x/".into(),
            ..Default::default()
        });
        assert_eq!(no_secret.base_url(), "http://x");
        assert!(no_secret.verify(&HeaderMap::new(), b"body").is_err());
    }

    const PAYLOAD: &str = r#"{
        "action": "created",
        "issue": {
            "number": 1,
            "title": "initial plan",
            "html_url": "http://forge.local:3000/shylock/forge-bot/issues/1"
        },
        "comment": {
            "id": 55,
            "body": "@agent do the thing",
            "html_url": "http://forge.local:3000/shylock/forge-bot/issues/1#issuecomment-55",
            "user": {"login": "shylock"}
        },
        "repository": {"full_name": "shylock/forge-bot"},
        "sender": {"login": "shylock"}
    }"#;

    #[test]
    fn verifies_and_parses() {
        let a = adapter();
        let body = PAYLOAD.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issue_comment", Some(&sig));
        let msgs = a.handle(&h, body).unwrap();
        assert_eq!(msgs.len(), 1);
        let m = &msgs[0];
        assert_eq!(m.author, "shylock");
        assert_eq!(m.repository, "shylock/forge-bot");
        assert_eq!(m.number, Some(1));
        assert_eq!(m.comment_id, Some(55));
        assert!(!m.is_pull_request);
        assert_eq!(m.location.fragment(), Some("issuecomment-55"));
    }

    #[test]
    fn rejects_bad_signature() {
        let a = adapter();
        let h = headers("issue_comment", Some("nope"));
        assert!(a.handle(&h, PAYLOAD.as_bytes()).is_err());
    }

    #[test]
    fn ignores_non_comment_events() {
        let a = adapter();
        let body = PAYLOAD.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("push", Some(&sig));
        assert!(a.handle(&h, body).unwrap().is_empty());
    }

    #[test]
    fn ignores_edited_comments() {
        let a = adapter();
        let body = PAYLOAD
            .replace("\"action\": \"created\"", "\"action\": \"edited\"")
            .into_bytes();
        let sig = hmac_sha256_hex(b"hush", &body);
        let h = headers("issue_comment", Some(&sig));
        assert!(a.handle(&h, &body).unwrap().is_empty());
    }

    #[test]
    fn detects_pull_request() {
        let a = adapter();
        let raw = r#"{
            "action": "created",
            "issue": {"number": 3, "pull_request": {"url": "x"},
                      "html_url": "http://forge.local:3000/a/b/pulls/3"},
            "comment": {"id": 1, "body": "@agent x", "user": {"login": "u"}},
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issue_comment", Some(&sig));
        let m = &a.handle(&h, body).unwrap()[0];
        assert!(m.is_pull_request);
    }

    #[test]
    fn links_pull_request_to_issue_from_description() {
        let a = adapter();
        let raw = r#"{
            "action": "created",
            "issue": {
                "number": 12,
                "body": "This fixes #5 and adds tests.",
                "pull_request": {"url": "x"},
                "html_url": "http://forge.local:3000/a/b/pulls/12"
            },
            "comment": {"id": 3, "body": "@agent x", "user": {"login": "u"}},
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issue_comment", Some(&sig));
        let m = &a.handle(&h, body).unwrap()[0];
        assert!(m.is_pull_request);
        assert_eq!(m.number, Some(12));
        assert_eq!(
            m.linked_issue,
            Some(IssueRef {
                repository: None,
                number: 5,
            })
        );
    }

    #[test]
    fn links_pull_request_to_issue_in_another_repository() {
        let a = adapter();
        let raw = r#"{
            "action": "created",
            "issue": {
                "number": 12,
                "body": "This fixes other/repo#5 and adds tests.",
                "pull_request": {"url": "x"},
                "html_url": "http://forge.local:3000/a/b/pulls/12"
            },
            "comment": {"id": 3, "body": "@agent x", "user": {"login": "u"}},
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issue_comment", Some(&sig));
        let m = &a.handle(&h, body).unwrap()[0];
        assert_eq!(
            m.linked_issue,
            Some(IssueRef {
                repository: Some("other/repo".into()),
                number: 5,
            })
        );
    }

    #[test]
    fn parses_issue_description() {
        let a = adapter();
        let raw = r#"{
            "action": "opened",
            "issue": {
                "number": 4,
                "title": "broken build",
                "body": "@agent please look at this",
                "html_url": "http://forge.local:3000/a/b/issues/4",
                "user": {"login": "u"}
            },
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issues", Some(&sig));
        let msgs = a.handle(&h, body).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].number, Some(4));
        assert_eq!(msgs[0].comment_id, None);
        assert!(!msgs[0].is_pull_request);
        assert_eq!(msgs[0].body, "@agent please look at this");
        assert_eq!(msgs[0].title.as_deref(), Some("broken build"));
    }

    #[test]
    fn parses_pull_request_description() {
        let a = adapter();
        let raw = r#"{
            "action": "opened",
            "pull_request": {
                "number": 7,
                "title": "add feature",
                "body": "@agent review this",
                "html_url": "http://forge.local:3000/a/b/pulls/7",
                "user": {"login": "u"}
            },
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("pull_request", Some(&sig));
        let msgs = a.handle(&h, body).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].is_pull_request);
        assert_eq!(msgs[0].number, Some(7));
        assert_eq!(
            msgs[0].location.as_str(),
            "http://forge.local:3000/a/b/pulls/7"
        );
    }

    #[test]
    fn ignores_closed_description_events() {
        let a = adapter();
        let raw = r#"{
            "action": "closed",
            "issue": {"number": 4, "body": "@agent x",
                      "html_url": "http://forge.local:3000/a/b/issues/4"},
            "repository": {"full_name": "a/b"}
        }"#;
        let body = raw.as_bytes();
        let sig = hmac_sha256_hex(b"hush", body);
        let h = headers("issues", Some(&sig));
        assert!(a.handle(&h, body).unwrap().is_empty());
    }

    fn review_headers() -> HeaderMap {
        review_headers_of("pull_request_comment")
    }

    fn review_headers_of(event: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forgejo-event", event.parse().unwrap());
        h
    }

    fn review_payload(content: &str) -> Vec<u8> {
        review_payload_of("pull_request_review_comment", content)
    }

    fn review_payload_of(kind: &str, content: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "reviewed",
            "number": 16,
            "pull_request": {
                "number": 16,
                "title": "feat: something",
                "body": "This fixes #5.",
                "html_url": "http://forge.local:3000/a/b/pulls/16"
            },
            "review": {"id": 103, "type": kind, "content": content},
            "repository": {"full_name": "a/b"},
            "sender": {"login": "shylock"}
        }))
        .unwrap()
    }

    #[test]
    fn pull_request_comment_does_not_error_parsing() {
        let a = adapter();
        let body = review_payload("");
        let h = review_headers();
        assert!(a.parse(&h, &body).unwrap().is_empty());
    }

    #[tokio::test]
    async fn enriches_approved_and_rejected_review_bodies() {
        // Forgejo maps an approving and a rejecting review onto their own
        // `X-Forgejo-Event` names. Both carry the review body, so a mention in
        // either must trigger exactly like a plain review comment.
        for (event, kind) in [
            ("pull_request_approved", "pull_request_review_approved"),
            ("pull_request_rejected", "pull_request_review_rejected"),
        ] {
            let a = adapter();
            let body = review_payload_of(kind, "@agent please address this review");
            assert!(
                a.parse(&review_headers_of(event), &body)
                    .unwrap()
                    .is_empty()
            );

            let mut messages = Vec::new();
            a.enrich(&mut messages, &review_headers_of(event), &body)
                .await
                .unwrap();

            assert_eq!(messages.len(), 1, "event {event} must yield one message");
            assert_eq!(messages[0].body, "@agent please address this review");
            assert_eq!(messages[0].author, "shylock");
            assert_eq!(messages[0].number, Some(16));
            assert!(messages[0].is_pull_request);
            assert_eq!(messages[0].reply_target, ReplyTarget::Conversation);
        }
    }

    #[tokio::test]
    async fn enriches_a_review_body_mention() {
        let a = adapter();
        let body = review_payload("@agent please look at this review");
        let mut messages = Vec::new();
        a.enrich(&mut messages, &review_headers(), &body)
            .await
            .unwrap();

        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.body, "@agent please look at this review");
        assert_eq!(message.author, "shylock");
        assert_eq!(message.number, Some(16));
        assert_eq!(
            message.linked_issue,
            Some(IssueRef {
                repository: None,
                number: 5
            })
        );
        assert!(message.is_pull_request);
        assert_eq!(message.comment_id, None);
        // A review body is not anchored to a code line.
        assert_eq!(message.reply_target, ReplyTarget::Conversation);
    }

    #[test]
    fn builds_message_from_an_inline_review_comment() {
        let payload = serde_json::from_slice::<Value>(&review_payload("")).unwrap();
        let comment = serde_json::json!({
            "id": 8991,
            "body": "@agent inline",
            "html_url": "http://forge.local:3000/a/b/pulls/16#issuecomment-8991",
            "user": {"login": "shylock"},
            "pull_request_review_id": 103,
            "path": "src/main.rs",
            "position": 30,
            "original_position": 0,
            "extra_lines_count": 2
        });
        let message = review_message(&payload, Some(&comment), "@agent inline").unwrap();
        assert_eq!(message.comment_id, Some(8991));
        assert_eq!(message.body, "@agent inline");
        assert_eq!(message.author, "shylock");
        assert_eq!(message.number, Some(16));
        assert_eq!(
            message.location.as_str(),
            "http://forge.local:3000/a/b/pulls/16#issuecomment-8991"
        );
        assert!(message.is_pull_request);
        // Inline comments carry the coordinates needed to answer in-thread.
        assert_eq!(
            message.reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 103,
                path: "src/main.rs".into(),
                line: 30,
                extra_lines_count: 2,
            })
        );
    }

    #[test]
    fn inline_comment_on_the_old_side_uses_a_negative_line() {
        let payload = serde_json::from_slice::<Value>(&review_payload("")).unwrap();
        let comment = serde_json::json!({
            "id": 8992,
            "body": "@agent old",
            "html_url": "http://forge.local:3000/a/b/pulls/16#issuecomment-8992",
            "user": {"login": "shylock"},
            "pull_request_review_id": 103,
            "path": "src/main.rs",
            "position": 0,
            "original_position": 12
        });
        let message = review_message(&payload, Some(&comment), "@agent old").unwrap();
        assert_eq!(
            message.reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 103,
                path: "src/main.rs".into(),
                line: -12,
                extra_lines_count: 0,
            })
        );
    }

    #[test]
    fn inlined_review_comment_reply_keeps_its_thread() {
        let a = adapter();
        let payload = serde_json::json!({
            "action": "created",
            "number": 16,
            "pull_request": {
                "number": 16,
                "title": "feat: something",
                "body": "This fixes #5.",
                "html_url": "http://forge.local:3000/a/b/pulls/16"
            },
            "comment": {
                "id": 9093,
                "body": "@agent why?",
                "html_url": "http://forge.local:3000/a/b/pulls/16#issuecomment-9093",
                "user": {"login": "shylock"},
                "pull_request_review_id": 111,
                "path": "src/agent/command.rs",
                "position": 161,
                "original_position": 0,
                "extra_lines_count": 1
            },
            "repository": {"full_name": "a/b"},
            "sender": {"login": "shylock"}
        });
        let body = serde_json::to_vec(&payload).unwrap();
        let messages = a
            .parse(&headers("pull_request_review_comment", None), &body)
            .unwrap();

        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.comment_id, Some(9093));
        assert!(message.is_pull_request);
        assert_eq!(
            message.reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 111,
                path: "src/agent/command.rs".into(),
                line: 161,
                extra_lines_count: 1,
            })
        );
    }

    #[test]
    fn inlined_review_comment_falls_back_to_the_review_id() {
        let a = adapter();
        let payload = serde_json::json!({
            "action": "created",
            "number": 16,
            "pull_request": {
                "number": 16,
                "html_url": "http://forge.local:3000/a/b/pulls/16"
            },
            "review": {"id": 111},
            "comment": {
                "id": 9094,
                "body": "@agent reply",
                "html_url": "http://forge.local:3000/a/b/pulls/16#issuecomment-9094",
                "user": {"login": "shylock"},
                "path": "src/agent/command.rs",
                "position": 0,
                "original_position": 7
            },
            "repository": {"full_name": "a/b"},
            "sender": {"login": "shylock"}
        });
        let body = serde_json::to_vec(&payload).unwrap();
        let messages = a.parse(&headers("issue_comment", None), &body).unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 111,
                path: "src/agent/command.rs".into(),
                line: -7,
                extra_lines_count: 0,
            })
        );
    }

    #[test]
    fn matches_both_review_ids_at_the_same_snapshot() {
        let row = serde_json::json!({"id":1111,"user":{"login":"shylock"},"state":"COMMENT","body":"same","submitted_at":"2026-01-02T10:00:00Z"});
        let snapshot = review_time(&row["submitted_at"]);
        let mut second = row.clone();
        second["id"] = 1112.into();
        let mut later = row.clone();
        later["id"] = 1113.into();
        later["submitted_at"] = "2026-01-02T10:00:01Z".into();
        let rows = [later, row, second];
        let ids: Vec<_> =
            matching_reviews(&rows, "shylock", "same", "pull_request_comment", snapshot)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
        assert_eq!(ids, [1111, 1112]);
        assert!(
            matching_reviews(&rows, "shylock", "same", "pull_request_comment", None).is_empty()
        );
    }

    #[tokio::test]
    async fn fetches_inline_review_comments_from_the_api() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.contains("/reviews/103/comments") {
                    r#"[{"id":8991,"body":"@agent inline","html_url":"http://forge.local/a/b/pulls/16#issuecomment-8991","user":{"login":"shylock"},"pull_request_review_id":103,"path":"src/main.rs","position":30,"original_position":0}]"#
                } else if request.contains("/pulls/16/reviews") {
                    r#"[{"id":103,"user":{"login":"shylock"},"body":"","state":"COMMENT","comments_count":1},{"id":104,"user":{"login":"other"},"body":"","state":"COMMENT","comments_count":1}]"#
                } else {
                    "[]"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let a = ForgejoAdapter::new(&ForgejoConfig {
            base_url: format!("http://{addr}"),
            webhook_secret: None,
            token: Some("test-token".into()),
            bot_username: None,
            ..Default::default()
        });
        let mut payload: Value = serde_json::from_slice(&review_payload("")).unwrap();
        payload["review"].as_object_mut().unwrap().remove("id");
        let body = serde_json::to_vec(&payload).unwrap();
        let mut messages = Vec::new();
        a.enrich(&mut messages, &review_headers(), &body)
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.comment_id, Some(8991));
        assert_eq!(message.body, "@agent inline");
        assert_eq!(message.author, "shylock");
        assert_eq!(message.number, Some(16));
        assert!(message.is_pull_request);
        assert_eq!(
            message.reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 103,
                path: "src/main.rs".into(),
                line: 30,
                extra_lines_count: 0,
            })
        );
    }

    #[tokio::test]
    async fn resolves_issue_comment_reply_to_an_older_review_thread() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let full_collection = serde_json::to_string(
                &(1..=100)
                    .map(|id| serde_json::json!({"id":id}))
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.contains("/reviews/121/comments") {
                    full_collection.as_str()
                } else if request.contains("/reviews/120/comments") {
                    r#"[{"id":9528,"path":"src/agent/command.rs","position":301,"original_position":0}]"#
                } else {
                    r#"[{"id":120},{"id":121}]"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let a = ForgejoAdapter::new(&ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: Some("test-token".into()),
            ..Default::default()
        });
        let payload = serde_json::json!({
            "action": "created",
            "issue": {"number": 54, "pull_request": {"url": "x"},
                      "html_url": "http://forge.local/a/b/pulls/54"},
            "comment": {"id": 9528, "body": "@agent avoid duplication",
                        "html_url": "http://forge.local/a/b/pulls/54#issuecomment-9528",
                        "user": {"login": "shylock"}},
            "repository": {"full_name": "a/b"}
        });
        let body = serde_json::to_vec(&payload).unwrap();
        let headers = headers("issue_comment", None);
        let mut messages = a.parse(&headers, &body).unwrap();
        assert_eq!(messages[0].reply_target, ReplyTarget::Conversation);
        a.enrich(&mut messages, &headers, &body).await.unwrap();
        server.await.unwrap();
        assert_eq!(
            messages[0].reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 120,
                path: "src/agent/command.rs".into(),
                line: 301,
                extra_lines_count: 0,
            })
        );
    }

    fn pull_request_comment_payload(comment_id: i64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "created",
            "issue": {
                "number": 54,
                "pull_request": {"url": "x"},
                "html_url": "http://forge.local/a/b/pulls/54"
            },
            "comment": {
                "id": comment_id,
                "body": "@shylock-reviewer please review",
                "html_url": format!("http://forge.local/a/b/pulls/54#issuecomment-{comment_id}"),
                "user": {"login": "shylock-bot"}
            },
            "repository": {"full_name": "a/b"}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn review_lookup_auth_failure_does_not_drop_the_mention() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await.unwrap();
            let body = "stale token";
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });

        let adapter = ForgejoAdapter::new(&ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: Some("stale-token".into()),
            ..Default::default()
        });
        let body = pull_request_comment_payload(29081);
        let headers = headers("issue_comment", None);
        let mut messages = adapter.parse(&headers, &body).unwrap();
        adapter
            .enrich(&mut messages, &headers, &body)
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].reply_target, ReplyTarget::Conversation);
        assert!(messages[0].body.contains("@shylock-reviewer"));
    }

    #[tokio::test]
    async fn retries_review_lookup_with_a_rotated_fj_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in [
                (401u16, "stale"),
                (200u16, r#"[{"id":111}]"#),
                (
                    200u16,
                    r#"[{"id":456,"path":"src/lib.rs","position":3,"original_position":0}]"#,
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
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
                    format!("127.0.0.1:{}", addr.port()): {
                        "type": "Application",
                        "token": "fresh-token"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let base = format!("http://{addr}");
        let adapter = ForgejoAdapter::with_token_file(
            &ForgejoConfig {
                base_url: base.clone(),
                token: Some("stale-token".into()),
                ..Default::default()
            },
            Some(ForgejoTokenFile::for_home(home.path(), &base, None)),
        );
        let body = pull_request_comment_payload(456);
        let headers = headers("issue_comment", None);
        let mut messages = adapter.parse(&headers, &body).unwrap();
        adapter
            .enrich(&mut messages, &headers, &body)
            .await
            .unwrap();
        let requests = server.await.unwrap();

        assert_eq!(
            messages[0].reply_target,
            ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id: 111,
                path: "src/lib.rs".into(),
                line: 3,
                extra_lines_count: 0,
            })
        );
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
        assert!(
            requests[2]
                .to_lowercase()
                .contains("authorization: token fresh-token"),
            "comments request did not use the refreshed token: {}",
            requests[2]
        );
    }
}
