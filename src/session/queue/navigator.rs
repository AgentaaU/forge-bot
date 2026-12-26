//! A Navigator delivery owns one pending file. Replacing it advances the
//! cursor without a gap between removing one job and persisting the next.
use super::issues::{Closure, RecordedMention};
use super::*;
use crate::agent::{NavigatorContext, NavigatorStep, NavigatorTask};
use crate::forge_api::IssueComment;
use crate::identity::{NavigationScope, NavigatorTargets};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Navigation {
    pub(crate) id: Uuid,
    parent: ForgeMessage,
    min: u32,
    max: Option<u32>,
    round: u32,
    step: NavigatorStep,
    issues: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_dependencies: Vec<Closure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reassessing: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reports: Vec<Report>,
    #[serde(default, alias = "recent", skip_serializing_if = "Vec::is_empty")]
    prior_findings: Vec<String>,
    phase: Phase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Phase {
    Prepare,
    // A POST may already have reached the forge. Only a lookup is safe.
    Creating,
    // A quarantined creation can only recover a child for cleanup.
    RecoveringHalt,
    Active,
    ReadyToMerge,
    Merging,
    Verifying(String),
    Verified(Verification),
    Reassess(String),
    CreatingWork(Delivery),
    PostingResearch(Delivery),
    Concluding(String),
    Publishing(Report),
    // Write-ahead checkpoints. On recovery only this destination is uncertain.
    PostingChild(Report),
    PostingParent(Report),
    PostingHandoff { body: String },
    Closing(Continuation),
    Stopped(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Continuation {
    Advance,
    Deliver(Delivery),
    Conclude(String),
    Halt(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Delivery {
    progress: String,
    instructions: String,
    dispatch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Enough,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report<S = NavigationScope> {
    findings: String,
    evidence: String,
    limitations: String,
    next_action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<Decision>,
    // Older checkpoints have no scope and must not dispatch work.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<S>,
}

// Published alongside the work link. Match the original authorized request
// (including its bounds) without copying arbitrary instructions into a marker.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Handoff {
    sequence: Uuid,
    round: u32,
    pub(super) work: u64,
    request: String,
}

impl Handoff {
    fn marker(&self, step: u8, destination: &str) -> String {
        format!(
            "<!-- forge-bot:navigator:{}:{}:{step}:{destination} -->",
            self.sequence, self.round
        )
    }

    pub(super) fn all(comments: &[IssueComment], login: &str) -> Vec<Self> {
        comments
            .iter()
            .filter_map(|IssueComment { author, body, .. }| {
                if !author.eq_ignore_ascii_case(login) {
                    return None;
                }
                let mut lines = body.lines().rev();
                let marker = lines.next()?;
                let data = lines.next()?;
                let data = if data.ends_with(":resolved -->") {
                    lines.next()?
                } else {
                    data
                };
                let data = data
                    .strip_prefix("<!-- forge-bot:delivery ")?
                    .strip_suffix(" -->")?;
                let handoff: Self = serde_json::from_str(data).ok()?;
                (marker == handoff.marker(NavigatorStep::COUNT, "parent")).then_some(handoff)
            })
            .collect()
    }

    pub(super) fn matches_request(&self, body: &str) -> bool {
        self.request == hex::encode(Sha256::digest(body))
    }

    fn closure_marker((work, at): &Closure, purpose: &str) -> String {
        let stamp = hex::encode(Sha256::digest(at.as_deref().unwrap_or_default()));
        format!("<!-- forge-bot:navigator:work:{work}:{stamp}:{purpose} -->")
    }

    fn receipt(closure: &Closure) -> String {
        Self::closure_marker(closure, "acceptance")
    }

    // A verdict consumes one delivery. Only satisfaction or a completed
    // reassessment releases that delivery for final goal closure.
    fn all_resolved(comments: &[IssueComment], login: &str, closed: &[Closure]) -> bool {
        let handoffs = Self::all(comments, login);
        let final_marker = format!(":{}:parent -->", NavigatorStep::COUNT);
        !handoffs.is_empty()
            && handoffs.iter().all(|handoff| {
                let Some(closure) = closed.iter().find(|c| c.0 == handoff.work) else {
                    return false;
                };
                let receipt = Self::receipt(closure);
                let resolved = Self::closure_marker(closure, "resolved");
                comments.iter().any(|IssueComment { author, body, .. }| {
                    let mut lines = body.lines().rev();
                    author.eq_ignore_ascii_case(login)
                        && lines.next().is_some_and(|line| {
                            line == receipt
                                || (line.starts_with("<!-- forge-bot:navigator:")
                                    && line.ends_with(&final_marker))
                        })
                        && lines.next() == Some(&resolved)
                })
            })
    }

    pub(super) async fn verification(
        &self,
        api: &dyn ForgeApi,
        login: &str,
        parent: &ForgeMessage,
        comments: &[IssueComment],
        dependencies: Vec<Closure>,
        request: RecordedMention<'_>,
    ) -> Result<Option<Navigation>> {
        let closure = dependencies
            .iter()
            .find(|c| c.0 == self.work)
            .ok_or_else(|| BotError::InvalidPayload("missing Navigator work closure".into()))?;
        let receipt = Self::receipt(closure);
        let authored = || {
            comments
                .iter()
                .filter(|IssueComment { author, .. }| author.eq_ignore_ascii_case(login))
        };
        // A sibling can reopen between publication and step one. Only a
        // changed verdict with a pending round can resume from its receipt.
        let verdict =
            authored().find(|IssueComment { body, .. }| body.lines().last() == Some(&receipt));
        if let Some(IssueComment { body, .. }) = verdict {
            let reassess = Self::closure_marker(closure, "reassess");
            let started = Self::closure_marker(closure, "started");
            if body.lines().rev().nth(1) != Some(&reassess)
                || authored().any(|IssueComment { body, .. }| {
                    let mut lines = body.lines().rev();
                    lines.next().is_some_and(|line| {
                        line.starts_with("<!-- forge-bot:navigator:")
                            && (line.ends_with(":1:parent -->")
                                || line.ends_with(":halt-parent -->"))
                    }) && lines.next() == Some(&started)
                })
            {
                return Ok(None);
            }
            // Require evidence before the action and markers, but leave it
            // on the goal issue so reassessment starts independently.
            if !body.contains("\n\n") && !body.contains("\r\n\r\n") {
                return Err(BotError::ForgeApi("missing Navigator evidence".into()));
            }
        }
        let bounds = request.bounds;
        if !bounds.valid() || self.round == 0 || bounds.max.is_some_and(|max| max < self.round) {
            return Err(BotError::InvalidPayload("invalid Navigator round".into()));
        }
        let mut nav = Navigation::new(self.sequence, parent.clone(), bounds);
        nav.round = self.round;
        nav.step = NavigatorStep::FeedbackAndExercise;
        nav.work = Some(self.work);
        let work = nav.issue(self.work);
        let last = nav.step.number();
        if !api
            .issue_closed(parent, &work, login, &self.marker(last, "work"))
            .await?
            || !api
                .has_issue_comment(&work, login, &self.marker(last, "handoff"))
                .await?
        {
            return Err(BotError::ForgeApi("unconfirmed Navigator handoff".into()));
        }
        for step in 1..=last {
            let marker = self.marker(step, "parent");
            let IssueComment { body: summary, .. } = comments
                .iter()
                .find(|IssueComment { author, body, .. }| {
                    author.eq_ignore_ascii_case(login) && body.lines().last() == Some(&marker)
                })
                .ok_or_else(|| BotError::ForgeApi("missing Navigator summary".into()))?;
            let compact = summary
                .split_once(" complete. ")
                .ok_or_else(|| BotError::ForgeApi("invalid Navigator summary".into()))?
                .1;
            if verdict.is_some() {
                continue;
            }
            let compact = compact
                .split_once("\n\nResearch stopped")
                .map_or(compact, |(s, _)| s);
            let compact = compact
                .split_once("\n\n<!-- forge-bot:navigator:")
                .map_or(compact, |(s, _)| s);
            nav.prior_findings.push(truncate(compact.trim_end(), 1100));
        }
        nav.verified_dependencies = dependencies;
        let goal = request.mention.message_or_default().to_owned();
        nav.phase = if verdict.is_some() {
            let Some(round) = nav.next_round() else {
                return Ok(None);
            };
            nav.round = round;
            nav.step = NavigatorStep::ProjectStatus;
            nav.reassessing = nav.work.take();
            Phase::Reassess(goal)
        } else {
            Phase::Verifying(goal)
        };
        Ok(Some(nav))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    result: ResultKind,
    findings: String,
    evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ResultKind {
    Changed,
    Satisfied,
    Blocked,
}

// Only the parent preview is bounded. Keep the full report and work list.
fn preview(text: &str) -> String {
    const LIMIT: usize = 500;
    let text = text.trim();
    let Some((end, _)) = text.char_indices().nth(LIMIT) else {
        return text.to_owned();
    };
    for (i, ch) in text[..end].char_indices().rev() {
        let after = i + ch.len_utf8();
        // Don't end the preview on a list marker such as "2. Recheck".
        if ch == '.' {
            let before = text[..i].trim_end_matches(|c: char| c.is_ascii_digit());
            if before.len() < i
                && (before.is_empty()
                    || before
                        .trim_end_matches([' ', '\t'])
                        .ends_with(['.', '!', '?', '\n']))
            {
                continue;
            }
        }
        if matches!(ch, '。' | '！' | '？')
            || (matches!(ch, '.' | '!' | '?') && text[after..].starts_with(char::is_whitespace))
        {
            return text[..after].to_owned();
        }
    }
    let mut prefix = text[..end].chars();
    prefix.next_back();
    format!("{}…", prefix.as_str().trim_end())
}

// Only publish known field names and expected values. Serde's raw error can
// contain arbitrary agent output, including private evidence.
fn parse_output<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, String> {
    if !text.trim_start().starts_with('{') {
        return Err("expected a JSON object".into());
    }
    let mut json = serde_json::Deserializer::from_str(text);
    let output = serde_path_to_error::deserialize(&mut json).map_err(|e| {
        let error = e.inner();
        if !error.is_data() {
            return format!(
                "invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            );
        }
        let path = e.path().to_string();
        let message = error.to_string();
        for field in [
            "findings",
            "evidence",
            "limitations",
            "next_action",
            "decision",
            "scope",
            "result",
        ] {
            if message.starts_with(&format!("missing field `{field}`")) {
                return format!("missing {field}");
            }
            if message.starts_with(&format!("duplicate field `{field}`")) {
                return format!("duplicate {field}");
            }
            if message.starts_with(&format!("unknown field `{field}`")) {
                return format!("unexpected {field}");
            }
            if path == field {
                let expected = match field {
                    "decision" => "enough or continue",
                    "result" => "changed, satisfied or blocked",
                    _ => "a string",
                };
                return format!("{field} must be {expected}");
            }
        }
        "expected a JSON object with only the requested fields".into()
    })?;
    json.end().map_err(|_| "unexpected text after JSON")?;
    Ok(output)
}

fn require_text(fields: &[(&str, &str)]) -> std::result::Result<(), String> {
    for (name, value) in fields {
        if value.trim().is_empty() {
            return Err(format!("{name} must not be blank"));
        }
    }
    Ok(())
}

impl Verification {
    fn parse(text: &str) -> std::result::Result<Self, String> {
        let result: Self = parse_output(text)?;
        require_text(&[
            ("findings", &result.findings),
            ("evidence", &result.evidence),
        ])?;
        Ok(result)
    }
}

impl Report {
    fn parse(text: &str, targets: Option<&NavigatorTargets>) -> std::result::Result<Self, String> {
        // Live reports name a prompted account. Keep the role-based checkpoint
        // format so already published decisions resume with the same semantics.
        let report: Report<String> = parse_output(text)?;
        require_text(&[
            ("findings", &report.findings),
            ("evidence", &report.evidence),
            ("limitations", &report.limitations),
            ("next_action", &report.next_action),
        ])?;
        let scope = if let Some(targets) = targets {
            report.decision.as_ref().ok_or("missing decision")?;
            let choice = report.scope.as_deref().ok_or("missing scope")?;
            Some(
                targets
                    .scope_for(choice)
                    .ok_or("scope must be a prompted login or none")?,
            )
        } else {
            if report.decision.is_some() {
                return Err("decision is only allowed in synthesis".into());
            }
            if report.scope.is_some() {
                return Err("scope is only allowed in synthesis".into());
            }
            None
        };
        Ok(Self {
            findings: report.findings,
            evidence: report.evidence,
            limitations: report.limitations,
            next_action: report.next_action,
            decision: report.decision,
            scope,
        })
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
            step: NavigatorStep::ProjectStatus,
            issues: vec![],
            work: None,
            verified_dependencies: vec![],
            reassessing: None,
            reports: Vec::new(),
            prior_findings: Vec::new(),
            phase: Phase::Prepare,
        }
    }

    // Keep the original request out of the synthetic mention used for routing.
    // The acceptance job becomes the new round's cursor on the first save.
    pub(super) fn attach_verification(mut self: Box<Self>, job: &mut Job) {
        match &self.phase {
            Phase::Verifying(goal) => job
                .mention
                .message
                .push_str(&format!("\n\nOriginal request\n{goal}")),
            Phase::Reassess(goal) => job.mention.message.clone_from(goal),
            _ => unreachable!("expected a Navigator delivery"),
        }
        self.id = job.id;
        job.navigator = Some(self);
    }

    pub(super) fn active(&self) -> bool {
        matches!(
            self.phase,
            Phase::Active | Phase::Merging | Phase::Verifying(_)
        )
    }

    pub(super) fn workspace_round(&self) -> (Uuid, u32) {
        (self.id, self.round)
    }

    pub(super) fn context(&self, targets: NavigatorTargets) -> NavigatorContext {
        NavigatorContext {
            targets,
            sequence_id: self.id,
            parent: format!(
                "{} ({})",
                self.parent.location,
                self.parent.title.as_deref().unwrap_or("original goal")
            ),
            round: self.round,
            task: match self.phase {
                Phase::Verifying(_) => NavigatorTask::Verify(self.prior_findings.join("\n")),
                Phase::Merging => NavigatorTask::Merge(
                    serde_json::to_string_pretty(&self.reports).expect("serializable reports"),
                ),
                _ => NavigatorTask::Research(self.step),
            },
        }
    }

    fn next_round(&self) -> Option<u32> {
        self.round
            .checked_add(1)
            .filter(|&round| self.max.is_none_or(|max| round <= max))
    }

    fn progress_marker(&self, marker: String, purpose: &str) -> String {
        if let Some(work) = self.reassessing
            && let Some(closure) = self.verified_dependencies.iter().find(|c| c.0 == work)
        {
            return format!("{}\n{marker}", Handoff::closure_marker(closure, purpose));
        }
        marker
    }

    fn stop_reason(&self, report: &Report) -> Option<&'static str> {
        if !self.step.is_final() {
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
            // Keep the independent feedback report alongside the synthesis on
            // the third issue, with one publication marker for recovery.
            let body = match nav.reports.last() {
                Some(feedback) if report.decision.is_some() => format!(
                    "{}\n\n### Round synthesis\n\n{}",
                    feedback.body(),
                    report.body()
                ),
                _ => report.body(),
            };
            let result = format!(
                "[{label}]({})\n\n{body}{decision}\n\n{child_marker}",
                nav.parent.location,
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
        let number = child
            .number
            .ok_or_else(|| BotError::InvalidPayload("missing Navigator child number".into()))?;
        let findings = preview(&report.findings);
        let actions = preview(&report.next_action);
        let mut progress = if nav.step.is_final() {
            format!(
                "[Navigator round {} · synthesis #{number}]({}) complete. {findings}\n\n{actions}{decision}",
                nav.round, child.location
            )
        } else {
            format!(
                "[{label}]({}) complete. #{number} — {findings} → {actions}",
                child.location
            )
        };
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
        let steps = usize::from(NavigatorStep::COUNT);
        if let Some(reason) = reason {
            let links = nav
                .issues
                .iter()
                .rev()
                .take(steps)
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
                let instructions = format!(
                    "for the [original goal]({}). Ensure the work linked in the final round reports {links} is finished and validated.\n\nNext action: {}",
                    nav.parent.location.as_str().replace('@', "%40"),
                    report.next_action
                );
                let dispatch = format!(
                    "{}{offset} {action} using this issue’s prioritized list and the [original goal]({}).\n\n{}",
                    target.trigger(),
                    nav.parent.location.as_str().replace('@', "%40"),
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
                let parent_marker = nav.progress_marker(parent_marker, "resolved");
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
                let parent_marker = if nav.issues.len() == 1 {
                    nav.progress_marker(parent_marker, "started")
                } else {
                    parent_marker
                };
                progress.push_str(&format!("\n\n{parent_marker}"));
                api.post_issue_comment(&nav.parent, &progress).await?;
            }
            nav.phase = Phase::Closing(Continuation::Advance);
        }
        Ok(())
    }

    fn halt(&mut self, reason: &str) {
        self.phase = match self.phase {
            Phase::Active
            | Phase::ReadyToMerge
            | Phase::Merging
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
                        &format!(
                            "forge-bot: {}\n\n{}",
                            self.halt_notice(child, reason),
                            self.progress_marker(notice, "started")
                        ),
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
        if let Continuation::Halt(reason) = continuation {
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
        self.step = match self.step {
            NavigatorStep::ProjectStatus => NavigatorStep::ExpertResearch,
            NavigatorStep::ExpertResearch => NavigatorStep::FeedbackAndExercise,
            NavigatorStep::FeedbackAndExercise => {
                self.reports.clear();
                self.round = self
                    .round
                    .checked_add(1)
                    .ok_or_else(|| BotError::InvalidPayload("round overflow".into()))?;
                NavigatorStep::ProjectStatus
            }
        };
        self.phase = Phase::Prepare;
        Ok(())
    }

    async fn reports_closed(
        &self,
        sequence: Uuid,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        // A verified delivery starts a fresh cursor at the next round.
        let steps = u64::from(NavigatorStep::COUNT);
        let total = u64::from(self.round) * steps;
        let count = self.issues.len() as u64;
        if !self.step.is_final()
            || count == 0
            || count > total
            || !count.is_multiple_of(steps)
            || (self.verified_dependencies.is_empty() && count != total)
        {
            return Ok(false);
        }
        for (i, &number) in self.issues.iter().enumerate() {
            let i = total - count + i as u64;
            let marker = format!(
                "<!-- forge-bot:navigator:{sequence}:{}:{} -->",
                i / steps + 1,
                i % steps + 1
            );
            let child = self.issue(number);
            let report = format!(
                "<!-- forge-bot:navigator:{sequence}:{}:{}:child -->",
                i / steps + 1,
                i % steps + 1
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
        identities: &Identities,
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
            let recipient = identities.recipient(&delivery.dispatch)?;
            api.assign_work(&nav.parent, &job.message, login, &recipient.login)
                .await?;
            let marker = nav.report_marker("parent");
            if !recovering || !api.has_issue_comment(&nav.parent, login, &marker).await? {
                let handoff = serde_json::to_string(&Handoff {
                    sequence: nav.id,
                    round: nav.round,
                    work: nav.work.unwrap(),
                    request: hex::encode(Sha256::digest(&nav.parent.body)),
                })?;
                let marker = nav.progress_marker(marker, "resolved");
                let progress = format!(
                    "{} [work issue #{}]({}).\n\n<!-- forge-bot:delivery {handoff} -->\n{marker}",
                    delivery.progress,
                    nav.work.unwrap(),
                    job.message.location
                );
                api.post_issue_comment(&nav.parent, &progress).await?;
            }
            nav.phase = Phase::PostingHandoff {
                body: delivery.dispatch.clone(),
            };
            store.save_job(job)?;
            recovering = false;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingHandoff { body } = &nav.phase {
            if nav.work.is_none() || nav.work != job.message.number {
                return Err(BotError::ForgeApi("missing work issue".into()));
            }
            if !recovering
                || !api
                    .has_issue_comment(&job.message, login, &nav.report_marker("handoff"))
                    .await?
            {
                if recovering {
                    // A missing dispatch may be retried long after the issue
                    // was created. Reconfirm the destination and assignment.
                    if api
                        .issue_closed(&nav.parent, &job.message, login, &nav.report_marker("work"))
                        .await?
                    {
                        return store.archive_navigation(nav.id);
                    }
                    let recipient = identities.recipient(body)?;
                    api.assign_work(&nav.parent, &job.message, login, &recipient.login)
                        .await?;
                }
                api.post_issue_comment(&job.message, body).await?;
            }
            return store.archive_navigation(nav.id);
        }
        Ok(())
    }

    fn report_marker(&self, destination: &str) -> String {
        format!(
            "<!-- forge-bot:navigator:{}:{}:{}:{destination} -->",
            self.id,
            self.round,
            self.step.number()
        )
    }

    fn marker(&self) -> String {
        format!(
            "<!-- forge-bot:navigator:{}:{}:{} -->",
            self.id,
            self.round,
            self.step.number()
        )
    }

    fn label(&self) -> String {
        let topic = match self.step {
            NavigatorStep::ProjectStatus => "project status and competitive product analysis",
            NavigatorStep::ExpertResearch => "expert research",
            NavigatorStep::FeedbackAndExercise => "user feedback and product exercise",
        };
        format!(
            "Navigator round {}, step {} · {topic}",
            self.round,
            self.step.number()
        )
    }
}

impl Inner {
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
        let text = outcome.final_answer.as_deref().unwrap_or(&outcome.summary);
        let phase = if !outcome.success {
            Err(cyber_policy_notice(job, outcome)
                .unwrap_or_else(|| "Agent failed. Check run history and permissions".into()))
        } else {
            match &nav.phase {
                Phase::Verifying(goal) => Verification::parse(text)
                    .map(|result| {
                        next.mention.message.clone_from(goal);
                        Phase::Verified(result)
                    })
                    .map_err(|reason| {
                        format!("Invalid Navigator verification — {reason}. The goal remains open")
                    }),
                Phase::Active => Report::parse(text, None)
                    .and_then(|report| {
                        nav.reports.push(report.clone());
                        if nav.step.is_final() {
                            (nav.reports.len() == usize::from(NavigatorStep::COUNT))
                                .then_some(Phase::ReadyToMerge)
                                .ok_or_else(|| "incomplete research reports".into())
                        } else {
                            Ok(Phase::Publishing(report))
                        }
                    })
                    .map_err(|reason| format!("Invalid Navigator result — {reason}")),
                Phase::Merging => Report::parse(text, Some(&self.identities.navigator_targets()))
                    .map(Phase::Publishing)
                    .map_err(|reason| format!("Invalid Navigator result — {reason}")),
                _ => unreachable!("inactive Navigator job"),
            }
        };
        nav.phase = match phase {
            Ok(phase) => phase,
            Err(reason) => {
                let mut failed = outcome.clone();
                if outcome.success {
                    failed.success = false;
                    failed.summary.clone_from(&reason);
                }
                self.stop_navigation(job, &reason).await;
                self.persist_outcome(&job.session_key(), job, agent, &failed);
                return;
            }
        };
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
                Phase::Concluding(_) | Phase::Verified(_) | Phase::Reassess(_)
            ) {
                self.reply(
                    &nav.parent,
                    "Could not confirm Navigator results or goal closure. Check issue access before recovery.",
                    job.user_id.as_deref(),
                ).await;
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
                    "Could not confirm Navigator handoff. Check dependency, assignment and comment permissions. Work remains open.",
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

    async fn verified_goal(
        &self,
        nav: &Navigation,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        if nav.verified_dependencies.is_empty() {
            return Ok(api.issue(&nav.parent).await?.is_none_or(|issue| {
                !issue.closed && (issue.assignees.is_empty() || issue.assigned_to(login))
            }) && api
                .issues_for(&nav.parent, crate::forge_api::Issues::Dependencies)
                .await?
                .is_empty());
        }
        let mut dependencies = api
            .issues_for(&nav.parent, crate::forge_api::Issues::Dependencies)
            .await?;
        dependencies.sort_unstable_by_key(|issue| issue.number);
        Ok(dependencies
            .iter()
            .map(|issue| (issue.number, &issue.closed_at))
            .eq(nav
                .verified_dependencies
                .iter()
                .map(|(number, at)| (*number, at)))
            && self
                .prerequisites_met(&nav.parent.repository, &dependencies)
                .await?
            && api
                .issue(&nav.parent)
                .await?
                .is_some_and(|issue| !issue.closed && issue.assigned_to(login)))
    }

    async fn can_close_goal(
        &self,
        nav: &Navigation,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        if !nav.verified_dependencies.is_empty()
            && !Handoff::all_resolved(
                &api.issue_comments(&nav.parent).await?,
                login,
                &nav.verified_dependencies,
            )
        {
            return Ok(false);
        }
        self.verified_goal(nav, api, login).await
    }

    async fn apply_verification(
        &self,
        job: &mut Job,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<()> {
        let nav = job.navigator.as_mut().unwrap();
        let Phase::Verified(result) = &nav.phase else {
            return Ok(());
        };
        let work = nav
            .work
            .ok_or_else(|| BotError::InvalidPayload("missing Navigator work issue".into()))?;
        let closure = nav
            .verified_dependencies
            .iter()
            .find(|c| c.0 == work)
            .ok_or_else(|| BotError::InvalidPayload("missing Navigator work closure".into()))?;
        let marker = Handoff::receipt(closure);
        let published = api.has_issue_comment(&nav.parent, login, &marker).await?;
        if !published && !self.verified_goal(nav, api, login).await? {
            return self.release_verification(job);
        }
        let next = nav.next_round();
        if !published {
            let action = match result.result {
                ResultKind::Blocked => "Acceptance is blocked. The goal remains open.".into(),
                ResultKind::Satisfied => format!(
                    "Goal satisfied without changes this round.\n{}",
                    Handoff::closure_marker(closure, "resolved")
                ),
                ResultKind::Changed => match next {
                    Some(round) => format!(
                        "Starting round {round} once all dependencies are verified.\n{}",
                        Handoff::closure_marker(closure, "reassess")
                    ),
                    None => format!(
                        "The round limit ({}) prevents reassessment. The goal remains open.",
                        nav.round
                    ),
                },
            };
            let body = format!(
                "Work #{work} — {}\n\n**Evidence** {}\n\n{action}\n{marker}",
                result.findings, result.evidence
            );
            api.post_issue_comment(&nav.parent, &body).await?;
        }
        if matches!(result.result, ResultKind::Changed) && next.is_some() {
            // Rebuild from the published evidence and the live graph, just
            // like a later closure event. The key pins this work's closure
            // but lets a sibling finish with a different timestamp.
            if self.refresh_update(job).await?.is_some()
                && matches!(job.navigator.as_ref().unwrap().phase, Phase::Reassess(_))
            {
                return Ok(());
            }
            return self.release_verification(job);
        }
        if matches!(result.result, ResultKind::Satisfied)
            && self.can_close_goal(nav, api, login).await?
        {
            api.close_dispatch(&nav.parent, None).await?;
        }
        self.sessions.archive_navigation(nav.id)
    }

    fn release_verification(&self, job: &Job) -> Result<()> {
        // Release before archiving. On a crash the pending job restores
        // the reservation, while a completed release allows reconciliation.
        if let Some(key) = &job.auto_key {
            self.auto.forget(key)?;
        }
        self.sessions
            .archive_navigation(job.navigator.as_ref().unwrap().id)
    }

    async fn advance_navigation(&self, job: &mut Job) -> Result<()> {
        let user = self.user_for(job.user_id.as_deref())?;
        let api = self.api_for(job.user_id.as_deref());
        if matches!(job.navigator.as_ref().unwrap().phase, Phase::Verified(_)) {
            self.apply_verification(job, api.as_ref(), &user.login)
                .await?;
            if !matches!(job.navigator.as_ref().unwrap().phase, Phase::Reassess(_)) {
                return Ok(());
            }
        }
        let nav = job.navigator.as_mut().unwrap();
        if matches!(nav.phase, Phase::ReadyToMerge) {
            nav.phase = Phase::Merging;
            return self.enqueue_navigation(job).await;
        }
        if matches!(nav.phase, Phase::Reassess(_)) {
            if !self.verified_goal(nav, api.as_ref(), &user.login).await? {
                return self.release_verification(job);
            }
            nav.phase = Phase::Prepare;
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
            return Navigation::deliver(
                job,
                &self.sessions,
                api.as_ref(),
                &user.login,
                &self.identities,
            )
            .await;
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
            // A research-only request can also arrive on an existing
            // coordination parent. Do not accept someone else's work.
            if !nav.parent.is_pull_request
                && self.can_close_goal(nav, api.as_ref(), &user.login).await?
            {
                api.close_dispatch(&nav.parent, None).await?;
            }
            return self.sessions.archive_navigation(nav.id);
        }
        if let Phase::Stopped(_) = &nav.phase {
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
        self.enqueue_navigation(job).await
    }

    async fn enqueue_navigation(&self, job: &mut Job) -> Result<()> {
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
            .context(Default::default())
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
    fn navigator_previews_end_on_sentences_within_the_budget() {
        let tail = "語".repeat(501);
        for sentence in [
            "First. Second!",
            "Verified round 2.",
            "Tested?",
            "检查完成。",
            "進めますか？",
            "成功！",
        ] {
            assert_eq!(preview(&format!("{sentence} {tail}")), sentence);
        }
        assert_eq!(preview(&format!("完成。{tail}")), "完成。");
        assert_eq!(
            preview(&format!("1. Check setup. 2. {tail}")),
            "1. Check setup."
        );
        let exact = format!("{}.", "🦀".repeat(499));
        assert_eq!(preview(&exact), exact);
        assert_eq!(preview(&format!("{exact} more")), exact);
        for prefix in ["v1.2 example.org/file ", ""] {
            let clipped = preview(&format!("{prefix}{tail}"));
            assert!(clipped.starts_with(prefix) && clipped.ends_with('…'));
            assert_eq!(clipped.chars().count(), 500);
        }
    }

    #[test]
    fn navigator_preserves_long_text_and_handles_in_every_output() {
        let targets = NavigatorTargets::default();
        for value in [
            "a".repeat(6000),
            "a".repeat(6001),
            "語".repeat(2000),
            format!("{}@", "語".repeat(2000)),
            format!("@agent --model=sample {}", "語".repeat(8000)),
        ] {
            let mut data = serde_json::json!({
                "findings": value, "evidence": value, "limitations": value, "next_action": value
            });
            let report = Report::parse(&data.to_string(), None).unwrap();
            assert_eq!(report.body().matches(&value).count(), 4);
            data["decision"] = "enough".into();
            data["scope"] = "none".into();
            let synthesis = Report::parse(&data.to_string(), Some(&targets)).unwrap();
            assert_eq!(synthesis.body(), report.body());
            let verification =
                serde_json::json!({"result":"changed", "findings":value, "evidence":value});
            let verified = Verification::parse(&verification.to_string()).unwrap();
            assert_eq!(verified.findings, value);
            assert_eq!(verified.evidence, value);
        }
    }

    #[test]
    fn navigator_identifies_invalid_fields_without_echoing_values() {
        let mut data = serde_json::json!({
            "findings":"ok", "evidence":"ok", "limitations":"ok", "next_action":"ok"
        });
        for field in ["findings", "evidence", "limitations", "next_action"] {
            for (value, reason) in [
                (serde_json::json!(" \n "), "must not be blank"),
                (serde_json::json!(42), "must be a string"),
            ] {
                data[field] = value;
                assert_eq!(
                    Report::parse(&data.to_string(), None).unwrap_err(),
                    format!("{field} {reason}")
                );
            }
            data[field] = "ok".into();
        }
        data["decision"] = "@secret".into();
        assert_eq!(
            Report::parse(&data.to_string(), Some(&NavigatorTargets::default())).unwrap_err(),
            "decision must be enough or continue"
        );
        let verification = |s| Verification::parse(s).unwrap_err();
        assert_eq!(
            verification(
                r#"{"result":"changed","findings":"ok","evidence":"ok","scope":"@secret"}"#
            ),
            "unexpected scope"
        );
        assert_eq!(
            verification(
                r#"{"result":"changed","findings":"ok","evidence":"ok","evidence":"@secret"}"#
            ),
            "duplicate evidence"
        );
        assert_eq!(
            verification(r#"{"result":"changed","findings":"ok"}"#),
            "missing evidence"
        );
        assert_eq!(
            verification(r#"{"result":"changed","findings":"ok","evidence":" "}"#),
            "evidence must not be blank"
        );
        assert_eq!(
            verification(r#"{"result":"@secret","findings":"ok","evidence":"ok"}"#),
            "result must be changed, satisfied or blocked"
        );
    }

    #[test]
    fn navigator_only_an_unambiguous_report_can_advance() {
        let targets = NavigatorTargets {
            orchestrator: "lead".into(),
            planner: "plan".into(),
            default: "worker".into(),
        };
        let research = |text: &str| Report::parse(text, None);
        let merge = |text: &str| Report::parse(text, Some(&targets));
        let valid = r#"{"findings":"a","evidence":"b","limitations":"c","next_action":"d"}"#;
        assert!(research(valid).is_ok());
        assert!(merge(valid).is_err());
        let old = valid.replace('}', r#","decision":"enough"}"#);
        assert!(serde_json::from_str::<Report>(&old).is_ok());
        assert!(merge(&old).is_err());
        let scope_only = valid.replace('}', r#","scope":"none"}"#);
        assert!(research(&scope_only).is_err());
        assert!(merge(&scope_only).is_err());
        assert!(merge(&scope_only.replace('}', r#","decision":"maybe"}"#)).is_err());
        for scope in [
            "lead",
            "plan",
            "worker",
            "none",
            "unknown",
            "@lead",
            "orchestrator",
            "planner",
            "default",
        ] {
            let input = old.replace('}', &format!(r#","scope":"{scope}"}}"#));
            assert_eq!(
                merge(&input).is_ok(),
                matches!(scope, "lead" | "plan" | "worker" | "none")
            );
            assert!(research(&input).is_err());
        }
        for invalid in [
            valid.replace("\"b\"", "\" \""),
            valid.replace("\"c\"", "\"  \""),
            valid.replace('}', ",\"decision\":\"enough\"}"),
            format!("prose {valid}"),
        ] {
            assert!(research(&invalid).is_err());
        }
    }

    fn pending_job(user: &str, parent: &ForgeMessage, nav: Navigation) -> Job {
        Job {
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
        let (job, api) = pending_child(user, Phase::Closing(Continuation::Advance)).await;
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
