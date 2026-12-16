//! A Navigator delivery owns one pending file. Replacing it advances the
//! cursor without a gap between removing one job and persisting the next.
use super::*;
use crate::agent::NavigatorContext;
use crate::identity::NavigationScope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) enum NavigationRequest {
    Research,
    Resume(Uuid),
    InvalidResume,
}

impl NavigationRequest {
    pub(super) fn parse(message: &str) -> Self {
        // Workers may copy the rendered command or its raw Markdown. Reserve
        // the keyword even if the closing delimiter or sequence is missing.
        let text = message.trim_start_matches('`');
        let opening = message.len() - text.len();
        let (command, rest) = if opening == 0 {
            (text, "")
        } else {
            text.split_at(text.find('`').unwrap_or(text.len()))
        };
        let mut words = command.split_whitespace();
        let keyword = words.next().unwrap_or_default();
        if !keyword.trim_end_matches('`').eq_ignore_ascii_case("resume") {
            return Self::Research;
        }
        let Some(sequence) = words.next().and_then(|id| Uuid::parse_str(id).ok()) else {
            return Self::InvalidResume;
        };
        let closing = rest.len() - rest.trim_start_matches('`').len();
        if keyword.ends_with('`') || opening != closing || (opening > 0 && words.next().is_some()) {
            return Self::InvalidResume;
        }
        Self::Resume(sequence)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Navigation {
    pub(crate) id: Uuid,
    parent: ForgeMessage,
    min: u32,
    max: Option<u32>,
    round: u32,
    step: u8,
    issues: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<u64>,
    recent: VecDeque<String>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff: Option<Handoff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Handoff {
    recipient: String,
    reporter: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Phase {
    Prepare,
    // A POST may already have reached the forge. Only a lookup is safe.
    Creating,
    // A quarantined creation can only recover a child for cleanup.
    RecoveringHalt,
    Active,
    // A report owns its own delivery checkpoint, never the research cursor.
    Resume { sequence: Uuid, recipient: String },
    PostingSummary(String),
    Completing { sequence: Uuid, summary: String },
    CreatingWork(Delivery),
    PostingResearch(Delivery),
    Concluding(String),
    Publishing(Report),
    // Write-ahead checkpoints. On recovery only this destination is uncertain.
    PostingChild(Report),
    PostingParent(Report),
    PostingHandoff { body: String, reason: String },
    Closing(Continuation),
    Stopped(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Continuation {
    Advance,
    Deliver(Delivery),
    Conclude(String),
    Finish(String),
    Halt(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Delivery {
    progress: String,
    instructions: String,
    dispatch: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Pending,
    Complete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reconciliation {
    status: Status,
    summary: String,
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
            work: None,
            recent: VecDeque::new(),
            phase: Phase::Prepare,
            handoff: None,
        }
    }

    pub(super) fn assigned_reporter(&self, author: &str) -> bool {
        self.handoff
            .as_ref()
            .is_some_and(|h| h.reporter.eq_ignore_ascii_case(author))
    }

    pub(super) fn work_marker(&self, sequence: Uuid) -> String {
        format!(
            "<!-- forge-bot:navigator:{sequence}:{}:{}:work -->",
            self.round, self.step
        )
    }

    pub(super) fn valid_dispatch(
        original: &Job,
        message: &ForgeMessage,
        login: &str,
        author: &str,
    ) -> bool {
        let Some(nav) = original.navigator.as_ref() else {
            return false;
        };
        original.user_id.as_deref() == Some(author)
            && nav
                .handoff
                .as_ref()
                .is_some_and(|h| h.recipient.eq_ignore_ascii_case(login))
            && nav.work == message.number
            && nav.parent.repository == message.repository
            && nav.parent.forge == message.forge
            && !message.is_pull_request
            && message.comment_id.is_some()
            && message.reply_target == crate::forge::ReplyTarget::Conversation
            && matches!(&nav.phase, Phase::PostingHandoff {body,..} if body.trim()==message.body.trim())
    }

    pub(super) fn resume(
        mut original: Job,
        user: &str,
        message: &ForgeMessage,
        agent_report: bool,
        id: Uuid,
    ) -> Option<Box<Self>> {
        let mut nav = original.navigator.take()?;
        let handoff = nav.handoff.take()?;
        if original.user_id.as_deref() != Some(user)
            || message.forge != nav.parent.forge
            || message.repository != nav.parent.repository
            || message.number != nav.work.or(nav.parent.number)
            || message.is_pull_request != (nav.work.is_none() && nav.parent.is_pull_request)
            || !matches!(
                (&nav.phase, nav.work),
                (Phase::PostingHandoff { .. }, _)
                    | (
                        Phase::Closing(Continuation::Finish(_)) | Phase::Stopped(_),
                        None
                    )
            )
            || message.comment_id.is_none()
            || message.reply_target != crate::forge::ReplyTarget::Conversation
            || (agent_report && !message.author.eq_ignore_ascii_case(&handoff.reporter))
        {
            return None;
        }
        nav.phase = Phase::Resume {
            sequence: nav.id,
            recipient: handoff.recipient,
        };
        nav.id = id;
        Some(nav)
    }

    pub(crate) fn selection_parent(&self) -> Option<&ForgeMessage> {
        matches!(self.phase, Phase::Resume { .. }).then_some(&self.parent)
    }

    pub(crate) fn has_work(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn halted(&self) -> bool {
        self.work.is_none()
            && self.handoff.is_none()
            && matches!(
                self.phase,
                Phase::Stopped(_) | Phase::Closing(Continuation::Halt(_))
            )
    }

    pub(in crate::session) fn callback_sequence(&self, message: &str) -> Option<Uuid> {
        self.work?;
        match self.phase {
            Phase::Resume { sequence, .. } | Phase::Completing { sequence, .. } => Some(sequence),
            // PostingSummary checkpoints retain the original resume command.
            Phase::PostingSummary(_) => match NavigationRequest::parse(message) {
                NavigationRequest::Resume(sequence) => Some(sequence),
                _ => None,
            },
            _ => None,
        }
    }

    pub(in crate::session) fn pending_update(&self, message: &str, sequence: Uuid) -> bool {
        matches!(self.phase, Phase::PostingSummary(_))
            && self.callback_sequence(message) == Some(sequence)
    }

    fn final_marker(sequence: Uuid) -> String {
        format!("<!-- forge-bot:navigator:{sequence}:final -->")
    }

    pub(super) fn active(&self) -> bool {
        matches!(self.phase, Phase::Active | Phase::Resume { .. })
    }

    pub(super) fn workspace_round(&self) -> (Uuid, u32) {
        (self.id, self.round)
    }

    pub(super) fn context(&self) -> NavigatorContext {
        NavigatorContext {
            sequence_id: self.id,
            resume: match &self.phase {
                Phase::Resume {
                    sequence,
                    recipient,
                } => Some(format!(
                    "Original request: {}\nHandoff {sequence} to {recipient}",
                    self.parent.body
                )),
                _ => None,
            },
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
                        "Coordinate implementation through completion and validation",
                    ),
                    UserRole::Planner => (
                        "planner",
                        "Plan the change and hand off implementation and validation",
                    ),
                    UserRole::Default => ("default agent", "Implement and validate the change"),
                    _ => unreachable!("invalid Navigator target"),
                };
                (target, role, action)
            });
        if nav.recent.len() == 4 {
            nav.recent.pop_front();
        }
        nav.recent.push_back(compact);
        if let Some(reason) = reason {
            let links = nav
                .issues
                .iter()
                .rev()
                .take(4)
                .rev()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            let details = format!(
                "after {} round(s). Stop reason — {reason}. Final round reports {links}.",
                nav.round
            );
            if let Some((target, role, action)) = handoff {
                let offset = job
                    .mention
                    .ascension
                    .map(|n| format!(" --ascension={n:+}"))
                    .unwrap_or_default();
                nav.handoff = Some(Handoff {
                    recipient: target.login.clone(),
                    reporter: target.login.clone(),
                });
                let callback = "After implementation or coordination, return the verified result yourself. For manual recovery only";
                let instructions = format!(
                    "for the [original goal]({}). Ensure the work linked in the final round reports {links} is finished and validated.\n\nNext action: {}",
                    nav.parent.location.as_str().replace('@', "%40"),
                    report.next_action
                );
                let dispatch = format!(
                    "{}{offset} {action} {instructions}\n\n{callback}: send a brief completion or blocker report in a separate top-level comment here. Mention only {login}, immediately followed by `resume {}`, then link this handoff and give the result. After a blocker, report again when resolved.\n\n<!-- forge-bot:parent:{} -->\n{}",
                    target.trigger(),
                    nav.id,
                    nav.id,
                    nav.report_marker("handoff")
                );
                progress.push_str(&format!(
                    "\n\nResearch stopped {details} Waiting for the {role} on"
                ));
                nav.phase = Phase::Closing(Continuation::Deliver(Delivery {
                    progress,
                    instructions,
                    dispatch,
                }));
            } else {
                let note = if report.scope.is_some() {
                    "No implementation handoff is planned."
                } else {
                    "No handoff decision was recorded."
                };
                progress.push_str(&format!(
                    "\n\nNavigator finished {details}\n\n{note}\n\n{parent_marker}"
                ));
                nav.phase = Phase::Closing(Continuation::Conclude(progress));
            }
        } else {
            if !recover_parent
                || !api
                    .has_issue_comment(&nav.parent, login, &parent_marker)
                    .await?
            {
                progress.push_str(&format!("\n\n{parent_marker}"));
                api.post_issue_comment(&nav.parent, &progress).await?;
            }
            nav.phase = Phase::Closing(Continuation::Advance);
        }
        Ok(())
    }

    fn halt(&mut self, reason: &str) {
        self.handoff = None;
        self.phase = match self.phase {
            Phase::Active
            | Phase::Publishing(_)
            | Phase::PostingChild(_)
            | Phase::PostingParent(_) => Phase::Closing(Continuation::Halt(reason.into())),
            _ => Phase::Stopped(reason.into()),
        };
    }

    // A crash between quarantine and rewriting the reason leaves the old
    // cursor in the halt file. It may only finish cleanup, never run again.
    pub(crate) fn recover_halt(&mut self) {
        match self.phase {
            Phase::Creating => self.phase = Phase::RecoveringHalt,
            Phase::RecoveringHalt | Phase::Closing(Continuation::Halt(_)) | Phase::Stopped(_) => {}
            _ => self.halt("The halt reason could not be saved"),
        }
    }

    fn record_child(&mut self, number: u64) -> Result<ForgeMessage> {
        if number == 0 || self.parent.number == Some(number) || self.issues.contains(&number) {
            return Err(BotError::ForgeApi("expected a new issue".into()));
        }
        self.issues.push(number);
        Ok(self.issue(number))
    }

    fn issue(&self, number: u64) -> ForgeMessage {
        let mut location = self.parent.location.clone();
        location.set_path(&format!("/{}/issues/{number}", self.parent.repository));
        location.set_fragment(None);
        location.set_query(None);
        ForgeMessage {
            location,
            number: Some(number),
            is_pull_request: false,
            linked_issue: None,
            comment_id: None,
            review_id: None,
            title: Some(self.label()),
            body: self.marker(),
            event: "issues".into(),
            reply_target: Default::default(),
            ..self.parent.clone()
        }
    }

    fn halt_notice(&self, child: &ForgeMessage, reason: &str) -> String {
        format!("{} halted. {reason} ({}).", self.label(), child.location)
    }

    async fn close(&mut self, child: &ForgeMessage, api: &dyn ForgeApi, login: &str) -> Result<()> {
        let Phase::Closing(continuation) = &self.phase else {
            return Ok(());
        };
        let marker = self.marker();
        if self.issues.last().copied() != child.number || child.body != marker {
            return Err(BotError::ForgeApi("unexpected Navigator child".into()));
        }
        // Closing(Halt) covers both writes. Reconcile the parent first, even
        // if the process died before sending the initial notice.
        let halt = match continuation {
            Continuation::Halt(reason) => {
                let notice = self.report_marker("halt-parent");
                if !api.has_issue_comment(&self.parent, login, &notice).await? {
                    api.post_issue_comment(
                        &self.parent,
                        &format!("forge-bot: {}\n\n{notice}", self.halt_notice(child, reason)),
                    )
                    .await?;
                }
                Some(format!(
                    "{} halted. {reason}.\n\n{}",
                    self.label(),
                    self.report_marker("halt")
                ))
            }
            _ => None,
        };
        api.close_issue(&self.parent, child, login, &marker, halt.as_deref())
            .await?;
        if let Continuation::Finish(reason) | Continuation::Halt(reason) = continuation {
            self.phase = Phase::Stopped(reason.clone());
            return Ok(());
        }
        if let Continuation::Conclude(body) = continuation {
            self.phase = Phase::Concluding(body.clone());
            return Ok(());
        }
        if matches!(continuation, Continuation::Deliver(_)) {
            // The caller checkpoints creation immediately before the POST.
            return Ok(());
        }
        if self.step == 4 {
            self.round = self
                .round
                .checked_add(1)
                .ok_or_else(|| BotError::InvalidPayload("round overflow".into()))?;
            self.step = 1;
        } else {
            self.step += 1;
        }
        self.phase = Phase::Prepare;
        Ok(())
    }

    async fn reports_closed(
        &self,
        sequence: Uuid,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        if self.step != 4 || self.issues.len() as u64 != u64::from(self.round) * 4 {
            return Ok(false);
        }
        for (i, &number) in self.issues.iter().enumerate() {
            let marker = format!(
                "<!-- forge-bot:navigator:{sequence}:{}:{} -->",
                i / 4 + 1,
                i % 4 + 1
            );
            let child = self.issue(number);
            let report = format!(
                "<!-- forge-bot:navigator:{sequence}:{}:{}:child -->",
                i / 4 + 1,
                i % 4 + 1
            );
            if !api
                .issue_closed(&self.parent, &child, login, &marker)
                .await?
                || !api.has_issue_comment(&child, login, &report).await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn deliver(
        job: &mut Job,
        store: &SessionStore,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<()> {
        let nav = job.navigator.as_mut().unwrap();
        let mut recovering = true;
        if let Phase::Closing(Continuation::Deliver(delivery)) | Phase::CreatingWork(delivery) =
            &nav.phase
        {
            let marker = nav.report_marker("work");
            let delivery = delivery.clone();
            let number = if matches!(nav.phase, Phase::CreatingWork(_)) {
                api.recover_issue(&nav.parent, login, &marker).await?
            } else {
                let title = format!(
                    "Navigator work for #{} · {}",
                    nav.parent.number.unwrap_or_default(),
                    truncate(nav.parent.title.as_deref().unwrap_or("Original goal"), 120)
                );
                let body = format!("Implementation {}\n\n{marker}", delivery.instructions);
                nav.phase = Phase::CreatingWork(delivery.clone());
                store.save_job(job)?;
                api.create_issue(&job.navigator.as_ref().unwrap().parent, &title, &body)
                    .await?
            };
            let nav = job.navigator.as_mut().unwrap();
            if number == 0 || Some(number) == nav.parent.number || nav.issues.contains(&number) {
                return Err(BotError::ForgeApi("expected a new work issue".into()));
            }
            nav.work = Some(number);
            job.message = nav.issue(number);
            job.message.body = marker;
            nav.phase = Phase::PostingResearch(delivery);
            store.save_job(job)?;
            recovering = false;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingResearch(delivery) = &nav.phase {
            // Verify the work destination before pointing anyone at it.
            api.issue_closed(&nav.parent, &job.message, login, &nav.report_marker("work"))
                .await?;
            let marker = nav.report_marker("parent");
            if !recovering || !api.has_issue_comment(&nav.parent, login, &marker).await? {
                let progress = format!(
                    "{} [work issue #{}]({}).\n\n{marker}",
                    delivery.progress,
                    nav.work.unwrap(),
                    job.message.location
                );
                api.post_issue_comment(&nav.parent, &progress).await?;
            }
            nav.phase = Phase::PostingHandoff {
                body: delivery.dispatch.clone(),
                reason: "waiting for delivery".into(),
            };
            store.save_job(job)?;
            recovering = false;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingHandoff { body, reason } = &nav.phase {
            // Legacy checkpoints dispatched directly on the parent.
            let destination = if nav.work.is_some() {
                &job.message
            } else {
                &nav.parent
            };
            if !recovering
                || !api
                    .has_issue_comment(destination, login, &nav.report_marker("handoff"))
                    .await?
            {
                // A missing dispatch may be retried long after PostingResearch
                // verified the issue. Check the destination again before writing.
                if recovering && nav.work.is_some() {
                    api.issue_closed(&nav.parent, destination, login, &nav.report_marker("work"))
                        .await?;
                }
                api.post_issue_comment(destination, body).await?;
            }
            if nav.work.is_some() {
                return store.wait_navigation(nav.id);
            }
            nav.phase = Phase::Closing(Continuation::Finish(reason.clone()));
            store.save_job(job)?;
            job.navigator
                .as_mut()
                .unwrap()
                .close(&job.message, api, login)
                .await?;
            store.archive_navigation(job.navigator.as_ref().unwrap().id)?;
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

impl Dispatcher {
    /// A signed event is a wake-up only. The serialized continuation reads
    /// Forgejo again and verifies the author, marker and actual state.
    pub(crate) fn work_closed(&self, repo: &str, number: u64) -> Result<()> {
        let store = &self.inner.sessions;
        if let Some(id) = store.take_work_wait(repo, number)
            && let Some(job) = store.navigation_job(id)?
            && job.navigator.as_ref().is_some_and(|nav| {
                nav.work == Some(number)
                    && nav.parent.repository.eq_ignore_ascii_case(repo)
                    && matches!(nav.phase, Phase::Completing { .. })
            })
        {
            self.inner.enqueue_wake(job);
        }
        Ok(())
    }
}

impl Inner {
    /// Called at the front of the work issue queue, including on restart.
    /// A lost final POST response must be resolved before running an agent
    /// or replaying any update. A failed lookup leaves the job recoverable.
    pub(super) async fn prepare_callback(
        &self,
        job: &Job,
        login: &str,
        sequence: Uuid,
    ) -> Result<bool> {
        let nav = job.navigator.as_ref().unwrap();
        if self.sessions.navigation_job(sequence)?.is_none() {
            return Ok(false);
        }
        let current = self.sessions.current_reconciliation(sequence)?;
        // An interrupted callback can still be in Resume. Compare the
        // same admission time used for queue recovery.
        if let Some((id, admitted)) = current
            && id != nav.id
            && (!matches!(nav.phase, Phase::Resume { .. }) || job.created_at < admitted)
        {
            return Ok(false);
        }
        // Supersede older writes before the first fallible forge lookup.
        // A failed lookup leaves this callback in Resume for recovery.
        let previous = current.map(|(id, _)| id);
        if previous != Some(nav.id) {
            self.sessions
                .begin_reconciliation(sequence, job, previous)?;
        }
        if let Some(number) = nav.work {
            self.sessions.take_work_wait(&nav.parent.repository, number);
        }
        let api = self.api_for(job.user_id.as_deref());
        if api
            .has_issue_comment(&nav.parent, login, &Navigation::final_marker(sequence))
            .await?
        {
            // The final write preceded closure. A recovered marker still
            // requires closing the original goal before releasing success.
            self.finish_goal(
                job,
                api.as_ref(),
                "Navigator delivery verified and published",
            )
            .await?;
            self.sessions.complete_navigation(sequence)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) async fn stop_navigation(&self, job: &Job, reason: &str) {
        let mut stopped = job.clone();
        let nav = stopped.navigator.as_mut().unwrap();
        let user = self.user_for(job.user_id.as_deref()).ok();
        let id = nav.id;
        if user
            .as_ref()
            .is_some_and(|user| user.role == UserRole::Navigator)
        {
            nav.halt(reason);
        } else {
            nav.handoff = None;
            nav.phase = Phase::Stopped(reason.into());
        }
        if let Err(error) = self.sessions.save_job(&stopped) {
            tracing::warn!(%error, %id, "quarantining stale Navigator cursor");
            if let Err(error) = self.sessions.quarantine_navigation(id) {
                tracing::error!(%error, %id, "could not quarantine Navigator cursor");
                return;
            }
            // Preserve the exact reason when only the normal temporary path
            // was unavailable. The rename alone already prevents replay.
            if let Err(error) = self.sessions.save_job(&stopped) {
                tracing::error!(%error, %id, "could not save Navigator halt reason");
            }
        }
        if let Some(user) = user {
            let nav = stopped.navigator.as_mut().unwrap();
            if matches!(nav.phase, Phase::Closing(_)) {
                let api = self.api_for(job.user_id.as_deref());
                if let Err(error) = nav.close(&job.message, api.as_ref(), &user.login).await {
                    self.report_close_error(&stopped, &error).await;
                    return;
                }
                if let Err(error) = self.sessions.save_job(&stopped) {
                    tracing::error!(%error, %id, "could not checkpoint closed Navigator issue");
                    return;
                }
            } else {
                self.reply(
                    &nav.parent,
                    &nav.halt_notice(&job.message, reason),
                    job.user_id.as_deref(),
                )
                .await;
            }
        }
        if let Err(error) = self.return_navigation(job, false, reason) {
            tracing::error!(%error,"could not return halted Navigator call");
            return;
        }
        if let Err(error) = self.sessions.archive_navigation(id) {
            tracing::error!(%error, %id, "could not archive Navigator sequence");
        }
    }

    async fn report_close_error(&self, job: &Job, error: &BotError) {
        tracing::warn!(%error,job=%job.id,"Navigator closure pending");
        let detail = if error.is_permission_denied() {
            "Forge permission denied"
        } else {
            "Check issue ownership and forge access"
        };
        self.reply(
            &job.navigator.as_ref().unwrap().parent,
            &format!("Could not confirm closure of [Navigator report]({}). {detail}. The checkpoint is retained for recovery.", job.message.location),
            job.user_id.as_deref(),
        ).await;
    }

    pub(super) async fn finish_navigation(
        self: &Arc<Self>,
        job: &Job,
        agent: &str,
        outcome: &AgentOutcome,
    ) {
        let mut next = job.clone();
        let nav = next.navigator.as_mut().unwrap();
        if let Phase::Resume { sequence, .. } = nav.phase {
            let answer = outcome.final_answer.as_deref().unwrap_or(&outcome.summary);
            let result = serde_json::from_str::<Reconciliation>(answer)
                .ok()
                .filter(|r| outcome.success && !r.summary.trim().is_empty());
            nav.phase = match result {
                Some(result) => {
                    let summary = result.summary.replace('@', "＠");
                    if nav.work.is_some() && matches!(result.status, Status::Complete) {
                        Phase::Completing { sequence, summary }
                    } else {
                        Phase::PostingSummary(summary)
                    }
                }
                None => Phase::PostingSummary(
                    "Could not verify delivery. Waiting for another report.".into(),
                ),
            };
            if let Err(error) = self.sessions.save_job(&next) {
                tracing::error!(%error, "could not checkpoint Navigator summary");
                self.stop_navigation(job, "Could not save the handoff update")
                    .await;
                self.persist_outcome(
                    &job.session_key(),
                    job,
                    agent,
                    &AgentOutcome::failure("Could not save handoff update", outcome.duration),
                );
                return;
            }
            self.persist_outcome(&job.session_key(), job, agent, outcome);
            self.drive_navigation(next).await;
            return;
        }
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
            if matches!(nav.phase, Phase::Closing(_)) {
                self.report_close_error(&job, &error).await;
                return;
            }
            if matches!(
                nav.phase,
                Phase::PostingSummary(_) | Phase::Completing { .. } | Phase::Concluding(_)
            ) {
                // Retry the marker lookup on recovery, never repeat research.
                return;
            }
            if matches!(nav.phase, Phase::RecoveringHalt) {
                // Lookup failure or ambiguity must never fall back to creation.
                self.reply(
                    &nav.parent,
                    "Could not uniquely identify the halted Navigator report. Check issue access and markers. The checkpoint is retained for recovery.",
                    job.user_id.as_deref(),
                ).await;
                return;
            }
            if matches!(
                nav.phase,
                Phase::PostingHandoff { .. } | Phase::CreatingWork(_) | Phase::PostingResearch(_)
            ) {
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

    async fn post_navigation_summary(
        &self,
        job: &Job,
        api: &dyn ForgeApi,
        login: &str,
        summary: &str,
    ) -> Result<()> {
        let nav = job.navigator.as_ref().unwrap();
        let marker = nav.report_marker("summary");
        if !api.has_issue_comment(&nav.parent, login, &marker).await? {
            let body = format!(
                "[Navigator update]({})\n\n{summary}\n\n{marker}",
                job.message.location
            );
            api.post_issue_comment(&nav.parent, &body).await?;
        }
        self.return_navigation(job, false, summary)?;
        self.sessions.archive_navigation(nav.id)
    }

    async fn finish_goal(&self, job: &Job, api: &dyn ForgeApi, summary: &str) -> Result<()> {
        let nav = job.navigator.as_ref().unwrap();
        if self
            .sessions
            .calls
            .lock()
            .unwrap()
            .owns_issue(&nav.parent, job.call.as_deref())
        {
            api.close_dispatch(&nav.parent, None).await?;
        }
        self.return_navigation(job, true, summary)
    }

    async fn complete_delivery(
        &self,
        job: &mut Job,
        api: &dyn ForgeApi,
        login: &str,
        sequence: Uuid,
        summary: &str,
    ) -> Result<()> {
        let nav = job.navigator.as_ref().unwrap();
        let marker = Navigation::final_marker(sequence);
        let number = nav.work.unwrap();
        let work = nav.issue(number);
        let ready = nav.reports_closed(sequence, api, login).await;
        let pending = match ready {
            Ok(true) if self.handoff_complete(job, sequence)? => None,
            Ok(true) => Some("Waiting for successful completion from the assigned role."),
            Ok(false) => Some(
                "Waiting for verified reports and closure of all research issues. Resume again after verification.",
            ),
            Err(error) => {
                tracing::warn!(%error, %sequence, "cannot verify research issues");
                Some(
                    "Could not verify the research issues. Check access and issue markers before resuming.",
                )
            }
        };
        if let Some(reason) = pending {
            // An interrupted pending update must never turn into a
            // successful delivery on restart without another wake.
            job.navigator.as_mut().unwrap().phase = Phase::PostingSummary(reason.into());
            self.sessions.save_job(job)?;
            return self.post_navigation_summary(job, api, login, reason).await;
        }
        // Register before GET so a concurrent close cannot be lost.
        self.sessions
            .watch_work(&nav.parent.repository, number, nav.id);
        if !api
            .issue_closed(&nav.parent, &work, login, &nav.work_marker(sequence))
            .await?
        {
            return Ok(());
        }
        self.sessions.take_work_wait(&nav.parent.repository, number);
        let body = format!(
            "Navigator finished. [Delivery report]({})\n\n{summary}\n\n{marker}",
            job.message.location
        );
        api.post_issue_comment(&nav.parent, &body).await?;
        self.finish_goal(job, api, summary).await?;
        self.sessions.complete_navigation(sequence)?;
        self.sessions.archive_navigation(job.id)
    }

    async fn advance_navigation(&self, job: &mut Job) -> Result<()> {
        let user = self.user_for(job.user_id.as_deref())?;
        let api = self.api_for(job.user_id.as_deref());
        match &job.navigator.as_ref().unwrap().phase {
            Phase::PostingSummary(summary) => {
                return self
                    .post_navigation_summary(job, api.as_ref(), &user.login, summary)
                    .await;
            }
            Phase::Completing { sequence, summary } => {
                return self
                    .complete_delivery(job, api.as_ref(), &user.login, *sequence, &summary.clone())
                    .await;
            }
            _ => {}
        }
        Navigation::publish(
            job,
            &self.sessions,
            api.as_ref(),
            &user.login,
            &self.identities,
        )
        .await?;
        let nav = job.navigator.as_mut().unwrap();
        if matches!(nav.phase, Phase::RecoveringHalt) {
            let number = api
                .recover_issue(&nav.parent, &user.login, &nav.marker())
                .await?;
            job.message = nav.record_child(number)?;
            nav.phase = Phase::Closing(Continuation::Halt(
                "Could not save Navigator progress after issue creation".into(),
            ));
        }
        let halting = matches!(nav.phase, Phase::Closing(Continuation::Halt(_)));
        if matches!(nav.phase, Phase::Closing(_)) {
            if let Err(error) = self.sessions.save_job(job) {
                if !halting {
                    return Err(error);
                }
                // The halt is already durable. A quarantined creation can
                // repeat the lookup if even the recovered number won't save.
                tracing::warn!(%error, job=%job.id, "continuing cleanup from saved halt");
            }
            job.navigator
                .as_mut()
                .unwrap()
                .close(&job.message, api.as_ref(), &user.login)
                .await?;
        }
        let nav = job.navigator.as_ref().unwrap();
        if matches!(
            nav.phase,
            Phase::Closing(Continuation::Deliver(_))
                | Phase::CreatingWork(_)
                | Phase::PostingResearch(_)
                | Phase::PostingHandoff { .. }
        ) {
            return Navigation::deliver(job, &self.sessions, api.as_ref(), &user.login).await;
        }
        if let Phase::Concluding(body) = &nav.phase {
            self.sessions.save_job(job)?;
            if !nav
                .reports_closed(nav.id, api.as_ref(), &user.login)
                .await?
            {
                return Err(BotError::ForgeApi(
                    "research report missing or issue still open".into(),
                ));
            }
            if !api
                .has_issue_comment(&nav.parent, &user.login, &nav.report_marker("parent"))
                .await?
            {
                api.post_issue_comment(&nav.parent, body).await?;
            }
            self.finish_goal(job, api.as_ref(), body).await?;
            return self.sessions.archive_navigation(nav.id);
        }
        if let Phase::Stopped(reason) = &nav.phase {
            self.return_navigation(job, false, reason)?;
            let id = nav.id;
            if !halting {
                self.sessions.save_job(job)?;
            }
            return self.sessions.archive_navigation(id);
        }
        let marker = nav.marker();
        let number = if matches!(nav.phase, Phase::Creating) {
            api.recover_issue(&nav.parent, &user.login, &marker).await?
        } else {
            let label = nav.label();
            let body = format!(
                "Goal and instructions: {}\n\n{}\n\n{marker}",
                nav.parent.location,
                job.mention.message_or_default().replace('@', "＠")
            );
            job.navigator.as_mut().unwrap().phase = Phase::Creating;
            self.sessions.save_job(job)?;
            api.create_issue(&job.navigator.as_ref().unwrap().parent, &label, &body)
                .await?
        };
        let nav = job.navigator.as_mut().unwrap();
        job.message = nav.record_child(number)?;
        nav.phase = Phase::Active;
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
            .order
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

    #[test]
    fn resume_prefix_requires_a_complete_command() {
        let id = Uuid::new_v4();
        for message in [
            format!("resume {id} checked `main`"),
            format!("`Resume {id}` checked"),
            format!("``resume {id}`` checked"),
        ] {
            assert!(
                matches!(NavigationRequest::parse(&message), NavigationRequest::Resume(found) if found == id)
            );
        }
        for message in [
            format!("`resume {id}``"),
            format!("resume {id}`"),
            format!("`resume {id} extra`"),
            "`resume`".into(),
        ] {
            assert!(matches!(
                NavigationRequest::parse(&message),
                NavigationRequest::InvalidResume
            ));
        }
        assert!(matches!(
            NavigationRequest::parse("investigate `resume`"),
            NavigationRequest::Research
        ));
    }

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

    fn pending_job(user: &str, parent: &ForgeMessage, nav: Navigation) -> Job {
        Job {
            call: None,
            id: nav.id,
            navigator: Some(Box::new(nav)),
            message: parent.clone(),
            mention: crate::mention::extract_mention(&parent.body, &format!("@{user}")).unwrap(),
            agent: "custom".into(),
            user_id: Some(user.into()),
            waiting: false,
            created_at: Utc::now(),
            auto_key: None,
            model_agent: None,
            configured_model_agent: None,
            recovered_effort: None,
            status_comment: None,
        }
    }

    #[test]
    fn navigator_recovery_prefers_admitted_callback_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut parent = message("o/r");
        parent.body = "@nav research".into();
        let sequence = Uuid::new_v4();
        let mut nav = Navigation::new(Uuid::new_v4(), parent.clone(), RoundOptions::default());
        nav.work = Some(105);
        nav.phase = Phase::Completing {
            sequence,
            summary: "obsolete".into(),
        };
        let old = pending_job("nav", &parent, nav.clone());
        store.save_job(&old).unwrap();
        store.begin_reconciliation(sequence, &old, None).unwrap();

        // Stop after durable admission, before the worker advances .current.
        nav.id = Uuid::new_v4();
        nav.phase = Phase::Resume {
            sequence,
            recipient: "worker".into(),
        };
        let mut newer = pending_job("nav", &parent, nav);
        newer.created_at = old.created_at + chrono::Duration::seconds(1);
        store.save_job(&newer).unwrap();

        let reopened = SessionStore::open(dir.path()).unwrap();
        let recovered = reopened.recover_jobs(|_| false).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].job.id, newer.id);
        assert!(reopened.navigation_exists(old.id).unwrap());
        assert_eq!(reopened.pending_jobs().unwrap().len(), 1);
    }

    #[test]
    fn navigator_store_keeps_waiting_and_legacy_callbacks_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let mut parent = message("o/r");
        parent.body = "@nav research".into();
        for (work, fast) in [(None, false), (Some(105), false), (Some(105), true)] {
            let id = Uuid::new_v4();
            let mut nav = Navigation::new(id, parent.clone(), RoundOptions::default());
            nav.work = work;
            nav.handoff = Some(Handoff {
                recipient: "planner".into(),
                reporter: "worker".into(),
            });
            nav.phase = if work.is_some() {
                Phase::PostingHandoff {
                    body: "dispatch".into(),
                    reason: "waiting".into(),
                }
            } else {
                Phase::Stopped("legacy".into())
            };
            store.save_job(&pending_job("nav", &parent, nav)).unwrap();
            if work.is_none() {
                store.archive_navigation(id).unwrap();
            } else if !fast {
                store.wait_navigation(id).unwrap();
            }
            let reopened = SessionStore::open(dir.path()).unwrap();
            assert_eq!(reopened.pending_jobs().unwrap().len(), usize::from(fast));
            assert!(reopened.navigation_exists(id).unwrap());
            let original = reopened.navigation_job(id).unwrap().unwrap();
            let mut report = parent.clone();
            report.author = "worker".into();
            report.number = work.or(parent.number);
            let resume = |message: &ForgeMessage| {
                Navigation::resume(original.clone(), "nav", message, true, Uuid::new_v4())
            };
            assert!(resume(&report).is_some());
            report.number = if work.is_some() {
                parent.number
            } else {
                Some(105)
            };
            assert!(resume(&report).is_none());
            if work.is_some() {
                reopened.complete_navigation(id).unwrap();
                if fast {
                    store.wait_navigation(id).unwrap();
                }
                assert!(store.navigation_job(id).unwrap().is_none());
                assert!(store.pending_jobs().unwrap().is_empty());
            }
        }
    }

    async fn pending_child(user: &str, phase: Phase) -> (Job, Arc<RecordingForgeApi>) {
        let mut parent = message("o/r");
        parent.body = format!("@{user} --agent=custom goal");
        let id = Uuid::new_v4();
        let mut nav = Navigation::new(id, parent.clone(), RoundOptions::default());
        let api = Arc::new(RecordingForgeApi::new());
        let marker = nav.marker();
        let number = api.create_issue(&parent, "child", &marker).await.unwrap();
        nav.issues.push(number);
        nav.phase = phase;
        let mut job = pending_job(user, &parent, nav);
        job.message.number = Some(number);
        job.message.body = marker;
        job.message
            .location
            .set_path(&format!("/o/r/issues/{number}"));
        (job, api)
    }

    #[tokio::test]
    async fn navigator_quarantined_active_cursor_recovers_only_the_halt() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        let user = "shylock-reviewer";
        config.users.get_mut(user).unwrap().role = UserRole::Navigator;
        let (job, api) = pending_child(user, Phase::Active).await;
        let id = job.navigator.as_ref().unwrap().id;

        // Simulate a crash after rename but before the reason can be written.
        let store = SessionStore::open(dir.path()).unwrap();
        store.save_job(&job).unwrap();
        store.quarantine_navigation(id).unwrap();
        assert!(store.navigation_exists(id).unwrap());
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        let _dispatcher = Dispatcher::new(
            Arc::new(config.clone()),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        wait_for_drain(&sessions).await;
        assert!(sessions.list().is_empty());
        assert!(api.closed_issues().is_empty());
        assert_eq!(api.comments().len(), 2);
        assert!(
            api.comments()
                .iter()
                .all(|(_, body)| body.contains("halted") && !body.contains('@'))
        );
    }

    #[tokio::test]
    async fn navigator_does_not_close_a_pending_child_after_a_role_change() {
        let dir = tempfile::tempdir().unwrap();
        let config = explicit_config(dir.path());
        let user = "shylock-reviewer";
        assert_eq!(config.users[user].role, UserRole::Reviewer);
        let (job, api) =
            pending_child(user, Phase::Closing(Continuation::Finish("done".into()))).await;
        let parent = &job.navigator.as_ref().unwrap().parent;
        let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
        sessions.save_job(&job).unwrap();
        let _dispatcher = Dispatcher::new(
            Arc::new(config.clone()),
            Arc::new(crate::agent::fixtures::registry(&config)),
            sessions.clone(),
            api.clone(),
            Policy::new(&config.policy),
        )
        .unwrap();
        wait_for_drain(&sessions).await;
        assert!(api.closed_issues().is_empty());
        assert!(sessions.list().is_empty());
        assert!(
            api.comments()
                .iter()
                .all(|(url, _)| url == &parent.location)
        );
    }

    #[tokio::test]
    async fn restart_reconciles_only_one_matching_child_and_never_reposts() {
        for (copies, quarantined) in [(0, false), (1, false), (2, false), (0, true), (2, true)] {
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
            let job = pending_job(user, &parent, nav);
            let store = SessionStore::open(dir.path()).unwrap();
            store.save_job(&job).unwrap();
            if quarantined {
                store.quarantine_navigation(id).unwrap();
            }
            let sessions = Arc::new(SessionStore::open(dir.path()).unwrap());
            let dispatcher = Dispatcher::new(
                Arc::new(config.clone()),
                Arc::new(crate::agent::fixtures::registry(&config)),
                sessions.clone(),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap();
            if quarantined {
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while api.comments().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert_eq!(sessions.pending_jobs().unwrap().len(), 1);
                assert!(sessions.list().is_empty());
                assert_eq!(api.issues().len(), copies);
                assert!(api.closed_issues().is_empty());
                assert!(
                    api.comments()
                        .iter()
                        .all(|(url, body)| url == &parent.location
                            && body.contains("Could not uniquely identify")
                            && !body.contains('@'))
                );
                continue;
            }
            wait_for_drain(&sessions).await;
            // The echo fixture returns a malformed result, so even a unique
            // match stops after one recovered conversation.
            assert_eq!(sessions.list().len(), usize::from(copies == 1));
            assert_eq!(api.issues().len(), copies);
            assert!(api.closed_issues().is_empty());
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
