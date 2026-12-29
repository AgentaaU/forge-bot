//! A leading --after belongs to one durable job, not the Forgejo issue graph.
//! A wake-up is a hint to read the prerequisite issue again.
use super::*;

impl Inner {
    // Older queues wrote native links. Don't dispatch those as children on upgrade.
    pub(super) fn legacy_scheduling_link(&self, task: &ForgeMessage, after: u64) -> Result<bool> {
        self.auto.is_seen(&format!(
            "dependency:{}:{}:{after}",
            task.repository.to_lowercase(),
            task.number.expect("issue")
        ))
    }

    pub(in crate::session::queue) async fn admit_after(
        &self,
        job: &Job,
        invalid: bool,
    ) -> Result<bool> {
        if let Some(key) = &job.auto_key
            && (self.delivery_recorded(key)? || self.auto.is_seen(&format!("rejected:{key}"))?)
        {
            return Ok(false);
        }
        if job.navigator.is_some() && self.sessions.navigation_exists(job.id)? {
            return Ok(false);
        }
        let result = match job.after {
            Some(number) if !invalid => self.after_ready(job, number, true).await,
            _ => Err(BotError::InvalidPayload(
                "Supply --after=N once, with a positive issue number.".into(),
            )),
        };
        let Err(error) = result else {
            // Even an already closed issue must be checked again at launch.
            return Ok(true);
        };
        tracing::warn!(%error, job=%job.id, "rejected sequential request");
        let detail = match error {
            BotError::InvalidPayload(reason) => reason,
            BotError::UnknownAgent(name) => unknown_agent_message(&name, &self.agents.names()),
            _ => "Cannot verify --after. Check read access to both issues and their dependencies."
                .into(),
        };
        if let Some(receipt) = &job.auto_key {
            // Deduplicate the rejection without issuing proof of admission.
            self.auto.remember(&format!("rejected:{receipt}"))?;
        }
        self.reply(
            &job.message,
            &format!("{detail} No job started. Correct the problem and post a new request."),
            job.user_id.as_deref(),
        )
        .await;
        // A close can observe the request before admission. Revisit the
        // deferred child under the same lock now that rejection is durable.
        if job.after.is_some()
            && job.message.forge == ForgeKind::Forgejo
            && (job.is_assignment()
                || job.user_id.as_deref() == Some(&self.identities.default_user().id))
            && !job.message.is_pull_request
            && let Err(error) = self.retry_deferred_child(&job.message).await
        {
            tracing::warn!(%error, job=%job.id, "could not recheck deferred handoff");
        }
        Ok(false)
    }

    async fn retry_deferred_child(&self, request: &ForgeMessage) -> Result<()> {
        let repo = &request.repository;
        let Some(task) = request.number.and_then(|n| self.issue_message(repo, n)) else {
            return Ok(());
        };
        let api = self.api_for(Some(&self.identities.default_user().id));
        for parent in api.issues_for(&task, Issues::Dependents).await? {
            if !parent.closed
                && let Some(message) = self.issue_message(repo, parent.number)
            {
                self.parent_updates(message, Recheck::DeferredChild(task.number.expect("issue")))
                    .await?;
            }
        }
        Ok(())
    }

