//! A Navigator delivery owns one pending job. Updating it advances the
//! cursor without a gap between removing one job and persisting the next.
use super::issues::{Closure, RecordedMention};
use super::*;
use crate::agent::{NavigatorContext, NavigatorStep, NavigatorTask};
use crate::forge_api::IssueComment;
use crate::identity::{NavigationScope, NavigatorTargets, UserRuntime};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Navigation {
    pub(crate) id: Uuid,
    pub(in crate::session) parent: ForgeMessage,
    // Legacy checkpoints retain the native prerequisite created or reused
    // at admission. New requests keep the wait solely on Job.after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<u64>,
    min: u32,
    max: Option<u32>,
    round: u32,
    step: NavigatorStep,
    issues: Vec<u64>,
    // Verified changes that still need assessment before the goal can close.
    #[serde(default)]
    round_changed: bool,
    #[serde(default)]
    more_rounds: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_dependencies: Vec<Closure>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    chain_stamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reassessing: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) paused_successor: Option<u64>,
    step_summary: String,
    phase: Phase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Phase {
    Prepare,
    // A POST may already have reached the forge. Only a lookup is safe.
    Creating,
    // Interrupted creation can only recover a child for cleanup after a halt.
    RecoveringHalt,
    Active,
    Verifying(String),
    Verified(Verification),
    Reassess(String, Option<Delivery>),
    Deliver(Delivery),
    CreatingWork(Delivery),
    PostingResearch(Delivery),
    Concluding(FinalReport, String),
    Recheck(FinalDecision),
    Publishing(Report),
    // Write-ahead checkpoints. On recovery only this destination is uncertain.
    PostingChild(Report),
    PostingParent(Report),
    PostingHandoff(Handoff),
    Closing(Continuation),
    Stopped(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Continuation {
    Advance,
    Deliver(Delivery),
    Conclude(FinalReport, String),
    Halt(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Delivery {
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<CreatedWork>,
    progress: String,
    instructions: String,
    scope: NavigationScope,
}

// The job ID changes on re-verification, but the marker on an already
// created issue must still match the sequence that created it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct CreatedWork {
    number: u64,
    sequence: Uuid,
}

// The report remains on its original issue. Reapply its decision to
// the current verdicts before publishing the outcome on the goal.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FinalReport {
    sequence: Uuid,
    decision: Decision,
    // A satisfied assessment covers the closures verified before step three,
    // not changes verified while the report was being published or later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    assessed: Vec<Closure>,
}

// A work verdict belongs to one closure. A final decision also depends
// on the closures of every preceding handoff in this request.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FinalDecision {
    stamp: String,
    round: u32,
    report: Option<(FinalReport, u64)>,
}

enum HandoffProgress {
    Waiting(WaitingStep, Option<Delivery>),
    Started,
    Passed,
    Changed,
    Final(FinalDecision),
}

pub(super) struct DeliverySnapshot<'a> {
    pub(super) stamp: String,
    closed: &'a [Closure],
    chain: Vec<&'a Closure>,
}

// The goal records the next action if a dependency changes after research.
// Keep the instructions readable and never deserialize a dispatch command.
#[derive(Debug, Serialize, Deserialize)]
struct WaitingStep {
    work: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<CreatedWork>,
    report: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_report: Option<FinalReport>,
    round: u32,
    step: NavigatorStep,
    round_changed: bool,
    more_rounds: bool,
    scope: Option<NavigationScope>,
}

impl WaitingStep {
    fn read(body: &str, work: u64) -> Option<(Self, Option<Delivery>)> {
        let (note, marker) = body.rsplit_once("\n\n<!-- forge-bot:waiting ")?;
        let waiting: Self = serde_json::from_str(marker.strip_suffix(" -->")?).ok()?;
        if waiting.work != work {
            return None;
        }
        let delivery = if let Some(scope) = waiting.scope {
            let (_, instructions) = note.split_once("\n\nImplementation ")?;
            Some(Delivery {
                created: waiting.created,
                progress: format!(
                    "Navigator round {}, step {} complete. See report #{}.\n\nResearch stopped for this step. Waiting on",
                    waiting.round,
                    waiting.step.number(),
                    waiting.report
                ),
                instructions: instructions.to_owned(),
                scope,
            })
        } else {
            None
        };
        Some((waiting, delivery))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Enough,
    Continue,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GoalStatus {
    ResearchOnly,
    Satisfied,
    Unmet,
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
    // Older publication checkpoints lack this field. Require it on new reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    goal_status: Option<GoalStatus>,
    scope: S,
}

// Published alongside the work link. Match the original authorized request
// (including its bounds) without copying arbitrary instructions into a marker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Handoff {
    sequence: Uuid,
    round: u32,
    pub(super) work: u64,
    request: String,
    step: NavigatorStep,
    previous: Option<u64>,
    scope: NavigationScope,
    #[serde(default)]
    round_changed: bool,
    #[serde(default)]
    more_rounds: bool,
}

fn step_marker(sequence: Uuid, round: u32, step: u8, destination: &str) -> String {
    format!("<!-- forge-bot:navigator:{sequence}:{round}:{step}:{destination} -->")
}

impl Handoff {
    fn parent_marker(line: &str) -> bool {
        line.starts_with("<!-- forge-bot:navigator:") && line.ends_with(":parent -->")
    }

    fn marker(&self, step: u8, destination: &str) -> String {
        step_marker(self.sequence, self.round, step, destination)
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
                (marker == handoff.marker(handoff.step.number(), "parent")).then_some(handoff)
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

    // The current verdict establishes readiness, not the history of changes.
    // Walk back to the receipt covered by the assessment: a later no-change
    // verification cannot undo an intervening change to this work issue.
    fn changed_since(assessed: &Closure, comments: &[IssueComment], login: &str) -> bool {
        let baseline = Self::receipt(assessed);
        let work = format!("<!-- forge-bot:navigator:work:{}:", assessed.0);
        for comment in comments
            .iter()
            .rev()
            .filter(|c| c.author.eq_ignore_ascii_case(login))
        {
            let mut lines = comment.body.lines().rev();
            let Some(marker) = lines.next() else { continue };
            if marker == baseline {
                return false;
            }
            // Require a matching action and acceptance for the same closure.
            if let Some(id) = marker.strip_suffix(":acceptance -->")
                && id.starts_with(&work)
                && let Some(action) = lines.next().and_then(|line| line.strip_prefix(id))
                && matches!(action, ":changed -->" | ":reassess -->")
            {
                return true;
            }
        }
        // Without the original receipt we cannot establish continuity.
        true
    }

    fn progress(
        &self,
        comments: &[IssueComment],
        login: &str,
        closed: &[Closure],
    ) -> Option<HandoffProgress> {
        let closure = closed.iter().find(|c| c.0 == self.work)?;
        let receipt = Self::receipt(closure);
        let resolved = Self::closure_marker(closure, "resolved");
        let changed = Self::closure_marker(closure, "changed");
        let started = Self::closure_marker(closure, "started");
        // A revised decision can start another round without changing the
        // original receipt. A pause in that round supersedes the decision
        // until later progress on this handoff consumes the pause.
        for comment in comments
            .iter()
            .rev()
            .filter(|c| c.author.eq_ignore_ascii_case(login))
        {
            if let Some((pending, delivery)) = WaitingStep::read(&comment.body, self.work) {
                return Some(HandoffProgress::Waiting(pending, delivery));
            }
            let mut lines = comment.body.lines().rev();
            let (Some(marker), Some(action)) = (lines.next(), lines.next()) else {
                continue;
            };
            if marker == receipt && action == changed {
                return Some(HandoffProgress::Changed);
            }
            if marker != receipt
                && !Self::parent_marker(marker)
                && !marker.ends_with(":halt-parent -->")
            {
                continue;
            }
            if action == started {
                return Some(HandoffProgress::Started);
            }
            if action == resolved {
                if let Some(data) = lines
                    .next()
                    .and_then(|line| line.strip_prefix("<!-- forge-bot:decision "))
                {
                    let decision = serde_json::from_str(data.strip_suffix(" -->")?).ok()?;
                    return Some(HandoffProgress::Final(decision));
                }
                return Some(HandoffProgress::Passed);
            }
        }
        None
    }

    // A sibling on the same goal can change independently. Only this
    // request's work and its predecessors invalidate its final decision.
    pub(super) fn snapshot<'a>(
        &self,
        handoffs: &[Self],
        closed: &'a [Closure],
    ) -> Option<DeliverySnapshot<'a>> {
        let mut digest = Sha256::new();
        let mut chain = Vec::new();
        for h in std::iter::once(self).chain(self.predecessors(handoffs)?) {
            let closure = closed.iter().find(|c| c.0 == h.work)?;
            chain.push(closure);
            digest.update(Self::receipt(closure));
        }
        Some(DeliverySnapshot {
            stamp: hex::encode(digest.finalize()),
            closed,
            chain,
        })
    }

