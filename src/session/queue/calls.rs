//! Durable agent calls. A call spans multiple turns. Each turn has a new
//! scheduler ID, while descendants address the original call explicitly.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Call {
    pub(crate) id: Uuid,
    pub(crate) caller: Option<String>,
    parent: Option<Uuid>,
    // Distinct from the immediate caller. Follow-ups and descendants can
    // revisit an issue after any number of intervening PRs or issues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue_owner: Option<Uuid>,
    // A fresh human request made *after* a standalone attempt stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_of: Option<Uuid>,
    pub(crate) returned: Option<String>,
    #[serde(default)]
    approval: Option<Merge>,
    #[serde(default)]
    findings_pr: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Merge {
    pr: u64,
    head: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Waiting,
    Findings,
    Approved,
    Blocked,
    Failed,
    Complete,
    WaitMerge,
}

impl Status {
    fn is_blocker(&self) -> bool {
        matches!(self, Self::Blocked | Self::Failed)
    }

    fn closes_call(&self) -> bool {
        matches!(self, Self::Complete | Self::Findings | Self::Approved)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    status: Status,
    summary: String,
    pr: Option<u64>,
    head: Option<String>,
}

pub(super) const INVALID_REPORT: &str =
    "Missing or invalid agent result. Verify the work before proceeding.";

impl Report {
    fn new(status: Status, summary: &str) -> Self {
        Self {
            status,
            summary: summary.into(),
            pr: None,
            head: None,
        }
    }

    fn parse(answer: &str) -> Option<Self> {
        serde_json::from_str::<Self>(answer)
            .ok()
            .filter(|r| !r.summary.trim().is_empty() && r.summary.len() <= 6000)
    }

    fn from_outcome(outcome: &AgentOutcome) -> Option<Self> {
        Self::parse(outcome.final_answer.as_deref().unwrap_or(&outcome.summary))
    }

    fn reviewed(&self) -> Option<Merge> {
        let head = self.head.as_ref()?;
        let pr = self.pr?;
        (pr > 0 && matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Merge {
                pr,
                head: head.clone(),
            })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Notice {
    turn: Uuid,
    body: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct Wait {
    turn: Uuid,
    deadline: chrono::DateTime<Utc>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    dispatch: Job,
    turns: HashSet<Uuid>,
    // The queued job files are the durable inbox. Rebuild this index from
    // them on recovery, omitting turns whose results already committed.
    #[serde(skip)]
    pending_returns: HashSet<Uuid>,
    result: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait: Option<Wait>,
    // Keep notices independent of the latest result. A resolution can arrive
    // while publication of the blocker is still awaiting confirmation.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    notices: VecDeque<Notice>,
    #[serde(skip)]
    publishing: bool,
    merges: Vec<Merge>,
    #[serde(default)]
    reviews: HashSet<u64>,
    #[serde(default)]
    mismatches: HashSet<u64>,
    #[serde(default)]
    reply_confirmed: bool,
    #[serde(default)]
    issue_closed: bool,
    // Written atomically with the result, cleared only after save_job.
    wake: Option<Job>,
}

impl Record {
    fn is_child_of(&self, id: Uuid) -> bool {
        self.dispatch
            .call
            .as_ref()
            .is_some_and(|c| c.parent == Some(id))
    }

    fn is_root(&self) -> bool {
        self.dispatch.navigator.is_none()
            && self
                .dispatch
                .call
                .as_ref()
                .is_some_and(|c| c.caller.is_none())
    }

    fn pending_finalization(&self) -> bool {
        (self.is_root() && !self.notices.is_empty()) || self.closed()
    }

    // One publisher per call, including retries. Claim under the calls lock
    // so recovery and a newly arrived resolution cannot race their POSTs.
    fn claim_finalization(&mut self) -> bool {
        if self.publishing || !self.pending_finalization() {
            return false;
        }
        self.publishing = true;
        true
    }

    fn closed(&self) -> bool {
        self.result.as_ref().is_some_and(|r| r.status.closes_call())
    }
}

pub(in crate::session) struct Calls {
    dir: PathBuf,
    records: HashMap<Uuid, Record>,
}

impl Calls {
    pub(in crate::session) fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut records = HashMap::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                let record: Record = serde_json::from_slice(&fs::read(path)?)?;
                let call =
                    record.dispatch.call.as_ref().ok_or_else(|| {
                        BotError::InvalidPayload("Missing persisted call ID".into())
                    })?;
                records.insert(call.id, record);
            }
        }
        Ok(Self { dir, records })
    }

    fn put(&mut self, record: Record) -> Result<()> {
        let id = record.dispatch.call.as_ref().unwrap().id;
        let path = self.dir.join(format!("{id}.json"));
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(&record)?)?;
        fs::rename(tmp, path)?;
        self.records.insert(id, record);
        Ok(())
    }

    fn archived(&self, id: Uuid) -> Result<bool> {
        Ok(self.dir.join(format!("{id}.done")).try_exists()?)
    }

    fn retired(&self, id: Uuid) -> Result<bool> {
        Ok(self.archived(id)? || self.dir.join(format!("{id}.superseded")).try_exists()?)
    }

    fn has_dependencies(&self, id: Uuid, record: &Record) -> bool {
        !record.pending_returns.is_empty()
            || record.wake.is_some()
            || !record.merges.is_empty()
            || self.records.values().any(|child| child.is_child_of(id))
    }

    fn can_retry(&self, id: Uuid, job: &Job) -> bool {
        let Some(record) = self.records.get(&id) else {
            return false;
        };
        let original = &record.dispatch;
        original.user_id == job.user_id
            && original.navigator.is_some() == job.navigator.is_some()
            && original.call.as_ref().unwrap().caller.is_none()
            && record
                .result
                .as_ref()
                .is_some_and(|r| r.status.is_blocker())
            && !record.publishing
            && record.notices.is_empty()
            && record.reviews.is_empty()
            && record.mismatches.is_empty()
            && !self.has_dependencies(id, record)
    }

    pub(super) fn register(&mut self, job: &Job) -> Result<()> {
        if let Some(call) = &job.call
            && !self.records.contains_key(&call.id)
            && !self.retired(call.id)?
        {
            let mut dispatch = job.clone();
            if !job.message.is_pull_request && call.issue_owner.is_none() {
                let mut owner = self.issue_owner(&job.message);
                // The retry job is durable now. Recheck for late children under
                // the calls lock. Keep the failed delivery for deduplication
                // without marking it complete or accepting more handoffs.
                if let Some(previous) = call.retry_of
                    && owner == Some(previous)
                    && self.can_retry(previous, job)
                {
                    let path = self.dir.join(format!("{previous}.json"));
                    fs::rename(&path, path.with_extension("superseded"))?;
                    self.records.remove(&previous);
                    owner = None;
                }
                dispatch.call.as_mut().unwrap().issue_owner = Some(owner.unwrap_or(call.id));
            }
            self.put(Record {
                dispatch,
                turns: HashSet::new(),
                pending_returns: HashSet::new(),
                notices: VecDeque::new(),
                publishing: false,
                result: None,
                wait: None,
                merges: vec![],
                reviews: HashSet::new(),
                mismatches: HashSet::new(),
                reply_confirmed: false,
                issue_closed: false,
                wake: None,
            })?;
        }
        Ok(())
    }

    fn unsupported_wait(&self, id: Uuid, record: &Record) -> bool {
        record
            .result
            .as_ref()
            .is_some_and(|r| r.status == Status::Waiting)
            && !self.has_dependencies(id, record)
    }

    fn track_return(&mut self, job: &Job) {
        if job.navigator.is_none()
            && let Some(call) = &job.call
            && call.returned.is_some()
            && let Some(parent) = self.records.get_mut(&call.id)
        {
            parent.pending_returns.insert(job.id);
        }
    }

