//! Forgejo issue relationships and review evidence. Always build authenticated
//! URLs locally, including when following pagination and cross references.
use super::*;
use crate::forge::reference;
use reqwest::Method;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Issue {
    pub number: u64,
    pub closed: bool,
    pub closed_at: Option<String>,
    pub assignees: Vec<String>,
    pub author: String,
    pub body: String,
    pub title: Option<String>,
}

#[derive(Clone, Copy)]
pub enum Issues {
    Open,
    /// Candidates only. Verify the exact comment and author before replying.
    ClosureBlockers,
    Dependencies,
    Dependents,
}

impl Issue {
    fn parse(message: &ForgeMessage, value: &Value, expected: Option<u64>) -> Result<Self> {
        let number = value["number"]
            .as_u64()
            .filter(|n| *n > 0 && expected.is_none_or(|x| x == *n))
            .ok_or_else(|| BotError::ForgeApi("incorrect issue number".into()))?;
        let closed = verified_closed(value, message, number, None)?;
        let mut assignees = Vec::new();
        if !value["assignees"].is_null() {
            for user in value["assignees"]
                .as_array()
                .ok_or_else(|| BotError::ForgeApi("invalid assignees".into()))?
            {
                assignees.push(
                    user["login"]
                        .as_str()
                        .ok_or_else(|| BotError::ForgeApi("missing assignee".into()))?
                        .to_owned(),
                );
            }
        }
        Ok(Self {
            number,
            closed,
            assignees,
            closed_at: value["closed_at"].as_str().map(String::from),
            author: value["user"]["login"].as_str().unwrap_or_default().into(),
            body: value["body"].as_str().unwrap_or_default().into(),
            title: value["title"].as_str().map(String::from),
        })
    }

    pub(crate) fn assigned_to(&self, login: &str) -> bool {
        matches!(self.assignees.as_slice(), [user] if login.eq_ignore_ascii_case(user))
    }
}

impl HttpForgeApi {
    async fn pages(&self, message: &ForgeMessage, path: &str) -> Result<Vec<Value>> {
        let timeline = path.ends_with("/timeline");
        let mut page = 1;
        let mut items = Vec::new();
        loop {
            let response = self
                .repo_request(message, Method::GET, path)?
                .query(&[("page", page), ("limit", 50)])
                .send()
                .await?
                .error_for_status()?;
            let next = next_comment_page(&response)?;
            let total = response
                .headers()
                .get("x-total-count")
                .and_then(|h| h.to_str().ok()?.parse::<usize>().ok());
            // Forgejo encodes an empty timeline page as either [] or null
            // with a zero count. Never treat an unconfirmed null as EOF.
            let values: Vec<Value> = if timeline && total == Some(0) {
                response.json::<Option<_>>().await?.unwrap_or_default()
            } else {
                response.json().await?
            };
            let count = values.len();
            if count > 0 && items.last() == values.last() {
                return Err(BotError::ForgeApi("repeated Forgejo page".into()));
            }
            items.extend(values);
            // Timeline counts are page-local. Even a short page without a
            // next link can precede a reopen. Read every page through EOF.
            let Some(next) = next.or_else(|| {
                ((timeline && count > 0)
                    || total.is_some_and(|n| n > items.len())
                    || (total.is_none() && count == 50))
                    .then_some(page + 1)
            }) else {
                return Ok(items);
            };
            if next <= page || count == 0 || (timeline && next != page + 1) {
                return Err(BotError::ForgeApi("invalid Forgejo pagination".into()));
            }
            page = next;
        }
    }

    pub(super) async fn read_issue(&self, message: &ForgeMessage) -> Result<Issue> {
        let n = dispatch_number(message)?;
        let value = self
            .issues_request(message, Method::GET, &format!("/{n}"))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Issue::parse(message, &value, Some(n))
    }

    pub(super) async fn read_issues(
        &self,
        message: &ForgeMessage,
        relation: Issues,
    ) -> Result<Vec<Issue>> {
        let path = match relation {
            Issues::Open => "issues?type=issues&state=open".into(),
            Issues::ClosureBlockers => {
                "issues?type=issues&state=closed&q=%22issue+closure+could+not+be+confirmed%22"
                    .into()
            }
            Issues::Dependencies => format!("issues/{}/dependencies", dispatch_number(message)?),
            Issues::Dependents => format!("issues/{}/blocks", dispatch_number(message)?),
        };
        self.pages(message, &path)
            .await?
            .iter()
            .map(|v| Issue::parse(message, v, None))
            .collect()
    }

    pub(super) async fn issue_comments(
        &self,
        message: &ForgeMessage,
    ) -> Result<Vec<(String, String)>> {
        let number = dispatch_number(message)?;
        Ok(self
            .pages(message, &format!("issues/{number}/comments"))
            .await?
            .into_iter()
            .filter_map(|v| {
                Some((
                    v["user"]["login"].as_str()?.into(),
                    v["body"].as_str()?.into(),
                ))
            })
            .collect())
    }

