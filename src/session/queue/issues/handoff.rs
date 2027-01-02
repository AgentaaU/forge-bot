//! Release ready children as ordinary Forgejo comments. The reconciliation
//! lock serializes close, poll and restart. The forge records each handoff.
use super::*;
use crate::notify::DescriptionKey;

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
                &self.coordination_parents(api.as_ref(), message).await?,
                message,
                Some(&message.body),
            ))
    }

    fn self_request(
        &self,
        owner: &UserRuntime,
        author: &str,
        body: &str,
    ) -> Option<RecordedMention<'_>> {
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
        let (target, mention, bounds) = self.parse_recipient(body).ok()??;
        (target.id == owner.id && !bounds.repeat).then_some(RecordedMention {
            target,
            leading: true,
            mention,
            bounds,
        })
    }

    pub(in crate::session::queue) fn has_coordination_parent(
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

    // A recorded delivery can predate the leading-handle rule. Never use this
    // path to start a plan or admit a new comment.
    pub(super) fn recorded_mention(
        &self,
        message: &mut ForgeMessage,
        author: &str,
        body: &str,
    ) -> Option<RecordedMention<'_>> {
        // A reminder cannot establish a plan or authorize another handoff.
        if idle::marked(body) {
            return None;
        }
        let matches = self.identities.agent_mentions(body);
        let [(target, range)] = matches.as_slice() else {
            return None;
        };
        self.check_author(message, author, target)?;
        let mut bounds = RequestOptions::default();
        let mention = crate::mention::options_after_handle(
            &body[range.end..],
            target.role == UserRole::Navigator,
            &mut bounds,
        )?;
        if bounds.invalid_after
            || (bounds.repeat && (target.role != UserRole::Default || !bounds.valid()))
        {
            return None;
        }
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

    fn comment_receipt(task: &ForgeMessage, id: i64, agent: bool) -> String {
        let mut comment = task.clone();
        comment.comment_id = Some(id);
        delivery_receipt(&delivery_key(&comment), agent)
    }

    fn cancelled_comment(&self, task: &ForgeMessage, comment: &IssueComment) -> Result<bool> {
        if let Some(id) = comment.id {
            let receipt = Self::comment_receipt(task, id, self.is_agent_author(&comment.author));
            self.delivery_cancelled(&receipt)
        } else {
            Ok(false)
        }
    }

    fn delivered_comment(&self, task: &ForgeMessage, id: i64, agent: bool) -> Result<bool> {
        self.delivery_seen(&Self::comment_receipt(task, id, agent))
    }

    pub(super) fn delivered_request(
        &self,
        task: &ForgeMessage,
        comment: &IssueComment,
    ) -> Result<bool> {
        let agent = self.is_agent_author(&comment.author);
        if let Some(id) = comment.id {
            return self.delivered_comment(task, id, agent);
        }
        self.delivery_seen(&Self::description_receipt(task, &comment.body, agent))
    }

    // Description keys include the original event, author and body hash.
    fn description_receipt(task: &ForgeMessage, body: &str, agent: bool) -> String {
        let key = DescriptionKey::new(task, "issues", body);
        delivery_receipt(&key.for_author(&task.author), agent)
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

    fn handoff_request(
        &self,
        message: &mut ForgeMessage,
        owner: &UserRuntime,
        comment: &IssueComment,
    ) -> Option<RecordedMention<'_>> {
        let request =
            if let Some(request) = self.self_request(owner, &comment.author, &comment.body) {
                if request.bounds.invalid_after {
                    return None;
                }
                message.author.clone_from(&comment.author);
                request
            } else {
                self.recorded_comment(message, comment)?
            };
        (request.leading || request.bounds.after.is_none()).then_some(request)
    }

    // Only accepted commands can establish a plan or prove delegation.
    fn recorded_handoff(
        &self,
        message: &mut ForgeMessage,
        owner: &UserRuntime,
        comment: &IssueComment,
    ) -> Result<Option<RecordedMention<'_>>> {
        let Some(request) = self.handoff_request(message, owner, comment) else {
            return Ok(None);
        };
        if self.cancelled_comment(message, comment)?
            || ((request.bounds.after.is_some() || request.bounds.repeat)
                && !self.delivered_request(message, comment)?)
        {
            return Ok(None);
        }
        Ok(Some(request))
    }

    // A direct human request can predate the leading-command rule. Rebuild
    // the original receipt only after checking today's author and recipient.
    fn direct_request(
        &self,
        message: &mut ForgeMessage,
        owner: &UserRuntime,
        issue: &Issue,
        comment: Option<&IssueComment>,
        comments: &[IssueComment],
        mut started: impl FnMut(&str, u64, Option<i64>) -> Result<bool>,
    ) -> Result<Option<(Mention, Option<u64>)>> {
        let Some(request) = (match comment {
            Some(c) => self.recorded_comment(message, c),
            None => self.recorded_mention(message, &issue.author, &issue.body),
        }) else {
            return Ok(None);
        };
        if request.target.id != owner.id || !request.bounds.valid() {
            return Ok(None);
        }
        let agent = self.is_agent_author(&message.author);
        let receipt = || match comment {
            Some(c) => Some(Self::comment_receipt(message, c.id?, agent)),
            None => Some(Self::description_receipt(message, &issue.body, agent)),
        };
        // Classify old scheduling links even when cancellation prevents
        // the request itself from authorizing this plan.
        if request.leading
            && let Some(after) = request.bounds.after
        {
            let Some(key) = receipt() else {
                return Ok(None);
            };
            if !started(&key, after, comment.and_then(|c| c.id))? {
                return Ok(None);
            }
        }
        let cancelled = match comment {
            Some(c) => self.cancelled_comment(message, c),
            None => self.auto.cancelled_description(message, &issue.body),
        };
        if cancelled? {
            return Ok(None);
        }
        // A plain Navigator reply may continue a linked PR discussion that
        // is invisible on this issue. Require positive evidence of research
        // for that exact comment before it can authorize dependency acceptance.
        if request.bounds.follow_up
            || (owner.role == UserRole::Navigator
                && request.bounds.allows_discussion()
                && comment
                    .is_some_and(|c| !Navigation::reported_first_step(owner, message, c, comments)))
        {
            return Ok(None);
        }
        if request.leading {
            return Ok(Some((request.mention, request.bounds.after)));
        }
        if agent {
            return Ok(None);
        }
        let Some(key) = receipt() else {
            return Ok(None);
        };
        Ok(self.delivery_seen(&key)?.then_some((request.mention, None)))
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
            for comment in api.issue_comments(&message).await? {
                if comment.author.eq_ignore_ascii_case(&owner.login)
                    && self
                        .recorded_handoff(&mut message, owner, &comment)?
                        .is_some_and(|r| r.leading && r.target.id == worker.id)
                    && links_parent(&comment.body, task)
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
        let mut legacy_waits = HashSet::new();
        for dependency in &dependencies {
            if self.legacy_scheduling_link(task, dependency.number)? {
                legacy_waits.insert(dependency.number);
            }
        }
        // An old delivery can outlive the receipt for the dependency it
        // created. Classify its link even while the request is still parked.
        let mut uncertain = HashMap::new();
        let mut queued = None;
        let mut started = |receipt: &str, after: u64, id: Option<i64>| {
            let jobs = match &queued {
                Some(jobs) => jobs,
                None => queued.insert(self.queued_waits(&task.repository)?),
            };
            let parked = |key: &str| jobs.iter().any(|job| job.auto_key.as_deref() == Some(key));
            let queue_only = queue_only_receipt(receipt);
            if self.auto.is_seen(&queue_only)? {
                return Ok(!parked(&queue_only));
            }
            let delivered = self.auto.is_seen(receipt)?;
            let pending = parked(receipt);
            let cancelled_legacy = self.auto.is_seen(&cancelled_receipt(receipt))?;
            if (delivered || pending || cancelled_legacy)
                && dependencies.iter().any(|d| d.number == after)
                && !legacy_waits.contains(&after)
                && !self.auto.is_seen(&format!("reused:{after}:{receipt}"))?
            {
                uncertain.entry(after).or_insert(id);
            }
            Ok(delivered && !pending)
        };
        let initial =
            self.direct_request(&mut message, owner, issue, None, comments, &mut started)?;
        let mut direct = initial.as_ref().is_some_and(|(_, after)| after.is_none());
        let opening = initial.as_ref().is_some_and(|(_, after)| after.is_some())
            && owner.role != UserRole::Navigator;
        let mut direct_offset = initial.and_then(|(m, _)| m.ascension);
        let mut scheduled_requests = Vec::new();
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
                if let Some((request, after)) = self.direct_request(
                    &mut message,
                    owner,
                    issue,
                    Some(comment),
                    comments,
                    &mut started,
                )? {
                    if after.is_none() {
                        direct = true;
                    } else if owner.role != UserRole::Navigator {
                        scheduled_requests.push(comment);
                    }
                    direct_offset = request.ascension.or(direct_offset);
                    offset = request.ascension.or(offset);
                }
                continue;
            }

            let Some(recorded) = self.handoff_request(&mut message, owner, comment) else {
                continue;
            };
            if recorded.target.id != owner.id {
                continue;
            }
            if let Some(after) = recorded.bounds.after {
                let Some(id) = comment.id else { continue };
                if !started(&Self::comment_receipt(&message, id, true), after, Some(id))? {
                    continue;
                }
            }
            if self.cancelled_comment(&message, comment)? {
                continue;
            }
            // Apply the same parent check as live assignment delivery.
            let parents = match &parents {
                Some(issues) => issues,
                None => parents.insert(self.coordination_parents(api.as_ref(), task).await?),
            };
            let same_account = owner.login.eq_ignore_ascii_case(author);
            if !self.has_coordination_parent(
                parents,
                &message,
                same_account.then_some(body.as_str()),
            ) {
                continue;
            }
            if !recorded.leading {
                let history = match &timeline {
                    Some(history) => history,
                    None => timeline.insert(api.issue_timeline(task).await?),
                };
                let mut source = None;
                for id in history.handoff_ids(author, &owner.login, comment) {
                    if self.delivered_comment(task, id, true)? {
                        source = Some(id);
                        break;
                    }
                }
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
            offset = recorded.mention.ascension.or(offset);
        }

        // Without proof that the link already belonged to the plan, keep
        // a possible legacy wait out of dispatch, even if history is down.
        if !uncertain.is_empty() {
            if timeline.is_none() {
                timeline = api.issue_timeline(task).await.ok();
            }
            for (number, id) in uncertain {
                if !timeline.as_ref().zip(id).is_some_and(|(history, id)| {
                    history.link_predates_request(&task.repository, number, id)
                }) {
                    legacy_waits.insert(number);
                }
            }
        }

        let mut links = if handoffs.is_empty() {
            None
        } else if timeline.is_none() && legacy_waits.is_empty() {
            api.dependencies_added_by(task, &owner.login, &handoffs)
                .await?
        } else {
            let history = match &timeline {
                Some(history) => history,
                None => timeline.insert(api.issue_timeline(task).await?),
            };
            history.links_added_by(&task.repository, &owner.login, &handoffs)
        };
        // Each set accounts for all removals through the end of the same
        // timeline. Preserve the children of the first verified handoff.
        if !recovered.is_empty() {
            links.get_or_insert_default().extend(recovered);
        }
        // Scheduling does not turn old dependencies into children. Without
        // an independent plan, only later links made by the coordinator
        // itself can establish work under the scheduled request.
        if links.is_none() && !direct && (opening || !scheduled_requests.is_empty()) {
            let history = match &timeline {
                Some(history) => history,
                None => timeline.insert(api.issue_timeline(task).await?),
            };
            links = history.links_after_requests(
                &task.repository,
                &owner.login,
                &scheduled_requests,
                opening,
            );
            if opening && let Some(links) = &mut links {
                message.author.clone_from(&issue.author);
                let key = Self::description_receipt(
                    &message,
                    &issue.body,
                    self.is_agent_author(&issue.author),
                );
                let Some(prior) = self.auto.receipt_suffix(&format!("opening:{key}:"))? else {
                    return Ok(None);
                };
                for number in serde_json::from_str::<Vec<u64>>(&prior)? {
                    links.remove(&number);
                }
            }
        }
        let current = self.sessions.workflow_ascension(task)?;
        // A previous assignment cannot authorize or suppress a direct plan.
        // A current handoff with no children must still wait for its own links.
        if links.is_none() && !direct {
            return Ok(None);
        }
        let (mut children, prerequisites): (Vec<_>, Vec<_>) =
            dependencies.into_iter().partition(|issue| {
                !legacy_waits.contains(&issue.number)
                    && links
                        .as_ref()
                        .is_none_or(|links| links.contains(&issue.number))
            });
        if children.is_empty() {
            return Ok(None);
        }
        // An old queue may have linked a follow-up to work downstream of
        // a child still to be dispatched. Don't deadlock that existing plan.
        let dispatching =
            owner.role == UserRole::Orchestrator && children.iter().any(|child| !child.closed);
        let mut deferred = HashSet::new();
        if dispatching && !legacy_waits.is_empty() {
            if links.is_none() {
                deferred = legacy_waits;
            } else if let Some(history) = &timeline {
                let later = history.links_after_first_child(&task.repository, &children);
                deferred.extend(legacy_waits.intersection(&later));
            }
        }
        if !self
            .prerequisites_met_except(&task.repository, &prerequisites, &deferred)
            .await?
        {
            return Ok(None);
        }
        if owner.role == UserRole::Orchestrator {
            self.expand_children(
                api.as_ref(),
                task,
                &owner.login,
                &mut children,
                &prerequisites,
            )
            .await?;
        }
        Ok(Some(Plan {
            children,
            prerequisites,
            ascension: current.or(if links.is_none() {
                direct_offset
            } else {
                offset
            }),
        }))
    }

    pub(super) async fn release_children(
        &self,
        parent: &ForgeMessage,
        owner: &UserRuntime,
        children: &[Issue],
        changed: Option<u64>,
        retry_child: Option<u64>,
    ) {
        let closed = children
            .iter()
            .any(|c| c.closed && changed.is_none_or(|n| n == c.number));
        for child in children
            .iter()
            .filter(|c| !c.closed && retry_child.is_none_or(|n| n == c.number))
        {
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
        // The dependency listing can omit the issue body. Check the
        // current description before both assignment and handoff.
        let Some(issue) = api.issue(task).await? else {
            return Ok(true);
        };
        if let Some(request) = self.recorded_mention(&mut message, &issue.author, &issue.body)
            && request.target.role == UserRole::Default
        {
            let description = DescriptionKey::new(task, "issues", &issue.body);
            let receipt = delivery_receipt(
                &description.for_author(&issue.author),
                self.is_agent_author(&issue.author),
            );
            if self.delivery_seen(&receipt)? {
                return Ok(true);
            }
            // A close can beat either an opening or an edit. Only rejection
            // of this exact body releases the handoff. Forgejo reports the
            // editor on the webhook but the creator on the issue.
            if request.leading
                && request.bounds.after.is_some()
                && !self.auto.rejected_description(&description)?
            {
                return Ok(true);
            }
        }
        let mut timeline = None;
        for comment in &api.issue_comments(task).await? {
            let IssueComment { author, body, .. } = comment;
            let Some(recorded) = self.handoff_request(&mut message, owner, comment) else {
                continue;
            };
            if recorded.target.id == owner.id
                && author.eq_ignore_ascii_case(&owner.login)
                && !links_parent(body, parent)
            {
                continue;
            }
            let target = recorded.target;
            if target.role != UserRole::Default
                && !(author.eq_ignore_ascii_case(&owner.login)
                    && matches!(target.role, UserRole::Planner | UserRole::Orchestrator))
            {
                continue;
            }
            if recorded.leading {
                // A close or startup sweep can see a comment before the
                // webhook or poller resolves it. Defer a competing dispatch
                // until admission has explicitly rejected the request.
                if recorded.bounds.after.is_some() || recorded.bounds.repeat {
                    let Some(id) = comment.id else { continue };
                    let receipt = Self::comment_receipt(task, id, self.is_agent_author(author));
                    if self.auto.is_seen(&format!("rejected:{receipt}"))? {
                        continue;
                    }
                }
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
            for id in history.handoff_ids(&owner.login, &target.login, comment) {
                if self.delivered_comment(task, id, agent)? {
                    return Ok(true);
                }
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

    pub(super) async fn handoff_authority(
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