    // Only the first active dispatch on the actual issue owns acceptance.
    // Use admission order for records written before we saved ownership.
    fn issue_owner(&self, message: &ForgeMessage) -> Option<Uuid> {
        if message.is_pull_request {
            return None;
        }
        self.records
            .values()
            .filter(|r| same_thread(&r.dispatch.message, message))
            // A follow-up may outlive its owner. It cannot inherit closure
            // or reserve the issue against a new assignment.
            .filter(|r| {
                let call = r.dispatch.call.as_ref().unwrap();
                call.issue_owner.is_none_or(|owner| owner == call.id)
            })
            .min_by_key(|r| (r.dispatch.created_at, r.dispatch.id))
            .map(|r| r.dispatch.call.as_ref().unwrap().id)
    }

    fn owner_for_call(&self, message: &ForgeMessage, call: Option<&Call>) -> Option<Uuid> {
        // Jobs and Navigator callbacks can predate registration.
        let call = call.map(|c| {
            self.records
                .get(&c.id)
                .and_then(|r| r.dispatch.call.as_deref())
                .unwrap_or(c)
        });
        call.and_then(|c| c.issue_owner)
            .or_else(|| self.issue_owner(message))
    }

    pub(super) fn owns_issue(&self, message: &ForgeMessage, call: Option<&Call>) -> bool {
        !message.is_pull_request
            && message.forge == crate::location::ForgeKind::Forgejo
            && self
                .owner_for_call(message, call)
                .is_none_or(|owner| call.is_some_and(|c| c.id == owner))
    }

    // A planner delegates delivery of its own issue, but still verifies the
    // result after merge. A nested planner cannot delegate another call's issue.
    pub(super) fn requires_non_closing_link(&self, job: &Job, requester: Option<UserRole>) -> bool {
        let Some(call) = job.call.as_deref() else {
            return false;
        };
        self.owner_for_call(&job.message, Some(call))
            .is_some_and(|owner| {
                let planner_handoff =
                    requester == Some(UserRole::Planner) && call.parent == Some(owner);
                owner != call.id && !planner_handoff
            })
    }

    fn needs_close(&self, record: &Record) -> bool {
        !record.issue_closed
            && record.dispatch.navigator.is_none()
            && record
                .result
                .as_ref()
                .is_some_and(|r| r.status == Status::Complete)
            && self.owns_issue(&record.dispatch.message, record.dispatch.call.as_deref())
    }

    fn publish(&mut self, store: &SessionStore, id: Uuid) -> Result<Option<Job>> {
        let mut record = self.records[&id].clone();
        if self.needs_close(&record) {
            return Ok(None);
        }
        let wake = record.wake.take();
        if let Some(job) = &wake {
            store.save_job(job)?;
            self.put(record.clone())?;
            self.track_return(job);
        }
        if record.closed() && !record.is_root() {
            self.archive(id)?;
        }
        Ok(wake)
    }

    fn archive(&mut self, id: Uuid) -> Result<()> {
        let path = self.dir.join(format!("{id}.json"));
        fs::rename(&path, path.with_extension("done"))?;
        self.records.remove(&id);
        Ok(())
    }
}

pub(super) enum ReturnRoute {
    Ignored,
    Queued(Uuid),
    Finalize(Uuid),
    Reconcile(Uuid),
}

impl Dispatcher {
    pub(super) fn attach_call(&self, job: &mut Job, delivery: &MentionDelivery) -> Result<bool> {
        let message = &job.message;
        if message.forge != crate::location::ForgeKind::Forgejo
            || job
                .navigator
                .as_ref()
                .is_some_and(|nav| nav.selection_parent().is_some())
            || (message.is_pull_request
                && self
                    .identities()
                    .users()
                    .iter()
                    .filter(|u| u.is_agent())
                    .count()
                    < 2)
        {
            return Ok(true);
        }
        let mut parent = None;

        let marker = message.body.split_once("<!-- forge-bot:parent:");
        if delivery.author_is_agent {
            let author = self.identities().by_login(&message.author).unwrap();
            let caller = Some(author.id.clone());
            let mut calls = self.inner.sessions.calls.lock().unwrap();
            if let Some((_, tail)) = marker {
                let Some(id) = tail
                    .split_once(" -->")
                    .map(|(id, _)| id)
                    .and_then(|id| Uuid::parse_str(id).ok())
                else {
                    return Ok(false);
                };
                if author.role == UserRole::Navigator {
                    let Some(original) = self.inner.sessions.navigation_job(id)? else {
                        return Ok(false);
                    };
                    if !Navigation::valid_dispatch(
                        &original,
                        message,
                        &self.inner.recipient_for(message).login,
                        &author.id,
                    ) {
                        return Ok(false);
                    }
                } else {
                    let Some(record) = calls.records.get(&id) else {
                        return Ok(false);
                    };
                    let origin = &record.dispatch;
                    if record.closed()
                        || origin.user_id != caller
                        || origin.message.repository != message.repository
                        || origin.message.forge != message.forge
                        || (author.role == UserRole::Planner
                            && !same_thread(&origin.message, message))
                    {
                        return Ok(false);
                    }
                }
                if tail.contains("<!-- forge-bot:parent:") {
                    return Ok(false);
                }
                // The callee must copy only its own marker on subsequent handoffs.
                job.mention.message = job
                    .mention
                    .message
                    .replace(&format!("<!-- forge-bot:parent:{id} -->"), "");
                parent = Some(id);
            }
            // One Navigator handoff per sequence, even if its POST was retried.
            let id = match (author.role, parent) {
                (UserRole::Navigator, Some(sequence)) => handoff_id(&author.id, sequence),
                _ => Navigation::sequence_id(&author.id, &format!("call:{}", delivery.key)),
            };
            if calls.records.contains_key(&id) || calls.archived(id)? {
                return Ok(false);
            }
            if parent.is_none() {
                // An untagged agent assignment has no known upstream frame.
                // Resume the author on the dispatch itself, never a recent session.
                let mut root = job.clone();
                root.id = Uuid::new_v4();
                root.user_id = caller.clone();
                root.navigator = None;
                root.message.author.clear();
                root.mention = Mention {
                    agent: None,
                    model: None,
                    effort: None,
                    ascension: None,
                    message: format!("Follow up on your dispatch at {}", message.location),
                };
                root.agent = self
                    .repository_agent(&message.repository, &author.id)
                    .or_else(|| author.agent.clone())
                    .unwrap_or_else(|| self.default_agent_name());
                root.model_agent = Some(root.agent.clone());
                root.configured_model_agent = Some(
                    author
                        .agent
                        .clone()
                        .unwrap_or_else(|| self.default_agent_name()),
                );
                root.call = Some(Box::new(Call::root(root.id)));
                calls.register(&root)?;
                parent = Some(root.id);
            }
            job.call = Some(Box::new(Call {
                caller,
                parent,
                ..Call::root(id)
            }));
        } else if marker.is_some() {
            return Ok(false);
        } else {
            let id = Navigation::sequence_id(
                job.user_id.as_deref().unwrap(),
                &format!("root:{}", delivery.key),
            );
            let calls = self.inner.sessions.calls.lock().unwrap();
            if calls.records.contains_key(&id) || calls.retired(id)? {
                return Ok(false);
            }
            // A human follow-up may sit in the queue until after its owner
            // finishes. Preserve ownership even if the owner archives first.
            let mut call = Call::root(id);
            if let Some(owner) = calls.issue_owner(message) {
                // A pending Navigator update also reports a blocker. Only
                // a halted research sequence can yield its goal to a retry.
                if calls.can_retry(owner, job)
                    && match &calls.records[&owner].dispatch.navigator {
                        Some(nav) => self
                            .inner
                            .sessions
                            .archived_navigation(nav.id)?
                            .and_then(|j| j.navigator)
                            .is_some_and(|n| n.halted()),
                        None => true,
                    }
                {
                    call.retry_of = Some(owner);
                } else {
                    call.issue_owner = Some(owner);
                }
            }
            job.call = Some(Box::new(call));
        }
        Ok(true)
    }

