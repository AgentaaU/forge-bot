//! Release ready children as ordinary Forgejo comments. The reconciliation
//! lock serializes close, poll and restart. The forge records each handoff.
use super::*;

pub(super) struct Plan {
    pub children: Vec<Issue>,
    pub prerequisites: Vec<Issue>,
    pub ascension: Option<i8>,
}

impl Inner {
    // Only a directed handoff on a different issue can address the
    // orchestrator itself. Ordinary replies and PRs stay in the same thread.
    pub(in crate::session::queue) async fn is_child_handoff(
        &self,
        message: &ForgeMessage,
        owner: &UserRuntime,
    ) -> Result<bool> {
        if message.is_pull_request
            || message.reply_target != crate::forge::ReplyTarget::Conversation
            || message.comment_id.is_none_or(|id| id <= 0)
            || message.number.is_none_or(|n| n == 0)
            || self
                .self_request(owner, &message.author, &message.body)
                .is_none()
        {
            return Ok(false);
        }
        let api = self.api_for(Some(&owner.id));
        Ok(api
            .issue(message)
            .await?
            .is_some_and(|issue| !issue.closed && issue.assigned_to(&owner.login))
            && self.has_coordination_parent(
                &api.issues_for(message, Issues::Dependents).await?,
                message,
                Some(&message.body),
            ))
    }

    fn self_request(&self, owner: &UserRuntime, author: &str, body: &str) -> Option<Mention> {
        if owner.role != UserRole::Orchestrator
            || owner.token.is_none()
            || !owner.login.eq_ignore_ascii_case(author)
            || !body
                .split_whitespace()
                .next()?
                .strip_prefix('@')?
                .eq_ignore_ascii_case(author)
        {
            return None;
        }
        let (target, mention) = self.parse_recipient(body).ok()??;
        (target.id == owner.id).then_some(mention)
    }

    pub(super) fn has_coordination_parent(
        &self,
        parents: &[Issue],
        task: &ForgeMessage,
        self_request: Option<&str>,
    ) -> bool {
        parents.iter().any(|parent| {
            !parent.closed
                && Some(parent.number) != task.number
                && parent.assigned_to(&task.author)
                && self_request.is_none_or(|body| {
                    self.agent_message(&task.repository, parent.number)
                        .is_some_and(|parent| links_parent(body, &parent))
                })
        })
    }

    pub(super) fn authorized_request(
        &self,
        message: &mut ForgeMessage,
        recipient: &UserRuntime,
        author: &str,
        body: &str,
    ) -> Option<Mention> {
        let (target, mention) = self.authorized_mention(message, author, body)?;
        (target.id == recipient.id).then_some(mention)
    }

    fn authorized_mention(
        &self,
        message: &mut ForgeMessage,
        author: &str,
        body: &str,
    ) -> Option<(&UserRuntime, Mention)> {
        let (target, mention) = self.parse_recipient(body).ok()??;
        if author.is_empty() || author.eq_ignore_ascii_case(&target.login) {
            return None;
        }
        message.author = author.to_owned();
        let agent = self
            .identities
            .by_login(author)
            .is_some_and(|u| u.is_agent());
        self.policy.authorize_with_agent(message, agent).ok()?;
        Some((target, mention))
    }

