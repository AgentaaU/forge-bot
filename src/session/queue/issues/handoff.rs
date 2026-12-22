//! Release ready children as ordinary Forgejo comments. The reconciliation
//! lock serializes close, poll and restart. The forge records each handoff.
use super::*;

pub(super) struct Plan {
    pub children: Vec<Issue>,
    pub prerequisites: Vec<Issue>,
}

impl Inner {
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
        owner: &UserRuntime,
        comments: &[(String, String)],
        dependencies: Vec<Issue>,
    ) -> Result<Option<Plan>> {
        let mut message = task.clone();
        let delegated = matches!(owner.role, UserRole::Planner | UserRole::Orchestrator)
            && comments.iter().any(|(author, body)| {
                self.identities
                    .by_login(author)
                    .is_some_and(|u| u.role == UserRole::Orchestrator)
                    && self
                        .authorized_request(&mut message, owner, author, body)
                        .is_some()
            });
        if !delegated {
            return Ok(Some(Plan {
                children: dependencies,
                prerequisites: vec![],
            }));
        }

        let links = self
            .api_for(Some(&owner.id))
            .dependencies_added_by(task, &owner.login)
            .await?;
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
        if self.already_dispatched(api, task, owner).await? {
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
            || self.already_dispatched(api, task, owner).await?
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
        task: &ForgeMessage,
        owner: &UserRuntime,
    ) -> Result<bool> {
        // The owner can delegate initial work and acceptance fixes to a peer.
        // A separate request for planning from someone else is not that handoff.
        let mut message = task.clone();
        Ok(api.conversation(task).await?.iter().any(|(author, body)| {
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
        let mut message = parent.clone();
        let mut authorized = false;
        let mut offset = 0;
        for (author, body) in std::iter::once(&(issue.author, issue.body)).chain(&comments) {
            if let Some(request) = self.authorized_request(&mut message, owner, author, body) {
                authorized = true;
                offset = request.ascension.unwrap_or(offset);
            }
        }
        if !authorized {
            return Ok(None);
        }
        let dependencies = api.issues_for(parent, Issues::Dependencies).await?;
        let Some(plan) = self
            .ready_plan(parent, owner, &comments, dependencies)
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
        Ok(Some(
            self.sessions.workflow_ascension(parent).unwrap_or(offset),
        ))
    }
}