    pub(super) fn explicit_return(
        &self,
        message: &ForgeMessage,
        text: &str,
    ) -> Result<ReturnRoute> {
        let Some((id, answer)) = text.split_once(' ') else {
            return Ok(ReturnRoute::Ignored);
        };
        let Ok(id) = Uuid::parse_str(id) else {
            return Ok(ReturnRoute::Ignored);
        };
        let recipient = self.inner.recipient_for(message);
        let mut calls = self.inner.sessions.calls.lock().unwrap();
        // A terminal handoff can still need more evidence. Keep its archive
        // immutable and route a fresh report through Navigator's normal
        // callback admission, including its durable delivery key.
        let archived;
        let record = if let Some(record) = calls.records.get(&id) {
            record
        } else if recipient.role == UserRole::Navigator && calls.archived(id)? {
            archived =
                serde_json::from_slice::<Record>(&fs::read(calls.dir.join(format!("{id}.done")))?)?;
            &archived
        } else {
            return Ok(ReturnRoute::Ignored);
        };
        let job = record.dispatch.clone();
        if !same_thread(&job.message, message)
            || message.comment_id.is_none()
            || message.reply_target != crate::forge::ReplyTarget::Conversation
            || !self
                .inner
                .user_for(job.user_id.as_deref())?
                .login
                .eq_ignore_ascii_case(&message.author)
            || job.call.as_ref().unwrap().caller.as_deref() != Some(&recipient.id)
            || !record.merges.is_empty()
        {
            return Ok(ReturnRoute::Ignored);
        }
        let report = match Report::parse(answer) {
            Some(report) => report,
            None if record.closed() => return Ok(ReturnRoute::Ignored),
            None => Report::new(Status::Blocked, INVALID_REPORT),
        };
        if matches!(report.status, Status::Waiting | Status::WaitMerge) {
            return Ok(ReturnRoute::Ignored);
        }
        let delivery =
            Navigation::sequence_id(&recipient.id, &format!("return:{}", delivery_key(message)));
        if record.closed() {
            if let Some(sequence) = job.call.as_ref().and_then(|c| c.parent)
                && id == handoff_id(&recipient.id, sequence)
                && !record.turns.contains(&delivery)
            {
                return Ok(ReturnRoute::Reconcile(sequence));
            }
            return Ok(ReturnRoute::Ignored);
        }
        let wake = self
            .inner
            .record_result(&mut calls, &job, Some(report), delivery)?;
        if calls.records.get(&id).is_some_and(|r| calls.needs_close(r)) {
            return Ok(ReturnRoute::Finalize(id));
        }
        Ok(wake.map_or(ReturnRoute::Ignored, ReturnRoute::Queued))
    }

    pub(crate) async fn reconcile_merges(&self, scope: Option<(&str, u64)>) {
        self.inner.check_merges(scope).await;
    }
}

impl Job {
    // A new issue owner needs a durable call before scheduling and must
    // never be steered into another run. A follow-up with an existing
    // owner can still join the live turn without creating an unused root.
    pub(super) fn needs_call_reservation(&self) -> bool {
        self.call.as_ref().is_some_and(|call| {
            call.requires_own_turn()
                || (!self.message.is_pull_request && call.issue_owner.is_none())
        })
    }
}

impl Call {
    pub(crate) fn approved_head(&self) -> Option<(u64, &str)> {
        self.approval.as_ref().map(|m| (m.pr, m.head.as_str()))
    }

    pub(crate) fn has_review_findings(&self) -> bool {
        self.findings_pr.is_some()
    }

    /// Register retries at durable admission like agent returns. Steering a
    /// live run with a retry would discard the new owner's call frame.
    pub(super) fn requires_own_turn(&self) -> bool {
        self.caller.is_some() || self.returned.is_some() || self.retry_of.is_some()
    }

    fn root(id: Uuid) -> Self {
        Self {
            id,
            caller: None,
            parent: None,
            issue_owner: None,
            retry_of: None,
            returned: None,
            approval: None,
            findings_pr: None,
        }
    }
}

fn handoff_id(user: &str, sequence: Uuid) -> Uuid {
    Navigation::sequence_id(user, &format!("handoff:{sequence}"))
}

fn same_thread(a: &ForgeMessage, b: &ForgeMessage) -> bool {
    a.forge == b.forge
        && a.repository == b.repository
        && a.number == b.number
        && a.is_pull_request == b.is_pull_request
}

impl Inner {
    pub(super) fn tracked_handoff(&self, user: &str, sequence: Uuid) -> Result<bool> {
        let id = handoff_id(user, sequence);
        let calls = self.sessions.calls.lock().unwrap();
        Ok(calls.records.contains_key(&id) || calls.archived(id)?)
    }

    // A tracked handoff must have committed success. For a manual recovery
    // without a call record only the assigned reporter can supply the result.
    pub(super) fn handoff_complete(&self, job: &Job, sequence: Uuid) -> Result<bool> {
        let user = self.user_for(job.user_id.as_deref())?;
        let id = handoff_id(&user.id, sequence);
        let calls = self.sessions.calls.lock().unwrap();
        if calls.records.contains_key(&id) {
            return Ok(false);
        }
        if calls.archived(id)? {
            let record: Record =
                serde_json::from_slice(&fs::read(calls.dir.join(format!("{id}.done")))?)?;
            return Ok(record.result.is_some_and(|r| r.status == Status::Complete));
        }
        Ok(self
            .sessions
            .navigation_job(sequence)?
            .and_then(|j| j.navigator)
            .is_some_and(|nav| nav.assigned_reporter(&job.message.author)))
    }

    pub(super) fn return_navigation(&self, job: &Job, complete: bool, summary: &str) -> Result<()> {
        if job.call.is_some() {
            let mut calls = self.sessions.calls.lock().unwrap();
            calls.register(job)?;
            let status = if complete {
                Status::Complete
            } else {
                Status::Blocked
            };
            self.record_result(&mut calls, job, Some(Report::new(status, summary)), job.id)?;
        }
        Ok(())
    }

    pub(super) fn recover_calls(&self) -> Result<Vec<Uuid>> {
        let mut calls = self.sessions.calls.lock().unwrap();
        let pending: Vec<_> = calls
            .records
            .iter()
            .filter_map(|(id, r)| (r.wake.is_some() || r.closed()).then_some(*id))
            .collect();
        for id in pending {
            calls.publish(&self.sessions, id)?;
        }
        for job in self.sessions.pending_jobs()? {
            if job.needs_call_reservation() {
                calls.register(&job)?;
            }
            if let Some(call) = &job.call
                && job.navigator.is_none()
                && (calls.retired(call.id)?
                    || calls
                        .records
                        .get(&call.id)
                        .is_some_and(|r| r.turns.contains(&job.id)))
            {
                self.sessions.remove_job(job.id)?;
            } else {
                calls.track_return(&job);
            }
        }
        Ok(calls
            .records
            .iter_mut()
            .filter_map(|(id, r)| r.claim_finalization().then_some(*id))
            .collect())
    }

    pub(super) async fn finalize_call(self: &Arc<Self>, id: Uuid) {
        if let Err(error) = self.finalize(id, false).await {
            tracing::warn!(%id, %error, "call finalization pending");
            self.retry_finalization(id, Duration::from_secs(5));
        }
    }