    /// For a delegated issue, only links the specialist added to this plan
    /// identify children. An issue's creator or prior dispatches say nothing
    /// about its role here. Forgejo records link events in both directions.
    pub(super) async fn ready_plan(
        &self,
        task: &ForgeMessage,
        issue: &Issue,
        owner: &UserRuntime,
        comments: &[(String, String)],
        dependencies: Vec<Issue>,
    ) -> Result<Option<Plan>> {
        let mut message = task.clone();
        let initial = self.authorized_request(&mut message, owner, &issue.author, &issue.body);
        let mut direct = initial.is_some();
        let mut direct_offset = initial.and_then(|m| m.ascension);
        let mut offset = direct_offset;
        let mut handoffs = Vec::new();
        let mut parents = None;
        let api = self.api_for(Some(&owner.id));
        // Read requests in forge order. An explicit zero resets an earlier
        // offset. A later retry does not start a new nested plan.
        for (author, body) in comments {
            let request = if let Some(request) = self.self_request(owner, author, body) {
                message.author.clone_from(author);
                request
            } else if let Some(request) = self.authorized_request(&mut message, owner, author, body)
            {
                request
            } else {
                continue;
            };
            if matches!(owner.role, UserRole::Planner | UserRole::Orchestrator)
                && self
                    .identities
                    .by_login(author)
                    .is_some_and(|u| u.role == UserRole::Orchestrator)
            {
                // Apply the same parent check as live assignment delivery.
                let parents = match &parents {
                    Some(issues) => issues,
                    None => parents.insert(api.issues_for(task, Issues::Dependents).await?),
                };
                let same_account = owner.login.eq_ignore_ascii_case(author);
                if !self.has_coordination_parent(
                    parents,
                    &message,
                    same_account.then_some(body.as_str()),
                ) {
                    continue;
                }
                handoffs.push((author.as_str(), body.as_str()));
            } else {
                direct = true;
                direct_offset = request.ascension.or(direct_offset);
            }
            offset = request.ascension.or(offset);
        }

        let links = if handoffs.is_empty() {
            None
        } else {
            api.dependencies_added_by(task, &owner.login, &handoffs)
                .await?
        };
        let current = self.sessions.workflow_ascension(task);
        // A previous assignment cannot authorize or suppress a direct plan.
        // A current handoff with no children must still wait for its own links.
        let Some(links) = links else {
            return Ok(direct.then_some(Plan {
                children: dependencies,
                prerequisites: vec![],
                ascension: current.or(direct_offset),
            }));
        };
        let (children, prerequisites): (Vec<_>, Vec<_>) = dependencies
            .into_iter()
            .partition(|issue| links.contains(&issue.number));
        if children.is_empty()
            || !self
                .prerequisites_met(&task.repository, &prerequisites)
                .await?
        {
            return Ok(None);
        }
        Ok(Some(Plan {
            children,
            prerequisites,
            ascension: current.or(offset),
        }))
    }

    pub(super) async fn release_children(
        &self,
        parent: &ForgeMessage,
        owner: &UserRuntime,
        children: &[Issue],
        changed: Option<u64>,
    ) {
        let closed = children
            .iter()
            .any(|c| c.closed && changed.is_none_or(|n| n == c.number));
        for child in children.iter().filter(|c| !c.closed) {
            let Some(task) = self.issue_message(&parent.repository, child.number) else {
                continue;
            };
            if let Err(error) = self
                .release_child(parent, owner, &task, closed, changed)
                .await
            {
                tracing::warn!(%error, number=child.number, "child handoff pending");
                if let Err(error) = self.report_blocker(parent, owner, &task).await {
                    tracing::warn!(%error, number=child.number, "cannot report blocked handoff");
                }
            }
        }
    }

    async fn release_child(
        &self,
        parent: &ForgeMessage,
        owner: &UserRuntime,
        task: &ForgeMessage,
        closed: bool,
        changed: Option<u64>,
    ) -> Result<()> {
        let worker = self.identities.default_user();
        let api = self.api_for(Some(&owner.id)).as_ref();
        if self.already_dispatched(api, parent, task, owner).await? {
            return Ok(());
        }
        // The orchestrator owns the initial assignments. An external
        // prerequisite can also release a child on a close or poll.
        let Some(blockers) = self.ready_prerequisites(api, task).await? else {
            return Ok(());
        };
        if !closed
            && !blockers
                .iter()
                .any(|b| changed.is_none_or(|n| n == b.number))
        {
            return Ok(());
        }
        if self.handoff_authority(parent, owner, task).await?.is_none() {
            return Ok(());
        }
        api.assign_child(task, &owner.login, &worker.login).await?;

        // The assignment and comment are separate forge writes. Re-read
        // everything that can invalidate the second, including manual work.
        let Some(offset) = self.handoff_authority(parent, owner, task).await? else {
            return Ok(());
        };
        let Some(child) = api.issue(task).await? else {
            return Ok(());
        };
        if child.closed
            || self.ready_prerequisites(api, task).await?.is_none()
            || self.already_dispatched(api, parent, task, owner).await?
        {
            return Ok(());
        }
        if !child.assigned_to(&worker.login) {
            return Err(BotError::ForgeApi("child assignment changed".into()));
        }
        let option = if offset == 0 {
            String::new()
        } else {
            format!(" --ascension={offset:+}")
        };
        let body = format!(
            "{}{option} Implement and validate this issue using its scope and checks. See the [parent plan]({}).",
            worker.trigger(),
            parent.location
        );
        // Webhooks and polling admit the real comment id. A lost response
        // is success if the same author and text are visible.
        if let Err(error) = api.post_issue_comment(task, &body).await
            && !api
                .conversation(task)
                .await?
                .iter()
                .any(|(author, text)| owner.login.eq_ignore_ascii_case(author) && text == &body)
        {
            return Err(error);
        }
        Ok(())
    }

