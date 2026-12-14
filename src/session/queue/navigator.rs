//! A Navigator delivery owns one pending file. Replacing it advances the
//! cursor without a gap between removing one job and persisting the next.
use super::*;
use crate::agent::NavigatorContext;
use crate::identity::NavigationScope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Navigation {
    pub(crate) id: Uuid,
    parent: ForgeMessage,
    min: u32,
    max: Option<u32>,
    round: u32,
    step: u8,
    issues: Vec<u64>,
    recent: VecDeque<String>,
    phase: Phase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Phase {
    Prepare,
    // A POST may already have reached the forge. Only a lookup is safe.
    Creating,
    Active,
    Publishing(Report),
    // Write-ahead checkpoints. On recovery only this destination is uncertain.
    PostingChild(Report),
    PostingParent(Report),
    PostingHandoff { body: String, reason: String },
    Stopped(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Enough,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    findings: String,
    evidence: String,
    limitations: String,
    next_action: String,
    decision: Option<Decision>,
    // Older checkpoints have no scope and must not dispatch work.
    scope: Option<NavigationScope>,
}

impl Report {
    fn parse(text: &str, step: u8) -> Option<Self> {
        let report: Self = serde_json::from_str(text).ok()?;
        if report.decision.is_some() != (step == 4)
            || report.scope.is_some() != (step == 4)
            || [
                &report.findings,
                &report.evidence,
                &report.limitations,
                &report.next_action,
            ]
            .iter()
            .any(|s| s.trim().is_empty() || s.contains('@') || s.len() > 6000)
        {
            return None;
        }
        Some(report)
    }

    fn body(&self) -> String {
        format!(
            "**Findings** {}\n\n**Evidence** {}\n\n**Limitations** {}\n\n**Next action** {}",
            self.findings, self.evidence, self.limitations, self.next_action
        )
    }
}

impl Navigation {
    pub(super) fn sequence_id(user: &str, delivery: &str) -> Uuid {
        let digest = Sha256::digest(format!("navigator:{user}:{delivery}"));
        Uuid::from_bytes(digest[..16].try_into().unwrap())
    }

    pub(super) fn new(id: Uuid, parent: ForgeMessage, bounds: RoundOptions) -> Self {
        Self {
            id,
            parent,
            min: bounds.min.unwrap_or(1),
            max: bounds.max,
            round: 1,
            step: 1,
            issues: vec![],
            recent: VecDeque::new(),
            phase: Phase::Prepare,
        }
    }

    pub(super) fn active(&self) -> bool {
        matches!(self.phase, Phase::Active)
    }

    pub(super) fn workspace_round(&self) -> (Uuid, u32) {
        (self.id, self.round)
    }

    pub(super) fn context(&self) -> NavigatorContext {
        NavigatorContext {
            sequence_id: self.id,
            parent: format!(
                "{} ({})",
                self.parent.location,
                self.parent.title.as_deref().unwrap_or("original goal")
            ),
            round: self.round,
            step: self.step,
            decisions: self.recent.iter().cloned().collect::<Vec<_>>().join("\n"),
        }
    }

    fn stop_reason(&self, report: &Report) -> Option<&'static str> {
        if self.step != 4 {
            return None;
        }
        match self.max {
            Some(max) if self.round == max => Some("maximum rounds reached"),
            None if self.round >= self.min && report.decision == Some(Decision::Enough) => {
                Some("minimum rounds completed and no further research recommended")
            }
            _ => None,
        }
    }

    async fn publish(
        job: &mut Job,
        store: &SessionStore,
        api: &dyn ForgeApi,
        login: &str,
        identities: &Identities,
    ) -> Result<()> {
        let nav = job.navigator.as_ref().unwrap();
        let (report, recover_child, recover_parent) = match &nav.phase {
            Phase::Publishing(report) => (report.clone(), false, false),
            Phase::PostingChild(report) => (report.clone(), true, false),
            Phase::PostingParent(report) => (report.clone(), false, true),
            Phase::PostingHandoff { .. } => return Self::post_handoff(job, api, login, true).await,
            _ => return Ok(()),
        };
        let label = nav.label();
        let reason = nav.stop_reason(&report);
        let child_marker = nav.report_marker("child");
        let parent_marker = nav.report_marker("parent");
        let decision = match report.decision {
            Some(Decision::Enough) => {
                "\n\nNavigator has enough evidence to recommend the next action."
            }
            Some(Decision::Continue) => "\n\nNavigator recommends more research.",
            None => "",
        };
        if !recover_parent {
            let result = format!(
                "[{label}]({})\n\n{}{decision}\n\n{child_marker}",
                nav.parent.location,
                report.body()
            );
            if !recover_child {
                job.navigator.as_mut().unwrap().phase = Phase::PostingChild(report.clone());
                store.save_job(job)?;
            }
            if !recover_child
                || !api
                    .has_issue_comment(&job.message, login, &child_marker)
                    .await?
            {
                api.post_issue_comment(&job.message, &result).await?;
            }
            job.navigator.as_mut().unwrap().phase = Phase::PostingParent(report.clone());
            store.save_job(job)?;
        }
        let child = &job.message;
        let nav = job.navigator.as_mut().unwrap();
        let compact = format!(
            "#{} — {} → {}{decision}",
            child
                .number
                .ok_or_else(|| BotError::InvalidPayload("missing Navigator child number".into()))?,
            truncate(&report.findings, 500),
            truncate(&report.next_action, 500)
        );
        let mut progress = format!("[{label}]({}) complete. {compact}", child.location);
        let handoff = reason
            .and(report.scope)
            .and_then(|scope| identities.navigator_target(scope))
            .map(|target| {
                let (role, action) = match target.role {
                    UserRole::Orchestrator => (
                        "orchestrator",
                        "Coordinate the remaining work and track it through validation",
                    ),
                    UserRole::Planner => (
                        "planner",
                        "Plan the change and validation, then hand off implementation",
                    ),
                    UserRole::Default => ("default agent", "Implement and validate the change"),
                    _ => unreachable!("invalid Navigator target"),
                };
                (target, role, action)
            });
        let mut links = String::new();
        if let Some(reason) = reason {
            links = nav
                .issues
                .iter()
                .rev()
                .take(4)
                .rev()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            progress.push_str(&format!(
                "\n\nNavigator finished after {} round(s). Stop reason — {reason}. Final round reports {links}.",
                nav.round
            ));
            match handoff {
                Some((_, role, _)) => progress.push_str(&format!(
                    "\n\nNavigator plans to hand off the work to the {role}."
                )),
                None if report.scope.is_some() => {
                    progress.push_str("\n\nNo implementation handoff is planned.")
                }
                None => progress.push_str("\n\nNo handoff decision was recorded."),
            }
        }
        if !recover_parent
            || !api
                .has_issue_comment(&nav.parent, login, &parent_marker)
                .await?
        {
            progress.push_str(&format!("\n\n{parent_marker}"));
            api.post_issue_comment(&nav.parent, &progress).await?;
        }
        if nav.recent.len() == 4 {
            nav.recent.pop_front();
        }
        nav.recent.push_back(compact);
        if let Some(reason) = reason {
            if let Some((target, _, action)) = handoff {
                let offset = job
                    .mention
                    .ascension
                    .map(|n| format!(" --ascension={n:+}"))
                    .unwrap_or_default();
                let body = format!(
                    "{}{offset} {action} for the [original goal]({}). See final round reports {links}.\n\nNext action: {}\n\n{}",
                    target.trigger(),
                    nav.parent.location,
                    report.next_action,
                    nav.report_marker("handoff")
                );
                nav.phase = Phase::PostingHandoff {
                    body,
                    reason: reason.into(),
                };
                store.save_job(job)?;
                return Self::post_handoff(job, api, login, false).await;
            }
            nav.phase = Phase::Stopped(reason.into());
            return Ok(());
        }
        if nav.step == 4 {
            nav.round = nav
                .round
                .checked_add(1)
                .ok_or_else(|| BotError::InvalidPayload("round overflow".into()))?;
            nav.step = 1;
        } else {
            nav.step += 1;
        }
        nav.phase = Phase::Prepare;
        Ok(())
    }

    async fn post_handoff(
        job: &mut Job,
        api: &dyn ForgeApi,
        login: &str,
        recovering: bool,
    ) -> Result<()> {
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingHandoff { body, reason } = &nav.phase {
            if !recovering
                || !api
                    .has_issue_comment(&nav.parent, login, &nav.report_marker("handoff"))
                    .await?
            {
                api.post_issue_comment(&nav.parent, body).await?;
            }
            nav.phase = Phase::Stopped(reason.clone());
        }
        Ok(())
    }

    fn report_marker(&self, destination: &str) -> String {
        format!(
            "<!-- forge-bot:navigator:{}:{}:{}:{destination} -->",
            self.id, self.round, self.step
        )
    }

    fn marker(&self) -> String {
        format!(
            "<!-- forge-bot:navigator:{}:{}:{} -->",
            self.id, self.round, self.step
        )
    }

    fn label(&self) -> String {
        let topic = match self.step {
            1 => "project status",
            2 => "user feedback",
            3 => "expert research",
            _ => "product exercise",
        };
        format!(
            "Navigator round {}, step {} · {topic}",
            self.round, self.step
        )
    }
}

impl Inner {
    pub(super) async fn stop_navigation(&self, job: &Job, reason: &str) {
        let mut stopped = job.clone();
        let nav = stopped.navigator.as_mut().unwrap();
        nav.phase = Phase::Stopped(reason.to_owned());
        let id = nav.id;
        let message = format!(
            "{} halted. {reason} ({}).",
            nav.label(),
            job.message.location
        );
        let parent = nav.parent.clone();
        if let Err(error) = self.sessions.save_job(&stopped) {
            tracing::error!(%error, %id, "could not checkpoint stopped Navigator sequence");
        }
        if self.user_for(job.user_id.as_deref()).is_ok() {
            self.reply(&parent, &message, job.user_id.as_deref()).await;
        }
        if let Err(error) = self.sessions.archive_navigation(id) {
            tracing::error!(%error, %id, "could not archive Navigator sequence");
        }
    }

    pub(super) async fn finish_navigation(&self, job: &Job, agent: &str, outcome: &AgentOutcome) {
        let mut next = job.clone();
        let nav = next.navigator.as_mut().unwrap();
        let report = outcome
            .success
            .then(|| {
                Report::parse(
                    outcome.final_answer.as_deref().unwrap_or(&outcome.summary),
                    nav.step,
                )
            })
            .flatten();
        let Some(report) = report else {
            let mut failed = outcome.clone();
            let reason = if outcome.success {
                failed.success = false;
                failed.summary = "Invalid Navigator result or missing decision or scope".into();
                "Invalid Navigator result or missing decision or scope"
            } else {
                "Agent failed. Check run history and permissions"
            };
            self.stop_navigation(job, reason).await;
            self.persist_outcome(&job.session_key(), job, agent, &failed);
            return;
        };
        nav.phase = Phase::Publishing(report);
        if let Err(error) = self.sessions.save_job(&next) {
            tracing::error!(%error,"could not checkpoint Navigator result");
            self.stop_navigation(job, "Could not save result").await;
            self.persist_outcome(
                &job.session_key(),
                job,
                agent,
                &AgentOutcome::failure("Could not save result", outcome.duration),
            );
            return;
        }
        self.persist_outcome(&job.session_key(), job, agent, outcome);
        self.drive_navigation(next).await;
    }

    pub(super) async fn drive_navigation(&self, mut job: Job) {
        if let Err(error) = self.advance_navigation(&mut job).await {
            tracing::warn!(%error,job=%job.id,"Navigator halted");
            let nav = job.navigator.as_ref().unwrap();
            if matches!(nav.phase, Phase::PostingHandoff { .. }) {
                // Preserve the checkpoint for author-verified recovery on restart.
                self.reply(
                    &nav.parent,
                    "Could not confirm Navigator handoff. Check forge access and comments before retrying.",
                    job.user_id.as_deref(),
                ).await;
                return;
            }
            let reason = if error.is_permission_denied() {
                "Forge permission denied. Check issue and comment access"
            } else if matches!(job.navigator.as_ref().unwrap().phase, Phase::Creating) {
                "Issue creation failed or was ambiguous. Check the repository before retrying"
            } else {
                "Could not save or publish Navigator progress. Check forge access and server logs"
            };
            self.stop_navigation(&job, reason).await;
        }
    }

    async fn advance_navigation(&self, job: &mut Job) -> Result<()> {
        let user = self.user_for(job.user_id.as_deref())?;
        let api = self.api_for(job.user_id.as_deref());
        Navigation::publish(
            job,
            &self.sessions,
            api.as_ref(),
            &user.login,
            &self.identities,
        )
        .await?;
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::Stopped(_) = nav.phase {
            let id = nav.id;
            self.sessions.save_job(job)?;
            return self.sessions.archive_navigation(id);
        }
        let marker = nav.marker();
        let label = nav.label();
        let number = if matches!(nav.phase, Phase::Creating) {
            api.recover_issue(&nav.parent, &user.login, &marker).await?
        } else {
            let body = format!(
                "Goal and instructions: {}\n\n{}\n\n{marker}",
                nav.parent.location,
                job.mention.message_or_default().replace('@', "＠")
            );
            nav.phase = Phase::Creating;
            self.sessions.save_job(job)?;
            api.create_issue(&job.navigator.as_ref().unwrap().parent, &label, &body)
                .await?
        };
        let nav = job.navigator.as_mut().unwrap();
        if number == 0 || nav.parent.number == Some(number) || nav.issues.contains(&number) {
            return Err(BotError::ForgeApi("expected a new issue".into()));
        }
        nav.issues.push(number);
        nav.phase = Phase::Active;
        let mut location = nav.parent.location.clone();
        location.set_path(&format!("/{}/issues/{number}", nav.parent.repository));
        location.set_fragment(None);
        location.set_query(None);
        job.message = ForgeMessage {
            location,
            number: Some(number),
            is_pull_request: false,
            linked_issue: None,
            comment_id: None,
            review_id: None,
            title: Some(label),
            body: marker,
            event: "issues".into(),
            reply_target: Default::default(),
            ..nav.parent.clone()
        };
        job.id = Uuid::new_v4();
        job.created_at = Utc::now();
        job.waiting = false;
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_| BotError::Other(anyhow::anyhow!("queue closed")))?;
        let _cleanup = self.workspace_cleanup.lock().await;
        self.sessions.inherit_ascension(job)?;
        self.sessions.save_job(job)?;
        self.waiting_jobs.fetch_add(1, Ordering::SeqCst);
        self.admissions
            .lock()
            .unwrap()
            .entry(job.session_key())
            .or_default()
            .push_back(job.id);
        permit.send(job.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{explicit_config, message, wait_for_drain};
    use super::*;
    use crate::forge_api::RecordingForgeApi;

    #[tokio::test]
    async fn navigator_routes_after_authorization_and_keeps_other_roles_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Navigator;
        let api = Arc::new(RecordingForgeApi::new());
        let dispatcher = Dispatcher::new(
            Arc::new(config.clone()),
            Arc::new(crate::agent::fixtures::registry(&config)),
            Arc::new(SessionStore::open(dir.path()).unwrap()),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        let mut parent = message("o/r");
        parent.body = "@shylock-bot --max_round=1 --model=sample task".into();
        let (mention, _) = dispatcher.route(&parent).unwrap().unwrap();
        assert_eq!(mention.message, "--max_round=1 --model=sample task");
        parent.body =
            "@shylock-reviewer --max_round=0 --effort=high --agent=custom --model=sample task"
                .into();
        let (mention, agent) = dispatcher.route(&parent).unwrap().unwrap();
        assert_eq!(agent, "custom");
        assert_eq!(mention.model.as_deref(), Some("sample"));
        assert_eq!(mention.effort.as_deref(), Some("high"));
        assert_eq!(mention.message, "task");
        for author in ["untrusted", "shylock-reviewer"] {
            parent.author = author.into();
            assert!(matches!(
                dispatcher
                    .submit(parent.clone(), mention.clone(), &agent)
                    .await,
                Err(BotError::Unauthorized(_))
            ));
        }
        assert!(api.comments().is_empty());
        assert!(api.issues().is_empty());
    }

    #[test]
    fn navigator_backend_isolates_requests_on_the_same_parent_and_other_users() {
        use crate::agent::conversation_key;
        let parent = message("o/r");
        let request = |delivery| {
            Navigation::new(
                Navigation::sequence_id("nav", delivery),
                parent.clone(),
                RoundOptions::default(),
            )
            .context()
        };
        let mut context = AgentContext {
            forge: Some(parent.forge),
            repository: parent.repository.clone(),
            issue_number: Some(101),
            user_id: Some("nav".into()),
            navigator: Some(request("first")),
            ..Default::default()
        };
        let first = conversation_key(&context);
        context.navigator = Some(request("second"));
        assert_ne!(first, conversation_key(&context));
        context.navigator = Some(request("first"));
        context.user_id = Some("other".into());
        assert_ne!(first, conversation_key(&context));
        context.user_id = Some("nav".into());
        context.navigator = None;
        assert_ne!(first, conversation_key(&context));
    }

    #[test]
    fn only_an_unambiguous_report_can_advance() {
        let valid = r#"{"findings":"a","evidence":"b","limitations":"c","next_action":"d"}"#;
        assert!(Report::parse(valid, 1).is_some());
        assert!(Report::parse(valid, 4).is_none());
        let old = valid.replace('}', r#","decision":"enough"}"#);
        assert!(serde_json::from_str::<Report>(&old).is_ok());
        assert!(Report::parse(&old, 4).is_none());
        for scope in ["orchestrator", "planner", "default", "none", "unknown"] {
            let input = old.replace('}', &format!(r#","scope":"{scope}"}}"#));
            assert_eq!(Report::parse(&input, 4).is_some(), scope != "unknown");
            assert!(Report::parse(&input, 3).is_none());
        }
        for invalid in [
            valid.replace("\"b\"", "\" \""),
            valid.replace("\"c\"", "\"@nav\""),
            valid.replace('}', ",\"decision\":\"enough\"}"),
            format!("prose {valid}"),
        ] {
            assert!(Report::parse(&invalid, 1).is_none());
        }
    }

    #[tokio::test]
    async fn restart_reconciles_only_one_matching_child_and_never_reposts() {
        for copies in 0..=2 {
            let dir = tempfile::tempdir().unwrap();
            let mut config = explicit_config(dir.path());
            config.policy.allow_all = true;
            config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Navigator;
            let user = "shylock-reviewer";
            let mut parent = message("o/r");
            parent.body = format!("@{user} --agent=custom --ascension=-2 goal");
            let id = Navigation::sequence_id(user, &delivery_key(&parent));
            assert_ne!(id, Navigation::sequence_id("other", &delivery_key(&parent)));
            let mut nav = Navigation::new(id, parent.clone(), RoundOptions::default());
            nav.phase = Phase::Creating;
            let api = Arc::new(RecordingForgeApi::new());
            for _ in 0..copies {
                api.create_issue(&parent, "child", &nav.marker())
                    .await
                    .unwrap();
            }
            let job = Job {
                id,
                load_recheck: None,
                navigator: Some(Box::new(nav)),
                message: parent.clone(),
                mention: crate::mention::extract_mention(&parent.body, &format!("@{user}"))
                    .unwrap(),
                agent: "custom".into(),
                user_id: Some(user.into()),
                waiting: false,
                created_at: Utc::now(),
                auto_key: None,
                model_agent: None,
                configured_model_agent: None,
                recovered_effort: None,
                status_comment: None,
            };
            SessionStore::open(dir.path())
                .unwrap()
                .save_job(&job)
                .unwrap();
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                Arc::new(config.clone()),
                Arc::new(crate::agent::fixtures::registry(&config)),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            wait_for_drain(&sessions).await;
            // The echo fixture returns a malformed result, so even a unique
            // match stops after one recovered conversation.
            assert_eq!(sessions.list().len(), usize::from(copies == 1));
            assert_eq!(api.issues().len(), copies);
            if copies == 1 {
                let mut worker = job.clone();
                worker.navigator = None;
                worker.user_id = Some("default".into());
                worker.message.number = Some(101);
                worker.mention.ascension = None;
                sessions
                    .select_conversation(&mut worker, |_| Ok(false))
                    .unwrap();
                assert_eq!(worker.mention.ascension, Some(-2));
            }
            assert!(sessions.navigation_exists(id).unwrap());
            parent.event = "issue_comment".into();
            let (mention, agent) = dispatcher.route(&parent).unwrap().unwrap();
            assert!(
                dispatcher
                    .submit(parent, mention, &agent)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
}