    pub(in crate::session::queue) async fn after_ready(
        &self,
        job: &Job,
        after: u64,
        admission: bool,
    ) -> Result<bool> {
        let request = &job.message;
        let repo = &request.repository;
        let invalid = |reason: &str| BotError::InvalidPayload(reason.to_owned());
        let Some(task) = request.number.and_then(|n| self.issue_message(repo, n)) else {
            return Err(invalid(
                "Use --after on an issue in a workflow-enabled repository.",
            ));
        };
        if request.forge != ForgeKind::Forgejo
            || request.is_pull_request
            || request.reply_target != crate::forge::ReplyTarget::Conversation
            || request.number == Some(after)
        {
            return Err(invalid(
                "Use --after with a different issue in the same Forgejo repository.",
            ));
        }
        let user = self.user_for(job.user_id.as_deref())?;
        let agent = self
            .identities
            .by_login(&request.author)
            .is_some_and(|u| u.is_agent());
        self.policy.authorize_with_agent(request, agent)?;
        if agent != job.is_assignment()
            || self.identities.recipient(&request.body)?.id != user.id
            || (user.role == UserRole::Navigator) != job.navigator.is_some()
            || (request.author.eq_ignore_ascii_case(&user.login)
                && !self.is_child_handoff(request, &user).await?)
        {
            return Err(BotError::Unauthorized(
                "sequential request identity changed".into(),
            ));
        }
        // is_child_handoff already verified a self-delegation's parent.
        if agent && !request.author.eq_ignore_ascii_case(&user.login) {
            self.check_assignment_parent(job, &user).await?;
        }
        self.agents.get(&job.agent)?;
        let api = self.api_for(Some(&user.id));
        let Some(issue) = api.issue(&task).await? else {
            return Err(invalid("Cannot verify the requesting issue."));
        };
        if issue.closed
            || (!issue.assignees.is_empty() && !issue.assigned_to(&user.login))
            || (agent && !issue.assigned_to(&user.login))
        {
            return Err(invalid(
                "Check that the requesting issue is open and assigned to the intended account. Direct requests may also be unassigned.",
            ));
        }
        // A deleted or retargeted comment cannot authorize an old delivery.
        let original = match request.comment_id {
            Some(id) => api.issue_comments(&task).await?.iter().any(|comment| {
                comment.id == Some(id)
                    && comment.author.eq_ignore_ascii_case(&request.author)
                    && comment.body == request.body
            }),
            None => {
                issue.author.eq_ignore_ascii_case(&request.author) && issue.body == request.body
            }
        };
        if !original {
            return Err(invalid(
                "Cannot confirm the original --after request on this issue.",
            ));
        }

        let dependencies = api.issues_for(&task, Issues::Dependencies).await?;
        let source = self
            .issue_message(repo, after)
            .ok_or_else(|| invalid("Invalid prerequisite."))?;
        let prerequisite = api
            .issue(&source)
            .await?
            .ok_or_else(|| invalid("Cannot verify the prerequisite issue."))?;
        if admission {
            self.check_cycle(api.as_ref(), &task, source).await?;
            // Unlike a comment, an opening description has no timeline
            // event. Keep the links already present at admission out of
            // the work attributed to this delivery.
            if request.comment_id.is_none()
                && matches!(user.role, UserRole::Planner | UserRole::Orchestrator)
                && let Some(key) = &job.auto_key
            {
                let prior: Vec<_> = dependencies.iter().map(|d| d.number).collect();
                self.auto
                    .remember(&format!("opening:{key}:{}", serde_json::to_string(&prior)?))?;
            }
        }
        // Verify the requested issue independently of any real dependencies.
        if !prerequisite.closed
            || !self.verified_dependency(repo, &prerequisite).await?
            || !self.prerequisites_met(repo, &dependencies).await?
        {
            return Ok(false);
        }
        // Keep the final handoff check inside the scheduler probe. Any error
        // or changed assignment parks this same delivery before worker claim.
        if !admission && job.needs_assignment_check(&user) {
            return self.assignment_ready(job, &user).await;
        }
        Ok(true)
    }

    // Recovery rechecks every wait still on disk, even if its worker was
    // running when the process stopped. Admission must see that same graph.
    fn replayable_waits(&self, repo: &str) -> Result<Vec<Job>> {
        let mut jobs = self.sessions.complete_pending_jobs()?;
        jobs.retain(|job| {
            job.after.is_some()
                && job.message.forge == ForgeKind::Forgejo
                && job.message.repository.eq_ignore_ascii_case(repo)
        });
        Ok(jobs)
    }

    // Only plan authorization distinguishes an active request from a parked one.
    pub(super) fn queued_waits(&self, repo: &str) -> Result<Vec<Job>> {
        let mut jobs = self.replayable_waits(repo)?;
        let active = self.active.lock().expect("active run mutex poisoned");
        jobs.retain(|job| {
            active
                .get(&job.session_key())
                .is_none_or(|run| run.job_id != job.id)
        });
        Ok(jobs)
    }

    // A path back to the requesting issue can cross both native dependencies
    // and other queued waits, including jobs restored after a restart.
    async fn check_cycle(
        &self,
        api: &dyn ForgeApi,
        task: &ForgeMessage,
        source: ForgeMessage,
    ) -> Result<()> {
        let waits = self.replayable_waits(&task.repository).map_err(|_| {
            BotError::InvalidPayload(
                "Cannot verify --after because the job queue could not be read.".into(),
            )
        })?;
        let mut pending = vec![source];
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node.number) {
                continue;
            }
            if seen.len() > MAX_GRAPH_ISSUES {
                return Err(BotError::InvalidPayload(
                    "Cannot verify the full prerequisite graph.".into(),
                ));
            }
            let dependencies = api.issues_for(&node, Issues::Dependencies).await?;
            let queued = waits
                .iter()
                .filter(|job| job.message.number == node.number)
                .filter_map(|job| job.after);
            for number in dependencies.iter().map(|d| d.number).chain(queued) {
                if Some(number) == task.number {
                    return Err(BotError::InvalidPayload(
                        "The requested wait would create a cycle.".into(),
                    ));
                }
                pending.push(
                    self.issue_message(&task.repository, number)
                        .ok_or_else(|| BotError::InvalidPayload("Invalid dependency.".into()))?,
                );
            }
        }
        Ok(())
    }
}
