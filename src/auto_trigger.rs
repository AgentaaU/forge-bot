//! Signed Forgejo events for CI failures and stale pull requests.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;
use url::Url;

use crate::config::{Config, ForgejoConfig};
use crate::error::{BotError, Result};
use crate::forge::{ForgeMessage, ReplyTarget, forgejo_issue_ref};
use crate::forge_api::{HttpForgeApi, MergeEvent};
use crate::location::ForgeKind;
use crate::mention::Mention;
use crate::session::Dispatcher;

const MAX_SEEN: usize = 4096;

/// Synthetic author recorded on messages that a signed forge event starts
/// without a user mention. The queue uses it to word its acknowledgement as an
/// automatic trigger instead of implying a human mentioned the bot.
pub(crate) const AUTO_TRIGGER_AUTHOR: &str = "forgejo-event";

pub(crate) struct AutoTrigger {
    client: reqwest::Client,
    path: PathBuf,
    seen: Mutex<Seen>,
}

#[derive(Clone, Default)]
struct Seen {
    order: VecDeque<String>,
    keys: HashSet<String>,
}

impl Seen {
    fn insert(&mut self, key: String) -> bool {
        if !self.keys.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_SEEN {
            if let Some(old) = self.order.pop_front() {
                self.keys.remove(&old);
            }
        }
        true
    }
}

