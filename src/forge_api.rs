//! Posting comments back to a forge.
//!
//! The gateway uses this for acknowledgements and result summaries. Agents may
//! also post comments themselves using the credentials exported into their
//! environment.

use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use url::Url;

use crate::config::Config;
use crate::error::{BotError, Result};
use crate::forge::{ForgeMessage, ReplyTarget, ReviewCommentTarget};
use crate::location::{ForgeKind, ForgeLocation};

mod workflow;
pub use workflow::{Issue, IssueTimeline, Issues, MergeTarget};

/// Bound traversals of native Forgejo issue relationships.
pub(crate) const MAX_GRAPH_ISSUES: usize = 32;

/// A top-level issue comment with its original delivery identity, when available.
#[derive(PartialEq, Eq)]
pub struct IssueComment {
    pub id: Option<i64>,
    /// The forge reports an update that cannot be attributed to creation.
    pub edited: bool,
    pub author: String,
    pub body: String,
}

/// One read-only graph page. Invalid rows still count toward pagination.
pub struct GraphPage {
    pub issues: Vec<Result<Issue>>,
    pub has_more: bool,
}

/// A legacy delivery may satisfy a closed dependency after a later native
/// closure, but must never close an issue that has since been reopened.
#[derive(Clone, Copy, PartialEq)]
pub enum MergeCheck {
    CurrentDelivery,
    ClosedDependency,
}