    async fn already_dispatched(
        &self,
        api: &dyn ForgeApi,
        parent: &ForgeMessage,
        task: &ForgeMessage,
        owner: &UserRuntime,
    ) -> Result<bool> {
        // The owner can delegate initial work and acceptance fixes on a child issue.
        // A separate request for planning from someone else is not that handoff.
        let mut message = task.clone();
        Ok(api.conversation(task).await?.iter().any(|(author, body)| {
            if self.self_request(owner, author, body).is_some() {
                return links_parent(body, parent);
            }
            self.authorized_mention(&mut message, author, body)
                .is_some_and(|(target, _)| {
                    target.role == UserRole::Default
                        || (author.eq_ignore_ascii_case(&owner.login)
                            && matches!(target.role, UserRole::Planner | UserRole::Orchestrator))
                })
        }))
    }

    async fn report_blocker(
        &self,
        parent: &ForgeMessage,
        owner: &UserRuntime,
        task: &ForgeMessage,
    ) -> Result<()> {
        if self.handoff_authority(parent, owner, task).await?.is_none() {
            return Ok(());
        }
        let api = self.api_for(Some(&owner.id));
        let blocker = format!(
            "Cannot confirm the assignment and handoff for #{}. Check the parent link, prerequisites, assignment and existing comments before retrying.",
            task.number.expect("authorized issue")
        );
        if !api
            .conversation(parent)
            .await?
            .iter()
            .any(|(login, body)| login.eq_ignore_ascii_case(&owner.login) && body == &blocker)
        {
            api.post_issue_comment(parent, &blocker).await?;
        }
        Ok(())
    }

    async fn handoff_authority(
        &self,
        parent: &ForgeMessage,
        owner: &UserRuntime,
        task: &ForgeMessage,
    ) -> Result<Option<i8>> {
        let api = self.api_for(Some(&owner.id));
        let Some(issue) = api.issue(parent).await? else {
            return Ok(None);
        };
        if issue.closed || !issue.assigned_to(&owner.login) {
            return Ok(None);
        }
        let comments = api.conversation(parent).await?;
        let dependencies = api.issues_for(parent, Issues::Dependencies).await?;
        let Some(plan) = self
            .ready_plan(parent, &issue, owner, &comments, dependencies)
            .await?
        else {
            return Ok(None);
        };
        if !plan
            .children
            .iter()
            .any(|c| Some(c.number) == task.number && !c.closed)
        {
            return Ok(None);
        }
        Ok(Some(plan.ascension.unwrap_or(0)))
    }
}

// Parse link destinations separately from ordinary text. A label such as
// [#1] can refer to an entirely different repository.
fn links_parent(body: &str, parent: &ForgeMessage) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let Some(number) = parent.number else {
        return false;
    };
    let reference = format!("#{number}");
    let local = |url: &str| {
        url.split_once("#issuecomment-")
            .map_or(url, |(base, _)| base)
            == parent.location.as_str()
    };
    let mut hidden = 0;
    Parser::new(body).any(|event| match event {
        Event::Start(Tag::Link { dest_url, .. }) => {
            hidden += 1;
            hidden == 1 && local(&dest_url)
        }
        Event::Start(Tag::Image { .. } | Tag::CodeBlock(_)) => {
            hidden += 1;
            false
        }
        Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => {
            hidden -= 1;
            false
        }
        Event::Text(text) if hidden == 0 => text.split_whitespace().any(|word| {
            let word = word
                .trim_start_matches('(')
                .trim_end_matches(['.', ',', ':', ';', '!', '?', ')']);
            word == reference || local(word)
        }),
        _ => false,
    })
}
