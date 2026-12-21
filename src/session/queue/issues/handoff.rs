//! Release ready children as ordinary Forgejo comments. The reconciliation
//! lock serializes close, poll and restart. The forge records each handoff.
use super::*;

impl Inner {
    pub(super) fn authorized_request(
        &self,
        message: &mut ForgeMessage,
        recipient: &UserRuntime,
        author: &str,
        body: &str,
    ) -> Option<Mention> {
        let (target, mention) = self.parse_recipient(body).ok()??;
        if target.id != recipient.id
            || author.is_empty()
            || author.eq_ignore_ascii_case(&recipient.login)
        {
            return None;
        }
        message.author = author.to_owned();
        let agent = self
            .identities
            .by_login(author)
            .is_some_and(|u| u.is_agent());
        self.policy.authorize_with_agent(message, agent).ok()?;
        Some(mention)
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
        if self.already_dispatched(api, task).await? {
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
            || self.already_dispatched(api, task).await?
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

    async fn already_dispatched(&self, api: &dyn ForgeApi, task: &ForgeMessage) -> Result<bool> {
        let mut message = task.clone();
        let worker = self.identities.default_user();
        Ok(api.conversation(task).await?.iter().any(|(author, body)| {
            self.authorized_request(&mut message, worker, author, body)
                .is_some()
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
        if !authorized
            || !api
                .issues_for(parent, Issues::Dependencies)
                .await?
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