    async fn finalize(&self, id: Uuid, mut recovering: bool) -> Result<()> {
        let (message, user, root, work) = {
            let mut calls = self.sessions.calls.lock().unwrap();
            let Some(record) = calls.records.get_mut(&id) else {
                return Ok(());
            };
            // Recovery claims pending calls before the scheduler starts new work.
            if !recovering && !record.claim_finalization() {
                return Ok(());
            }
            let dispatch = &record.dispatch;
            let call = dispatch.call.as_ref().unwrap();
            let work = match (&call.caller, call.parent) {
                (Some(caller), Some(sequence)) if handoff_id(caller, sequence) == id => {
                    let original = self
                        .sessions
                        .navigation_job(sequence)?
                        .and_then(|j| j.navigator)
                        .ok_or_else(|| BotError::ForgeApi("missing Navigator dispatch".into()))?;
                    Some((
                        self.user_for(Some(caller))?.login.clone(),
                        original.work_marker(sequence),
                    ))
                }
                _ => None,
            };
            (
                dispatch.message.clone(),
                self.user_for(dispatch.user_id.as_deref())?,
                record.is_root(),
                work,
            )
        };
        let api = self.api_for(Some(&user.id));
        if root {
            loop {
                let (marker, summary, final_reply) = {
                    let mut calls = self.sessions.calls.lock().unwrap();
                    let record = calls.records.get_mut(&id).unwrap();
                    if record.reply_confirmed {
                        break;
                    }
                    if let Some(notice) = record.notices.front() {
                        (
                            format!("<!-- forge-bot:call:{id}:notice:{} -->", notice.turn),
                            notice.body.replace('@', "＠"),
                            false,
                        )
                    } else if let Some(result) =
                        record.result.as_ref().filter(|r| r.status.closes_call())
                    {
                        (
                            format!("<!-- forge-bot:call:{id}:final -->"),
                            result.summary.replace('@', "＠"),
                            true,
                        )
                    } else {
                        record.publishing = false;
                        return Ok(());
                    }
                };
                // After any interruption, check the specific notice or final reply
                // under the original identity before retrying.
                if !recovering || !api.has_reply(&message, &user.login, &marker).await? {
                    let body = format!("{summary}\n\n{marker}");
                    if let Err(error) = api.reply(&message, &body).await
                        && !api.has_reply(&message, &user.login, &marker).await?
                    {
                        return Err(error);
                    }
                }
                let mut calls = self.sessions.calls.lock().unwrap();
                // Start from the latest record to preserve results received during I/O.
                let mut record = calls.records[&id].clone();
                if final_reply {
                    record.reply_confirmed = true;
                    calls.put(record)?;
                    break;
                }
                record.notices.pop_front();
                calls.put(record)?;
                recovering = false;
            }
        }
        let close = {
            let calls = self.sessions.calls.lock().unwrap();
            calls.needs_close(&calls.records[&id])
        };
        if close {
            api.close_dispatch(
                &message,
                work.as_ref()
                    .map(|(login, marker)| (login.as_str(), marker.as_str())),
            )
            .await?;
        }
        let mut calls = self.sessions.calls.lock().unwrap();
        if root {
            return calls.archive(id);
        }
        let mut record = calls.records[&id].clone();
        record.issue_closed = true;
        // A denied close may have held this result across later callbacks.
        // Order it by release, persisting the timestamp with the confirmed
        // close before publishing the same wake ID, including on recovery.
        if let Some(wake) = &mut record.wake {
            wake.created_at = Utc::now();
        }
        calls.put(record)?;
        if let Some(job) = calls.publish(&self.sessions, id)? {
            self.enqueue_wake(job);
        }
        Ok(())
    }

