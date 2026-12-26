//! A leading --after creates one native prerequisite, never an assignment.
//! Only admission writes the link. A wake-up is a hint to read it again.
use super::*;

// The native edge survives deletion of the comment that created it.
pub(super) fn link_receipt(task: &ForgeMessage, after: u64) -> String {
    format!(
        "dependency:{}:{}:{after}",
        task.repository.to_lowercase(),
        task.number.expect("issue")
    )
}

impl Inner {
    pub(in crate::session::queue) async fn admit_after(
        &self,
        job: &Job,
        invalid: bool,
    ) -> Result<bool> {
        // Serialize cycle checks and edge creation with other deliveries.
        let _guard = self.reconciliation.lock().await;
        if job.auto_key.as_ref().is_some_and(|key| {
            self.auto.is_seen(key) || self.auto.is_seen(&format!("rejected:{key}"))
        }) || (job.navigator.is_some() && self.sessions.navigation_exists(job.id)?)
        {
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
            _ => "Cannot verify --after. Check issue access and dependency permissions.".into(),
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

        let mut dependencies = api.issues_for(&task, Issues::Dependencies).await?;
        let linked = dependencies.iter().any(|d| d.number == after);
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
            if !linked {
                // Even a lost POST response can be resolved by a fresh read.
                let write = api.add_dependency(&task, after).await;
                dependencies = api.issues_for(&task, Issues::Dependencies).await?;
                if !dependencies.iter().any(|d| d.number == after) {
                    write?;
                    return Err(invalid("Forgejo did not confirm the requested dependency."));
                }
            }
            if matches!(
                user.role,
                UserRole::Planner | UserRole::Orchestrator | UserRole::Navigator
            ) {
                let edge = link_receipt(&task, after);
                if !linked {
                    self.auto.remember(&edge)?;
                } else if !self.auto.is_seen(&edge)
                    && let Some(key) = &job.auto_key
                {
                    // A delivery receipt by itself cannot prove reuse if the
                    // earlier dependency write receipt has been evicted.
                    self.auto.remember(&format!("reused:{after}:{key}"))?;
                }
            }
        } else if !linked {
            return Err(invalid("The requested dependency was removed."));
        }
        if !prerequisite.closed || !self.prerequisites_met(repo, &dependencies).await? {
            return Ok(false);
        }
        // Keep the final handoff check inside the scheduler probe. Any error
        // or changed assignment parks this same delivery before worker claim.
        if !admission && job.needs_assignment_check(&user) {
            return self.assignment_ready(job, &user).await;
        }
        Ok(true)
    }

    // Follow outgoing links only. A shared ancestor is fine, a path back
    // to the requesting issue would make the new edge cyclic.
    async fn check_cycle(
        &self,
        api: &dyn ForgeApi,
        task: &ForgeMessage,
        source: ForgeMessage,
    ) -> Result<()> {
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
            for child in api.issues_for(&node, Issues::Dependencies).await? {
                if Some(child.number) == task.number {
                    return Err(BotError::InvalidPayload(
                        "The requested dependency would create a cycle.".into(),
                    ));
                }
                pending.push(
                    self.issue_message(&task.repository, child.number)
                        .ok_or_else(|| BotError::InvalidPayload("Invalid dependency.".into()))?,
                );
            }
        }
        Ok(())
    }
}