/// Only a signed approval starts a merge. A retry is limited to the
/// original target. Refreshes just check for stale branches.
#[derive(Clone, Copy)]
pub enum MergeEvent<'a> {
    Approval,
    Retry(&'a MergeTarget),
    Refresh(Option<&'a str>),
}

pub enum PullDecision {
    Done,
    WaitingForChecks(MergeTarget),
    Stale(StalePull),
}

pub struct StalePull {
    pub author: String,
    pub head: String,
    pub base: String,
}

/// Minimal forge API used by the gateway.
#[async_trait]
pub trait ForgeApi: Send + Sync {
    async fn create_issue(&self, _parent: &ForgeMessage, _title: &str, _body: &str) -> Result<u64> {
        Err(BotError::ForgeApi("issue creation unavailable".into()))
    }

    /// Verify the identity and marker without changing the issue.
    async fn issue_closed(
        &self,
        _parent: &ForgeMessage,
        _child: &ForgeMessage,
        _login: &str,
        _marker: &str,
    ) -> Result<bool> {
        Err(BotError::ForgeApi("issue lookup unavailable".into()))
    }

    /// Close the original issue under its owner's account. Navigator work
    /// also requires the creating login and the exact work marker.
    async fn close_dispatch(
        &self,
        _message: &ForgeMessage,
        _work: Option<(&str, &str)>,
    ) -> Result<()> {
        Err(BotError::ForgeApi("issue closure unavailable".into()))
    }

    /// Finish a verified Navigator research issue. Halt notes leave it open.
    async fn close_issue(
        &self,
        _parent: &ForgeMessage,
        _child: &ForgeMessage,
        _login: &str,
        _marker: &str,
        _halt: Option<&str>,
    ) -> Result<()> {
        Err(BotError::ForgeApi("issue closure unavailable".into()))
    }

    /// Recover a POST whose response may have been lost. Never retry that POST.
    async fn recover_issue(
        &self,
        _parent: &ForgeMessage,
        _login: &str,
        _marker: &str,
    ) -> Result<u64> {
        Err(BotError::ForgeApi("issue recovery unavailable".into()))
    }

    /// Post to the original issue or PR conversation, even for an inline trigger.
    async fn post_issue_comment(&self, message: &ForgeMessage, body: &str) -> Result<()> {
        self.post_comment(&message.location, body).await
    }

    /// Check for an accepted write before replaying an interrupted publication.
    async fn has_issue_comment(
        &self,
        _message: &ForgeMessage,
        _login: &str,
        _marker: &str,
    ) -> Result<bool> {
        Err(BotError::ForgeApi("comment recovery unavailable".into()))
    }

    /// A different agent may have published the request before a restart.
    async fn has_issue_comment_from(
        &self,
        message: &ForgeMessage,
        logins: &[&str],
        marker: &str,
    ) -> Result<bool> {
        for login in logins {
            if self.has_issue_comment(message, login, marker).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Look for a marked reply in the same thread used by `reply`.
    async fn has_reply(&self, message: &ForgeMessage, login: &str, marker: &str) -> Result<bool> {
        self.has_issue_comment(message, login, marker).await
    }

    /// True only for a verified closed issue or standalone pull request.
    async fn thread_closed(
        &self,
        _forge: ForgeKind,
        _repo: &str,
        _number: u64,
        _pull: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Whether a repository is visible on a configured forge. Fail closed when
    /// validation is unavailable rather than persisting an unchecked scope.
    async fn repository_exists(&self, _repository: &str) -> Result<bool> {
        Err(BotError::ForgeApi(
            "repository validation is unavailable".into(),
        ))
    }

    /// Fetch and validate a single issue. Unsupported clients return None.
    async fn issue(&self, _message: &ForgeMessage) -> Result<Option<Issue>> {
        Ok(None)
    }
    /// The empty assignee list must mean verified unassigned for status.
    async fn status_issue(&self, message: &ForgeMessage) -> Result<Option<Issue>> {
        self.issue(message).await
    }

    /// Verify the original object and return its conversation in forge order.
    /// For review bodies include activity at or after the submission time.
    /// An approved reviewer waiting on the current head is not actionable.
    async fn idle_snapshot(
        &self,
        message: &ForgeMessage,
        _reviewer: Option<&str>,
    ) -> Result<Option<(Issue, Vec<IssueComment>)>> {
        if message.is_pull_request {
            return Ok(None);
        }
        let Some(issue) = self.issue(message).await? else {
            return Ok(None);
        };
        Ok(Some((issue, self.issue_comments(message).await?)))
    }

    /// List repository issues or one direction of an issue dependency.
    async fn issues_for(&self, _message: &ForgeMessage, _relation: Issues) -> Result<Vec<Issue>> {
        Ok(vec![])
    }
    /// Write only the dependency. Callers verify it against the native list.
    async fn add_dependency(&self, _issue: &ForgeMessage, _number: u64) -> Result<()> {
        Err(BotError::ForgeApi("issue dependencies unavailable".into()))
    }
    /// Complete chronological history for assignment and dependency checks.
    async fn issue_timeline(&self, _message: &ForgeMessage) -> Result<IssueTimeline> {
        Err(BotError::ForgeApi("issue timeline unavailable".into()))
    }
    /// Prerequisites linked by the coordinator before delegating the task.
    async fn task_prerequisites(&self, task: &ForgeMessage, owner: &str) -> Result<HashSet<u64>> {
        Ok(self
            .issue_timeline(task)
            .await?
            .task_prerequisites(&task.repository, owner))
    }
    /// Links added by this assignee after the first verified handoff in the
    /// current assignment. None means no matching handoff. An empty set
    /// means a handoff exists but there are no nested links yet.
    async fn dependencies_added_by(
        &self,
        message: &ForgeMessage,
        login: &str,
        handoffs: &[(&str, &str)],
    ) -> Result<Option<HashSet<u64>>> {
        Ok(self
            .issue_timeline(message)
            .await?
            .links_added_by(&message.repository, login, handoffs))
    }
    /// Fetch just one page for display. Workflow decisions must use the
    /// complete, strictly validated list from `issues_for`.
    async fn graph_page(
        &self,
        _message: &ForgeMessage,
        _relation: Issues,
        _page: u64,
        _seen: usize,
    ) -> Result<GraphPage> {
        Err(BotError::ForgeApi("graph lookup unavailable".into()))
    }
    /// Top-level comment authors and bodies in publication order.
    async fn conversation(&self, _message: &ForgeMessage) -> Result<Vec<(String, String)>> {
        Ok(vec![])
    }
    /// Preserve source IDs for recovery without requiring them on older clients.
    async fn issue_comments(&self, message: &ForgeMessage) -> Result<Vec<IssueComment>> {
        Ok(self
            .conversation(message)
            .await?
            .into_iter()
            .map(|(author, body)| IssueComment {
                id: None,
                edited: false,
                author,
                body,
            })
            .collect())
    }
    /// Revalidate the live PR and reviews before any pinned fast-forward.
    async fn check_approved_pull(
        &self,
        _message: &ForgeMessage,
        _pr: u64,
        _reviewer: &str,
        _event: MergeEvent<'_>,
    ) -> Result<PullDecision> {
        Err(BotError::ForgeApi("approval check unavailable".into()))
    }
    /// Implementation issue and PR author for a verified reviewed merge.
    async fn approved_merge(
        &self,
        _message: &ForgeMessage,
        _pr: u64,
        _reviewer: &str,
        _check: MergeCheck,
    ) -> Result<Option<(u64, String)>> {
        Ok(None)
    }
    /// Assign only this issue, or verify that the caller already did so.
    /// Never create links or change the parent during reconciliation.
    async fn assign_child(
        &self,
        _child: &ForgeMessage,
        _caller: &str,
        _worker: &str,
    ) -> Result<()> {
        Err(BotError::ForgeApi("issue assignment unavailable".into()))
    }

    async fn assign_work(
        &self,
        _parent: &ForgeMessage,
        _child: &ForgeMessage,
        _caller: &str,
        _callee: &str,
    ) -> Result<()> {
        Err(BotError::ForgeApi("issue assignment unavailable".into()))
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

/// A [`ForgeApi`] that posts over HTTP to the supported forges.
pub struct HttpForgeApi {
    client: reqwest::Client,
    config: Config,
    /// Effective Forgejo/Gitea token for this client. It is set from the
    /// addressed user's own token, so one user never replies with another's
    /// credential.
    forgejo_token: Option<String>,
}

impl HttpForgeApi {
    fn repository_requests(
        &self,
        repository: &str,
        suffix: &str,
    ) -> Vec<(ForgeKind, reqwest::RequestBuilder)> {
        let mut requests = Vec::new();
        if let Some(cfg) = &self.config.forges.forgejo {
            let mut request = self.client.get(format!(
                "{}/api/v1/repos/{repository}{suffix}",
                cfg.base_url.trim_end_matches('/')
            ));
            if let Some(token) = &self.forgejo_token {
                request = request.header("Authorization", format!("token {token}"));
            }
            requests.push((ForgeKind::Forgejo, request));
        }
        if let Some(cfg) = &self.config.forges.github {
            let base = if cfg.base_url.is_empty() {
                "https://api.github.com"
            } else {
                cfg.base_url.trim_end_matches('/')
            };
            let mut request = self
                .client
                .get(format!("{base}/repos/{repository}{suffix}"));
            if let Some(token) = &cfg.token {
                request = request.bearer_auth(token);
            }
            requests.push((ForgeKind::GitHub, request));
        }
        if let Some(cfg) = &self.config.forges.gitlab {
            let base = if cfg.base_url.is_empty() {
                "https://gitlab.com"
            } else {
                cfg.base_url.trim_end_matches('/')
            };
            let mut request = self.client.get(format!(
                "{base}/api/v4/projects/{}{suffix}",
                urlencoding(repository)
            ));
            if let Some(token) = &cfg.token {
                request = request.header("PRIVATE-TOKEN", token);
            }
            requests.push((ForgeKind::GitLab, request));
        }
        requests
    }

    async fn verified_thread(
        &self,
        forge: ForgeKind,
        repo: &str,
        number: u64,
        pull: bool,
    ) -> Result<serde_json::Value> {
        let endpoint = match (forge, pull) {
            (_, false) => "issues",
            (ForgeKind::GitLab, true) => "merge_requests",
            _ => "pulls",
        };
        let target = if forge == ForgeKind::Gitea {
            ForgeKind::Forgejo
        } else {
            forge
        };
        let request = self
            .repository_requests(repo, &format!("/{endpoint}/{number}"))
            .into_iter()
            .find(|(kind, _)| *kind == target)
            .ok_or_else(|| BotError::ForgeApi("thread forge unavailable".into()))?
            .1;
        let item: serde_json::Value = request.send().await?.error_for_status()?.json().await?;
        let (id, link) = if forge == ForgeKind::GitLab {
            ("iid", "web_url")
        } else {
            ("number", "html_url")
        };
        let url = item[link].as_str().and_then(|link| Url::parse(link).ok());
        let matches = if target == ForgeKind::Forgejo {
            // The API may run on loopback. Check the returned public link
            // against the configured web origin and installation subpath.
            self.config
                .forges
                .forgejo
                .as_ref()
                .and_then(|cfg| Url::parse(cfg.web_base()).ok())
                .zip(url)
                .is_some_and(|(base, url)| {
                    let prefix = base.path().trim_end_matches('/');
                    url.origin() == base.origin()
                        && url.path().strip_prefix(prefix).is_some_and(|path| {
                            path.eq_ignore_ascii_case(&format!("/{repo}/{endpoint}/{number}"))
                        })
                })
        } else {
            let kind = if pull {
                crate::location::LocationKind::PullRequest
            } else {
                crate::location::LocationKind::Issue
            };
            url.and_then(|url| ForgeLocation::parse_for(&url, forge).ok())
                .is_some_and(|loc| {
                    loc.number == Some(number)
                        && loc.kind == kind
                        && loc.repository().eq_ignore_ascii_case(repo)
                })
        };
        if item[id] != number || !matches {
            return Err(BotError::ForgeApi("unverified thread identity".into()));
        }
        Ok(item)
    }

    async fn pull_details(&self, repository: &str, number: u64) -> Result<serde_json::Value> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("forgejo is not configured".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/pulls/{number}",
            cfg.base_url.trim_end_matches('/'),
            repository
        );
        let mut request = self.client.get(url);
        if let Some(token) = &self.forgejo_token {
            request = request.header("Authorization", format!("token {token}"));
        }
        let pr: serde_json::Value = request.send().await?.error_for_status()?.json().await?;
        Ok(pr)
    }

    pub fn new(config: Config) -> Result<Self> {
        let token = config.forges.forgejo.as_ref().and_then(|c| c.token.clone());
        Self::with_forgejo_token(config, token)
    }

    /// Build a client that uses `token` for Forgejo/Gitea requests instead of
    /// the global token.
    pub fn with_forgejo_token(config: Config, token: Option<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("forge-bot/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            config,
            forgejo_token: token,
        })
    }

    async fn issue_state(
        &self,
        message: &ForgeMessage,
        method: reqwest::Method,
        mark: Option<(&str, &str)>,
    ) -> Result<bool> {
        let number = dispatch_number(message)?;
        let patch = method == reqwest::Method::PATCH;
        let mut request = self.issues_request(message, method, &format!("/{number}"))?;
        if patch {
            request = request.json(&serde_json::json!({"state":"closed"}));
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(forge_error(response.status(), "issue state request failed"));
        }
        verified_closed(&response.json().await?, message, number, mark)
    }

    fn comments_request(
        &self,
        message: &ForgeMessage,
        method: reqwest::Method,
    ) -> Result<reqwest::RequestBuilder> {
        let number = message
            .number
            .filter(|n| *n > 0)
            .ok_or_else(|| BotError::ForgeApi("missing issue number".into()))?;
        self.issues_request(message, method, &format!("/{number}/comments"))
    }

    fn issues_request(
        &self,
        parent: &ForgeMessage,
        method: reqwest::Method,
        suffix: &str,
    ) -> Result<reqwest::RequestBuilder> {
        self.repo_request(parent, method, &format!("issues{suffix}"))
    }

    fn repo_request(
        &self,
        parent: &ForgeMessage,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let cfg = self
            .config
            .forges
            .forgejo
            .as_ref()
            .filter(|_| matches!(parent.forge, ForgeKind::Forgejo | ForgeKind::Gitea))
            .ok_or_else(|| BotError::ForgeApi("request needs Forgejo or Gitea".into()))?;
        let token = self
            .forgejo_token
            .as_ref()
            .ok_or_else(|| BotError::ForgeApi("Forgejo token missing".into()))?;
        let url = format!(
            "{}/api/v1/repos/{}/{path}",
            cfg.base_url.trim_end_matches('/'),
            parent.repository
        );
        Ok(self
            .client
            .request(method, url)
            .header("Authorization", format!("token {token}")))
    }

    async fn find_comment(
        &self,
        message: &ForgeMessage,
        logins: &[&str],
        marker: &str,
        inline: Option<&ReviewCommentTarget>,
    ) -> Result<bool> {
        let mut page = 1u64;
        let mut seen = std::collections::HashSet::new();
        loop {
            let request = if let Some(target) = inline {
                let number = message
                    .number
                    .ok_or_else(|| BotError::ForgeApi("missing PR number".into()))?;
                self.repo_request(
                    message,
                    reqwest::Method::GET,
                    &format!("pulls/{number}/reviews/{}/comments", target.review_id),
                )?
            } else {
                self.comments_request(message, reqwest::Method::GET)?
            };
            let response = request
                .query(&[("page", page)])
                .send()
                .await?
                .error_for_status()?;
            let next = next_comment_page(&response)?;
            let total = response
                .headers()
                .get("x-total-count")
                .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
            let comments: Vec<serde_json::Value> = response.json().await?;
            if comments.iter().any(|comment| {
                logins
                    .iter()
                    .any(|login| authored_marker(comment, login, marker))
                    && inline.is_none_or(|target| {
                        crate::forge::forgejo::review_reply_target_with_id(
                            comment,
                            Some(target.review_id),
                        )
                        .as_ref()
                            == Some(&message.reply_target)
                    })
            }) {
                return Ok(true);
            }
            if comments.is_empty() {
                return Ok(false);
            }

            // Forgejo can ignore page and return the entire conversation.
            // A nonempty response alone is not evidence of another page.
            let previous = seen.len();
            for comment in comments {
                seen.insert(comment.get("id").cloned().unwrap_or(comment));
            }
            let Some(candidate) = next.or_else(|| {
                total
                    .filter(|count| *count > seen.len())
                    .and_then(|_| page.checked_add(1))
            }) else {
                return Ok(false);
            };
            if candidate <= page || seen.len() == previous {
                // An incomplete scan cannot establish that a POST is safe.
                return Err(BotError::ForgeApi(
                    "comment pagination made no progress".into(),
                ));
            }
            page = candidate;
        }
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
        let mut req = self
            .client
            .patch(&url)
            .json(&serde_json::json!({ "body": body }));
        if let Some(token) = &self.forgejo_token {
            req = req.header("Authorization", format!("token {token}"));
        }
        send(req).await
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
        let mut req = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": body }));
        if let Some(token) = &self.forgejo_token {
            req = req.header("Authorization", format!("token {token}"));
        }
        let response = req.send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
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
        let mut req = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "body": body }));
        if let Some(token) = &self.forgejo_token {
            req = req.header("Authorization", format!("token {token}"));
        }
        send(req).await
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
        let mut req = self.client.post(&url).json(&serde_json::json!({
            "body": body,
            "path": target.path,
            "new_position": new_position,
            "old_position": old_position,
            "extra_lines_count": target.extra_lines_count,
        }));
        if let Some(token) = &self.forgejo_token {
            req = req.header("Authorization", format!("token {token}"));
        }
        let response = req.send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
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
    async fn issue(&self, message: &ForgeMessage) -> Result<Option<Issue>> {
        self.read_issue(message).await.map(Some)
    }

    async fn status_issue(&self, message: &ForgeMessage) -> Result<Option<Issue>> {
        self.read_status_issue(message).await.map(Some)
    }

    async fn idle_snapshot(
        &self,
        message: &ForgeMessage,
        reviewer: Option<&str>,
    ) -> Result<Option<(Issue, Vec<IssueComment>)>> {
        if message.is_pull_request {
            self.read_idle_pull(message, reviewer).await
        } else {
            let issue = self.read_issue(message).await?;
            Ok(Some((issue, self.read_issue_comments(message).await?)))
        }
    }

    async fn issues_for(&self, message: &ForgeMessage, relation: Issues) -> Result<Vec<Issue>> {
        self.read_issues(message, relation).await
    }
    async fn add_dependency(&self, issue: &ForgeMessage, number: u64) -> Result<()> {
        self.post_dependency(issue, number).await
    }
    async fn issue_timeline(&self, message: &ForgeMessage) -> Result<IssueTimeline> {
        self.read_timeline(message).await
    }
    async fn graph_page(
        &self,
        message: &ForgeMessage,
        relation: Issues,
        page: u64,
        seen: usize,
    ) -> Result<GraphPage> {
        self.read_graph_page(message, relation, page, seen).await
    }
    async fn conversation(&self, message: &ForgeMessage) -> Result<Vec<(String, String)>> {
        Ok(self
            .issue_comments(message)
            .await?
            .into_iter()
            .map(|comment| (comment.author, comment.body))
            .collect())
    }
    async fn issue_comments(&self, message: &ForgeMessage) -> Result<Vec<IssueComment>> {
        self.read_issue_comments(message).await
    }
    async fn check_approved_pull(
        &self,
        message: &ForgeMessage,
        pr: u64,
        reviewer: &str,
        event: MergeEvent<'_>,
    ) -> Result<PullDecision> {
        self.try_merge(message, pr, reviewer, event).await
    }
    async fn approved_merge(
        &self,
        message: &ForgeMessage,
        pr: u64,
        reviewer: &str,
        check: MergeCheck,
    ) -> Result<Option<(u64, String)>> {
        self.reviewed_merge(message, pr, reviewer, check).await
    }
    async fn assign_child(&self, child: &ForgeMessage, caller: &str, worker: &str) -> Result<()> {
        self.assign(child, worker, Some(caller)).await
    }

    async fn assign_work(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        caller: &str,
        callee: &str,
    ) -> Result<()> {
        self.bind_work(parent, child, caller, callee).await
    }

    async fn post_issue_comment(&self, message: &ForgeMessage, body: &str) -> Result<()> {
        let request = self.comments_request(message, reqwest::Method::POST)?;
        send(request.json(&serde_json::json!({"body":body}))).await
    }

    async fn has_reply(&self, message: &ForgeMessage, login: &str, marker: &str) -> Result<bool> {
        let inline = match &message.reply_target {
            ReplyTarget::ReviewComment(target) if target.line != 0 => Some(target),
            _ => None,
        };
        self.find_comment(message, &[login], marker, inline).await
    }

    async fn has_issue_comment(
        &self,
        message: &ForgeMessage,
        login: &str,
        marker: &str,
    ) -> Result<bool> {
        self.find_comment(message, &[login], marker, None).await
    }

    async fn has_issue_comment_from(
        &self,
        message: &ForgeMessage,
        logins: &[&str],
        marker: &str,
    ) -> Result<bool> {
        self.find_comment(message, logins, marker, None).await
    }

    async fn create_issue(&self, parent: &ForgeMessage, title: &str, body: &str) -> Result<u64> {
        let response = self
            .issues_request(parent, reqwest::Method::POST, "")?
            .json(&serde_json::json!({"title":title,"body":body}))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(forge_error(response.status(), "issue creation failed"));
        }
        let issue: serde_json::Value = response.json().await?;
        issue["number"]
            .as_u64()
            .ok_or_else(|| BotError::ForgeApi("missing issue number".into()))
    }

    async fn issue_closed(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        login: &str,
        marker: &str,
    ) -> Result<bool> {
        child_number(parent, child)?;
        self.issue_state(child, reqwest::Method::GET, Some((login, marker)))
            .await
    }

    async fn close_dispatch(
        &self,
        message: &ForgeMessage,
        work: Option<(&str, &str)>,
    ) -> Result<()> {
        if self
            .issue_state(message, reqwest::Method::GET, work)
            .await?
            || self
                .issue_state(message, reqwest::Method::PATCH, work)
                .await?
        {
            return Ok(());
        }
        Err(BotError::ForgeApi("issue still open".into()))
    }

    async fn close_issue(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        login: &str,
        marker: &str,
        halt: Option<&str>,
    ) -> Result<()> {
        child_number(parent, child)?;
        if let Some(note) = halt {
            self.issue_closed(parent, child, login, marker).await?;
            return record_halt(self, child, login, note).await;
        }
        self.close_dispatch(child, Some((login, marker))).await
    }

    async fn recover_issue(&self, parent: &ForgeMessage, login: &str, marker: &str) -> Result<u64> {
        let mut found = None;
        let ambiguous = || BotError::ForgeApi("could not uniquely recover Navigator issue".into());
        for page in 1.. {
            let issues: Vec<serde_json::Value> = self
                .issues_request(parent, reqwest::Method::GET, "")?
                .query(&[
                    ("state", "all"),
                    ("type", "issues"),
                    ("created_by", login),
                    ("page", &page.to_string()),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if issues.is_empty() {
                break;
            }
            for issue in issues {
                if authored_by(&issue, login)
                    && issue["pull_request"].is_null()
                    && issue["body"].as_str().and_then(|body| body.lines().last()) == Some(marker)
                {
                    if found.is_some() {
                        return Err(ambiguous());
                    }
                    found = Some(issue["number"].as_u64().ok_or_else(ambiguous)?);
                }
            }
        }
        found.ok_or_else(ambiguous)
    }

    async fn thread_closed(
        &self,
        forge: ForgeKind,
        repo: &str,
        number: u64,
        pull: bool,
    ) -> Result<bool> {
        let item = self.verified_thread(forge, repo, number, pull).await?;
        Ok(item["state"] == "closed"
            || (forge == ForgeKind::GitLab && pull && item["state"] == "merged"))
    }

    async fn repository_exists(&self, repository: &str) -> Result<bool> {
        let requests = self.repository_requests(repository, "");
        if requests.is_empty() {
            return Err(BotError::ForgeApi("no forge is configured".into()));
        }
        let mut failure = None;
        for (_, request) in requests {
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
        let pr = self.pull_details(&message.repository, number).await?;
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
    async fn close_dispatch(&self, message: &ForgeMessage, _: Option<(&str, &str)>) -> Result<()> {
        dispatch_number(message).map(|_| ())
    }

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
    issues: std::sync::Mutex<Vec<(String, String, String)>>,
    closed: std::sync::Mutex<Vec<u64>>,
    comments: std::sync::Mutex<Vec<(Url, String)>>,
}

impl RecordingForgeApi {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issues(&self) -> Vec<(String, String)> {
        self.issues
            .lock()
            .unwrap()
            .iter()
            .map(|(_, title, body)| (title.clone(), body.clone()))
            .collect()
    }

    pub fn mark_closed(&self, number: u64) {
        let mut closed = self.closed.lock().unwrap();
        if !closed.contains(&number) {
            closed.push(number);
        }
    }

    pub fn closed_issues(&self) -> Vec<u64> {
        self.closed.lock().unwrap().clone()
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
    async fn assign_work(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        _: &str,
        _: &str,
    ) -> Result<()> {
        child_number(parent, child).map(|_| ())
    }
    async fn has_issue_comment(
        &self,
        message: &ForgeMessage,
        _login: &str,
        marker: &str,
    ) -> Result<bool> {
        Ok(self
            .comments()
            .iter()
            .any(|(url, body)| url == &message.location && comment_has_marker(body, marker)))
    }

    async fn create_issue(&self, parent: &ForgeMessage, title: &str, body: &str) -> Result<u64> {
        let mut issues = self.issues.lock().unwrap();
        issues.push((parent.repository.clone(), title.to_owned(), body.to_owned()));
        Ok(100 + issues.len() as u64)
    }

    async fn issue_closed(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        _login: &str,
        marker: &str,
    ) -> Result<bool> {
        let number = child_number(parent, child)?;
        if !self
            .issues
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .any(|(i, (repo, _, body))| {
                101 + i as u64 == number
                    && repo == &parent.repository
                    && body.lines().last() == Some(marker)
            })
        {
            return Err(BotError::ForgeApi("unverified Navigator issue".into()));
        }
        Ok(self.closed.lock().unwrap().contains(&number))
    }

    async fn close_issue(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        login: &str,
        marker: &str,
        halt: Option<&str>,
    ) -> Result<()> {
        self.issue_closed(parent, child, login, marker).await?;
        if let Some(note) = halt {
            return record_halt(self, child, login, note).await;
        }
        self.close_dispatch(child, None).await
    }

    async fn close_dispatch(
        &self,
        message: &ForgeMessage,
        work: Option<(&str, &str)>,
    ) -> Result<()> {
        let number = dispatch_number(message)?;
        if let Some((login, marker)) = work {
            let mut parent = message.clone();
            parent.number = None;
            self.issue_closed(&parent, message, login, marker).await?;
        }
        self.mark_closed(number);
        Ok(())
    }

    async fn recover_issue(
        &self,
        parent: &ForgeMessage,
        _login: &str,
        marker: &str,
    ) -> Result<u64> {
        let matches: Vec<_> = self
            .issues
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, (repo, _, body))| {
                repo == &parent.repository && body.lines().last() == Some(marker)
            })
            .map(|(i, _)| 101 + i as u64)
            .collect();
        match matches.as_slice() {
            [number] => Ok(*number),
            _ => Err(BotError::ForgeApi("ambiguous issue".into())),
        }
    }

    async fn post_comment(&self, location: &Url, body: &str) -> Result<()> {
        self.comments
            .lock()
            .expect("recording forge api mutex poisoned")
            .push((location.clone(), body.to_owned()));
        Ok(())
    }
}

/// Extract only the page number so the authenticated request stays on the
/// configured forge and the original repository and issue.
fn next_comment_page(response: &reqwest::Response) -> Result<Option<u64>> {
    let invalid = || BotError::ForgeApi("invalid next comment page".into());
    for header in response.headers().get_all(reqwest::header::LINK) {
        for link in header.to_str().map_err(|_| invalid())?.split(',') {
            let mut fields = link.split(';');
            let target = fields.next().unwrap_or_default().trim();
            if fields.any(|field| matches!(field.trim(), "rel=\"next\"" | "rel=next")) {
                let url = response
                    .url()
                    .join(target.trim_matches(['<', '>']))
                    .map_err(|_| invalid())?;
                let page = url
                    .query_pairs()
                    .find(|(key, _)| key == "page")
                    .and_then(|(_, value)| value.parse().ok())
                    .ok_or_else(invalid)?;
                return Ok(Some(page));
            }
        }
    }
    response
        .headers()
        .get("x-next-page")
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid)
        })
        .transpose()
}

async fn record_halt(
    api: &dyn ForgeApi,
    child: &ForgeMessage,
    login: &str,
    note: &str,
) -> Result<()> {
    let marker = note
        .lines()
        .last()
        .ok_or_else(|| BotError::ForgeApi("missing Navigator halt marker".into()))?;
    if !api.has_issue_comment(child, login, marker).await? {
        api.post_issue_comment(child, note).await?;
    }
    Ok(())
}

fn comment_has_marker(body: &str, marker: &str) -> bool {
    // Agent-authored prose can quote a marker on a line of its own.
    // Only the dispatcher appends the last line of a published comment.
    body.lines().last() == Some(marker)
        // Older child halt notes put the marker after the reason on one line.
        || (marker.starts_with("<!-- forge-bot:navigator:")
            && marker.ends_with(":halt -->")
            && body.trim_end().strip_suffix(marker).is_some_and(|prefix| prefix.ends_with(". ")))
}

fn dispatch_number(message: &ForgeMessage) -> Result<u64> {
    message
        .number
        .filter(|n| *n > 0 && !message.is_pull_request && message.forge == ForgeKind::Forgejo)
        .ok_or_else(|| BotError::ForgeApi("expected a Forgejo issue".into()))
}

fn verified_closed(
    issue: &serde_json::Value,
    parent: &ForgeMessage,
    number: u64,
    mark: Option<(&str, &str)>,
) -> Result<bool> {
    if issue["number"] != number
        || !issue["pull_request"].is_null()
        || !issue["repository"]["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(&parent.repository))
        || mark.is_some_and(|(login, marker)| {
            !authored_by(issue, login)
                || issue["body"].as_str().and_then(|body| body.lines().last()) != Some(marker)
        })
    {
        return Err(BotError::ForgeApi("unverified issue".into()));
    }
    match issue["state"].as_str() {
        Some("closed") => Ok(true),
        Some("open") => Ok(false),
        _ => Err(BotError::ForgeApi("unknown issue state".into())),
    }
}

fn child_number(parent: &ForgeMessage, child: &ForgeMessage) -> Result<u64> {
    child
        .number
        .filter(|n| {
            *n > 0
                && Some(*n) != parent.number
                && !child.is_pull_request
                && child.forge == parent.forge
                && child.repository == parent.repository
        })
        .ok_or_else(|| BotError::ForgeApi("invalid Navigator child".into()))
}

fn authored_by(item: &serde_json::Value, login: &str) -> bool {
    item["user"]["login"]
        .as_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(login))
}

fn authored_marker(item: &serde_json::Value, login: &str, marker: &str) -> bool {
    authored_by(item, login)
        && item["body"]
            .as_str()
            .is_some_and(|body| comment_has_marker(body, marker))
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
    async fn idle_pull_checks_repository_state_merge_and_original_review() {
        use axum::{Json, Router, routing::get};
        use serde_json::json;
        let mut request = review_message();
        let body = request.body.clone();
        let pull = |axum::extract::Path(n): axum::extract::Path<u64>| async move {
            let repo = if n == 23 { "other/project" } else { "a/b" };
            let state = if n == 24 { "unknown" } else { "open" };
            Json(json!({
                "number": n, "base": {"repo": {"full_name": repo}},
                "state": state, "merged": n == 25
            }))
        };
        let comments = move || async move {
            Json(json!([{"id":9039, "user":{"login":"shylock"}, "body":body}]))
        };
        let app = Router::new()
            .route("/api/v1/repos/a/b/pulls/{n}", get(pull))
            .route(
                "/api/v1/repos/a/b/issues/22/comments",
                get(|| async { Json(json!([])) }),
            )
            .route(
                "/api/v1/repos/a/b/pulls/22/reviews/103/comments",
                get(comments),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            token: Some("test".into()),
            ..Default::default()
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpForgeApi::new(config).unwrap();
        assert!(
            !api.idle_snapshot(&request, None)
                .await
                .unwrap()
                .unwrap()
                .0
                .closed
        );
        request.body.push_str(" edited");
        assert!(api.idle_snapshot(&request, None).await.unwrap().is_none());
        for number in [23, 24] {
            request.number = Some(number);
            assert!(api.idle_snapshot(&request, None).await.is_err());
        }
        request.number = Some(25);
        assert!(
            api.idle_snapshot(&request, None)
                .await
                .unwrap()
                .unwrap()
                .0
                .closed
        );
        server.abort();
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
    async fn reply_recovery_checks_inline_thread_and_author() {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route(
            "/api/v1/repos/a/b/pulls/22/reviews/103/comments",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "token reviewer-token");
                Json(serde_json::json!([
                    {"user":{"login":"reviewer"}, "path":"src/agent/registry.rs", "position":30, "body":"done\nmarker"},
                    {"user":{"login":"reviewer"}, "path":"src/agent/registry.rs", "position":31, "body":"other-line"},
                    {"user":{"login":"other"}, "path":"src/agent/registry.rs", "position":30, "body":"wrong-user"}
                ]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpForgeApi::with_forgejo_token(config, Some("reviewer-token".into())).unwrap();
        for marker in ["marker", "other-line", "wrong-user"] {
            assert_eq!(
                api.has_reply(&review_message(), "reviewer", marker)
                    .await
                    .unwrap(),
                marker == "marker"
            );
        }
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
    async fn thread_closure_checks_the_configured_forge_and_object() {
        use axum::{Json, Router, routing::get};
        let app = Router::new()
            .route("/api/v1/repos/a/b/issues/7", get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "token agent");
                Json(serde_json::json!({"number":7,"state":"closed","assignees":[],"html_url":"https://forge/site/a/b/issues/7"}))
            }))
            .route("/api/v1/repos/a/b/issues/8", get(|| async {
                Json(serde_json::json!({"number":8,"state":"closed","html_url":"https://other/site/a/b/issues/8"}))
            }))
            .route("/repos/a/b/issues/22", get(|| async {
                Json(serde_json::json!({"number":22,"state":"open","html_url":"http://forge/a/b/issues/22","assignees":[{"login":"agent"}]}))
            }))
            .route("/api/v4/projects/{project}/issues/22", get(|| async {
                Json(serde_json::json!({"iid":22,"state":"opened","web_url":"http://forge/a/b/c/-/issues/22","assignees":[{"username":"agent"}]}))
            }))
            .route("/repos/a/b/pulls/7", get(|| async {
                Json(serde_json::json!({"number":7,"state":"closed","html_url":"http://forge/a/b/pull/7"}))
            }))
            .route("/repos/a/b/issues/7", get(|| async {
                Json(serde_json::json!({"number":7,"state":"closed","html_url":"http://forge/a/c/issues/7"}))
            }))
            .route("/api/v4/projects/{project}/merge_requests/7", get(|| async {
                Json(serde_json::json!({"iid":7,"state":"merged","web_url":"http://forge/a/b/c/-/merge_requests/7"}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = config_with(
            Some(ForgejoConfig {
                web_url: Some("https://forge/site/".into()),
                base_url: base_url.clone(),
                ..Default::default()
            }),
            Some(crate::config::GithubConfig {
                base_url: base_url.clone(),
                ..Default::default()
            }),
            Some(crate::config::GitlabConfig {
                base_url,
                ..Default::default()
            }),
        );
        let api = HttpForgeApi::with_forgejo_token(cfg, Some("agent".into())).unwrap();
        assert!(
            api.thread_closed(ForgeKind::Gitea, "a/b", 7, false)
                .await
                .unwrap()
        );
        assert!(
            api.thread_closed(ForgeKind::Forgejo, "a/b", 8, false)
                .await
                .is_err()
        );
        assert!(
            api.thread_closed(ForgeKind::GitHub, "a/b", 7, true)
                .await
                .unwrap()
        );
        assert!(
            api.thread_closed(ForgeKind::GitHub, "a/b", 7, false)
                .await
                .is_err()
        );
        assert!(
            api.thread_closed(ForgeKind::GitLab, "a/b/c", 7, true)
                .await
                .unwrap()
        );
        for (forge, repository, number, closed) in [
            (ForgeKind::Gitea, "a/b", 7, true),
            (ForgeKind::GitHub, "a/b", 22, false),
            (ForgeKind::GitLab, "a/b/c", 22, false),
        ] {
            let request = ForgeMessage {
                forge,
                repository: repository.into(),
                number: Some(number),
                ..issue_message()
            };
            let issue = api.status_issue(&request).await.unwrap().unwrap();
            assert_eq!(issue.closed, closed);
            assert_eq!(issue.assigned_to("agent"), !closed);
        }
        server.abort();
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
    #[tokio::test]
    async fn navigator_issue_creation_and_marker_recovery_use_only_the_addressed_account() {
        use axum::{Json, Router, extract::Query, http::HeaderMap, routing::post};
        let create = post(
            |headers: HeaderMap, Json(issue): Json<serde_json::Value>| async move {
                assert_eq!(headers["authorization"], "token navigator-token");
                assert_eq!(issue["body"], "marker");
                if issue["title"] == "denied" {
                    return Err(axum::http::StatusCode::FORBIDDEN);
                }
                Ok(Json(serde_json::json!({"number": 42})))
            },
        );
        let routes = create.get(
            |headers: HeaderMap,
             Query(params): Query<std::collections::HashMap<String, String>>| async move {
                assert_eq!(headers["authorization"], "token navigator-token");
                Json(match params["page"].as_str() {
                    "1" => serde_json::json!([
                        {"number":41,"body":"marker","user":{"login":"other"}},
                        {"number":42,"body":"goal\nmarker","user":{"login":"nav"}},
                        {"number":44,"body":"marker\ngoal","user":{"login":"nav"}},
                        {"number":45,"body":"marker","pull_request":{},"user":{"login":"nav"}}
                    ]),
                    "2" => serde_json::json!([{"number":43,"body":"goal","user":{"login":"nav"}}]),
                    _ => serde_json::json!([]),
                })
            },
        );
        let app = Router::new().route("/api/v1/repos/a/b/issues", routes);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut cfg = Config::default();
        cfg.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{addr}"),
            token: Some("global".into()),
            ..Default::default()
        });
        let api = HttpForgeApi::with_forgejo_token(cfg, Some("navigator-token".into())).unwrap();
        let parent = issue_message();
        assert_eq!(
            api.create_issue(&parent, "new", "marker").await.unwrap(),
            42
        );
        assert!(
            api.create_issue(&parent, "denied", "marker")
                .await
                .unwrap_err()
                .is_permission_denied()
        );
        assert_eq!(
            api.recover_issue(&parent, "nav", "marker").await.unwrap(),
            42
        );
        for marker in ["goal", "missing"] {
            assert!(api.recover_issue(&parent, "nav", marker).await.is_err());
        }
        server.abort();
    }

    #[tokio::test]
    async fn navigator_closes_only_verified_issues_and_confirms_the_result() {
        use axum::{
            Json, Router,
            http::{HeaderMap, StatusCode},
            routing::get,
        };
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        let original = json!({
            "number":42, "repository":{"full_name":"a/b"}, "user":{"login":"NAV"},
            "body":"goal\nmarker", "state":"open"
        });
        let issue = Arc::new(Mutex::new(original.clone()));
        let read = issue.clone();
        let write = issue.clone();
        let patches = Arc::new(Mutex::new(0));
        let writes = patches.clone();
        let routes = get(move |headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "token navigator-token");
            Json(read.lock().unwrap().clone())
        })
        .patch(
            move |headers: HeaderMap, Json(data): Json<Value>| async move {
                assert_eq!(headers["authorization"], "token navigator-token");
                assert_eq!(data, json!({"state":"closed"}));
                let mut count = writes.lock().unwrap();
                *count += 1;
                let mut issue = write.lock().unwrap();
                match *count {
                    1 => return Err(StatusCode::FORBIDDEN),
                    2 => (), // An HTTP success alone cannot confirm the close.
                    _ => issue["state"] = json!("closed"),
                }
                Ok(Json(issue.clone()))
            },
        );
        let app = Router::new().route("/api/v1/repos/a/b/issues/42", routes);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = Config::default();
        cfg.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            token: Some("global".into()),
            ..Default::default()
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpForgeApi::with_forgejo_token(cfg, Some("navigator-token".into())).unwrap();
        let parent = issue_message();
        let mut child = parent.clone();
        child.number = Some(42);
        assert!(
            api.close_issue(&parent, &parent, "nav", "marker", None)
                .await
                .is_err()
        );
        let close = || api.close_issue(&parent, &child, "nav", "marker", None);
        for (key, value) in [
            ("number", json!(43)),
            ("repository", json!({"full_name":"a/c"})),
            ("user", json!({"login":"other"})),
            ("body", json!("goal\nmarker-extra")),
            ("body", json!("marker\nother-marker")),
            ("pull_request", json!({})),
            ("state", Value::Null),
        ] {
            let mut changed = original.clone();
            changed[key] = value;
            *issue.lock().unwrap() = changed;
            assert!(close().await.is_err());
        }
        assert_eq!(*patches.lock().unwrap(), 0);
        *issue.lock().unwrap() = original;
        assert!(close().await.unwrap_err().is_permission_denied());
        assert!(close().await.is_err());
        close().await.unwrap();
        close().await.unwrap();
        assert_eq!(*patches.lock().unwrap(), 3);
        // The dispatch belongs to the assigned agent, even on an issue
        // authored by someone else. Already closed needs no second PATCH.
        api.close_dispatch(&child, None).await.unwrap();
        let mut pr = child.clone();
        pr.is_pull_request = true;
        assert!(api.close_dispatch(&pr, None).await.is_err());
        for (key, value) in [
            ("number", json!(43)),
            ("repository", json!({"full_name":"a/c"})),
            ("pull_request", json!({})),
            ("state", json!("unknown")),
        ] {
            let saved = issue.lock().unwrap().clone();
            issue.lock().unwrap()[key] = value;
            assert!(api.close_dispatch(&child, None).await.is_err());
            *issue.lock().unwrap() = saved;
        }
        assert_eq!(*patches.lock().unwrap(), 3);
        issue.lock().unwrap()["state"] = json!("open");
        api.close_dispatch(&child, None).await.unwrap();
        assert_eq!(*patches.lock().unwrap(), 4);
        server.abort();
    }

    #[test]
    fn navigator_halt_marker_matches_only_the_author_and_step_even_for_legacy_notes() {
        let marker = "<!-- forge-bot:navigator:sequence:1:1:halt -->";
        for body in [
            format!("cancelled. {marker}"),
            format!("unknown reason.\n\n{marker}"),
        ] {
            let note = serde_json::json!({"user":{"login":"NAV"}, "body":body});
            assert!(authored_marker(&note, "nav", marker));
            assert!(!authored_marker(&note, "other", marker));
            assert!(!authored_marker(
                &note,
                "nav",
                &marker.replace(":1:halt", ":2:halt")
            ));
        }
    }

    #[tokio::test]
    async fn navigator_follows_explicit_comment_pages_and_rejects_repeated_ids() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            routing::get,
        };
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let comments = get(
            move |Path(issue): Path<u64>, Query(query): Query<HashMap<String, u64>>| {
                let page = query["page"];
                log.lock().unwrap().push((issue, page));
                async move {
                    let header = match (issue, page) {
                        (22, 1) => (
                            "link",
                            r#"<https://other.test/?page=9>; rel="last", <?page=3>; rel="next""#,
                        ),
                        (22, 3) => ("x-next-page", "4"),
                        (23, _) => ("x-total-count", "2"),
                        (24, _) => ("x-total-count", "5"),
                        _ => ("x-total-count", "1"),
                    };
                    let id = if issue == 24 { 1 } else { page };
                    let login = if page == 1 { "other" } else { "nav" };
                    (
                        [header],
                        Json(
                            serde_json::json!([{"id":id,"user":{"login":login},"body":format!("marker-{page}")}]),
                        ),
                    )
                }
            },
        );
        let app = Router::new().route("/api/v1/repos/a/b/issues/{issue}/comments", comments);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::default();
        config.forges.forgejo = Some(ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            token: Some("navigator".into()),
            ..Default::default()
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpForgeApi::new(config).unwrap();
        let mut message = issue_message();
        tokio::time::timeout(Duration::from_secs(2), async {
            assert!(
                api.has_issue_comment(&message, "nav", "marker-4")
                    .await
                    .unwrap()
            );
            message.number = Some(23);
            assert!(
                api.has_issue_comment(&message, "nav", "marker-2")
                    .await
                    .unwrap()
            );
            message.number = Some(24);
            assert!(matches!(
                api.has_issue_comment(&message, "nav", "missing").await,
                Err(BotError::ForgeApi(_))
            ));
            message.number = Some(25);
            assert!(
                !api.has_issue_comment(&message, "nav", "marker-1")
                    .await
                    .unwrap()
            );
        })
        .await
        .expect("comment pagination stalled");
        assert_eq!(
            *requests.lock().unwrap(),
            [
                (22, 1),
                (22, 3),
                (22, 4),
                (23, 1),
                (23, 2),
                (24, 1),
                (24, 2),
                (25, 1)
            ]
        );
        server.abort();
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
    async fn mixed_repositories_are_partial_only_for_graph_reads() {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route(
            "/api/v1/repos/a/b/issues/22/dependencies",
            get(|| async {
                Json(serde_json::json!([
                    {"number": 1, "repository": {"full_name": "a/b"}, "state": "open"},
                    {"number": 2, "repository": {"full_name": "other/repo"}, "state": "closed"},
                ]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let forgejo = ForgejoConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            token: Some("test".into()),
            ..Default::default()
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = HttpForgeApi::new(config_with(Some(forgejo), None, None)).unwrap();
        let message = issue_message();
        let page = api
            .graph_page(&message, Issues::Dependencies, 1, 0)
            .await
            .unwrap();
        assert_eq!(page.issues[0].as_ref().unwrap().number, 1);
        assert!(page.issues[1].is_err());
        assert!(
            api.issues_for(&message, Issues::Dependencies)
                .await
                .is_err()
        );
        server.abort();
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