    // Follow explicit work links, not request text: two independent mentions
    // on a shared goal can have identical bodies.
    pub(super) fn predecessors<'a>(&self, handoffs: &'a [Self]) -> Option<Vec<&'a Self>> {
        let mut chain = Vec::new();
        let mut current = self;
        while let Some(work) = current.previous {
            let previous = handoffs.iter().find(|h| h.work == work)?;
            if previous.request != self.request
                || (previous.round, previous.step.number())
                    >= (current.round, current.step.number())
            {
                return None;
            }
            chain.push(previous);
            current = previous;
        }
        Some(chain)
    }

    pub(super) fn superseded(work: u64, handoffs: &[Self]) -> bool {
        handoffs.iter().any(|h| h.previous == Some(work))
    }

    pub(super) fn reconcile(
        &mut self,
        handoffs: &[Self],
        comments: &[IssueComment],
        login: &str,
        closed: &[Closure],
    ) -> bool {
        let Some(chain) = self.predecessors(handoffs) else {
            return false;
        };
        for previous in chain {
            match previous.progress(comments, login, closed) {
                Some(HandoffProgress::Changed) if previous.round == self.round => {
                    self.round_changed = true
                }
                Some(HandoffProgress::Waiting(..) | HandoffProgress::Started) | None => {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    // Assignment can fail after Forgejo has linked the dependency. Only
    // the issue named by the latest pause on this chain may be set aside.
    pub(super) async fn awaiting_assignment(
        &self,
        api: &dyn ForgeApi,
        parent: &ForgeMessage,
        work: &ForgeMessage,
        login: &str,
        comments: &[IssueComment],
    ) -> Result<bool> {
        let Some((waiting, Some(_))) = comments
            .iter()
            .rev()
            .filter(|c| c.author.eq_ignore_ascii_case(login))
            .find_map(|c| WaitingStep::read(&c.body, self.work))
        else {
            return Ok(false);
        };
        let Some(created) = waiting.created.filter(|c| Some(c.number) == work.number) else {
            return Ok(false);
        };
        let marker = |purpose| {
            step_marker(
                created.sequence,
                waiting.round,
                waiting.step.number(),
                purpose,
            )
        };
        Ok(!api
            .issue_closed(parent, work, login, &marker("work"))
            .await?
            && !api
                .has_issue_comment(work, login, &marker("handoff"))
                .await?)
    }

    pub(super) async fn paused(
        &self,
        api: &dyn ForgeApi,
        work: &ForgeMessage,
        login: &str,
        comments: &[IssueComment],
    ) -> Result<bool> {
        let step = self.step.number();
        let pause = self.marker(step, "paused");
        Ok(self.previous.is_some()
            && comments.iter().any(|c| {
                c.author.eq_ignore_ascii_case(login) && c.body.lines().last() == Some(&pause)
            })
            && !api
                .has_issue_comment(work, login, &self.marker(step, "handoff"))
                .await?)
    }

    pub(super) fn resume_dispatch(
        self,
        parent: ForgeMessage,
        bounds: RequestOptions,
        closed: Vec<Closure>,
    ) -> Option<Navigation> {
        if !bounds.valid() || self.round == 0 || bounds.max.is_some_and(|max| max < self.round) {
            return None;
        }
        let mut nav = Navigation::new(self.sequence, parent, bounds);
        nav.round = self.round;
        nav.step = self.step;
        nav.verified_dependencies = closed;
        nav.reassessing = self.previous;
        nav.work = Some(self.work);
        nav.phase = Phase::PostingHandoff(self);
        Some(nav)
    }

    fn all_resolved(comments: &[IssueComment], login: &str, closed: &[Closure]) -> bool {
        let handoffs = Self::all(comments, login);
        !handoffs.is_empty()
            && handoffs
                .iter()
                .all(|h| match h.progress(comments, login, closed) {
                    Some(HandoffProgress::Final(decision)) => h
                        .snapshot(&handoffs, closed)
                        .is_some_and(|snapshot| snapshot.stamp == decision.stamp),
                    Some(HandoffProgress::Passed | HandoffProgress::Changed) => {
                        Self::superseded(h.work, &handoffs)
                    }
                    Some(HandoffProgress::Waiting(..) | HandoffProgress::Started) | None => false,
                })
    }

    pub(super) async fn verification(
        &self,
        api: &dyn ForgeApi,
        login: &str,
        parent: &ForgeMessage,
        comments: &[IssueComment],
        snapshot: DeliverySnapshot<'_>,
        request: RecordedMention<'_>,
    ) -> Result<Option<Navigation>> {
        let DeliverySnapshot {
            closed: dependencies,
            stamp,
            chain,
        } = snapshot;
        let closure = chain
            .first()
            .filter(|c| c.0 == self.work)
            .ok_or_else(|| BotError::InvalidPayload("missing Navigator work closure".into()))?;
        let receipt = Self::receipt(closure);
        let verdict = comments.iter().find(|c| {
            c.author.eq_ignore_ascii_case(login) && c.body.lines().last() == Some(&receipt)
        });
        let mut changed = self.round_changed;
        let progress = verdict.and_then(|_| self.progress(comments, login, dependencies));
        if let Some(IssueComment { body, .. }) = verdict {
            let action = body.lines().rev().nth(1);
            let resolved = action == Some(&Self::closure_marker(closure, "resolved"));
            if action == Some(&Self::closure_marker(closure, "reassess")) {
                changed = true;
            } else if !resolved && action != Some(&Self::closure_marker(closure, "advance")) {
                return Ok(None);
            }
            match &progress {
                Some(HandoffProgress::Waiting(..)) => {}
                Some(HandoffProgress::Final(decision)) if decision.stamp != stamp => {}
                None if !resolved => {}
                _ => return Ok(None),
            }
            if !body.contains("\n\n") && !body.contains("\r\n\r\n") {
                return Err(BotError::ForgeApi("missing Navigator evidence".into()));
            }
        }
        let bounds = request.bounds;
        if !bounds.valid() || self.round == 0 || bounds.max.is_some_and(|max| max < self.round) {
            return Err(BotError::InvalidPayload("invalid Navigator round".into()));
        }
        let needs_reassessment = |report: Option<&FinalReport>, round| {
            let Some(report) = report.filter(|r| !r.assessed.is_empty()) else {
                return changed && self.round == round;
            };
            chain.iter().any(|&current| {
                let Some(assessed) = report.assessed.iter().find(|c| c.0 == current.0) else {
                    return true;
                };
                current != assessed && Self::changed_since(assessed, comments, login)
            })
        };
        let mut nav = Navigation::new(self.sequence, parent.clone(), bounds);
        nav.round = self.round;
        nav.step = self.step;
        nav.round_changed = changed;
        nav.more_rounds = self.more_rounds;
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
        if verdict.is_none() {
            let marker = self.marker(last, "parent");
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
            let compact = compact
                .split_once("\n\nResearch stopped")
                .map_or(compact, |(s, _)| s);
            let compact = compact
                .split_once("\n\n<!-- forge-bot:navigator:")
                .map_or(compact, |(s, _)| s);
            nav.step_summary = truncate(compact.trim_end(), 1100);
        }
        nav.verified_dependencies = dependencies.to_vec();
        nav.chain_stamp = stamp;
        let goal = request.mention.message_or_default().to_owned();
        nav.phase = if let Some(HandoffProgress::Final(decision)) = progress {
            // The last delivery itself has already passed. Reuse its evidence
            // and check whether the final assessment still applies.
            nav.reassessing = nav.work.take();
            nav.step = NavigatorStep::FeedbackAndExercise;
            nav.round = decision.round;
            nav.round_changed =
                needs_reassessment(decision.report.as_ref().map(|(r, _)| r), decision.round);
            if let Some((report, number)) = &decision.report {
                nav.issues.push(*number);
                if !nav.reports_closed(report.sequence, api, login).await? {
                    return Err(BotError::ForgeApi(
                        "unconfirmed final Navigator report".into(),
                    ));
                }
                nav.issues.clear();
            }
            if nav.round_changed && nav.advance_step() {
                Phase::Reassess(goal, None)
            } else {
                Phase::Recheck(decision)
            }
        } else if verdict.is_some() {
            nav.reassessing = nav.work.take();
            if let Some(HandoffProgress::Waiting(pending, delivery)) = progress {
                nav.step = pending.step;
                nav.round = pending.round;
                nav.round_changed = pending.round_changed
                    || needs_reassessment(pending.final_report.as_ref(), nav.round);
                nav.more_rounds = pending.more_rounds;
                if let Some(report) = pending.final_report {
                    nav.issues.push(pending.report);
                    if nav.stop_reason(Some(report.decision)).is_some() {
                        let progress =
                            format!("{} complete. See report #{}.", nav.label(), pending.report);
                        Phase::Concluding(report, progress)
                    } else {
                        if !nav.reports_closed(report.sequence, api, login).await? {
                            return Err(BotError::ForgeApi(
                                "unconfirmed final Navigator report".into(),
                            ));
                        }
                        if !nav.advance_step() {
                            return Ok(None);
                        }
                        nav.issues.clear();
                        Phase::Reassess(goal, None)
                    }
                } else {
                    if delivery.is_some() {
                        nav.issues.push(pending.report);
                    }
                    Phase::Reassess(goal, delivery)
                }
            } else {
                if !nav.advance_step() {
                    return Ok(None);
                }
                Phase::Reassess(goal, None)
            }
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
            "goal_status",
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
                    "goal_status" => "research_only, satisfied or unmet",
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
    fn parse(
        text: &str,
        targets: &NavigatorTargets,
        last: bool,
    ) -> std::result::Result<Self, String> {
        let report: Report<String> = parse_output(text)?;
        require_text(&[
            ("findings", &report.findings),
            ("evidence", &report.evidence),
            ("limitations", &report.limitations),
            ("next_action", &report.next_action),
        ])?;
        if last {
            report.decision.as_ref().ok_or("missing decision")?;
        } else if report.decision.is_some() {
            return Err("decision is only allowed at the end of a round".into());
        }
        let scope = targets
            .scope_for(&report.scope)
            .ok_or("scope must be a prompted login or none")?;
        // Validate before checkpointing: neither a research decision nor a
        // round limit can authorize closure without a consistent assessment.
        match (report.goal_status.ok_or("missing goal_status")?, scope) {
            (GoalStatus::Unmet, NavigationScope::None) => {
                return Err("goal_status is unmet but scope is none. \
                            A handoff is required. The goal remains open"
                    .into());
            }
            (GoalStatus::Unmet, _) | (_, NavigationScope::None) => {}
            _ => return Err("scope must be none for a research_only or satisfied goal".into()),
        }
        Ok(Self {
            findings: report.findings,
            evidence: report.evidence,
            limitations: report.limitations,
            next_action: report.next_action,
            decision: report.decision,
            goal_status: report.goal_status,
            scope,
        })
    }

    fn body(&self) -> String {
        let goal = match self.goal_status {
            Some(GoalStatus::Unmet) => "**Parent goal** Unmet. Implementation required.\n\n",
            Some(GoalStatus::Satisfied) => "**Parent goal** Already satisfied.\n\n",
            Some(GoalStatus::ResearchOnly) => "**Parent goal** Research only.\n\n",
            None => "",
        };
        format!(
            "{goal}**Findings** {}\n\n**Evidence** {}\n\n**Limitations** {}\n\n**Next action** {}",
            self.findings, self.evidence, self.limitations, self.next_action
        )
    }
}

impl Navigation {
    pub(super) fn sequence_id(user: &str, delivery: &str) -> Uuid {
        let digest = Sha256::digest(format!("navigator:{user}:{delivery}"));
        Uuid::from_bytes(digest[..16].try_into().unwrap())
    }

    pub(super) fn reported_first_step(
        owner: &UserRuntime,
        task: &ForgeMessage,
        comment: &IssueComment,
        comments: &[IssueComment],
    ) -> bool {
        let Some(id) = comment.id else { return false };
        let mut source = task.clone();
        source.comment_id = Some(id);
        let sequence = Self::sequence_id(&owner.id, &delivery_key(&source));
        let marker = step_marker(sequence, 1, 1, "parent");
        comments.iter().any(|c| {
            c.author.eq_ignore_ascii_case(&owner.login) && c.body.lines().last() == Some(&marker)
        })
    }

    pub(super) fn new(id: Uuid, parent: ForgeMessage, bounds: RequestOptions) -> Self {
        Self {
            id,
            parent,
            after: None,
            min: bounds.min.unwrap_or(1),
            max: bounds.max,
            round: 1,
            step: NavigatorStep::ProjectStatus,
            issues: vec![],
            round_changed: false,
            more_rounds: false,
            work: None,
            verified_dependencies: vec![],
            chain_stamp: String::new(),
            reassessing: None,
            paused_successor: None,
            step_summary: String::new(),
            phase: Phase::Prepare,
        }
    }

    // Keep the original request out of the synthetic mention used for routing.
    // The acceptance job becomes the next step's cursor on the first save.
    pub(super) fn attach_verification(mut self: Box<Self>, job: &mut Job) {
        match &self.phase {
            Phase::Verifying(goal) => job
                .mention
                .message
                .push_str(&format!("\n\nOriginal request\n{goal}")),
            Phase::Reassess(goal, _) => job.mention.message.clone_from(goal),
            Phase::PostingHandoff(_) | Phase::Concluding(..) | Phase::Recheck(_) => {}
            _ => unreachable!("expected a Navigator delivery"),
        }
        self.id = job.id;
        job.navigator = Some(self);
    }

    pub(super) fn resuming(&self) -> bool {
        matches!(
            self.phase,
            Phase::Reassess(..)
                | Phase::PostingHandoff(_)
                | Phase::Concluding(..)
                | Phase::Recheck(_)
        )
    }

    pub(crate) fn verifying(&self) -> bool {
        matches!(self.phase, Phase::Verifying(_))
    }

    pub(crate) fn active(&self) -> bool {
        matches!(self.phase, Phase::Active | Phase::Verifying(_))
    }

    pub(super) fn workspace_round(&self) -> (Uuid, u32) {
        // Adapters can resume by cwd. Keep each step separate even when no
        // handoff intervenes, and never reuse the verification checkout.
        let id = if !matches!(self.phase, Phase::Verifying(_)) {
            Self::sequence_id(&self.id.to_string(), &self.step.number().to_string())
        } else {
            self.id
        };
        (id, self.round)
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
                Phase::Verifying(_) => NavigatorTask::Verify(self.step, self.step_summary.clone()),
                _ => NavigatorTask::Research(self.step),
            },
        }
    }

    fn next_round(&self) -> Option<u32> {
        self.round
            .checked_add(1)
            .filter(|&round| self.max.is_none_or(|max| round <= max))
    }

    fn advance_step(&mut self) -> bool {
        self.step = match self.step {
            NavigatorStep::ProjectStatus => NavigatorStep::ExpertResearch,
            NavigatorStep::ExpertResearch => NavigatorStep::FeedbackAndExercise,
            NavigatorStep::FeedbackAndExercise => {
                let Some(round) = self.next_round() else {
                    return false;
                };
                self.round = round;
                self.round_changed = false;
                self.more_rounds = false;
                NavigatorStep::ProjectStatus
            }
        };
        true
    }

    fn progress_marker(&self, marker: String, purpose: &str) -> String {
        if let Some(work) = self.reassessing
            && let Some(closure) = self.verified_dependencies.iter().find(|c| c.0 == work)
        {
            return format!("{}\n{marker}", Handoff::closure_marker(closure, purpose));
        }
        marker
    }

    fn stop_reason(&self, decision: Option<Decision>) -> Option<&'static str> {
        if !self.step.is_final() {
            return None;
        }
        match self.max {
            Some(max) if self.round == max => Some("maximum rounds reached"),
            None if !self.round_changed
                && self.round >= self.min
                && decision == Some(Decision::Enough) =>
            {
                Some("minimum rounds completed and no further research recommended")
            }
            _ => None,
        }
    }

    fn decision_marker(&self, report: Option<(FinalReport, u64)>) -> Result<String> {
        let decision = FinalDecision {
            stamp: self.chain_stamp.clone(),
            round: self.round,
            report,
        };
        Ok(format!(
            "<!-- forge-bot:decision {} -->",
            serde_json::to_string(&decision)?
        ))
    }

    fn conclusion(&self, report: FinalReport, progress: &str, reason: &str) -> Result<String> {
        // A capped round that delivered changes still owes reassessment.
        // A sibling's acceptance must not close this goal on its behalf.
        let (note, purpose) = if self.round_changed {
            (
                "The round limit prevents reassessment of verified changes. The goal remains open.",
                "started",
            )
        } else {
            ("No implementation handoff is planned.", "resolved")
        };
        let marker = step_marker(report.sequence, self.round, self.step.number(), "parent");
        let mut marker = self.progress_marker(marker, purpose);
        if !self.round_changed && self.reassessing.is_some() {
            let number = self
                .issues
                .last()
                .copied()
                .ok_or_else(|| BotError::InvalidPayload("missing final report".into()))?;
            marker = format!(
                "{}\n{marker}",
                self.decision_marker(Some((report, number)))?
            );
        }
        Ok(format!(
            "{progress}\n\nNavigator finished after {} round(s). Stop reason — {reason}.\n\n{note}\n\n{marker}",
            self.round
        ))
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
            let body = report.body();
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
        // Only step three can return a decision. Keep its original snapshot
        // so a resumed report cannot accept changes verified afterwards.
        let assessed = if nav.max.is_none()
            && nav.round >= nav.min
            && matches!(report.goal_status, Some(GoalStatus::Satisfied))
            && matches!(report.scope, NavigationScope::None)
            && report.decision == Some(Decision::Enough)
        {
            nav.round_changed = false;
            nav.verified_dependencies.clone()
        } else {
            vec![]
        };
        let reason = nav.stop_reason(report.decision);
        let findings = preview(&report.findings);
        let actions = preview(&report.next_action);
        let mut progress = format!(
            "[{label}]({}) complete. #{number} — {findings} → {actions}{decision}",
            child.location
        );
        if let Some(target) = identities.navigator_target(report.scope) {
            let role = match target.role {
                UserRole::Orchestrator => "orchestrator",
                UserRole::Planner => "planner",
                UserRole::Default => "default agent",
                _ => unreachable!("invalid Navigator target"),
            };
            nav.more_rounds = nav.step.is_final() && reason.is_none();
            let instructions = format!(
                "for the [original goal]({}). Ensure the work linked in the step report #{number} is finished and validated.\n\nNext action: {}",
                nav.parent.location.as_str().replace('@', "%40"),
                report.next_action
            );
            progress.push_str("\n\nResearch stopped");
            if let Some(reason) = reason {
                progress.push_str(&format!(
                    " after {} round(s). Stop reason — {reason}",
                    nav.round
                ));
            } else {
                progress.push_str(" for this step");
            }
            progress.push_str(&format!(". Waiting for the {role} on"));
            nav.phase = Phase::Closing(Continuation::Deliver(Delivery {
                created: None,
                progress,
                instructions,
                scope: report.scope,
            }));
        } else if reason.is_some() {
            let final_report = FinalReport {
                sequence: nav.id,
                assessed,
                decision: report
                    .decision
                    .ok_or_else(|| BotError::InvalidPayload("missing final decision".into()))?,
            };
            nav.phase = Phase::Closing(Continuation::Conclude(final_report, progress));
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

    pub(crate) fn halting(&self) -> bool {
        matches!(
            self.phase,
            Phase::RecoveringHalt | Phase::Closing(Continuation::Halt(_)) | Phase::Stopped(_)
        )
    }

    fn halt(&mut self, reason: &str) {
        if self.halting() {
            return;
        }
        // A pending close still owns the child. Replace its continuation
        // with marker-checked halt notices before archiving the cursor.
        self.phase = match self.phase {
            Phase::Active
            | Phase::Publishing(_)
            | Phase::PostingChild(_)
            | Phase::PostingParent(_)
            | Phase::Closing(_) => Phase::Closing(Continuation::Halt(reason.into())),
            _ => Phase::Stopped(reason.into()),
        };
    }

    // A crash between quarantine and rewriting the reason leaves the old
    // cursor in the quarantined row. It may only finish cleanup, never run again.
    pub(crate) fn recover_halt(&mut self) {
        match self.phase {
            Phase::Creating => self.phase = Phase::RecoveringHalt,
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
        if let Continuation::Conclude(report, progress) = continuation {
            self.phase = Phase::Concluding(report.clone(), progress.clone());
            return Ok(());
        }
        if let Continuation::Deliver(delivery) = continuation {
            self.phase = Phase::Deliver(delivery.clone());
            return Ok(());
        }
        if !self.advance_step() {
            return Err(BotError::InvalidPayload("round overflow".into()));
        }
        self.phase = Phase::Prepare;
        Ok(())
    }

    // Once the report closes, remember the action it authorized on the
    // goal. Re-verification may run with an entirely empty session directory.
    async fn record_wait(
        &self,
        work: u64,
        report: u64,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<()> {
        let mut note = format!(
            "Navigator paused after report #{report}. Waiting for the goal assignment and verified dependencies."
        );
        let (scope, created) = match &self.phase {
            Phase::Deliver(delivery) | Phase::PostingResearch(delivery) => {
                if let Some(created) = delivery.created {
                    note.push_str(&format!(
                        " Work issue #{} awaits assignment.",
                        created.number
                    ));
                }
                note.push_str(&format!("\n\nImplementation {}", delivery.instructions));
                (Some(delivery.scope), delivery.created)
            }
            _ => (None, None),
        };
        let final_report = if let Phase::Concluding(report, progress) = &self.phase {
            note.push_str(&format!("\n\n{progress}"));
            Some(report.clone())
        } else {
            None
        };
        let pending = WaitingStep {
            work,
            created,
            report,
            final_report,
            round: self.round,
            step: self.step,
            round_changed: self.round_changed,
            more_rounds: self.more_rounds,
            scope,
        };
        let marker = format!(
            "<!-- forge-bot:waiting {} -->",
            serde_json::to_string(&pending)?
        );
        if !api.has_issue_comment(&self.parent, login, &marker).await? {
            api.post_issue_comment(&self.parent, &format!("{note}\n\n{marker}"))
                .await?;
        }
        Ok(())
    }

    async fn reports_closed(
        &self,
        sequence: Uuid,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        // A verified delivery starts a fresh cursor at the next step.
        let steps = u64::from(NavigatorStep::COUNT);
        let total = u64::from(self.round) * steps;
        let count = self.issues.len() as u64;
        if !self.step.is_final()
            || count == 0
            || count > total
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

    async fn deliver(job: &mut Job, inner: &Inner, api: &dyn ForgeApi, login: &str) -> Result<()> {
        let store = &inner.sessions;
        let identities = &inner.identities;
        let nav = job.navigator.as_mut().unwrap();
        let mut recovering = true;
        if let Phase::Deliver(delivery) | Phase::CreatingWork(delivery) = &nav.phase {
            let mut delivery = delivery.clone();
            let sequence = delivery.created.map_or(nav.id, |created| created.sequence);
            let marker = step_marker(sequence, nav.round, nav.step.number(), "work");
            let number = if let Some(created) = delivery.created {
                created.number
            } else if matches!(nav.phase, Phase::CreatingWork(_)) {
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
            recovering = delivery.created.is_some();
            delivery.created = Some(CreatedWork { number, sequence });
            nav.work = Some(number);
            job.message = nav.issue(number);
            job.message.body = marker;
            nav.phase = Phase::PostingResearch(delivery);
            store.save_job(job)?;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingResearch(delivery) = &nav.phase {
            let created = delivery
                .created
                .ok_or_else(|| BotError::InvalidPayload("missing created work issue".into()))?;
            if Some(created.number) != job.message.number || nav.work != job.message.number {
                return Err(BotError::InvalidPayload(
                    "unexpected Navigator work issue".into(),
                ));
            }
            let handoff = Handoff {
                sequence: created.sequence,
                round: nav.round,
                work: created.number,
                request: hex::encode(Sha256::digest(&nav.parent.body)),
                step: nav.step,
                previous: nav.reassessing,
                round_changed: nav.round_changed,
                more_rounds: nav.more_rounds,
                scope: delivery.scope,
            };
            // Verify the original destination before assigning a recovered issue.
            if api
                .issue_closed(
                    &nav.parent,
                    &job.message,
                    login,
                    &handoff.marker(nav.step.number(), "work"),
                )
                .await?
            {
                return Err(BotError::ForgeApi(
                    "Navigator work closed before assignment".into(),
                ));
            }
            let recipient = identities
                .navigator_target(delivery.scope)
                .ok_or_else(|| BotError::InvalidPayload("missing Navigator recipient".into()))?;
            // A failed summary POST can leave both the dependency and the
            // assignment intact. Reconcile that handoff before deciding
            // whether we need to pause assignment or only dispatch.
            let assigned = recovering
                && nav.reassessing.is_some()
                && api
                    .issues_for(&nav.parent, crate::forge_api::Issues::Dependencies)
                    .await?
                    .iter()
                    .any(|issue| {
                        issue.number == created.number
                            && !issue.closed
                            && issue.assigned_to(&recipient.login)
                    });
            if assigned {
                if !api
                    .issue(&nav.parent)
                    .await?
                    .is_some_and(|goal| !goal.closed && goal.assigned_to(login))
                {
                    return Err(BotError::ForgeApi(
                        "Navigator goal assignment changed".into(),
                    ));
                }
            } else {
                if let Some(work) = nav.reassessing
                    && !inner.verified_goal(nav, api, login).await?
                {
                    let report = nav.issues.last().copied().ok_or_else(|| {
                        BotError::InvalidPayload("missing Navigator report".into())
                    })?;
                    nav.record_wait(work, report, api, login).await?;
                    return inner.release_verification(job);
                }
                api.assign_work(&nav.parent, &job.message, login, &recipient.login)
                    .await?;
            }
            let marker = handoff.marker(nav.step.number(), "parent");
            if !recovering || !api.has_issue_comment(&nav.parent, login, &marker).await? {
                let handoff = serde_json::to_string(&handoff)?;
                let marker = nav.progress_marker(marker, "resolved");
                let progress = format!(
                    "{} [work issue #{}]({}).\n\n<!-- forge-bot:delivery {handoff} -->\n{marker}",
                    delivery.progress, created.number, job.message.location
                );
                api.post_issue_comment(&nav.parent, &progress).await?;
            }
            nav.phase = Phase::PostingHandoff(handoff);
            store.save_job(job)?;
            recovering = assigned;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::PostingHandoff(handoff) = &nav.phase {
            if nav.work != Some(handoff.work) {
                return Err(BotError::ForgeApi("missing work issue".into()));
            }
            // A resumed dispatch runs on the goal queue. Keep its session
            // key there and address only the dispatch to the work issue.
            let work = nav.issue(handoff.work);
            let step = handoff.step.number();
            let recipient = identities
                .navigator_target(handoff.scope)
                .ok_or_else(|| BotError::InvalidPayload("missing Navigator recipient".into()))?;
            if recovering {
                // Recovery uses the original work markers even though the
                // verification queue gives the retry its own job ID.
                if api
                    .has_issue_comment(&work, login, &handoff.marker(step, "handoff"))
                    .await?
                    || api
                        .issue_closed(&nav.parent, &work, login, &handoff.marker(step, "work"))
                        .await?
                {
                    return store.archive_navigation(nav.id);
                }
                if !api
                    .issue(&work)
                    .await?
                    .is_some_and(|issue| issue.assigned_to(&recipient.login))
                {
                    return Err(BotError::ForgeApi("Navigator assignment changed".into()));
                }
            }
            if nav.reassessing.is_some() && !inner.verified_goal(nav, api, login).await? {
                // The new work is already linked. Leave a recoverable pause
                // on the goal instead of retrying a stale closure snapshot.
                let marker = handoff.marker(step, "paused");
                if !api.has_issue_comment(&nav.parent, login, &marker).await? {
                    let note = format!(
                        "Dispatch of work #{} paused until dependencies are verified again.\n\n{marker}",
                        handoff.work
                    );
                    api.post_issue_comment(&nav.parent, &note).await?;
                }
                return inner.release_verification(job);
            }
            let action = match recipient.role {
                UserRole::Orchestrator => {
                    "Coordinate implementation through completion and validation"
                }
                UserRole::Planner => "Plan the change and hand off implementation and validation",
                UserRole::Default => "Implement and validate the change",
                _ => unreachable!("invalid Navigator target"),
            };
            let offset = job
                .mention
                .ascension
                .map(|n| format!(" --ascension={n:+}"))
                .unwrap_or_default();
            let dispatch = format!(
                "{}{offset} {action} using this issue’s prioritized list and the [original goal]({}).\n\n{}",
                recipient.trigger(),
                nav.parent.location.as_str().replace('@', "%40"),
                handoff.marker(step, "handoff")
            );
            api.post_issue_comment(&work, &dispatch).await?;
            return store.archive_navigation(nav.id);
        }
        Ok(())
    }

    fn report_marker(&self, destination: &str) -> String {
        step_marker(self.id, self.round, self.step.number(), destination)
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
    pub(super) async fn stop_navigation(&self, job: &Job, reason: &str) -> Result<()> {
        let stopped = Self::retry_run_write(job, || {
            self.checkpoint_navigation_stop(job.clone(), reason, super::Receipt::Keep)
        })
        .await?;
        self.complete_navigation_stop(stopped, reason).await;
        Ok(())
    }

    pub(super) async fn warn_unsafe_cursor(&self, job: &Job, error: BotError) {
        tracing::error!(%error, job=%job.id, "could not quarantine Navigator cursor");
        self.reply(&job.message, &format!(
            "⚠ Could not save the Navigator halt for job {}. Reconcile the cursor and run history before restarting. Cleanup is still pending.", job.id
        ), job.user_id.as_deref()).await;
    }

    pub(super) async fn stop_navigation_with_outcome(
        &self,
        job: &Job,
        reason: &str,
        agent: &str,
        outcome: &AgentOutcome,
    ) {
        let halt = self.stop_navigation(job, reason).await;
        // If both cursor writes failed, the terminal run is the durable
        // evidence that startup must convert the cursor to cleanup only.
        self.persist_outcome(&job.session_key(), job, agent, outcome)
            .await;
        if let Err(error) = halt {
            self.warn_unsafe_cursor(job, error).await;
        }
    }

    pub(super) fn cancel_queued_navigation(
        self: &Arc<Self>,
        mut job: Job,
        receipt: super::Receipt,
    ) -> Result<()> {
        const REASON: &str = "cancelled by administrator";
        // A recovered creation may have reached the forge before its child
        // number was saved. Persist lookup-only cleanup before returning.
        let nav = job.navigator.as_mut().unwrap();
        if matches!(nav.phase, Phase::Creating) {
            nav.phase = Phase::RecoveringHalt;
        }
        let stopped = self.checkpoint_navigation_stop(job, REASON, receipt)?;
        let inner = self.clone();
        tokio::spawn(async move {
            if matches!(
                stopped.navigator.as_ref().unwrap().phase,
                Phase::RecoveringHalt
            ) {
                inner.drive_navigation(stopped).await;
            } else {
                inner.complete_navigation_stop(stopped, REASON).await;
            }
        });
        Ok(())
    }

    fn checkpoint_navigation_stop(
        &self,
        mut stopped: Job,
        reason: &str,
        receipt: super::Receipt,
    ) -> Result<Job> {
        stopped.after = None;
        let nav = stopped.navigator.as_mut().unwrap();
        let user = self.user_for(stopped.user_id.as_deref()).ok();
        if user
            .as_ref()
            .is_some_and(|user| user.role == UserRole::Navigator)
        {
            nav.halt(reason);
        } else {
            nav.phase = Phase::Stopped(reason.into());
        }
        self.sessions.stop_navigation(&stopped, receipt)?;
        Ok(stopped)
    }

    async fn complete_navigation_stop(&self, mut stopped: Job, reason: &str) {
        let id = stopped.navigator.as_ref().unwrap().id;
        if let Ok(user) = self.user_for(stopped.user_id.as_deref()) {
            let nav = stopped.navigator.as_mut().unwrap();
            if matches!(nav.phase, Phase::Closing(_)) {
                let api = self.api_for(stopped.user_id.as_deref());
                if let Err(error) = nav.close(&stopped.message, api.as_ref(), &user.login).await {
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
                    &nav.halt_notice(&stopped.message, reason),
                    stopped.user_id.as_deref(),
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
                Phase::Active => Report::parse(
                    text,
                    &self.identities.navigator_targets(),
                    nav.step.is_final(),
                )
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
                self.stop_navigation_with_outcome(job, &reason, agent, &failed)
                    .await;
                return;
            }
        };
        if let Err(error) = Self::retry_run_write(job, || {
            self.sessions.finish_with_cursor(
                &job.session_key(),
                job.id,
                agent,
                outcome,
                Some(&next),
            )
        })
        .await
        {
            tracing::error!(%error,"could not checkpoint Navigator result");
            self.stop_navigation_with_outcome(
                job,
                "Could not save result",
                agent,
                &AgentOutcome::failure("Could not save result", outcome.duration),
            )
            .await;
            return;
        }
        self.report_outcome(job, agent, outcome);
        self.drive_navigation(next).await;
    }

    pub(super) async fn drive_navigation(&self, mut job: Job) {
        // The request has started. Its wait does not apply to research reports.
        job.after = None;
        if let Err(error) = self.advance_navigation(&mut job).await {
            tracing::warn!(%error,job=%job.id,"Navigator halted");
            let nav = job.navigator.as_ref().unwrap();
            if matches!(nav.phase, Phase::Closing(_)) {
                self.report_close_error(&job, &error).await;
                return;
            }
            if matches!(
                nav.phase,
                Phase::Concluding(..)
                    | Phase::Recheck(_)
                    | Phase::Verified(_)
                    | Phase::Reassess(..)
                    | Phase::Deliver(_)
            ) || (matches!(nav.phase, Phase::Prepare) && nav.reassessing.is_some())
            {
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
                Phase::PostingHandoff(_) | Phase::CreatingWork(_) | Phase::PostingResearch(_)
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
            if let Err(error) = self.stop_navigation(&job, reason).await {
                self.warn_unsafe_cursor(&job, error).await;
            }
        }
    }

    async fn verified_goal(
        &self,
        nav: &Navigation,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<bool> {
        let mut dependencies = api
            .issues_for(&nav.parent, crate::forge_api::Issues::Dependencies)
            .await?;
        if nav.verified_dependencies.is_empty() {
            // Research alone can cover only the exact prerequisite recorded
            // in an old checkpoint, even after its link receipt expires.
            return Ok(dependencies.iter().map(|d| d.number).eq(nav.after)
                && self
                    .prerequisites_met(&nav.parent.repository, &dependencies)
                    .await?
                && api.issue(&nav.parent).await?.is_none_or(|issue| {
                    !issue.closed && (issue.assignees.is_empty() || issue.assigned_to(login))
                }));
        }
        // Only the linked work awaiting dispatch is exempt from the
        // closure snapshot, including while its predecessor is reverified.
        let awaiting_dispatch = match &nav.phase {
            Phase::PostingHandoff(handoff) => Some(handoff.work),
            _ => nav.paused_successor,
        };
        if let Some(work) = awaiting_dispatch {
            if !dependencies
                .iter()
                .any(|issue| issue.number == work && !issue.closed)
            {
                return Ok(false);
            }
            dependencies.retain(|issue| issue.number != work);
        } else if matches!(nav.phase, Phase::PostingResearch(_)) {
            dependencies.retain(|issue| Some(issue.number) != nav.work);
        }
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
        let comments = api.issue_comments(&nav.parent).await?;
        let published = comments.iter().any(|c| {
            c.author.eq_ignore_ascii_case(login) && c.body.lines().last() == Some(&marker)
        });
        // A later assignment already consumed this step. A new closure still
        // needs verification, but can only release that successor.
        let superseded = Handoff::superseded(work, &Handoff::all(&comments, login));
        if !published && !self.verified_goal(nav, api, login).await? {
            return self.release_verification(job);
        }
        let changed = matches!(result.result, ResultKind::Changed);
        let blocked = matches!(result.result, ResultKind::Blocked);
        let resume = !blocked
            && !superseded
            && (!nav.step.is_final() || changed || nav.round_changed || nav.more_rounds);
        let limited = resume && nav.step.is_final() && nav.next_round().is_none();
        if !published {
            let action = if blocked {
                "Acceptance is blocked. The goal remains open.".into()
            } else if superseded {
                format!(
                    "Earlier delivery verified. Continuing with the existing assignment.\n{}",
                    Handoff::closure_marker(closure, if changed { "changed" } else { "resolved" })
                )
            } else if limited {
                format!(
                    "The round limit ({}) prevents reassessment. The goal remains open.",
                    nav.round
                )
            } else if resume {
                let next = if nav.step.is_final() {
                    format!("round {}", nav.next_round().unwrap())
                } else {
                    format!("step {} of round {}", nav.step.number() + 1, nav.round)
                };
                let purpose = if changed { "reassess" } else { "advance" };
                format!(
                    "Starting {next} once all dependencies are verified.\n{}",
                    Handoff::closure_marker(closure, purpose)
                )
            } else {
                format!(
                    "Goal satisfied without changes this round.\n{}\n{}",
                    nav.decision_marker(None)?,
                    Handoff::closure_marker(closure, "resolved")
                )
            };
            let body = format!(
                "Work #{work} — {}\n\n**Evidence** {}\n\n{action}\n{marker}",
                result.findings, result.evidence
            );
            api.post_issue_comment(&nav.parent, &body).await?;
        }
        if resume && !limited {
            // Rebuild from the published evidence and the live graph, just
            // like a later closure event. The key pins this chain's closures
            // but lets a sibling finish with a different timestamp.
            if self.refresh_update(job).await?.is_some()
                && job.navigator.as_ref().unwrap().resuming()
            {
                return Ok(());
            }
            return self.release_verification(job);
        }
        if !superseded && !blocked && !limited && self.can_close_goal(nav, api, login).await? {
            api.close_dispatch(&nav.parent, None).await?;
        }
        self.sessions.archive_navigation(nav.id)
    }

    fn release_verification(&self, job: &Job) -> Result<()> {
        self.sessions
            .archive_job(job.navigator.as_ref().unwrap().id, job.auto_key.as_deref())
    }

    async fn recheck_decision(
        &self,
        job: &Job,
        decision: &FinalDecision,
        api: &dyn ForgeApi,
        login: &str,
    ) -> Result<()> {
        let nav = job.navigator.as_ref().unwrap();
        if !self.verified_goal(nav, api, login).await? {
            return self.release_verification(job);
        }
        self.sessions.save_job(job)?;
        let marker = nav.report_marker("parent");
        if !api.has_issue_comment(&nav.parent, login, &marker).await? {
            let body = if nav.round_changed {
                let marker = nav.progress_marker(marker, "started");
                format!(
                    "The round limit ({}) prevents reassessment. The goal remains open.\n\n{marker}",
                    nav.round
                )
            } else {
                let marker = nav.progress_marker(marker, "resolved");
                format!(
                    "Earlier deliveries verified. The final decision still applies.\n\n{}\n{marker}",
                    nav.decision_marker(decision.report.clone())?
                )
            };
            api.post_issue_comment(&nav.parent, &body).await?;
        }
        if !nav.round_changed && self.can_close_goal(nav, api, login).await? {
            api.close_dispatch(&nav.parent, None).await?;
        }
        self.sessions.archive_navigation(nav.id)
    }

    async fn advance_navigation(&self, job: &mut Job) -> Result<()> {
        let user = self.user_for(job.user_id.as_deref())?;
        let api = self.api_for(job.user_id.as_deref());
        if matches!(job.navigator.as_ref().unwrap().phase, Phase::Verified(_)) {
            self.apply_verification(job, api.as_ref(), &user.login)
                .await?;
            if !job.navigator.as_ref().unwrap().resuming() {
                return Ok(());
            }
        }
        if let Phase::Recheck(decision) = &job.navigator.as_ref().unwrap().phase {
            return self
                .recheck_decision(job, decision, api.as_ref(), &user.login)
                .await;
        }
        let nav = job.navigator.as_mut().unwrap();
        if let Phase::Reassess(_, delivery) = &mut nav.phase {
            nav.phase = delivery.take().map_or(Phase::Prepare, Phase::Deliver);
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
                "Navigator issue creation was interrupted".into(),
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
        if let Some(work) = nav.reassessing
            && matches!(
                nav.phase,
                Phase::Prepare | Phase::Deliver(_) | Phase::Concluding(..)
            )
            && !self.verified_goal(nav, api.as_ref(), &user.login).await?
        {
            if let Some(&report) = nav.issues.last() {
                nav.record_wait(work, report, api.as_ref(), &user.login)
                    .await?;
            }
            return self.release_verification(job);
        }
        if matches!(
            nav.phase,
            Phase::Deliver(_)
                | Phase::CreatingWork(_)
                | Phase::PostingResearch(_)
                | Phase::PostingHandoff(_)
        ) {
            return Navigation::deliver(job, self, api.as_ref(), &user.login).await;
        }
        if let Phase::Concluding(report, progress) = &nav.phase {
            self.sessions.save_job(job)?;
            if !nav
                .reports_closed(report.sequence, api.as_ref(), &user.login)
                .await?
            {
                return Err(BotError::ForgeApi(
                    "research report missing or issue still open".into(),
                ));
            }
            if !api
                .has_issue_comment(
                    &nav.parent,
                    &user.login,
                    &step_marker(report.sequence, nav.round, nav.step.number(), "parent"),
                )
                .await?
            {
                let reason = nav.stop_reason(Some(report.decision)).ok_or_else(|| {
                    BotError::InvalidPayload("Navigator still requires reassessment".into())
                })?;
                let body = nav.conclusion(report.clone(), progress, reason)?;
                api.post_issue_comment(&nav.parent, &body).await?;
            }
            // A research-only request can also arrive on an existing
            // coordination parent. Do not accept someone else's work.
            if !nav.parent.is_pull_request
                && !nav.round_changed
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
        self.admissions.lock().unwrap().admit(job);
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
                RequestOptions::default(),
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
    fn navigator_counts_only_matching_change_receipts_after_the_assessed_closure() {
        let assessed = (102, Some("first".into()));
        let later = (102, Some("later".into()));
        let sibling = (103, Some("later".into()));
        let verdict = |author: &str, closure, action, receipt| IssueComment {
            id: None,
            edited: false,
            author: author.into(),
            body: format!(
                "{}\n{}",
                Handoff::closure_marker(closure, action),
                Handoff::receipt(receipt)
            ),
        };
        let mut comments = vec![
            verdict("nav", &assessed, "reassess", &assessed),
            verdict("nav", &sibling, "changed", &sibling),
            verdict("other", &later, "changed", &later),
            verdict("nav", &assessed, "changed", &later),
            verdict("nav", &later, "resolved", &later),
        ];
        assert!(!Handoff::changed_since(&assessed, &comments, "nav"));
        for action in ["changed", "reassess"] {
            comments.push(verdict("nav", &later, action, &later));
            assert!(Handoff::changed_since(&assessed, &comments, "nav"));
            comments.pop();
        }
        assert!(Handoff::changed_since(&assessed, &comments[1..], "nav"));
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
                "findings": value, "evidence": value, "limitations": value, "next_action": value,
                "goal_status":"satisfied", "scope":"none"
            });
            let report =
                Report::parse(&data.to_string(), &NavigatorTargets::default(), false).unwrap();
            assert_eq!(report.body().matches(&value).count(), 4);
            data["decision"] = "enough".into();
            data["scope"] = "none".into();
            let final_report = Report::parse(&data.to_string(), &targets, true).unwrap();
            assert_eq!(final_report.body(), report.body());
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
            "findings":"ok", "evidence":"ok", "limitations":"ok", "next_action":"ok","scope":"none"
        });
        for field in ["findings", "evidence", "limitations", "next_action"] {
            for (value, reason) in [
                (serde_json::json!(" \n "), "must not be blank"),
                (serde_json::json!(42), "must be a string"),
            ] {
                data[field] = value;
                assert_eq!(
                    Report::parse(&data.to_string(), &NavigatorTargets::default(), false)
                        .unwrap_err(),
                    format!("{field} {reason}")
                );
            }
            data[field] = "ok".into();
        }
        data["goal_status"] = "@secret".into();
        assert_eq!(
            Report::parse(&data.to_string(), &NavigatorTargets::default(), false).unwrap_err(),
            "goal_status must be research_only, satisfied or unmet"
        );
        data["goal_status"] = "satisfied".into();
        data["decision"] = "@secret".into();
        assert_eq!(
            Report::parse(&data.to_string(), &NavigatorTargets::default(), true).unwrap_err(),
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
        let step = |text: &str| Report::parse(text, &targets, false);
        let final_step = |text: &str| Report::parse(text, &targets, true);
        let valid = r#"{"findings":"a","evidence":"b","limitations":"c","next_action":"d","goal_status":"unmet"}"#;
        assert_eq!(step(valid).unwrap_err(), "missing scope");
        assert!(final_step(valid).is_err());
        let old = valid.replace('}', r#","decision":"enough"}"#);
        assert!(final_step(&old).is_err());
        let scope_only = valid.replace('}', r#","scope":"lead"}"#);
        assert!(step(&scope_only).is_ok());
        assert!(final_step(&scope_only).is_err());
        assert!(final_step(&scope_only.replace('}', r#","decision":"maybe"}"#)).is_err());
        for scope in [
            "lead",
            "plan",
            "worker",
            "unknown",
            "@lead",
            "orchestrator",
            "planner",
            "default",
        ] {
            let input = old.replace('}', &format!(r#","scope":"{scope}"}}"#));
            let allowed = matches!(scope, "lead" | "plan" | "worker");
            assert_eq!(final_step(&input).is_ok(), allowed);
            assert!(step(&input).is_err());
            assert_eq!(step(&scope_only.replace("lead", scope)).is_ok(), allowed);
        }
        for invalid in [
            valid.replace("\"b\"", "\" \""),
            valid.replace("\"c\"", "\"  \""),
            valid.replace('}', ",\"decision\":\"enough\"}"),
            format!("prose {valid}"),
        ] {
            assert!(step(&invalid).is_err());
        }
    }

    #[test]
    fn navigator_requires_consistent_goal_status_and_scope_on_every_step() {
        let targets = NavigatorTargets {
            orchestrator: "lead".into(),
            ..Default::default()
        };
        for last in [false, true] {
            let mut data = serde_json::json!({
                "findings":"a", "evidence":"b", "limitations":"c", "next_action":"d", "scope":"none"
            });
            if last {
                data["decision"] = "enough".into();
            }
            let parse = |data: &serde_json::Value| Report::parse(&data.to_string(), &targets, last);
            assert_eq!(parse(&data).unwrap_err(), "missing goal_status");
            // A previously accepted publication checkpoint can still resume.
            let old: Report = serde_json::from_value(data.clone()).unwrap();
            assert!(old.body().starts_with("**Findings**"));
            for status in ["unmet", "satisfied", "research_only"] {
                data["goal_status"] = status.into();
                data["scope"] = "none".into();
                assert_eq!(parse(&data).is_ok(), status != "unmet");
                data["scope"] = "lead".into();
                assert_eq!(parse(&data).is_ok(), status == "unmet");
            }
        }
    }

    fn pending_job(user: &str, parent: &ForgeMessage, nav: Navigation) -> Job {
        Job {
            after: None,
            id: nav.id,
            navigator: Some(Box::new(nav)),
            navigator_follow_up: false,
            repeat: false,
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
    fn navigator_effort_confirmation_follows_parent_admission_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        let parent = message("o/r");
        let child = |number, level: &str| {
            let nav = Navigation::new(Uuid::new_v4(), parent.clone(), RequestOptions::default());
            let mut job = pending_job("agent", &parent, nav);
            job.mention.effort = Some(level.into());
            store
                .accept_job(&mut job, None, |_, _| {
                    Ok(Some(EffortConfirmation::Dispatch))
                })
                .unwrap();
            job.id = Uuid::new_v4();
            job.message = job
                .navigator
                .as_mut()
                .unwrap()
                .record_child(number)
                .unwrap();
            job
        };
        let older = child(2, "high");
        let cancelled = child(3, "low");
        let newer = child(4, "medium");
        store.reject_pending_effort(&cancelled).unwrap();
        for job in [newer, older] {
            store.begin_dispatch(&job, false).unwrap();
            store
                .record_dispatch(&job, &job.agent, "go", 0, false)
                .unwrap();
            let selection = store
                .conversation_selection(&parent, Some("agent"))
                .unwrap();
            assert_eq!(selection.effort.as_deref(), Some("medium"));
        }
    }

    async fn pending_child(user: &str, phase: Phase) -> (Job, Arc<RecordingForgeApi>) {
        let mut parent = message("o/r");
        parent.body = format!("@{user} --agent=custom goal");
        let id = Uuid::new_v4();
        let mut nav = Navigation::new(id, parent.clone(), RequestOptions::default());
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

    // Keep the scheduler in the host sample until the test releases it.
    fn held_navigator(
        dir: &std::path::Path,
        api: Arc<dyn ForgeApi>,
    ) -> (Arc<Dispatcher>, oneshot::Sender<()>) {
        let mut config = explicit_config(dir);
        config.policy.allow_all = true;
        config.users.get_mut("shylock-reviewer").unwrap().role = UserRole::Navigator;
        let (release, wait) = oneshot::channel();
        let wait = Mutex::new(Some(wait));
        let dispatcher = Dispatcher::with_sampler(
            Arc::new(config.clone()),
            Arc::new(crate::agent::fixtures::registry(&config)),
            Arc::new(SessionStore::open(dir).unwrap()),
            api,
            Policy::new(&config.policy),
            move || {
                if let Some(wait) = wait.lock().unwrap().take() {
                    let _ = wait.blocking_recv();
                }
                crate::load::Readings {
                    cpu_busy: Some(0.),
                    memory_available: Some(80.),
                    io_some_avg10: Some(0.),
                }
            },
        )
        .unwrap();
        (dispatcher, release)
    }

    #[tokio::test]
    async fn cancelling_pending_close_halts_child_without_continuing() {
        for continuation in [
            Continuation::Advance,
            Continuation::Deliver(Delivery {
                created: None,
                progress: String::new(),
                instructions: "implement".into(),
                scope: NavigationScope::Default,
            }),
            Continuation::Conclude(
                FinalReport {
                    sequence: Uuid::new_v4(),
                    decision: Decision::Enough,
                    assessed: vec![],
                },
                String::new(),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (job, api) = pending_child("shylock-reviewer", Phase::Closing(continuation)).await;
            SessionStore::open(dir.path())
                .unwrap()
                .save_job(&job)
                .unwrap();
            let (d, release) = held_navigator(dir.path(), api.clone());
            assert!(d.terminate_queued(&job.session_key()).await.unwrap());
            release.send(()).unwrap();
            wait_for_drain(&d.inner.sessions).await;
            assert!(d.inner.sessions.list().is_empty());
            assert_eq!(api.issues().len(), 1);
            assert!(api.closed_issues().is_empty());
            let notices = api.comments();
            assert_eq!(notices.len(), 2);
            assert_eq!(
                notices[0].0,
                job.navigator.as_ref().unwrap().parent.location
            );
            assert_eq!(notices[1].0, job.message.location);
            assert!(
                notices
                    .iter()
                    .all(|(_, body)| body.contains("cancelled by administrator"))
            );
        }
    }

    #[tokio::test]
    async fn cancelled_close_retries_only_missing_child_notice() {
        struct FailedNotice(Arc<RecordingForgeApi>);
        #[async_trait::async_trait]
        impl ForgeApi for FailedNotice {
            async fn post_comment(&self, url: &url::Url, body: &str) -> Result<()> {
                self.0.post_comment(url, body).await
            }

            async fn has_issue_comment(
                &self,
                message: &ForgeMessage,
                login: &str,
                marker: &str,
            ) -> Result<bool> {
                self.0.has_issue_comment(message, login, marker).await
            }

            async fn close_issue(
                &self,
                parent: &ForgeMessage,
                child: &ForgeMessage,
                login: &str,
                marker: &str,
                halt: Option<&str>,
            ) -> Result<()> {
                self.0.issue_closed(parent, child, login, marker).await?;
                assert!(halt.is_some());
                Err(BotError::ForgeApi("child notice failed".into()))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (job, api) =
            pending_child("shylock-reviewer", Phase::Closing(Continuation::Advance)).await;
        SessionStore::open(dir.path())
            .unwrap()
            .save_job(&job)
            .unwrap();
        let (d, release) = held_navigator(dir.path(), Arc::new(FailedNotice(api.clone())));
        assert!(d.terminate_queued(&job.session_key()).await.unwrap());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !api
                .comments()
                .iter()
                .any(|(_, body)| body.contains("checkpoint is retained"))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let pending = d.inner.sessions.pending_jobs().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            pending[0].navigator.as_ref().unwrap().phase,
            Phase::Closing(Continuation::Halt(_))
        ));
        drop(d);

        let (d, release) = held_navigator(dir.path(), api.clone());
        release.send(()).unwrap();
        wait_for_drain(&d.inner.sessions).await;
        let notices: Vec<_> = api
            .comments()
            .into_iter()
            .filter(|(_, body)| body.contains("halted"))
            .collect();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[1].0, job.message.location);
        assert!(api.closed_issues().is_empty());
        assert!(d.inner.sessions.list().is_empty());
    }

    #[tokio::test]
    async fn cancelled_recovered_creation_only_reconciles_the_child() {
        for copies in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let (mut job, api) = pending_child("shylock-reviewer", Phase::Creating).await;
            let nav = job.navigator.as_mut().unwrap();
            nav.issues.clear();
            job.message = nav.parent.clone();
            if copies == 2 {
                api.create_issue(&nav.parent, "child", &nav.marker())
                    .await
                    .unwrap();
            }
            SessionStore::open(dir.path())
                .unwrap()
                .save_job(&job)
                .unwrap();
            let (d, release) = held_navigator(dir.path(), api.clone());
            assert!(d.terminate_queued(&job.session_key()).await.unwrap());
            release.send(()).unwrap();
            if copies == 1 {
                wait_for_drain(&d.inner.sessions).await;
                let notices = api.comments();
                assert_eq!(notices.len(), 2);
                assert!(notices.iter().all(|(_, body)| body.contains("halted")));
                assert!(notices.iter().any(|(url, _)| url != &job.message.location));
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while api.comments().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(api.comments()[0].1.contains("Could not uniquely identify"));
                let jobs = d.inner.sessions.pending_jobs().unwrap();
                assert_eq!(jobs.len(), 1);
                assert!(matches!(
                    jobs[0].navigator.as_ref().unwrap().phase,
                    Phase::RecoveringHalt
                ));
            }
            assert_eq!(api.issues().len(), copies);
            assert!(api.closed_issues().is_empty());
            assert!(d.inner.sessions.list().is_empty());
        }
    }

    #[tokio::test]
    async fn queued_halt_cleanup_survives_cancellation_and_ignores_old_wait() {
        for lookup in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut job, api) = pending_child(
                "shylock-reviewer",
                Phase::Closing(Continuation::Halt("original".into())),
            )
            .await;
            if lookup {
                let nav = job.navigator.as_mut().unwrap();
                nav.issues.clear();
                nav.phase = Phase::RecoveringHalt;
                job.message = nav.parent.clone();
            }
            job.after = Some(42);
            SessionStore::open(dir.path())
                .unwrap()
                .save_job(&job)
                .unwrap();
            let (d, release) = held_navigator(dir.path(), api.clone());
            assert!(!d.terminate_queued(&job.session_key()).await.unwrap());
            assert_eq!(d.capacity().queued, 0);
            release.send(()).unwrap();
            wait_for_drain(&d.inner.sessions).await;
            assert_eq!(api.comments().len(), 2);
            assert!(
                api.comments()
                    .iter()
                    .all(|(_, body)| body.contains("halted"))
            );
            assert_eq!(api.issues().len(), 1);
        }
    }

    #[tokio::test]
    async fn cancelled_navigator_unblocks_linked_work_during_slow_halt_reply() {
        #[derive(Default)]
        struct SlowHalt {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        #[async_trait::async_trait]
        impl ForgeApi for SlowHalt {
            async fn post_comment(&self, _: &url::Url, body: &str) -> Result<()> {
                if body.contains("halted") {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let api = Arc::new(SlowHalt::default());
        let (d, release) = held_navigator(dir.path(), api.clone());
        let mut pr = message("o/r");
        pr.body = "@shylock-reviewer --agent=custom goal".into();
        pr.is_pull_request = true;
        pr.location.set_path("/o/r/pulls/1");
        let (mention, agent) = d.route(&pr).unwrap().unwrap();
        let old_key = SessionStore::key(&pr, Some("shylock-reviewer"));
        d.submit(pr.clone(), mention, &agent).await.unwrap();
        pr.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 2,
        });
        pr.comment_id = Some(123);
        pr.body = "@shylock-reviewer --follow-up --agent=custom discuss".into();
        let key = SessionStore::key(&pr, Some("shylock-reviewer"));
        let (mention, agent) = d.route(&pr).unwrap().unwrap();
        d.submit(pr, mention, &agent).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !d.inner.admissions.lock().unwrap().order.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(d.terminate_queued(&old_key).await.unwrap());
        tokio::time::timeout(Duration::from_secs(3), api.started.notified())
            .await
            .unwrap();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while d.session(&key).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("linked job should run before archival");
        api.release.notify_one();
        wait_for_drain(&d.inner.sessions).await;
    }

    #[tokio::test]
    async fn navigator_quarantined_active_cursor_recovers_only_the_halt() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        let user = "shylock-reviewer";
        config.users.get_mut(user).unwrap().role = UserRole::Navigator;
        let (job, api) = pending_child(user, Phase::Active).await;
        let id = job.navigator.as_ref().unwrap().id;

        // Crash between quarantine and saving the reason.
        let store = SessionStore::open(dir.path()).unwrap();
        store.save_job(&job).unwrap();
        store.quarantine_navigation(id).unwrap();
        drop(store);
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
            let mut nav = Navigation::new(id, parent.clone(), RequestOptions::default());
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
                    .select_conversation(&mut worker, |_, _| Ok(None))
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