impl AutoTrigger {
    pub(crate) fn new(config: &Config) -> Self {
        let path = crate::config::expand_tilde(&config.session.dir).join("auto-triggers.json");
        let mut seen = Seen::default();
        if let Ok(raw) = std::fs::read(&path) {
            match serde_json::from_slice::<Vec<String>>(&raw) {
                Ok(keys) => {
                    for key in keys {
                        seen.insert(key);
                    }
                }
                Err(error) => tracing::warn!(%error, "ignoring invalid auto-trigger state"),
            }
        }
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("HTTP client configuration is valid"),
            path,
            seen: Mutex::new(seen),
        }
    }

    pub(crate) async fn handle(
        &self,
        config: &Config,
        dispatcher: &Dispatcher,
        event: &str,
        body: &[u8],
    ) -> Result<usize> {
        if !matches!(event, "action_run_failure" | "pull_request" | "push") {
            return Ok(0);
        }
        let payload: Value = serde_json::from_slice(body)?;
        let repo = if event == "action_run_failure" {
            payload.pointer("/run/repository/full_name")
        } else {
            payload.pointer("/repository/full_name")
        }
        .and_then(Value::as_str)
        .unwrap_or_default();
        if repo.is_empty() || !dispatcher.policy().repo_in_scope(repo) {
            return Ok(0);
        }
        if event == "action_run_failure" && !dispatcher.policy().has_allowlist() {
            return Ok(0);
        }
        let Some(forgejo) = config.forges.forgejo.as_ref() else {
            return Ok(0);
        };
        // Mentionless execution requires an authenticated delivery.
        if forgejo.webhook_secret.as_deref().is_none_or(str::is_empty) {
            return Ok(0);
        }
        match event {
            "action_run_failure" => self.ci_failure(forgejo, repo, &payload, dispatcher).await,
            "pull_request" | "push" => {
                self.stale_pulls(forgejo, repo, event, &payload, dispatcher)
                    .await
            }
            _ => Ok(0),
        }
    }

    async fn ci_failure(
        &self,
        forgejo: &ForgejoConfig,
        repo: &str,
        payload: &Value,
        dispatcher: &Dispatcher,
    ) -> Result<usize> {
        let Some(run) = payload.get("run") else {
            return Ok(0);
        };
        let (Some(run_id), Some(run_sha)) = (
            run.get("id").and_then(Value::as_i64),
            run.get("commit_sha").and_then(Value::as_str),
        ) else {
            return Ok(0);
        };
        let trigger: Value = run
            .get("event_payload")
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or(Value::Null);
        let number = trigger
            .pointer("/pull_request/number")
            .and_then(Value::as_u64);
        let (base, token) = default_api(forgejo, dispatcher)?;
        let candidates = if let Some(number) = number {
            vec![number]
        } else {
            self.open_prs(base, token, repo)
                .await?
                .iter()
                .filter_map(|pr| pr.get("number").and_then(Value::as_u64))
                .collect()
        };
        let mut accepted = 0;
        for number in candidates {
            let pr = self.get_pr(base, token, repo, number).await?;
            if dispatcher
                .authorize_pr_author(repo, pr_author(&pr))
                .is_err()
            {
                continue;
            }
            if pr.get("state").and_then(Value::as_str) != Some("open") {
                continue;
            }
            let head = pr.pointer("/head/sha").and_then(Value::as_str);
            let event_head = trigger
                .pointer("/pull_request/head/sha")
                .and_then(Value::as_str);
            if head.is_none() || (head != Some(run_sha) && head != event_head) {
                continue; // A newer push already superseded this failure.
            }
            let key = format!("ci:{repo}:{run_id}:{number}");
            let run_url = run
                .get("html_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let instruction = format!(
                "Investigate and fix the failed Forgejo Actions run {run_id} for this pull request. Run: {run_url}. Verify the fix and update the branch."
            );
            let message =
                auto_message(base, repo, number, &pr, "action_run_failure", &instruction)?;
            accepted += self
                .submit(dispatcher, key, message, instruction, pr_author(&pr))
                .await?;
        }
        Ok(accepted)
    }

    async fn stale_pulls(
        &self,
        forgejo: &ForgejoConfig,
        repo: &str,
        event: &str,
        payload: &Value,
        dispatcher: &Dispatcher,
    ) -> Result<usize> {
        let users = dispatcher.identities();
        if users.reviewer_for(&users.default_user().login).is_none() {
            return Ok(0);
        }
        let branch = match event {
            "push" => payload["ref"]
                .as_str()
                .and_then(|r| r.strip_prefix("refs/heads/")),
            "pull_request"
                if payload["action"] == "closed" && payload["pull_request"]["merged"] == true =>
            {
                payload["pull_request"]["base"]["ref"].as_str()
            }
            "pull_request"
                if matches!(
                    payload["action"].as_str(),
                    Some("opened" | "reopened" | "synchronized" | "synchronize" | "edited")
                ) =>
            {
                if let Some(number) = payload["pull_request"]["number"].as_u64() {
                    dispatcher
                        .check_pull(repo, number, MergeEvent::Refresh(None))
                        .await?;
                }
                return Ok(0);
            }
            _ => None,
        };
        let Some(branch) = branch else { return Ok(0) };
        let (base, token) = default_api(forgejo, dispatcher)?;
        let mut failure = None;
        for pr in self.open_prs(base, token, repo).await? {
            if pr["base"]["ref"] == branch
                && let Some(number) = pr["number"].as_u64()
                && let Err(error) = dispatcher
                    .check_pull(repo, number, MergeEvent::Refresh(Some(branch)))
                    .await
            {
                tracing::warn!(%error, repo, number, "could not check stale pull request");
                failure = Some(error);
            }
        }
        // The mention in the reviewer's comment routes any resulting job.
        failure.map_or(Ok(0), Err)
    }

    /// Record `key` as handled and persist the seen set. Returns `false` when
    /// the key was already handled.
    pub(crate) fn remember(&self, key: &str) -> Result<bool> {
        let mut seen = self.seen.lock().expect("auto-trigger state poisoned");
        if seen.keys.contains(key) {
            return Ok(false);
        }
        let mut next = seen.clone();
        next.insert(key.to_owned());
        self.save(&next)?;
        *seen = next;
        Ok(true)
    }

    /// An obsolete dependency update never ran. Allow that work to become
    /// actionable again, e.g. when a temporarily revoked assignment returns.
    pub(crate) fn forget(&self, key: &str) -> Result<()> {
        let mut seen = self.seen.lock().expect("auto-trigger state poisoned");
        if seen.keys.contains(key) {
            let mut next = seen.clone();
            next.keys.remove(key);
            next.order.retain(|stored| stored != key);
            self.save(&next)?;
            *seen = next;
        }
        Ok(())
    }

    fn save(&self, next: &Seen) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec(&next.order)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(tmp, &self.path)?;
        Ok(())
    }

    async fn submit(
        &self,
        dispatcher: &Dispatcher,
        key: String,
        message: ForgeMessage,
        instruction: String,
        pr_author: &str,
    ) -> Result<usize> {
        let mention = Mention {
            ascension: None,
            model: None,
            effort: None,
            agent: None,
            message: instruction,
        };
        // An automatic trigger continues the thread's conversation, so it
        // reuses the adapter the thread last ran instead of the default.
        let agent = dispatcher.auto_trigger_agent(&message);
        let accepted = dispatcher
            .submit_auto(message, mention, &agent, pr_author, key)
            .await?;
        Ok(usize::from(accepted))
    }

    pub(crate) fn is_seen(&self, key: &str) -> bool {
        self.seen
            .lock()
            .expect("auto-trigger state poisoned")
            .keys
            .contains(key)
    }

    async fn get_pr(&self, base: &str, token: &str, repo: &str, number: u64) -> Result<Value> {
        let url = format!("{base}/api/v1/repos/{repo}/pulls/{number}");
        Ok(self
            .get(&url, token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn open_prs(&self, base: &str, token: &str, repo: &str) -> Result<Vec<Value>> {
        let url = format!("{base}/api/v1/repos/{repo}/pulls?state=open");
        HttpForgeApi::collect_pages(100, false, || Ok(self.get(&url, token))).await
    }

    fn get(&self, url: &str, token: &str) -> reqwest::RequestBuilder {
        self.client
            .get(url)
            .header("Authorization", format!("token {token}"))
    }
}

// Only CI recovery and listing PRs need the default user's API token.
// A single-PR refresh uses the reviewer's client.
fn default_api<'a>(
    forgejo: &'a ForgejoConfig,
    dispatcher: &'a Dispatcher,
) -> Result<(&'a str, &'a str)> {
    let token = dispatcher
        .identities()
        .default_user()
        .effective_token(forgejo.token.as_deref())
        .ok_or_else(|| {
            BotError::Config("automatic Forgejo triggers require a Forgejo API token".into())
        })?;
    Ok((forgejo.base_url.trim_end_matches('/'), token))
}

fn pr_author(pr: &Value) -> &str {
    pr.pointer("/user/login")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn auto_message(
    base: &str,
    repo: &str,
    number: u64,
    pr: &Value,
    event: &str,
    instruction: &str,
) -> Result<ForgeMessage> {
    // Prefer the public `html_url` the API returns so every user-facing link
    // (the status page, the agent prompt) points at the web UI rather than the
    // internal API `base_url`.
    let location_text = pr
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{base}/{repo}/pulls/{number}"));
    let location = Url::parse(&location_text).map_err(|error| BotError::InvalidLocation {
        location: location_text,
        reason: error.to_string(),
    })?;
    let body = pr.get("body").and_then(Value::as_str).unwrap_or_default();
    Ok(ForgeMessage {
        forge: ForgeKind::Forgejo,
        location,
        body: instruction.to_owned(),
        author: AUTO_TRIGGER_AUTHOR.into(),
        repository: repo.to_owned(),
        comment_id: None,
        review_id: None,
        number: Some(number),
        is_pull_request: true,
        linked_issue: forgejo_issue_ref(body),
        event: event.to_owned(),
        title: pr.get("title").and_then(Value::as_str).map(str::to_owned),
        reply_target: ReplyTarget::Conversation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn auto_message_prefers_the_public_html_url() {
        let pr = json!({
            "html_url": "https://forgejo.example.com/o/r/pulls/7",
            "title": "t",
            "body": "Fixes #3",
        });
        let message = auto_message(
            "http://127.0.0.1:3000",
            "o/r",
            7,
            &pr,
            "action_run_failure",
            "fix CI",
        )
        .unwrap();
        assert_eq!(
            message.location.as_str(),
            "https://forgejo.example.com/o/r/pulls/7"
        );
    }

    #[test]
    fn auto_message_falls_back_to_the_api_base() {
        let pr = json!({ "title": "t" });
        let message = auto_message(
            "http://127.0.0.1:3000",
            "o/r",
            7,
            &pr,
            "action_run_failure",
            "fix CI",
        )
        .unwrap();
        assert_eq!(
            message.location.as_str(),
            "http://127.0.0.1:3000/o/r/pulls/7"
        );
    }
}
