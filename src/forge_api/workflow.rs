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

impl Issues {
    fn path(self, message: &ForgeMessage) -> Result<String> {
        Ok(match self {
            Issues::Open => "issues?type=issues&state=open".into(),
            Issues::ClosureBlockers => {
                "issues?type=issues&state=closed&q=%22issue+closure+could+not+be+confirmed%22"
                    .into()
            }
            Issues::Dependencies => format!("issues/{}/dependencies", dispatch_number(message)?),
            Issues::Dependents => format!("issues/{}/blocks", dispatch_number(message)?),
        })
    }
}

impl Issue {
    fn parse(message: &ForgeMessage, value: &Value, expected: Option<u64>) -> Result<Self> {
        let number = value["number"]
            .as_u64()
            .filter(|n| *n > 0 && expected.is_none_or(|x| x == *n))
            .ok_or_else(|| BotError::ForgeApi("incorrect issue number".into()))?;
        let closed = verified_closed(value, message, number, None)?;
        Self::from_item(value, number, closed)
    }

    fn from_item(value: &Value, number: u64, closed: bool) -> Result<Self> {
        Self::from_item_for(value, number, closed, "login")
    }

    fn from_item_for(value: &Value, number: u64, closed: bool, login: &str) -> Result<Self> {
        let mut assignees = Vec::new();
        if !value["assignees"].is_null() {
            for user in value["assignees"]
                .as_array()
                .ok_or_else(|| BotError::ForgeApi("invalid assignees".into()))?
            {
                assignees.push(
                    user[login]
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
        Self::collect_pages(50, path.ends_with("/timeline"), || {
            self.repo_request(message, Method::GET, path)
        })
        .await
    }

    pub(crate) async fn collect_pages(
        limit: u64,
        timeline: bool,
        request: impl Fn() -> Result<reqwest::RequestBuilder>,
    ) -> Result<Vec<Value>> {
        let mut page = 1;
        let mut items = Vec::new();
        loop {
            let (values, has_more) =
                Self::fetch_page(request()?, page, limit, items.len(), timeline).await?;
            if !values.is_empty() && items.last() == values.last() {
                return Err(BotError::ForgeApi("repeated Forgejo page".into()));
            }
            items.extend(values);
            if !has_more {
                return Ok(items);
            }
            page += 1;
        }
    }

    async fn fetch_page(
        request: reqwest::RequestBuilder,
        page: u64,
        limit: u64,
        seen: usize,
        timeline: bool,
    ) -> Result<(Vec<Value>, bool)> {
        let response = request
            .query(&[("page", page), ("limit", limit)])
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
        // Timeline counts are page-local. Even a short page without a
        // next link can precede a reopen. Read every page through EOF.
        let has_more = next.is_some()
            || (timeline && count > 0)
            || total.is_some_and(|n| n > seen + count)
            || (total.is_none() && count as u64 == limit);
        if (has_more && count == 0) || next.is_some_and(|n| n != page + 1) {
            return Err(BotError::ForgeApi("invalid Forgejo pagination".into()));
        }
        Ok((values, has_more))
    }

    pub(super) async fn read_graph_page(
        &self,
        message: &ForgeMessage,
        relation: Issues,
        page: u64,
        seen: usize,
    ) -> Result<GraphPage> {
        let request = self.repo_request(message, Method::GET, &relation.path(message)?)?;
        let (values, has_more) = Self::fetch_page(request, page, 50, seen, false).await?;
        Ok(GraphPage {
            issues: values
                .iter()
                .map(|v| Issue::parse(message, v, None))
                .collect(),
            has_more,
        })
    }

    async fn issue_item(&self, message: &ForgeMessage, n: u64) -> Result<Value> {
        Ok(self
            .issues_request(message, Method::GET, &format!("/{n}"))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    pub(super) async fn read_issue(&self, message: &ForgeMessage) -> Result<Issue> {
        let n = dispatch_number(message)?;
        Issue::parse(message, &self.issue_item(message, n).await?, Some(n))
    }

    pub(super) async fn read_status_issue(&self, message: &ForgeMessage) -> Result<Issue> {
        let forge = message.forge;
        let number = message
            .number
            .filter(|n| *n > 0 && !message.is_pull_request)
            .ok_or_else(|| BotError::ForgeApi("expected an issue".into()))?;
        let login = if forge == ForgeKind::GitLab {
            "username"
        } else {
            "login"
        };
        let (value, issue) = if forge == ForgeKind::Forgejo {
            let value = self.issue_item(message, number).await?;
            let issue = Issue::parse(message, &value, Some(number))?;
            (value, issue)
        } else {
            let value = self
                .verified_thread(forge, &message.repository, number, false)
                .await?;
            let open = if forge == ForgeKind::GitLab {
                "opened"
            } else {
                "open"
            };
            if !value["pull_request"].is_null()
                || (value["state"] != open && value["state"] != "closed")
            {
                return Err(BotError::ForgeApi("unverified issue state".into()));
            }
            let issue = Issue::from_item_for(&value, number, value["state"] == "closed", login)?;
            (value, issue)
        };

        // Forgejo also represents an unassigned issue with two explicit nulls.
        // Indexing would treat a missing field as null too.
        if forge == ForgeKind::Forgejo
            && value.get("assignee") == Some(&Value::Null)
            && value.get("assignees") == Some(&Value::Null)
        {
            return Ok(issue);
        }
        if !value["assignees"].is_array()
            || value.get("assignee").is_some_and(|user| {
                if user.is_null() {
                    !issue.assignees.is_empty()
                } else {
                    !user[login]
                        .as_str()
                        .is_some_and(|name| issue.assigned_to(name))
                }
            })
        {
            return Err(BotError::ForgeApi("unverified issue ownership".into()));
        }
        Ok(issue)
    }

    pub(super) async fn read_idle_pull(
        &self,
        message: &ForgeMessage,
        reviewer: Option<&str>,
    ) -> Result<Option<(Issue, Vec<IssueComment>)>> {
        let invalid = || BotError::ForgeApi("unverified pull request".into());
        let number = message
            .number
            .filter(|n| *n > 0 && message.forge == ForgeKind::Forgejo)
            .ok_or_else(invalid)?;
        let pull = self.pull_details(&message.repository, number).await?;
        if pull["number"] != number
            || !pull["base"]["repo"]["full_name"]
                .as_str()
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&message.repository))
        {
            return Err(invalid());
        }
        if pull["state"] == "closed" || pull["merged"] == true {
            return Ok(Some((Issue::from_item(&pull, number, true)?, vec![])));
        }
        if pull["state"] != "open" || pull["merged"] != false {
            return Err(invalid());
        }
        let reviews = if message.review_id.is_some() || reviewer.is_some() {
            self.pages(message, &format!("pulls/{number}/reviews"))
                .await?
        } else {
            vec![]
        };
        if let Some(login) = reviewer {
            let head = pull["head"]["sha"]
                .as_str()
                .filter(|sha| {
                    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .ok_or_else(invalid)?;
            // One reviewer's work may be done even if branch rules require
            // further approvals and no automatic merge retry is scheduled.
            if reviewer_approved(&reviews, login, head)? {
                return Ok(None);
            }
        }
        let original =
            |row: &Value| authored_by(row, &message.author) && row["body"] == message.body;
        let mut since = None;
        let mut comments = vec![];
        if let ReplyTarget::ReviewComment(target) = &message.reply_target {
            let id = message
                .comment_id
                .filter(|id| *id > 0)
                .ok_or_else(invalid)?;
            let rows = self
                .pages(
                    message,
                    &format!("pulls/{number}/reviews/{}/comments", target.review_id),
                )
                .await?;
            if !rows.iter().any(|row| row["id"] == id && original(row)) {
                return Ok(None);
            }
            // Forgejo omits inline replies from the top-level conversation.
            // Both streams use the same monotonically increasing comment IDs.
            for row in rows {
                let reply = parse_comment(&row).ok_or_else(invalid)?;
                if reply.id.ok_or_else(invalid)? > id {
                    comments.push(reply);
                }
            }
        } else if let Some(id) = message.review_id {
            if id <= 0 {
                return Err(invalid());
            }
            let Some(review) = reviews.iter().find(|row| {
                row["id"] == id
                    && original(row)
                    && crate::forge::forgejo::review_event(&row["state"]).is_some()
            }) else {
                return Ok(None);
            };
            // Pending reviews retain their creation time in submitted_at.
            // Match the poller's visibility timestamp. Review IDs and issue
            // comment IDs belong to different sequences.
            let visible = review
                .get("updated_at")
                .filter(|t| !t.is_null())
                .unwrap_or(&review["submitted_at"]);
            since = Some(timestamp(visible).ok_or_else(invalid)?);
        }
        for row in self
            .pages(message, &format!("issues/{number}/comments"))
            .await?
        {
            if let Some(start) = since {
                let created = timestamp(&row["created_at"]).ok_or_else(invalid)?;
                // Keep ties for the activity check. A simultaneous request
                // or human wait blocks action. An acknowledgement can pass.
                if created < start {
                    continue;
                }
            }
            comments.push(parse_comment(&row).ok_or_else(invalid)?);
        }
        if matches!(message.reply_target, ReplyTarget::ReviewComment(_)) {
            comments.sort_by_key(|comment| comment.id);
        }
        Ok(Some((Issue::from_item(&pull, number, false)?, comments)))
    }

    pub(super) async fn read_issues(
        &self,
        message: &ForgeMessage,
        relation: Issues,
    ) -> Result<Vec<Issue>> {
        let path = relation.path(message)?;
        self.pages(message, &path)
            .await?
            .iter()
            .map(|v| Issue::parse(message, v, None))
            .collect()
    }

    pub(super) async fn read_issue_comments(
        &self,
        message: &ForgeMessage,
    ) -> Result<Vec<IssueComment>> {
        let number = message
            .number
            .filter(|n| *n > 0 && message.forge == ForgeKind::Forgejo)
            .ok_or_else(|| BotError::ForgeApi("expected a Forgejo issue or pull".into()))?;
        Ok(self
            .pages(message, &format!("issues/{number}/comments"))
            .await?
            .into_iter()
            .filter_map(|v| parse_comment(&v))
            .collect())
    }

    pub(super) async fn read_timeline(&self, task: &ForgeMessage) -> Result<IssueTimeline> {
        let number = dispatch_number(task)?;
        self.pages(task, &format!("issues/{number}/timeline"))
            .await
            .map(IssueTimeline)
    }

    pub(super) async fn assign(
        &self,
        message: &ForgeMessage,
        login: &str,
        require_origin: Option<&str>,
    ) -> Result<()> {
        let issue = self.read_issue(message).await?;
        if !issue.closed && issue.assigned_to(login) {
            // Only resume an interrupted handoff when the timeline confirms
            // this coordinator assigned this worker since the last reopen.
            if let Some(caller) = require_origin
                && self
                    .issue_timeline(message)
                    .await?
                    .after_assignment(caller, login)
                    .is_none()
            {
                return Err(BotError::ForgeApi(
                    "cannot establish assignment origin".into(),
                ));
            }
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

    // A new native link is cyclic only if the child already reaches the
    // parent through native dependencies. Follow closed issues as well.
    async fn check_dependency_cycle(&self, parent: &ForgeMessage, child: u64) -> Result<()> {
        let target = dispatch_number(parent)?;
        let mut pending = vec![child];
        let mut seen = HashSet::new();
        let mut issue = parent.clone();
        while let Some(number) = pending.pop() {
            if number == target {
                return Err(BotError::ForgeApi(
                    "The requested dependency would create a cycle.".into(),
                ));
            }
            if !seen.insert(number) {
                continue;
            }
            if seen.len() > MAX_GRAPH_ISSUES {
                return Err(BotError::ForgeApi(
                    "Cannot verify the full prerequisite graph.".into(),
                ));
            }
            issue.number = Some(number);
            for dependency in self.read_issues(&issue, Issues::Dependencies).await? {
                pending.push(dependency.number);
            }
        }
        Ok(())
    }

    pub(super) async fn post_dependency(&self, parent: &ForgeMessage, number: u64) -> Result<()> {
        self.check_dependency_cycle(parent, number).await?;
        let (owner, repo) = parent
            .repository
            .split_once('/')
            .ok_or_else(|| BotError::ForgeApi("invalid repository".into()))?;
        let path = format!("/{}/dependencies", dispatch_number(parent)?);
        send(
            self.issues_request(parent, Method::POST, &path)?
                .json(&json!({"owner":owner,"repo":repo,"index":number})),
        )
        .await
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
            self.assign(parent, caller, None).await?;
            let dependencies = self.read_issues(parent, Issues::Dependencies).await?;
            if !dependencies.iter().any(|i| i.number == number) {
                self.add_dependency(parent, number).await?;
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
        self.assign(child, callee, None).await
    }

    pub(super) async fn try_merge(
        &self,
        message: &ForgeMessage,
        pr: u64,
        reviewer: &str,
        event: MergeEvent<'_>,
    ) -> Result<PullDecision> {
        let repo = &message.repository;
        let pull = self.pull_details(repo, pr).await?;
        let Some(target) = merge_target(&pull, repo, pr)? else {
            return Ok(PullDecision::Done);
        };
        if let MergeEvent::Retry(expected) = event
            && *expected != target
        {
            return Ok(PullDecision::Done);
        }
        if let MergeEvent::Refresh(branch) = event
            && (branch.is_some_and(|name| name != target.branch)
                || target.ancestry(&pull) != Ancestry::Stale)
        {
            return Ok(PullDecision::Done);
        }
        let branch: String =
            url::form_urlencoded::byte_serialize(target.branch.as_bytes()).collect();
        let rules: BranchRules = self
            .repo_request(message, Method::GET, &format!("branches/{branch}"))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if rules.name != target.branch {
            return Err(BotError::ForgeApi("incorrect base branch".into()));
        }
        let reviews = self.pages(message, &format!("pulls/{pr}/reviews")).await?;
        if !approvals_met(&reviews, reviewer, &target.head, rules.required_approvals)? {
            return Ok(PullDecision::Done);
        }
        // The merge endpoint guards the head but has no base parameter.
        // Recheck both after reading the rules and all review pages.
        let current = self.pull_details(repo, pr).await?;
        if merge_target(&current, repo, pr)?.as_ref() != Some(&target) {
            return Ok(PullDecision::Done);
        }
        let ancestry = target.ancestry(&current);
        if ancestry == Ancestry::Stale {
            let author = current["user"]["login"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BotError::ForgeApi("missing PR creator".into()))?;
            return Ok(PullDecision::Stale(StalePull {
                author: author.into(),
                head: target.head,
                base: target.base,
            }));
        }
        if ancestry != Ancestry::Current || matches!(event, MergeEvent::Refresh(_)) {
            return Ok(PullDecision::Done);
        }
        if !rules.user_can_merge {
            return Err(BotError::ForgePermissionDenied(
                "reviewer cannot merge into base branch".into(),
            ));
        }

        // A native Forgejo schedule follows the PR across pushes even when
        // head_commit_id is supplied. Only an immediate merge checks the SHA.
        let response = self
            .repo_request(message, Method::POST, &format!("pulls/{pr}/merge"))?
            .json(&json!({
                "Do": "fast-forward-only",
                "merge_when_checks_succeed": false,
                "head_commit_id": target.head,
            }))
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(PullDecision::Done);
        }
        let body = response.text().await?;
        // Other 405s include review and branch protection failures.
        const CHECKS_BLOCKED: &str =
            "not allowed to merge [reason: Not all required status checks successful]";
        if status == reqwest::StatusCode::METHOD_NOT_ALLOWED
            && serde_json::from_str::<Value>(&body)
                .is_ok_and(|error| error["message"] == CHECKS_BLOCKED)
        {
            return Ok(PullDecision::WaitingForChecks(target));
        }
        Err(forge_error(status, &body))
    }

    pub(super) async fn reviewed_merge(
        &self,
        message: &ForgeMessage,
        pr: u64,
        reviewer: &str,
        check: MergeCheck,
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
        if reviewer_approved(&reviews, reviewer, head)?
            && let Some(author) = pull["user"]["login"].as_str()
        {
            // A reopen retires an old reciprocal link. Never use that merge
            // to close the issue again. Once the forge confirms a later
            // closure, the old link no longer holds up dependent work.
            let timeline = self
                .pages(message, &format!("issues/{issue}/timeline"))
                .await?;
            let verified = match delivery_status(&pull, &timeline) {
                Some(Delivery::Current) => true,
                Some(Delivery::Superseded) => {
                    check == MergeCheck::ClosedDependency
                        && message.number == Some(issue)
                        && self.read_issue(message).await?.closed
                }
                None => false,
            };
            if verified {
                return Ok(Some((issue, author.into())));
            }
        }
        Ok(None)
    }
}

#[derive(serde::Deserialize)]
struct BranchRules {
    name: String,
    required_approvals: u64,
    user_can_merge: bool,
}

#[derive(Clone, PartialEq)]
pub struct MergeTarget {
    head: String,
    branch: String,
    base: String,
}

#[derive(PartialEq)]
enum Ancestry {
    Current,
    Stale,
    Unknown,
}

impl MergeTarget {
    // A clean merge may still need a rebase. Only a confirmed merge base
    // can establish whether a fast-forward is possible.
    fn ancestry(&self, pull: &Value) -> Ancestry {
        match pull["merge_base"].as_str() {
            Some(ancestor) if ancestor == self.base => Ancestry::Current,
            Some(ancestor)
                if ancestor.len() == self.base.len()
                    && ancestor.bytes().all(|b| b.is_ascii_hexdigit())
                    && self.head != self.base =>
            {
                Ancestry::Stale
            }
            _ => Ancestry::Unknown,
        }
    }
}

fn timestamp(value: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok()
}

fn parse_comment(v: &Value) -> Option<IssueComment> {
    Some(IssueComment {
        id: v["id"].as_i64().filter(|id| *id > 0),
        edited: comment_edited(v),
        author: v["user"]["login"].as_str()?.into(),
        body: v["body"].as_str()?.into(),
    })
}

// Legacy responses may omit update metadata. If an update is reported,
// only equal instants establish that it was the original creation.
fn comment_edited(comment: &Value) -> bool {
    !comment["updated_at"].is_null()
        && !matches!(
            (timestamp(&comment["created_at"]), timestamp(&comment["updated_at"])),
            (Some(created), Some(updated)) if created == updated
        )
}

fn original_comment(event: &Value, author: &str, body: &str) -> bool {
    event["type"] == "comment"
        && authored_by(event, author)
        && event["body"] == body
        && !comment_edited(event)
}

/// Keep the assignment, handoff and subsequent links on one timeline snapshot.
pub struct IssueTimeline(Vec<Value>);

impl IssueTimeline {
    /// Links made while preparing a task belong to the enclosing plan.
    /// Work linked after assignment belongs to the assignee's own plan,
    /// even if an orchestrator delegated to the same account.
    pub(crate) fn task_prerequisites(&self, repo: &str, owner: &str) -> HashSet<u64> {
        let mut preparing = true;
        let mut links = HashSet::new();
        for event in &self.0 {
            match event["type"].as_str() {
                Some("assignees" | "assignee") => preparing = false,
                Some("add_dependency" | "remove_dependency") => {
                    let Some(number) = dependency_number(repo, event) else {
                        continue;
                    };
                    if preparing && event["type"] == "add_dependency" && authored_by(event, owner) {
                        links.insert(number);
                    } else {
                        links.remove(&number);
                    }
                }
                _ => {}
            }
        }
        links
    }

    fn after_assignment(&self, caller: &str, worker: &str) -> Option<&[Value]> {
        for (i, event) in self.0.iter().enumerate().rev() {
            match event["type"].as_str() {
                Some("assignees" | "assignee") => {
                    return (authored_by(event, caller)
                        && event["assignee"]["login"]
                            .as_str()
                            .is_some_and(|login| worker.eq_ignore_ascii_case(login))
                        && event["removed_assignee"] == false)
                        .then_some(&self.0[i + 1..]);
                }
                None | Some("reopen" | "reopened") => break,
                _ => {}
            }
        }
        None
    }

    /// Only a matching comment in the current assignment can supply a
    /// delivery receipt. Never borrow an id from an earlier assignment.
    pub(crate) fn handoff_ids<'a>(
        &'a self,
        assigner: &str,
        login: &str,
        comment: &'a IssueComment,
    ) -> impl Iterator<Item = i64> + 'a {
        self.after_assignment(assigner, login)
            .unwrap_or_default()
            .iter()
            .filter(move |event| original_comment(event, &comment.author, &comment.body))
            .filter_map(|event| event["id"].as_i64().filter(|id| *id > 0))
            .filter(move |&id| comment.id.is_none_or(|source| source == id))
    }

    pub(crate) fn delegated_links(
        &self,
        repo: &str,
        author: &str,
        login: &str,
        body: &str,
        source: Option<i64>,
    ) -> Option<HashSet<u64>> {
        let events = self.after_assignment(author, login)?;
        // A different comment may have the same author and body. When a
        // receipt exists, only consider links after that specific delivery.
        let start = events.iter().position(|event| {
            original_comment(event, author, body)
                && source.is_none_or(|id| event["id"].as_i64() == Some(id))
        })?;
        links_added_by(repo, login, &[(author, body)], &events[start..])
            .filter(|links| !links.is_empty())
    }

    pub(crate) fn links_added_by(
        &self,
        repo: &str,
        login: &str,
        handoffs: &[(&str, &str)],
    ) -> Option<HashSet<u64>> {
        links_added_by(repo, login, handoffs, &self.0)
    }

    // A bare dependency is ambiguous after receipt loss. Only a link
    // already present before this request can belong to the prior plan.
    pub(crate) fn link_predates_request(&self, repo: &str, number: u64, id: i64) -> bool {
        // Inspect the latest change to this edge. A removal and new
        // addition supersede any evidence from a previous link.
        let mut saw_request = false;
        for event in self.0.iter().rev() {
            if event["type"] == "comment" && event["id"] == id {
                saw_request = true;
            }
            if dependency_number(repo, event) == Some(number) {
                match event["type"].as_str() {
                    Some("add_dependency") => return saw_request,
                    Some("remove_dependency") => return false,
                    _ => {}
                }
            }
        }
        false
    }

    // Locate the first surviving child link. A later legacy scheduling link
    // cannot have been a prerequisite of that existing plan.
    pub(crate) fn links_after_first_child(&self, repo: &str, children: &[Issue]) -> HashSet<u64> {
        let mut additions = std::collections::HashMap::new();
        for (position, event) in self.0.iter().enumerate() {
            let Some(number) = dependency_number(repo, event) else {
                continue;
            };
            match event["type"].as_str() {
                Some("add_dependency") => {
                    additions.insert(number, position);
                }
                Some("remove_dependency") => {
                    additions.remove(&number);
                }
                _ => {}
            }
        }
        let Some(first) = children
            .iter()
            .filter_map(|c| additions.get(&c.number))
            .min()
            .copied()
        else {
            return HashSet::new();
        };
        additions
            .into_iter()
            .filter_map(|(n, position)| (position > first).then_some(n))
            .collect()
    }

    // A retry can have exactly the same text as a rejected request. Match
    // the admitted comment before counting links created by its recipient.
    pub(crate) fn links_after_requests(
        &self,
        repo: &str,
        login: &str,
        requests: &[&IssueComment],
        opening: bool,
    ) -> Option<HashSet<u64>> {
        let start = if opening {
            PlanStart::Description
        } else {
            PlanStart::Comment
        };
        links_after(repo, login, &self.0, start, |event| {
            requests.iter().any(|request| {
                request.id.is_some_and(|id| event["id"] == id)
                    && original_comment(event, &request.author, &request.body)
            })
        })
    }
}

fn links_added_by(
    repo: &str,
    login: &str,
    handoffs: &[(&str, &str)],
    events: &[Value],
) -> Option<HashSet<u64>> {
    links_after(repo, login, events, PlanStart::Handoff, |event| {
        event["body"].as_str().is_some_and(|body| {
            handoffs
                .iter()
                .any(|(author, request)| body == *request && authored_by(event, author))
        })
    })
}

enum PlanStart {
    Description,
    Comment,
    Handoff,
}

fn dependency_number(repo: &str, event: &Value) -> Option<u64> {
    let other = &event["dependent_issue"];
    if !other["repository"]["full_name"]
        .as_str()?
        .eq_ignore_ascii_case(repo)
        || !other["pull_request"].is_null()
    {
        return None;
    }
    other["number"].as_u64()
}

// Timeline entries are chronological. A removal or a new link by a
// different user supersedes any earlier link for that issue.
fn links_after(
    repo: &str,
    login: &str,
    events: &[Value],
    start: PlanStart,
    starts_plan: impl Fn(&Value) -> bool,
) -> Option<HashSet<u64>> {
    // A parent can assign itself before linking prerequisites. Only the
    // first verified handoff in this assignment starts the nested plan.
    let mut started = matches!(start, PlanStart::Description);
    let mut first_assignment = true;
    let mut links = HashSet::new();
    for event in events {
        let added = match event["type"].as_str() {
            // A previous assignment on this same issue can have its own plan.
            Some("assignees" | "assignee")
                if event["assignee"]["login"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(login)) =>
            {
                // An unassigned direct request can precede the coordinator
                // taking ownership. Never carry a plan across reassignment.
                started = started
                    && first_assignment
                    && event["removed_assignee"] == false
                    && (matches!(start, PlanStart::Description)
                        || (matches!(start, PlanStart::Comment) && authored_by(event, login)));
                first_assignment = false;
                links.clear();
                continue;
            }
            Some("comment") if !started => {
                started = starts_plan(event);
                continue;
            }
            _ if !started => continue,
            Some("add_dependency") => true,
            Some("remove_dependency") => false,
            _ => continue,
        };
        let Some(index) = dependency_number(repo, event) else {
            continue;
        };
        if added && authored_by(event, login) {
            links.insert(index);
        } else {
            links.remove(&index);
        }
    }
    started.then_some(links)
}

fn merge_target(pull: &Value, repo: &str, pr: u64) -> Result<Option<MergeTarget>> {
    if pull["merged"] == true || pull["state"] == "closed" || pull["draft"] == true {
        return Ok(None);
    }
    let invalid = || BotError::ForgeApi("invalid pull request details".into());
    if pull["number"] != pr
        || pull["state"] != "open"
        || pull["merged"] != false
        || pull["draft"] != false
        || !pull["base"]["repo"]["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(repo))
    {
        return Err(invalid());
    }
    let sha = |side: &str| {
        pull[side]["sha"]
            .as_str()
            .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(invalid)
    };
    Ok(Some(MergeTarget {
        head: sha("head")?.into(),
        branch: pull["base"]["ref"]
            .as_str()
            .filter(|name| !matches!(*name, "" | "." | ".."))
            .ok_or_else(invalid)?
            .into(),
        base: sha("base")?.into(),
    }))
}

fn latest_decisions(reviews: &[Value]) -> Result<impl Iterator<Item = &Value>> {
    // Pick the latest decision *before* testing validity. A dismissed or
    // stale decision must never resurrect an earlier approval.
    let mut latest = std::collections::HashMap::new();
    for review in reviews {
        let invalid = || BotError::ForgeApi("invalid formal review".into());
        let state = review["state"].as_str().ok_or_else(invalid)?;
        if !matches!(state, "APPROVED" | "REQUEST_CHANGES") {
            continue;
        }
        let login = review["user"]["login"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let id = review["id"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let entry = latest
            .entry(login.to_ascii_lowercase())
            .or_insert((id, review));
        if id > entry.0 {
            *entry = (id, review);
        }
    }

    Ok(latest.into_values().map(|(_, review)| review))
}

// Completion of a review is independent of other votes and branch rules.
fn reviewer_approved(reviews: &[Value], reviewer: &str, head: &str) -> Result<bool> {
    let Some(review) = latest_decisions(reviews)?.find(|r| authored_by(r, reviewer)) else {
        return Ok(false);
    };
    let invalid = || BotError::ForgeApi("incomplete reviewer decision".into());
    Ok(review["state"] == "APPROVED"
        && !review["dismissed"].as_bool().ok_or_else(invalid)?
        && !review["stale"].as_bool().ok_or_else(invalid)?
        && review["commit_id"].as_str().ok_or_else(invalid)? == head)
}

fn approvals_met(reviews: &[Value], reviewer: &str, head: &str, required: u64) -> Result<bool> {
    let mut approvals = 0;
    let mut configured = false;
    for review in latest_decisions(reviews)? {
        let invalid = || BotError::ForgeApi("incomplete review status".into());
        if !review["official"].as_bool().ok_or_else(invalid)?
            || review["dismissed"].as_bool().ok_or_else(invalid)?
            || review["stale"].as_bool().ok_or_else(invalid)?
            || review["commit_id"].as_str().ok_or_else(invalid)? != head
        {
            continue;
        }
        if review["state"] == "REQUEST_CHANGES" {
            return Ok(false);
        }
        configured |= authored_by(review, reviewer);
        approvals += 1;
    }
    Ok(configured && approvals >= required)
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Current,
    Superseded,
}

fn delivery_status(pull: &Value, timeline: &[Value]) -> Option<Delivery> {
    let mut latest = None;
    for event in timeline {
        if matches!(event["type"].as_str()?, "reopen" | "reopened") {
            latest = latest.max(Some(timestamp(&event["created_at"])?));
        }
    }
    let Some(reopen) = latest else {
        return Some(Delivery::Current);
    };
    match timestamp(&pull["merged_at"])?.cmp(&reopen) {
        std::cmp::Ordering::Greater => Some(Delivery::Current),
        std::cmp::Ordering::Less => Some(Delivery::Superseded),
        std::cmp::Ordering::Equal => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_updates_must_match_creation_when_reported() {
        let created = "2026-12-22T12:00:00Z";
        assert!(!comment_edited(&json!({})));
        assert!(!comment_edited(
            &json!({"created_at":created, "updated_at":"2026-12-22T20:00:00+08:00"})
        ));
        assert!(comment_edited(
            &json!({"created_at":created, "updated_at":"2026-12-22T12:00:01Z"})
        ));
        assert!(comment_edited(&json!({"updated_at":created})));
        assert!(comment_edited(
            &json!({"created_at":created, "updated_at":"invalid"})
        ));
    }

    #[test]
    fn legacy_handoff_must_follow_the_current_assignment() {
        let assign = json!({"type":"assignees","user":{"login":"lead"},
            "assignee":{"login":"worker"},"removed_assignee":false});
        let comment =
            json!({"id":42,"type":"comment","user":{"login":"lead"},"body":"Please @worker help"});
        let mut history = IssueTimeline(vec![assign.clone()]);
        let source = IssueComment {
            id: None,
            edited: false,
            author: "lead".into(),
            body: "Please @worker help".into(),
        };
        let ids = |h: &IssueTimeline| h.handoff_ids("lead", "worker", &source).collect::<Vec<_>>();
        assert!(ids(&history).is_empty());
        history.0.push(comment.clone());
        assert_eq!(ids(&history), [42]);
        assert!(
            history
                .handoff_ids("other", "worker", &source)
                .next()
                .is_none()
        );
        assert!(
            history
                .handoff_ids("lead", "other", &source)
                .next()
                .is_none()
        );
        history.0.push(json!({"type":"reopen"}));
        assert!(ids(&history).is_empty());
        history.0.push(assign);
        assert!(ids(&history).is_empty());
        history.0.push(comment);
        history.0[4]["id"] = json!(43);
        assert_eq!(ids(&history), [43]);
        // The conversation can be missing timestamps even when the timeline
        // shows the edit. The ID must still be ineligible.
        history.0[4]["created_at"] = json!("2026-12-22T12:00:00Z");
        history.0[4]["updated_at"] = json!("2026-12-22T12:01:00Z");
        assert!(ids(&history).is_empty());
        history.0[4]["updated_at"] = history.0[4]["created_at"].clone();
        assert_eq!(ids(&history), [43]);
        history.0[4]["user"]["login"] = json!("other");
        assert!(ids(&history).is_empty());
    }

    #[test]
    fn repeated_handoff_text_does_not_backdate_a_delivery() {
        let comment = |id| json!({"type":"comment","id":id,"user":{"login":"lead"},"body":"Please @planner help"});
        let link = |number| {
            json!({"type":"add_dependency","user":{"login":"planner"},
            "dependent_issue":{"number":number,"repository":{"full_name":"a/b"}}})
        };
        let history = IssueTimeline(vec![
            json!({"type":"assignees","user":{"login":"lead"},
                "assignee":{"login":"planner"},"removed_assignee":false}),
            comment(41),
            link(4),
            comment(42),
            link(5),
        ]);
        assert_eq!(
            history.delegated_links("a/b", "lead", "planner", "Please @planner help", Some(42)),
            Some(HashSet::from([5]))
        );
    }

    #[test]
    fn dependency_links_belong_to_the_current_assignment_and_repository() {
        let link = |user: &str, n: u64| {
            json!({
                "type":"add_dependency", "user":{"login":user},
                "dependent_issue":{"number":n, "repository":{"full_name":"A/B"}}
            })
        };
        let mut removed = link("lead", 2);
        removed["type"] = json!("remove_dependency");
        let mut foreign = link("lead", 4);
        foreign["dependent_issue"]["repository"]["full_name"] = json!("other/repo");
        let events = vec![
            json!({"type":"comment","user":{"login":"lead"},"body":"old plan"}),
            link("lead", 1),
            json!({"type":"assignees","assignee":{"login":"Lead"}}),
            link("lead", 6),
            json!({"type":"comment","user":{"login":"peer"},"body":"new plan"}),
            link("lead", 2),
            removed,
            link("lead", 3),
            link("other", 3),
            foreign,
            link("other", 5),
            link("LEAD", 5),
        ];
        assert_eq!(
            links_added_by(
                "a/b",
                "lead",
                &[("lead", "old plan"), ("peer", "new plan")],
                &events
            ),
            Some(HashSet::from([5]))
        );
    }

    #[test]
    fn self_delegation_requires_a_matching_timeline_comment_after_assignment() {
        let link = |n| {
            json!({"type":"add_dependency", "user":{"login":"lead"},
            "dependent_issue":{"number":n, "repository":{"full_name":"a/b"}}})
        };
        let handoff = json!({"type":"comment","user":{"login":"lead"},"body":"delegate"});
        let mut events = vec![
            handoff.clone(),
            link(1),
            json!({"type":"assignees","assignee":{"login":"Lead"}}),
            json!({"type":"comment","user":{"login":"other"},"body":"delegate"}),
            json!({"type":"comment","user":{"login":"lead"},"body":"status"}),
            link(2),
        ];
        let handoffs = &[("lead", "delegate")];
        assert_eq!(links_added_by("a/b", "lead", handoffs, &events), None);
        events.push(handoff.clone());
        assert_eq!(
            links_added_by("a/b", "lead", handoffs, &events),
            Some(HashSet::new())
        );
        events.extend([link(3), handoff, link(4)]);
        assert_eq!(
            links_added_by("a/b", "lead", handoffs, &events),
            Some(HashSet::from([3, 4]))
        );
    }

    fn vote(id: u64, login: &str) -> Value {
        json!({"id":id, "user":{"login":login}, "state":"APPROVED", "official":true,
               "dismissed":false, "stale":false, "commit_id":"head"})
    }

    #[test]
    fn approval_count_requires_the_reviewer_even_at_zero() {
        let meets =
            |reviews: &[Value], count| approvals_met(reviews, "bot", "head", count).unwrap();
        assert!(!meets(&[], 0));
        assert!(!meets(&[vote(1, "other")], 0));
        assert!(meets(&[vote(1, "bot")], 0));
        assert!(meets(&[vote(1, "bot")], 1));
        assert!(!meets(&[vote(1, "bot")], 2));
        assert!(reviewer_approved(&[vote(1, "bot")], "bot", "head").unwrap());
        assert!(!meets(&[vote(1, "bot"), vote(2, "BOT")], 2));
        assert!(meets(&[vote(2, "bot"), vote(1, "other")], 2));
    }

    #[test]
    fn only_latest_formal_decisions_on_the_tested_head_count() {
        for (field, value) in [
            ("official", json!(false)),
            ("dismissed", json!(true)),
            ("stale", json!(true)),
            ("commit_id", json!("previous")),
            ("state", json!("REQUEST_CHANGES")),
        ] {
            let mut latest = vote(3, "Bot");
            latest[field] = value;
            let reviews = [latest, vote(1, "bot"), vote(2, "other")];
            assert_eq!(
                reviewer_approved(&reviews, "bot", "head").unwrap(),
                field == "official",
                "{field}"
            );
            assert!(
                !approvals_met(&reviews, "bot", "head", 1).unwrap(),
                "{field}"
            );
            assert!(
                !approvals_met(&reviews, "other", "head", 2).unwrap(),
                "{field}"
            );
        }
        let mut reviews = [vote(1, "other"), vote(2, "bot")];
        reviews[0]["state"] = json!("REQUEST_CHANGES");
        assert!(!approvals_met(&reviews, "bot", "head", 1).unwrap());
        reviews[0]["state"] = json!("COMMENT");
        assert!(approvals_met(&reviews, "bot", "head", 1).unwrap());
        assert!(approvals_met(&[vote(0, "bot")], "bot", "head", 1).is_err());
    }

    #[test]
    fn only_a_merge_strictly_after_every_reopen_counts() {
        let pull = json!({"merged_at":"2026-12-16T12:00:00Z"});
        let earlier = json!({"type":"reopen", "created_at":"2026-12-16T19:59:59+08:00"});
        let same = json!({"type":"reopen", "created_at":"2026-12-16T20:00:00+08:00"});
        let later = json!({"type":"reopened", "created_at":"2026-12-16T20:00:01+08:00"});
        assert_eq!(
            delivery_status(&pull, &[earlier.clone(), json!({"type":"comment"})]),
            Some(Delivery::Current)
        );
        assert_eq!(
            delivery_status(&pull, &[later.clone(), earlier.clone()]),
            Some(Delivery::Superseded)
        );
        assert_eq!(delivery_status(&pull, &[same, earlier.clone()]), None);
        assert_eq!(
            delivery_status(&pull, &[later, json!({"type":"reopen"})]),
            None
        );
        assert_eq!(delivery_status(&json!({}), &[earlier]), None);
    }
}