    async fn assign(&self, message: &ForgeMessage, login: &str) -> Result<()> {
        let issue = self.read_issue(message).await?;
        if !issue.closed && issue.assigned_to(login) {
            return Ok(());
        }
        if issue.assignees.is_empty() && !issue.closed {
            let value = self
                .issues_request(message, Method::PATCH, &format!("/{}", issue.number))?
                .json(&json!({"assignees":[login]}))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let assigned = Issue::parse(message, &value, Some(issue.number))?;
            if !assigned.closed && assigned.assigned_to(login) {
                return Ok(());
            }
        }
        Err(BotError::ForgeApi(
            "could not verify open issue and assignment".into(),
        ))
    }

    pub(super) async fn bind_work(
        &self,
        parent: &ForgeMessage,
        child: &ForgeMessage,
        caller: &str,
        callee: &str,
    ) -> Result<()> {
        let number = child_number(parent, child)?;
        if !parent.is_pull_request {
            self.assign(parent, caller).await?;
            let dependencies = self.read_issues(parent, Issues::Dependencies).await?;
            if !dependencies.iter().any(|i| i.number == number) {
                let (owner, repo) = parent
                    .repository
                    .split_once('/')
                    .ok_or_else(|| BotError::ForgeApi("invalid repository".into()))?;
                let path = format!("/{}/dependencies", dispatch_number(parent)?);
                send(
                    self.issues_request(parent, Method::POST, &path)?
                        .json(&json!({"owner":owner,"repo":repo,"index":number})),
                )
                .await?;
                if !self
                    .read_issues(parent, Issues::Dependencies)
                    .await?
                    .iter()
                    .any(|i| i.number == number)
                {
                    return Err(BotError::ForgeApi("dependency was not recorded".into()));
                }
            }
        }
        self.assign(child, callee).await
    }

    pub(super) async fn reviewed_merge(
        &self,
        message: &ForgeMessage,
        pr: u64,
        reviewer: &str,
    ) -> Result<Option<(u64, String)>> {
        let pull = self.pull_details(&message.repository, pr).await?;
        let Some(issue) = pull["body"]
            .as_str()
            .and_then(|s| reference(s, "Implementation issue: #"))
        else {
            return Ok(None);
        };
        let head = pull["head"]["sha"].as_str().unwrap_or_default();
        if pull["number"] != pr
            || pr == issue
            || pull["merged"] != true
            || !pull["base"]["repo"]["full_name"]
                .as_str()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&message.repository))
            || !matches!(head.len(), 40 | 64)
            || !head.bytes().all(|b| b.is_ascii_hexdigit())
            || pull["merge_commit_sha"] != head
        {
            return Ok(None);
        }
        let reviews = self.pages(message, &format!("pulls/{pr}/reviews")).await?;
        let decision = reviews
            .iter()
            .filter(|r| {
                authored_by(r, reviewer)
                    && matches!(r["state"].as_str(), Some("APPROVED" | "REQUEST_CHANGES"))
            })
            .max_by_key(|r| r["id"].as_u64());
        if decision.is_some_and(|r| {
            r["state"] == "APPROVED"
                && r["dismissed"] == false
                && r["stale"] == false
                && r["commit_id"] == head
        }) && let Some(author) = pull["user"]["login"].as_str()
        {
            // Reopening withdraws acceptance of the previous delivery.
            // Neither a redelivery nor a new link to an old merge is enough.
            let timeline = self
                .pages(message, &format!("issues/{issue}/timeline"))
                .await?;
            if merge_is_current(&pull, &timeline) {
                return Ok(Some((issue, author.into())));
            }
        }
        Ok(None)
    }
}

fn merge_is_current(pull: &Value, timeline: &[Value]) -> bool {
    let timestamp = |value: &Value| chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok();
    let merged = timestamp(&pull["merged_at"]);
    timeline.iter().all(|event| match event["type"].as_str() {
        Some("reopen" | "reopened") => merged
            .zip(timestamp(&event["created_at"]))
            .is_some_and(|(delivery, reopen)| delivery > reopen),
        Some(_) => true,
        None => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_merge_strictly_after_every_reopen_counts() {
        let pull = json!({"merged_at":"2026-12-16T12:00:00Z"});
        let earlier = json!({"type":"reopen", "created_at":"2026-12-16T19:59:59+08:00"});
        let same = json!({"type":"reopen", "created_at":"2026-12-16T20:00:00+08:00"});
        assert!(merge_is_current(
            &pull,
            &[earlier.clone(), json!({"type":"comment"})]
        ));
        assert!(!merge_is_current(&pull, &[same, earlier.clone()]));
        assert!(!merge_is_current(&pull, &[json!({"type":"reopen"})]));
        assert!(!merge_is_current(&json!({}), &[earlier]));
    }
}
