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

    fn authorized_request(
        &self,
        message: &mut ForgeMessage,
        recipient: &UserRuntime,
        author: &str,
        body: &str,
    ) -> Option<Mention> {
        let (target, mention) = self.parse_recipient(body).ok()??;
        self.check_author(message, author, target)?;
        (target.id == recipient.id).then_some(mention)
    }

    // A recorded delivery can predate the leading-handle rule. Never use this
    // path to start a plan or admit a new comment.
    pub(super) fn recorded_mention(
        &self,
        message: &mut ForgeMessage,
        author: &str,
        body: &str,
    ) -> Option<RecordedMention<'_>> {
        let matches = self.identities.agent_mentions(body);
        let [(target, range)] = matches.as_slice() else {
            return None;
        };
        self.check_author(message, author, target)?;
        let mut bounds = RoundOptions::default();
        let mention = crate::mention::options_after_handle(
            &body[range.end..],
            (target.role == UserRole::Navigator).then_some(&mut bounds),
        )?;
        Some(RecordedMention {
            target,
            leading: body[..range.start].trim().is_empty(),
            mention,
            bounds,
        })
    }

    fn check_author(
        &self,
        message: &mut ForgeMessage,
        author: &str,
        target: &UserRuntime,
    ) -> Option<()> {
        if author.is_empty() || author.eq_ignore_ascii_case(&target.login) {
            return None;
        }
        message.author = author.to_owned();
        self.policy
            .authorize_with_agent(message, self.is_agent_author(author))
            .ok()
    }

    fn is_agent_author(&self, author: &str) -> bool {
        self.identities
            .by_login(author)
            .is_some_and(|u| u.is_agent())
    }

    fn delivered_comment(&self, task: &ForgeMessage, id: i64, agent: bool) -> bool {
        let mut comment = task.clone();
        comment.comment_id = Some(id);
        self.auto
            .is_seen(&delivery_receipt(&delivery_key(&comment), agent))
    }

    pub(super) fn delivered_request(&self, task: &ForgeMessage, comment: &IssueComment) -> bool {
        let agent = self.is_agent_author(&comment.author);
        if let Some(id) = comment.id {
            return self.delivered_comment(task, id, agent);
        }
        self.delivered_description(task, &comment.body, agent)
    }

    // Description keys include the original event, author and body hash.
    fn delivered_description(&self, task: &ForgeMessage, body: &str, agent: bool) -> bool {
        let mut source = task.clone();
        source.event = "issues".into();
        source.body = body.to_owned();
        source.comment_id = None;
        source.review_id = None;
        self.auto
            .is_seen(&delivery_receipt(&delivery_key(&source), agent))
    }

    // An edit can change the recipient while keeping the same receipt ID.
    // Only unchanged comments may use the legacy non-leading syntax.
    pub(super) fn recorded_comment(
        &self,
        message: &mut ForgeMessage,
        comment: &IssueComment,
    ) -> Option<RecordedMention<'_>> {
        self.recorded_mention(message, &comment.author, &comment.body)
            .filter(|request| request.leading || !comment.edited)
    }

    // A direct human request can predate the leading-command rule. Rebuild
    // the original receipt only after checking today's author and recipient.
    fn direct_request(
        &self,
        message: &mut ForgeMessage,
        owner: &UserRuntime,
        issue: &Issue,
        comment: Option<&IssueComment>,
    ) -> Option<Mention> {
        let request = match comment {
            Some(c) => self.recorded_comment(message, c)?,
            None => self.recorded_mention(message, &issue.author, &issue.body)?,
        };
        if request.target.id != owner.id {
            return None;
        }
        if request.leading {
            return Some(request.mention);
        }
        if self.is_agent_author(&message.author) {
            return None;
        }
        let delivered = match comment {
            Some(c) => self.delivered_comment(message, c.id?, false),
            None => self.delivered_description(message, &issue.body, false),
        };
        delivered.then_some(request.mention)
    }

    /// With no local receipt, an established plan needs a second, independent
    /// handoff from the specialist to an assigned worker on one of its links.
    async fn has_worker_handoff(
        &self,
        task: &ForgeMessage,
        owner: &UserRuntime,
        dependencies: &[Issue],
        links: &HashSet<u64>,
    ) -> Result<bool> {
        let worker = self.identities.default_user();
        let api = self.api_for(Some(&owner.id));
        for child in dependencies {
            if !links.contains(&child.number) || !child.assigned_to(&worker.login) {
                continue;
            }
            let Some(mut message) = self.agent_message(&task.repository, child.number) else {
                continue;
            };
            for (author, body) in api.conversation(&message).await? {
                if author.eq_ignore_ascii_case(&owner.login)
                    && self
                        .authorized_request(&mut message, worker, &author, &body)
                        .is_some()
                    && links_parent(&body, task)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// For a delegated issue, only links the specialist added to this plan
    /// identify children. An issue's creator or prior dispatches say nothing
    /// about its role here. Forgejo records link events in both directions.
    pub(super) async fn ready_plan(
        &self,
        task: &ForgeMessage,
        issue: &Issue,
        owner: &UserRuntime,
        comments: &[IssueComment],
        dependencies: Vec<Issue>,
    ) -> Result<Option<Plan>> {
        let mut message = task.clone();
        let initial = self.direct_request(&mut message, owner, issue, None);
        let mut direct = initial.is_some();
        let mut direct_offset = initial.and_then(|m| m.ascension);
        let mut offset = direct_offset;
        let mut handoffs = Vec::new();
        let mut recovered = HashSet::new();
        let mut timeline = None;
        let mut parents = None;
        let api = self.api_for(Some(&owner.id));
        // Read requests in forge order. An explicit zero resets an earlier
        // offset. A later retry does not start a new nested plan.
        for comment in comments {
            let IssueComment { author, body, .. } = comment;
            let delegated = matches!(owner.role, UserRole::Planner | UserRole::Orchestrator)
                && self
                    .identities
                    .by_login(author)
                    .is_some_and(|u| u.role == UserRole::Orchestrator);
            if !delegated {
                if let Some(request) =
                    self.direct_request(&mut message, owner, issue, Some(comment))
                {
                    direct = true;
                    direct_offset = request.ascension.or(direct_offset);
                    offset = request.ascension.or(offset);
                }
                continue;
            }

            let (request, leading) = if let Some(request) = self.self_request(owner, author, body) {
                message.author.clone_from(author);
                (request, true)
            } else {
                let Some(recorded) = self.recorded_comment(&mut message, comment) else {
                    continue;
                };
                if recorded.target.id != owner.id {
                    continue;
                }
                (recorded.mention, recorded.leading)
            };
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
            if !leading {
                let history = match &timeline {
                    Some(history) => history,
                    None => timeline.insert(api.issue_timeline(task).await?),
                };
                let source = history
                    .handoff_ids(author, &owner.login, comment)
                    .find(|&id| self.delivered_comment(task, id, true));
                let Some(links) =
                    history.delegated_links(&task.repository, author, &owner.login, body, source)
                else {
                    continue;
                };
                // A status note between two links cannot split a direct plan.
                // Forge-only recovery requires both handoffs to name their parent.
                if source.is_none()
                    && (direct
                        || !self.has_coordination_parent(parents, &message, Some(body))
                        || !self
                            .has_worker_handoff(task, owner, &dependencies, &links)
                            .await?)
                {
                    continue;
                }
                recovered.extend(links);
            } else {
                handoffs.push((author.as_str(), body.as_str()));
            }
            offset = request.ascension.or(offset);
        }

        let mut links = if handoffs.is_empty() {
            None
        } else if let Some(history) = timeline {
            history.links_added_by(&task.repository, &owner.login, &handoffs)
        } else {
            api.dependencies_added_by(task, &owner.login, &handoffs)
                .await?
        };
        // Each set accounts for all removals through the end of the same
        // timeline. Preserve the children of the first verified handoff.
        if !recovered.is_empty() {
            links.get_or_insert_default().extend(recovered);
        }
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
                .release_child(parent, owner, &task, child, closed, changed)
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
        original: &Issue,
        closed: bool,
        changed: Option<u64>,
    ) -> Result<()> {
        let worker = self.identities.default_user();
        let api = self.api_for(Some(&owner.id)).as_ref();
        if self
            .already_dispatched(api, parent, task, owner, original)
            .await?
        {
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
            || self
                .already_dispatched(api, parent, task, owner, original)
                .await?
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
        original: &Issue,
    ) -> Result<bool> {
        // The owner can delegate initial work and acceptance fixes on a child issue.
        // A separate request for planning from someone else is not that handoff.
        let mut message = task.clone();
        let mut timeline = None;
        for comment in &api.issue_comments(task).await? {
            let IssueComment { author, body, .. } = comment;
            if self.self_request(owner, author, body).is_some() {
                if links_parent(body, parent) {
                    return Ok(true);
                }
                continue;
            }
            let Some(recorded) = self.recorded_comment(&mut message, comment) else {
                continue;
            };
            let target = recorded.target;
            if target.role != UserRole::Default
                && !(author.eq_ignore_ascii_case(&owner.login)
                    && matches!(target.role, UserRole::Planner | UserRole::Orchestrator))
            {
                continue;
            }
            if recorded.leading {
                return Ok(true);
            }
            let agent = self.is_agent_author(author);
            if !original.assigned_to(&target.login)
                || (agent && !author.eq_ignore_ascii_case(&owner.login))
            {
                continue;
            }
            let history = match &timeline {
                Some(history) => history,
                None => timeline.insert(api.issue_timeline(task).await?),
            };
            if history
                .handoff_ids(&owner.login, &target.login, comment)
                .any(|id| self.delivered_comment(task, id, agent))
            {
                return Ok(true);
            }
        }
        Ok(false)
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
        let comments = api.issue_comments(parent).await?;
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