    pub(super) fn retry_finalization(self: &Arc<Self>, id: Uuid, mut delay: Duration) {
        let inner = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = inner.dispatcher.closed() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                match inner.finalize(id, true).await {
                    Ok(()) => break,
                    Err(error) => tracing::warn!(%id, %error, "call finalization pending"),
                }
                delay = (delay * 2).clamp(Duration::from_secs(5), Duration::from_secs(300));
            }
        });
    }

    pub(super) fn register_call(&self, job: &Job) -> Result<bool> {
        let mut calls = self.sessions.calls.lock().unwrap();
        calls.register(job)?;
        if job.navigator.is_none()
            && let Some(call) = &job.call
            && (calls.retired(call.id)? || calls.records.get(&call.id).is_some_and(Record::closed))
        {
            self.sessions.remove_job(job.id)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn enqueue_wake(&self, job: Job) {
        self.admissions
            .lock()
            .unwrap()
            .order
            .entry(job.session_key())
            .or_default()
            .push_back(job.id);
        self.waiting_jobs.fetch_add(1, Ordering::SeqCst);
        // A full channel must never hold the last worker.
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(job).await;
        });
    }

    fn wake_job(&self, calls: &Calls, job: &Job, report: &Report) -> Result<Option<Job>> {
        let call = job.call.as_ref().unwrap();
        let Some(parent) = call.parent else {
            return Ok(None);
        };
        let user = self.user_for(call.caller.as_deref())?;
        let id = Uuid::new_v4();
        let details = format!(
            "Return from {} for dispatch {} (call {}). {}",
            job.user_id.as_deref().unwrap_or_default(),
            job.message.location,
            call.id,
            serde_json::to_string(report)?
        );
        let mut wake = if let Some(origin) = calls.records.get(&parent)
            && origin.dispatch.navigator.is_none()
        {
            if origin.closed() || origin.dispatch.user_id != call.caller {
                return Ok(None);
            }
            let mut wake = origin.dispatch.clone();
            let frame = wake.call.as_mut().unwrap();
            frame.returned = Some(details);
            frame.findings_pr = if report.status == Status::Findings
                && job.message.is_pull_request
                && self.user_for(job.user_id.as_deref())?.role == UserRole::Reviewer
            {
                job.message.number
            } else {
                None
            };
            frame.approval = (report.status == Status::Approved)
                .then(|| report.reviewed())
                .flatten();
            wake
        } else {
            let Some(mut original) = self.sessions.navigation_job(parent)? else {
                return Ok(None);
            };
            let mut message = job.message.clone();
            message.author = self.user_for(job.user_id.as_deref())?.login.clone();
            let Some(nav) = Navigation::resume(original.clone(), &user.id, &message, true, id)
            else {
                return Ok(None);
            };
            original.navigator = Some(nav);
            original.message = message;
            original.mention.message = format!("resume {parent} {details}");
            original
        };
        self.refresh_wake(&mut wake, id)?;
        Ok(Some(wake))
    }

    fn refresh_wake(&self, wake: &mut Job, id: Uuid) -> Result<()> {
        wake.id = id;
        wake.created_at = Utc::now();
        wake.waiting = false;
        wake.status_comment = None;
        wake.mention.agent = None;
        wake.mention.effort = None;
        wake.mention.model = None;
        // A return is not a new user selection. Resolve the workflow's
        // current offset under the same lock as the caller's other choices.
        wake.mention.ascension = None;
        self.sessions.select_conversation(wake, |name| {
            self.agents.get(name).map(|agent| agent.supports_effort())
        })
    }

    pub(super) fn root_report_error(
        &self,
        job: &Job,
        outcome: &AgentOutcome,
    ) -> Option<&'static str> {
        if !outcome.success || job.call.as_ref()?.caller.is_some() {
            return None;
        }
        match Report::from_outcome(outcome) {
            Some(report) => self.report_error(job, &report),
            None => Some(INVALID_REPORT),
        }
    }

    fn report_error(&self, job: &Job, report: &Report) -> Option<&'static str> {
        if report.status == Status::Approved
            && (!job.message.is_pull_request
                || report.reviewed().is_none()
                || job.message.number != report.pr
                || !self
                    .user_for(job.user_id.as_deref())
                    .is_ok_and(|u| u.role == UserRole::Reviewer))
        {
            return Some("Missing or invalid reviewed PR and final head");
        }
        if report.status == Status::WaitMerge {
            let approval = job.call.as_ref().and_then(|c| c.approval.as_ref());
            if approval.is_none() || approval != report.reviewed().as_ref() {
                return Some("Merge wait does not match the approved PR and head");
            }
        }
        None
    }

    fn record_result(
        &self,
        calls: &mut Calls,
        job: &Job,
        report: Option<Report>,
        turn: Uuid,
    ) -> Result<Option<Uuid>> {
        let call = job.call.as_ref().unwrap();
        let Some(mut record) = calls.records.get(&call.id).cloned() else {
            return Ok(None);
        };
        // Deduplicate by turn ID. Consecutive blockers can request different actions.
        if record.closed() || !record.turns.insert(turn) {
            return Ok(None);
        }
        // Adapter failures already have a dedicated queue notice. Only a
        // structured result needs the root publication path below.
        let reported = report.is_some();
        let mut report = report.unwrap_or_else(|| {
            Report::new(
                Status::Failed,
                "Agent run failed or was cancelled. Check the run history.",
            )
        });
        record.pending_returns.remove(&turn);
        if !record.pending_returns.is_empty() && report.status.closes_call() {
            report = Report::new(Status::Waiting, "Awaiting queued child results");
        }
        if let Some(error) = self.report_error(job, &report) {
            report = Report::new(Status::Blocked, error);
        }
        // The durable inbox holds the approval until this turn commits.
        // Install the requirement even on an early complete or failed turn.
        if let Some(pr) = call.findings_pr {
            record.reviews.insert(pr);
        }
        if let Some(approved) = &call.approval {
            record.reviews.remove(&approved.pr);
            record.mismatches.remove(&approved.pr);
            record.merges.retain(|m| m.pr != approved.pr);
            record.merges.push(approved.clone());
        }
        // Reviews and explicit returns must drain the same work as completions.
        if report.status.closes_call() {
            for child in calls.records.values().filter(|r| r.is_child_of(call.id)) {
                if let Some(blocker) = &child.result
                    && blocker.status.is_blocker()
                {
                    // An early completion can leave a sibling blocked. Keep
                    // its outstanding state without repeating a notice when
                    // the caller has already reported being blocked.
                    if record
                        .result
                        .as_ref()
                        .is_some_and(|r| r.status.is_blocker())
                    {
                        record.result = Some(blocker.clone());
                        calls.put(record)?;
                        return Ok(None);
                    }
                    report = blocker.clone();
                    break;
                }
                report = Report::new(Status::Waiting, "Awaiting outstanding child calls");
            }
            if report.status.closes_call() && !record.reviews.is_empty() {
                report = Report::new(
                    Status::Blocked,
                    "Resolve findings and request review of the updated PR",
                );
            }
            if report.status.closes_call() && !record.mismatches.is_empty() {
                report = Report::new(
                    Status::Blocked,
                    "PR merged with a different head than the approved commit",
                );
            }
            if report.status.closes_call() && !record.merges.is_empty() {
                report = Report::new(Status::Waiting, "Awaiting confirmed merges");
            }
        }
        // Check after draining child replies so an early invalid review
        // cannot wake the implementer while the reviewer is still working.
        if report.status == Status::Complete
            && call.caller.is_some()
            && job.message.is_pull_request
            && self.user_for(job.user_id.as_deref())?.role == UserRole::Reviewer
        {
            report = Report::new(
                Status::Blocked,
                "Delegated PR review requires findings or approval with the PR number and full reviewed head. Return the review outcome on the original call.",
            );
        }
        self.save_result(calls, record, turn, report, reported)
    }

    fn save_result(
        &self,
        calls: &mut Calls,
        mut record: Record,
        turn: Uuid,
        report: Report,
        reported: bool,
    ) -> Result<Option<Uuid>> {
        let id = record.dispatch.call.as_ref().unwrap().id;
        if reported && record.is_root() && report.status.is_blocker() {
            let label = if report.status == Status::Blocked {
                "Blocked"
            } else {
                "Failed"
            };
            record.notices.push_back(Notice {
                turn,
                body: format!("**{label}**\n\n{}", report.summary),
            });
        }
        if !matches!(report.status, Status::Waiting | Status::WaitMerge) {
            record.wake = self.wake_job(calls, &record.dispatch, &report)?;
        }
        record.result = Some(report);
        record.wait = calls
            .unsupported_wait(id, &record)
            .then(|| self.new_wait(turn));
        calls.put(record)?;
        if let Some(wake) = calls.publish(&self.sessions, id)? {
            let id = wake.id;
            self.enqueue_wake(wake);
            return Ok(Some(id));
        }
        Ok(None)
    }

    fn new_wait(&self, turn: Uuid) -> Wait {
        let poller = &self.config.poller;
        let interval = if poller.enabled {
            poller.interval_secs
        } else {
            0
        };
        // Leave time for delayed webhooks and for the poll itself to run.
        let grace = Duration::from_secs(interval.saturating_add(30));
        let deadline = chrono::Duration::from_std(grace)
            .ok()
            .and_then(|d| Utc::now().checked_add_signed(d))
            .unwrap_or(chrono::DateTime::<Utc>::MAX_UTC);
        Wait { turn, deadline }
    }

    // Run only after recovery has replayed wakes, rebuilt the inboxes and
    // admitted saved jobs. Otherwise an overdue wake could be admitted twice.
    pub(super) fn restore_waits(self: &Arc<Self>) -> Result<()> {
        let mut calls = self.sessions.calls.lock().unwrap();
        let stranded: Vec<_> = calls
            .records
            .iter()
            .filter_map(|(&id, r)| calls.unsupported_wait(id, r).then_some(id))
            .collect();
        for id in stranded {
            let record = &calls.records[&id];
            let wait = match record.wait {
                Some(wait) => wait,
                None => {
                    // Legacy turns are unordered. If the last one is unknown,
                    // persist a fresh identity so we never reuse a notice marker.
                    let mut record = record.clone();
                    let turn = if record.turns.len() == 1 {
                        *record.turns.iter().next().unwrap()
                    } else {
                        Uuid::new_v4()
                    };
                    let wait = self.new_wait(turn);
                    record.wait = Some(wait);
                    calls.put(record)?;
                    wait
                }
            };
            self.schedule_wait(id, wait);
        }
        Ok(())
    }

    fn schedule_wait(self: &Arc<Self>, id: Uuid, wait: Wait) {
        let delay = (wait.deadline - Utc::now()).to_std().unwrap_or_default();
        let timer = tokio::time::sleep(delay);
        let inner = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = inner.dispatcher.closed() => return,
                _ = timer => {}
            }
            match inner.expire_wait(id, wait) {
                Ok(true) => inner.finalize_call(id).await,
                Ok(false) => {}
                Err(error) => tracing::error!(%id, %error, "wait reconciliation pending recovery"),
            }
        });
    }

    fn expire_wait(&self, id: Uuid, wait: Wait) -> Result<bool> {
        let mut calls = self.sessions.calls.lock().unwrap();
        let Some(record) = calls.records.get(&id) else {
            return Ok(false);
        };
        if record.wait != Some(wait) || !calls.unsupported_wait(id, record) {
            return Ok(false);
        }
        let summary = format!(
            "Dispatch {} (call {id}) reported waiting but no child was registered. Return the actual review or task result, or describe the concrete obstacle.",
            record.dispatch.message.location
        );
        let report = Report::new(Status::Blocked, &summary);
        let root = record.is_root();
        let record = record.clone();
        self.save_result(&mut calls, record, wait.turn, report, true)?;
        Ok(root)
    }

    pub(super) fn checkpoint_call(
        self: &Arc<Self>,
        job: &Job,
        outcome: &AgentOutcome,
    ) -> Result<()> {
        let Some(call) = &job.call else { return Ok(()) };
        let report = (outcome.success && outcome.follow_up_failure.is_none()).then(|| {
            Report::from_outcome(outcome)
                .unwrap_or_else(|| Report::new(Status::Blocked, INVALID_REPORT))
        });
        let mut calls = self.sessions.calls.lock().unwrap();
        calls.register(job)?;
        self.record_result(&mut calls, job, report, job.id)?;
        if let Some(record) = calls.records.get(&call.id) {
            if let Some(wait) = record.wait
                && wait.turn == job.id
            {
                self.schedule_wait(call.id, wait);
            }
            if !record.merges.is_empty() {
                self.merge_check.notify_one();
            }
        }
        Ok(())
    }

    pub(super) async fn check_merges(&self, scope: Option<(&str, u64)>) {
        let waits: Vec<_> = self
            .sessions
            .calls
            .lock()
            .unwrap()
            .records
            .iter()
            .flat_map(|(id, r)| {
                r.merges
                    .iter()
                    .filter(move |wait| {
                        !r.mismatches.contains(&wait.pr)
                            && scope.is_none_or(|(repo, number)| {
                                r.dispatch.message.repository == repo && wait.pr == number
                            })
                    })
                    .map(move |wait| (*id, r.dispatch.clone(), wait.clone()))
            })
            .collect();
        for (id, mut job, wait) in waits {
            let result = self
                .api_for(job.user_id.as_deref())
                .merged_head(&job.message.repository, wait.pr)
                .await;
            let head = match result {
                Ok(Some(head)) => head,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error,pr=wait.pr,"merge verification pending");
                    continue;
                }
            };
            let mut calls = self.sessions.calls.lock().unwrap();
            let Some(mut record) = calls.records.get(&id).cloned() else {
                continue;
            };
            if !record.merges.contains(&wait) || record.mismatches.contains(&wait.pr) {
                continue;
            }
            let frame = job.call.as_mut().unwrap();
            frame.returned = Some(if head == wait.head {
                record.merges.retain(|m| m != &wait);
                format!(
                    "Confirmed merge of PR #{} at reviewed head {head}. Finish validation and return upstream.",
                    wait.pr
                )
            } else {
                record.mismatches.insert(wait.pr);
                format!(
                    "Blocked. PR #{} merged with a different head. Verify before proceeding.",
                    wait.pr
                )
            });
            if let Err(error) = self.refresh_wake(&mut job, Uuid::new_v4()) {
                tracing::error!(%error,"cannot resolve merge continuation");
                continue;
            }
            record.wake = Some(job);
            match calls
                .put(record)
                .and_then(|_| calls.publish(&self.sessions, id))
            {
                Ok(Some(job)) => self.enqueue_wake(job),
                Err(error) => tracing::error!(%error,"could not resume merge wait"),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{dispatcher_for, explicit_config, message, wait_for_drain};
    use super::*;

    fn assignment(user: &str) -> Job {
        let id = Uuid::new_v4();
        Job {
            id,
            call: Some(Box::new(Call::root(id))),
            navigator: None,
            auto_key: None,
            message: message("o/r"),
            mention: Mention {
                agent: None,
                model: None,
                effort: None,
                ascension: None,
                message: "original request".into(),
            },
            agent: "custom".into(),
            model_agent: None,
            configured_model_agent: None,
            user_id: Some(user.into()),
            recovered_effort: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        }
    }

    fn waiting() -> AgentOutcome {
        AgentOutcome::success(
            r#"{"status":"waiting","summary":"delegated"}"#,
            Duration::ZERO,
        )
    }

    #[test]
    fn only_the_owning_planner_can_delegate_a_closing_reference() {
        let dir = tempfile::tempdir().unwrap();
        let mut calls = Calls::open(dir.path().to_path_buf()).unwrap();
        let owner = assignment("planner");
        let mut worker = assignment("worker");
        worker.call.as_mut().unwrap().parent = Some(owner.id);
        let mut nested = assignment("worker");
        nested.call.as_mut().unwrap().parent = Some(worker.id);
        for job in [&owner, &worker, &nested] {
            calls.register(job).unwrap();
        }
        assert!(!calls.requires_non_closing_link(&worker, Some(UserRole::Planner)));
        assert!(calls.requires_non_closing_link(&worker, Some(UserRole::Reviewer)));
        assert!(calls.requires_non_closing_link(&nested, Some(UserRole::Planner)));
        assert!(!calls.owns_issue(&worker.message, worker.call.as_deref()));
    }

    #[test]
    fn retry_rechecks_outstanding_work_before_replacing_a_blocked_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut calls = Calls::open(dir.path().to_path_buf()).unwrap();
        let owner = assignment("worker");
        let mut retry = assignment("worker");
        calls.register(&owner).unwrap();
        let mut record = calls.records[&owner.id].clone();
        record.result = Some(Report::new(Status::Blocked, "missing access"));
        calls.put(record.clone()).unwrap();
        assert!(calls.can_retry(owner.id, &retry));
        assert!(!calls.can_retry(owner.id, &assignment("other")));
        retry.call.as_mut().unwrap().retry_of = Some(owner.id);

        // Each of these can arrive between the mention and durable admission.
        let mut pending = record.clone();
        pending.notices.push_back(Notice {
            turn: owner.id,
            body: "blocked".into(),
        });
        calls.put(pending).unwrap();
        assert!(!calls.can_retry(owner.id, &retry));
        let mut review = record.clone();
        review.reviews.insert(7);
        calls.put(review).unwrap();
        assert!(!calls.can_retry(owner.id, &retry));
        let mut merge = record.clone();
        merge.merges.push(Merge {
            pr: 7,
            head: "a".repeat(40),
        });
        calls.put(merge).unwrap();
        assert!(!calls.can_retry(owner.id, &retry));
        calls.put(record).unwrap();
        let mut child = assignment("other");
        child.call.as_mut().unwrap().parent = Some(owner.id);
        calls.register(&child).unwrap();
        calls.register(&retry).unwrap();
        assert!(calls.owns_issue(&owner.message, owner.call.as_deref()));
        assert!(!calls.owns_issue(&retry.message, retry.call.as_deref()));
    }

    #[test]
    fn durable_retry_recovers_an_interrupted_ownership_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let owner = assignment("worker");
        let mut retry = assignment("worker");
        retry.call.as_mut().unwrap().retry_of = Some(owner.id);
        {
            let store = SessionStore::open(dir.path()).unwrap();
            let mut calls = store.calls.lock().unwrap();
            calls.register(&owner).unwrap();
            let mut record = calls.records[&owner.id].clone();
            record.result = Some(Report::new(Status::Failed, "missing access"));
            calls.put(record).unwrap();
            store.save_job(&retry).unwrap();
            // Stop after retiring the failed attempt but before putting the retry.
            fs::create_dir(calls.dir.join(format!("{}.tmp", retry.id))).unwrap();
            assert!(calls.register(&retry).is_err());
            assert!(calls.retired(owner.id).unwrap());
            fs::remove_dir(calls.dir.join(format!("{}.tmp", retry.id))).unwrap();
        }
        let store = SessionStore::open(dir.path()).unwrap();
        let saved = store.pending_jobs().unwrap().pop().unwrap();
        assert!(saved.call.as_ref().unwrap().requires_own_turn());
        let mut calls = store.calls.lock().unwrap();
        calls.register(&saved).unwrap();
        assert!(calls.retired(owner.id).unwrap());
        assert_eq!(calls.issue_owner(&saved.message), Some(retry.id));
    }

    #[tokio::test]
    async fn recovery_reserves_the_first_saved_request_before_scheduling() {
        let dir = tempfile::tempdir().unwrap();
        let owner = assignment("shylock-bot");
        let mut later = assignment("shylock-reviewer");
        later.created_at = owner.created_at + chrono::Duration::seconds(1);
        // Simulate interruption after saving the jobs but before registration.
        let store = SessionStore::open(dir.path()).unwrap();
        store.save_job(&later).unwrap();
        store.save_job(&owner).unwrap();
        drop(store);

        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let calls = d.inner.sessions.calls.lock().unwrap();
        assert_eq!(calls.issue_owner(&owner.message), Some(owner.id));
        assert!(!calls.owns_issue(&later.message, later.call.as_deref()));
    }

    #[test]
    fn follow_up_cannot_inherit_or_reserve_the_issue_after_owner_archives() {
        let dir = tempfile::tempdir().unwrap();
        let mut calls = Calls::open(dir.path().to_path_buf()).unwrap();
        let owner = assignment("worker");
        let follow_up = assignment("worker");
        calls.register(&owner).unwrap();
        calls.register(&follow_up).unwrap();
        assert!(calls.owns_issue(&owner.message, owner.call.as_deref()));
        calls.archive(owner.id).unwrap();
        drop(calls);

        let mut calls = Calls::open(dir.path().to_path_buf()).unwrap();
        assert!(!calls.owns_issue(&follow_up.message, follow_up.call.as_deref()));
        let next = assignment("worker");
        calls.register(&next).unwrap();
        assert!(calls.owns_issue(&next.message, next.call.as_deref()));
        assert!(!calls.owns_issue(&follow_up.message, follow_up.call.as_deref()));
    }

    #[tokio::test]
    async fn polling_only_includes_the_interval_when_recovering_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.agents.overrides.clear();
        config.users.get_mut("shylock-bot").unwrap().agent = None;
        config.poller.interval_secs = 90;
        assert!(!config.poller.enabled);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.forges.forgejo.as_mut().unwrap().base_url =
            format!("http://{}", listener.local_addr().unwrap());
        let job = assignment("shylock-bot");
        {
            let store = SessionStore::open(dir.path()).unwrap();
            let mut calls = store.calls.lock().unwrap();
            calls.register(&job).unwrap();
            let mut record = calls.records[&job.id].clone();
            record.turns.insert(job.id);
            record.result = Report::from_outcome(&waiting());
            calls.put(record).unwrap();
        }

        // Recovery runs before the first request in the polling-only command.
        let before = Utc::now();
        tokio::select! {
            result = crate::poll(config) => panic!("poll exited early: {result:?}"),
            request = tokio::time::timeout(Duration::from_secs(5), listener.accept()) => {
                request.unwrap().unwrap();
            }
        }
        let store = SessionStore::open(dir.path()).unwrap();
        let calls = store.calls.lock().unwrap();
        let wait = calls.records[&job.id].wait.unwrap();
        assert!(wait.deadline >= before + chrono::Duration::seconds(120));
        assert!(wait.deadline <= Utc::now() + chrono::Duration::seconds(120));
    }

    #[tokio::test(start_paused = true)]
    async fn restart_preserves_deadlines_and_gives_legacy_waits_one_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        config.poller.enabled = true;
        config.poller.interval_secs = 90;
        let future = assignment("shylock-bot");
        let overdue = assignment("shylock-bot");
        let legacy = assignment("shylock-bot");
        let now = Utc::now();
        {
            let store = SessionStore::open(dir.path()).unwrap();
            let mut calls = store.calls.lock().unwrap();
            for (job, seconds) in [(&future, Some(10)), (&overdue, Some(-10)), (&legacy, None)] {
                calls.register(job).unwrap();
                let mut record = calls.records[&job.id].clone();
                record.turns.insert(job.id);
                if seconds.is_none() {
                    record.turns.insert(Uuid::new_v4());
                }
                record.result = Report::from_outcome(&waiting());
                record.wait = seconds.map(|s| Wait {
                    turn: job.id,
                    deadline: now + chrono::Duration::seconds(s),
                });
                calls.put(record).unwrap();
            }
        }
        let api = Arc::new(crate::forge_api::RecordingForgeApi::new());
        let config = Arc::new(config);
        let start = || {
            Dispatcher::new(
                config.clone(),
                Arc::new(crate::agent::fixtures::registry(&config)),
                Arc::new(SessionStore::open(dir.path()).unwrap()),
                api.clone(),
                Policy::new(&config.policy),
            )
            .unwrap()
        };
        let first = start();
        let persisted = || {
            let store = SessionStore::open(dir.path()).unwrap();
            store.calls.lock().unwrap().records[&legacy.id]
                .wait
                .unwrap()
        };
        let grace = persisted();
        assert!(grace.deadline >= now + chrono::Duration::seconds(120));
        assert_ne!(grace.turn, legacy.id);
        drop(first);
        let d = start();
        d.inner.restore_waits().unwrap();
        assert_eq!(persisted(), grace);
        for (elapsed, job, turn, count) in [
            (1, &overdue, overdue.id, 1),
            (10, &future, future.id, 2),
            (110, &legacy, grace.turn, 3),
        ] {
            tokio::time::sleep(Duration::from_secs(elapsed)).await;
            let posts = api.comments();
            assert_eq!(posts.len(), count);
            let body = &posts[count - 1].1;
            assert!(body.contains("no child was registered"));
            assert!(body.contains(&format!(":notice:{turn} -->")));
            let calls = d.inner.sessions.calls.lock().unwrap();
            let record = &calls.records[&job.id];
            assert_eq!(record.result.as_ref().unwrap().status, Status::Blocked);
            assert!(record.wait.is_none());
            assert!(record.notices.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wait_expiry_rechecks_inbox_merge_and_latest_turn() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let queued = assignment("shylock-bot");
        let merging = assignment("shylock-bot");
        let unpublished = assignment("shylock-bot");
        let newer = assignment("shylock-bot");
        for job in [&queued, &merging, &unpublished, &newer] {
            d.inner.checkpoint_call(job, &waiting()).unwrap();
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
        let mut reply = queued.clone();
        reply.id = Uuid::new_v4();
        reply.call.as_mut().unwrap().returned = Some("verified".into());
        {
            let mut calls = d.inner.sessions.calls.lock().unwrap();
            calls.track_return(&reply);
            calls
                .records
                .get_mut(&merging.id)
                .unwrap()
                .merges
                .push(Merge {
                    pr: 7,
                    head: "a".repeat(40),
                });
            calls.records.get_mut(&unpublished.id).unwrap().wake = Some(reply.clone());
        }
        let mut next = newer.clone();
        next.id = Uuid::new_v4();
        d.inner.checkpoint_call(&next, &waiting()).unwrap();
        tokio::time::sleep(Duration::from_secs(15)).await;
        {
            let calls = d.inner.sessions.calls.lock().unwrap();
            for record in calls.records.values() {
                assert_eq!(record.result.as_ref().unwrap().status, Status::Waiting);
            }
            assert_eq!(calls.records[&newer.id].wait.unwrap().turn, next.id);
        }
        // Consuming the last queued reply must allow a fresh deadline.
        d.inner.checkpoint_call(&reply, &waiting()).unwrap();
        tokio::time::sleep(Duration::from_secs(31)).await;
        let calls = d.inner.sessions.calls.lock().unwrap();
        for id in [queued.id, newer.id] {
            assert_eq!(
                calls.records[&id].result.as_ref().unwrap().status,
                Status::Blocked
            );
        }
    }

    #[tokio::test]
    async fn restart_materializes_one_wake_on_either_side_of_job_write() {
        for written in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let config = explicit_config(dir.path());
            let parent = assignment("shylock-bot");
            let mut child = assignment("shylock-reviewer");
            let frame = child.call.as_mut().unwrap();
            frame.parent = Some(parent.id);
            frame.caller = parent.user_id.clone();
            let wake_id = {
                let d = dispatcher_for(config.clone(), dir.path());
                let store = &d.inner.sessions;
                let mut calls = store.calls.lock().unwrap();
                calls.register(&parent).unwrap();
                store.save_job(&child).unwrap();
                let report = Report::new(Status::Findings, "fix this");
                let wake = d.inner.wake_job(&calls, &child, &report).unwrap().unwrap();
                calls
                    .put(Record {
                        dispatch: child.clone(),
                        turns: HashSet::from([child.id]),
                        pending_returns: HashSet::new(),
                        notices: VecDeque::new(),
                        publishing: false,
                        result: Some(report),
                        wait: None,
                        merges: vec![],
                        reviews: HashSet::new(),
                        mismatches: HashSet::new(),
                        reply_confirmed: false,
                        issue_closed: false,
                        wake: Some(wake.clone()),
                    })
                    .unwrap();
                if written {
                    store.save_job(&wake).unwrap();
                }
                wake.id
            };
            for _ in 0..2 {
                let d = dispatcher_for(config.clone(), dir.path());
                wait_for_drain(&d.inner.sessions).await;
                let runs = d.session(&parent.session_key()).unwrap().runs;
                assert_eq!(runs.len(), 1);
                assert_eq!(runs[0].job_id, wake_id);
                assert!(runs[0].summary.as_deref().unwrap().contains("fix this"));
                assert!(d.session(&child.session_key()).is_none());
            }
        }
    }

    #[tokio::test]
    async fn empty_final_item_and_unverified_merge_cannot_complete_a_call() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        for answer in [
            "",
            r#"{"status":"approved","summary":"passed"}"#,
            r#"{"status":"wait_merge","summary":"pending","pr":7,"head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        ] {
            let job = assignment("shylock-bot");
            let mut outcome = AgentOutcome::success(
                r#"{"status":"complete","summary":"progress"}"#,
                Duration::ZERO,
            );
            outcome.final_answer = Some(answer.into());
            assert!(d.inner.root_report_error(&job, &outcome).is_some());
            d.inner.checkpoint_call(&job, &outcome).unwrap();
            let calls = d.inner.sessions.calls.lock().unwrap();
            let record = &calls.records[&job.id];
            assert_eq!(record.result.as_ref().unwrap().status, Status::Blocked);
            assert!(record.merges.is_empty());
        }
    }

    #[tokio::test]
    async fn no_terminal_status_can_bypass_a_required_merge() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let mut job = assignment("shylock-reviewer");
        job.message.number = Some(7);
        job.message.is_pull_request = true;
        let mut calls = d.inner.sessions.calls.lock().unwrap();
        calls.register(&job).unwrap();
        let mut record = calls.records[&job.id].clone();
        record.merges.push(Merge {
            pr: 9,
            head: "b".repeat(40),
        });
        calls.put(record).unwrap();
        for status in [Status::Approved, Status::Findings, Status::Complete] {
            let mut report = Report::new(status, "verified");
            report.pr = Some(7);
            report.head = Some("a".repeat(40));
            d.inner
                .record_result(&mut calls, &job, Some(report), Uuid::new_v4())
                .unwrap();
            assert_eq!(
                calls.records[&job.id].result.as_ref().unwrap().status,
                Status::Waiting
            );
        }
    }

    #[tokio::test]
    async fn distinct_blocker_turns_persist_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let mut job = assignment("shylock-bot");
        for action in ["select a target", "supply a fixture"] {
            job.id = Uuid::new_v4();
            let outcome = AgentOutcome::success(
                format!(r#"{{"status":"blocked","summary":"{action}"}}"#),
                Duration::ZERO,
            );
            d.inner.checkpoint_call(&job, &outcome).unwrap();
            d.inner.checkpoint_call(&job, &outcome).unwrap();
        }
        let store = SessionStore::open(dir.path()).unwrap();
        let calls = store.calls.lock().unwrap();
        let id = job.call.as_ref().unwrap().id;
        let notices = &calls.records[&id].notices;
        assert_eq!(notices.len(), 2);
        assert!(notices[0].body.contains("select a target"));
        assert!(notices[1].body.contains("supply a fixture"));
        assert_ne!(notices[0].turn, notices[1].turn);
    }

    #[tokio::test]
    async fn outstanding_children_hold_only_their_own_parent() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let parent = assignment("shylock-bot");
        let other = assignment("shylock-bot");
        let mut child = assignment("shylock-reviewer");
        let call = child.call.as_mut().unwrap();
        call.parent = Some(parent.id);
        call.caller = parent.user_id.clone();
        let mut calls = d.inner.sessions.calls.lock().unwrap();
        for job in [&parent, &other, &child] {
            calls.register(job).unwrap();
        }
        for job in [&parent, &other] {
            d.inner
                .record_result(
                    &mut calls,
                    job,
                    Some(Report::new(Status::Complete, "done")),
                    job.id,
                )
                .unwrap();
        }
        assert!(calls.records[&other.id].pending_finalization());
        assert_eq!(
            calls.records[&parent.id].result.as_ref().unwrap().status,
            Status::Waiting
        );
        let mut worker = calls.records[&child.id].clone();
        worker.result = Some(Report::new(Status::Blocked, "needs access"));
        calls.put(worker).unwrap();
        d.inner
            .record_result(
                &mut calls,
                &parent,
                Some(Report::new(Status::Complete, "done")),
                Uuid::new_v4(),
            )
            .unwrap();
        assert_eq!(
            calls.records[&parent.id].result.as_ref().unwrap().status,
            Status::Blocked
        );
    }

    #[tokio::test]
    async fn recovery_drains_every_queued_return_before_archiving_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = explicit_config(dir.path());
        let agent = config.agents.overrides.get_mut("custom").unwrap();
        agent.command = Some("sh".into());
        agent.args = Some(vec![
            "-c".into(),
            r#"cat >/dev/null; echo '{"status":"complete","summary":"verified"}'"#.into(),
        ]);
        let parent = assignment("shylock-bot");
        let mut expected = vec![];
        {
            let store = SessionStore::open(dir.path()).unwrap();
            store.calls.lock().unwrap().register(&parent).unwrap();
            for n in [2, 3] {
                let mut wake = parent.clone();
                wake.id = Uuid::new_v4();
                wake.created_at = Utc::now();
                wake.call.as_mut().unwrap().returned = Some(format!("child {n}"));
                expected.push(wake.id);
                store.save_job(&wake).unwrap();
            }
        }
        for _ in 0..2 {
            let d = dispatcher_for(config.clone(), dir.path());
            wait_for_drain(&d.inner.sessions).await;
            let runs = d.session(&parent.session_key()).unwrap().runs;
            assert_eq!(runs.iter().map(|r| r.job_id).collect::<Vec<_>>(), expected);
            assert!(
                d.inner
                    .sessions
                    .calls
                    .lock()
                    .unwrap()
                    .archived(parent.id)
                    .unwrap()
            );
        }
    }

    #[tokio::test]
    async fn return_reads_current_workflow_offset_without_restoring_dispatch_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let d = dispatcher_for(explicit_config(dir.path()), dir.path());
        let store = &d.inner.sessions;
        let mut parent = assignment("shylock-bot");
        parent.mention.ascension = Some(1);
        store
            .select_conversation(&mut parent, |_| Ok(true))
            .unwrap();
        for offset in [0, -2] {
            let mut update = assignment("shylock-bot");
            update.mention.ascension = Some(offset);
            store
                .select_conversation(&mut update, |_| Ok(true))
                .unwrap();
            let mut wake = parent.clone();
            d.inner.refresh_wake(&mut wake, Uuid::new_v4()).unwrap();
            assert_eq!(wake.mention.ascension, update.mention.ascension);
            let mut later = assignment("shylock-bot");
            SessionStore::open(dir.path())
                .unwrap()
                .select_conversation(&mut later, |_| Ok(true))
                .unwrap();
            assert_eq!(later.mention.ascension, update.mention.ascension);
        }
    }
}
