//! Remind through the ordinary comment delivery path. Only dispatch provenance
//! and delivery receipts survive restart. The forge decides what is actionable.
use super::*;
use crate::forge::ReplyTarget;
use crate::forge_api::{Issue, IssueComment, Issues};
use crate::identity::UserRuntime;
use crate::location::ForgeKind;
use rusqlite::{Connection, params};

const MARK: &str = "<!-- forge-bot:idle:";

pub(super) fn marked(body: &str) -> bool {
    body.lines()
        .last()
        .is_some_and(|line| line.starts_with(MARK))
}

fn source(job: &Job) -> &ForgeMessage {
    job.navigator
        .as_ref()
        .map_or(&job.message, |nav| &nav.parent)
}

/// Called in the same transaction as the actual adapter dispatch (or steer).
/// Use the original goal for Navigator, never an intermediate research issue.
pub(in crate::session) fn dispatched(db: &Connection, job: &Job) -> Result<()> {
    if job.is_idle_reminder() {
        // A newer admission can retire the receipt during the final forge
        // read. Roll the prompt write back if that admission won the race.
        return accepted(db, job)?
            .map(|_| ())
            .ok_or_else(|| BotError::Unauthorized("superseded idle reminder".into()));
    }
    // Older queued work can publish a receipt after repeat admission.
    // Retire it atomically with the fresh conversation's first prompt.
    if job.repeat {
        return cancel(db, job);
    }
    let message = source(job);
    let (Some(user), Some(receipt)) = (&job.user_id, &job.auto_key) else {
        return Ok(());
    };
    if message.forge != ForgeKind::Forgejo
        || message.number.is_none_or(|n| n == 0)
        || !(receipt.starts_with("delivery:") || receipt.starts_with("handoff:"))
        || marked(&message.body)
    {
        return Ok(());
    }
    let cycle = job
        .navigator
        .as_ref()
        .map_or(job.id, |nav| nav.id)
        .to_string();
    // The active research issue changes between steps. Keep the retention
    // and worker-settlement key attached to the current step.
    if job.navigator.is_some()
        && db.execute(
            "UPDATE idle_receipts SET session_key=?1 WHERE cycle=?2",
            params![job.session_key(), cycle],
        )? != 0
    {
        return Ok(());
    }
    // Fallback, recovery and later steps of the same goal are not new requests.
    db.execute(
        "INSERT OR REPLACE INTO idle_receipts
         (conversation,object,session_key,cycle,user_id,request,receipt,activity)
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8 WHERE NOT EXISTS
         (SELECT 1 FROM idle_receipts WHERE cycle=?4)",
        params![
            SessionStore::key(message, None),
            SessionStore::object_key(message, None),
            job.session_key(),
            cycle,
            user,
            serde_json::to_string(message)?,
            receipt,
            Utc::now().timestamp_millis()
        ],
    )?;
    Ok(())
}

pub(in crate::session) fn cancel(db: &Connection, job: &Job) -> Result<()> {
    let message = source(job);
    db.execute(
        "DELETE FROM idle_receipts WHERE conversation=?1 OR object=?2",
        params![
            SessionStore::key(message, None),
            SessionStore::object_key(message, None)
        ],
    )?;
    Ok(())
}

/// A webhook can arrive before the POST returns. Consume only the exact
/// outstanding publication, atomically with its normal delivery receipt.
pub(in crate::session) fn accept(db: &Connection, job: &mut Job) -> Result<()> {
    let m = &job.message;
    if m.forge != ForgeKind::Forgejo {
        return Ok(());
    }
    if !marked(&m.body) {
        // A newly accepted request supersedes an in-transit reminder even
        // before the new job reaches dispatch. A failed admission rolls back.
        if job.delivery_to_cancel().is_some() {
            cancel(db, job)?;
        }
        return Ok(());
    }
    if job.navigator.is_some() || m.comment_id.is_none_or(|id| id <= 0)
        || m.reply_target != ReplyTarget::Conversation
        || !job
            .auto_key
            .as_deref()
            .is_some_and(|key| key.starts_with("handoff:"))
        || db.execute(
            "UPDATE idle_receipts SET delivered=1, posts=posts+pending, pending=0, activity=max(activity,?1)
             WHERE conversation=?2 AND object=?3 AND sender=?4 COLLATE NOCASE AND body=?5
               AND user_id=?6 AND delivered=0",
            params![
                Utc::now().timestamp_millis(),
                SessionStore::key(m, None),
                SessionStore::object_key(m, None),
                m.author,
                m.body,
                job.user_id
            ],
        )? != 1
    {
        return Err(BotError::Unauthorized(
            "unrecognized or superseded idle reminder".into(),
        ));
    }
    // Keep the receipt on the forge and out of the agent's instructions.
    if let Some((text, _)) = job.mention.message.rsplit_once("\n\n<!-- forge-bot:idle:") {
        job.mention.message = text.to_owned();
    }
    Ok(())
}

fn accepted(db: &Connection, job: &Job) -> Result<Option<Candidate>> {
    let transport = &job.message;
    let mut stmt = db.prepare(
        "SELECT cycle,user_id,request,receipt,activity,posts,pending,sender,body
         FROM idle_receipts WHERE conversation=?1 AND object=?2 AND user_id=?3
         AND sender=?4 COLLATE NOCASE AND body=?5 AND delivered=1",
    )?;
    let mut rows = stmt.query(params![
        SessionStore::key(transport, None),
        SessionStore::object_key(transport, None),
        job.user_id,
        transport.author,
        transport.body
    ])?;
    rows.next()?.map(Candidate::read).transpose()
}

impl Inner {
    fn idle_credentials(&self, user: &UserRuntime) -> bool {
        let token = self
            .config
            .forges
            .forgejo
            .as_ref()
            .and_then(|forge| forge.token.as_deref());
        user.effective_token(token)
            .is_some_and(|value| !value.trim().is_empty())
    }

    // Admission authenticates the sender. At launch (including recovery),
    // recheck the original authority and route replies to that requester.
    pub(super) async fn idle_request(
        &self,
        job: &Job,
        target: &UserRuntime,
    ) -> Result<Option<ForgeMessage>> {
        let transport = &job.message;
        if !self
            .identities
            .by_login(&transport.author)
            .is_some_and(|peer| {
                peer.is_agent() && peer.id != target.id && !self.policy.is_ignored(&peer.login)
            })
            || !self.idle_credentials(target)
            || (target.role == UserRole::Navigator) != job.navigator_follow_up
        {
            return Ok(None);
        }
        let Some(c) = self.sessions.db.read(|db| accepted(db, job))? else {
            return Ok(None);
        };
        if !c.authorized(self, target)? {
            return Ok(None);
        }
        let api = self.api_for(Some(&target.id));
        // The snapshot below verifies assignment and dependencies for all
        // roles. Also retain the parent check for an orchestrator sender.
        if !transport.is_pull_request
            && self.requester_role(transport) == Some(UserRole::Orchestrator)
            && !self.has_coordination_parent(
                &self.coordination_parents(api.as_ref(), transport).await?,
                transport,
                None,
            )
        {
            return Ok(None);
        }
        let Some((item, comments)) = api.idle_snapshot(&c.request, c.reviewer(target)).await?
        else {
            return Ok(None);
        };
        if !c.owns(&item, target)
            || !c.current(self, &item, &comments)
            || !c.actionable(self, target, &comments, None).await?
        {
            return Ok(None);
        }
        Ok(Some(c.request))
    }

    pub(super) fn settle_idle(&self, key: &str) {
        let mut admissions = self.admissions.lock().unwrap();
        admissions.executing.remove(key);
        if !status::conversation_key(key).starts_with("forgejo:") {
            return;
        }
        let conversation = status::conversation_key(key);
        if let Err(error) = self.sessions.db.write(|db| {
            db.execute(
                "UPDATE idle_receipts SET checked=0,activity=max(activity,?1)
                WHERE conversation=?2 OR object=?2 OR session_key=?3",
                params![Utc::now().timestamp_millis(), conversation, key],
            )?;
            Ok(())
        }) {
            tracing::warn!(%error,key,"could not record idle interval");
        }
    }
}

struct Candidate {
    cycle: String,
    user: String,
    request: ForgeMessage,
    receipt: String,
    activity: i64,
    posts: u32,
    pending: bool,
    sender: Option<String>,
    body: Option<String>,
}

impl Candidate {
    fn read(row: &rusqlite::Row<'_>) -> Result<Self> {
        Ok(Self {
            cycle: row.get(0)?,
            user: row.get(1)?,
            request: serde_json::from_str(&row.get::<_, String>(2)?)?,
            receipt: row.get(3)?,
            activity: row.get(4)?,
            posts: row.get(5)?,
            pending: row.get(6)?,
            sender: row.get(7)?,
            body: row.get(8)?,
        })
    }

    fn reviewer<'a>(&self, target: &'a UserRuntime) -> Option<&'a str> {
        (self.request.is_pull_request && target.role == UserRole::Reviewer).then_some(&target.login)
    }

    fn quiet(&self, inner: &Inner) -> Result<bool> {
        self.check_queue(inner, &inner.admissions.lock().unwrap())
    }

    fn check_queue(&self, inner: &Inner, admissions: &Admissions) -> Result<bool> {
        let conversation = SessionStore::key(&self.request, None);
        let object = SessionStore::object_key(&self.request, None);
        let matches = |key: &String| {
            let key = status::conversation_key(key);
            key.eq_ignore_ascii_case(&conversation) || key.eq_ignore_ascii_case(&object)
        };
        if admissions.waiting.values().any(matches)
            || admissions.executing.iter().any(matches)
            || inner.active.lock().unwrap().keys().any(matches)
            || inner.running.lock().unwrap().keys().any(matches)
        {
            return Ok(false);
        }
        inner.sessions.db.read(|db| {
            // Check parked and recovering jobs too, including the Navigator
            // cursor while it is executing on another issue.
            let mut stmt = db.prepare(
                "SELECT session_key FROM jobs WHERE state IN ('pending','halt')
                UNION ALL SELECT session_key FROM active_runs",
            )?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                if matches(&row?) {
                    return Ok(false);
                }
            }
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM idle_receipts
                WHERE cycle=?1 AND activity=?2 AND posts=?3 AND pending=?4 AND alerted=0)
                AND NOT EXISTS(SELECT 1 FROM jobs WHERE id=?1 AND state IN ('pending','halt'))",
                params![self.cycle, self.activity, self.posts, self.pending],
                |r| r.get(0),
            )?)
        })
    }

    async fn dependencies_ready(
        &self,
        inner: &Inner,
        target: &UserRuntime,
        mut dependencies: Vec<Issue>,
    ) -> Result<bool> {
        let m = &self.request;
        if target.role == UserRole::Orchestrator {
            inner
                .expand_children(
                    inner.api_for(Some(&target.id)).as_ref(),
                    m,
                    &target.login,
                    &mut dependencies,
                    &[],
                )
                .await?;
        }
        inner.prerequisites_met(&m.repository, &dependencies).await
    }

    async fn actionable(
        &self,
        inner: &Inner,
        target: &UserRuntime,
        comments: &[IssueComment],
        reconcile: Option<(&Dispatcher, &ForgeMessage)>,
    ) -> Result<bool> {
        let m = &self.request;
        let api = inner.api_for(Some(&target.id));
        if m.author.eq_ignore_ascii_case(&target.login)
            && !inner.is_child_handoff(m, target).await?
        {
            return Ok(false);
        }
        if !m.is_pull_request {
            if inner.requester_role(m) == Some(UserRole::Orchestrator)
                && !inner.has_coordination_parent(
                    &inner.coordination_parents(api.as_ref(), m).await?,
                    m,
                    None,
                )
            {
                return Ok(false);
            }
            let dependencies = api.issues_for(m, Issues::Dependencies).await?;
            if !dependencies.is_empty()
                && matches!(
                    target.role,
                    UserRole::Navigator | UserRole::Planner | UserRole::Orchestrator
                )
                && let Some((dispatcher, item)) = reconcile
            {
                let Ok(_guard) = inner.reconciliation.try_lock() else {
                    return Ok(false);
                };
                dispatcher.resume_parent(item.clone(), None).await?;
                if !self.quiet(inner)? {
                    return Ok(false);
                }
            }
            if !self.dependencies_ready(inner, target, dependencies).await? {
                return Ok(false);
            }
            if let Some(pr) = comments
                .iter()
                .rev()
                .filter(|c| c.author.eq_ignore_ascii_case(&target.login))
                .find_map(|c| crate::forge::reference(&c.body, "Implementation PR: #"))
                && !api.thread_closed(m.forge, &m.repository, pr, true).await?
            {
                return Ok(false);
            }
        } else if inner
            .reconciliation
            .lock()
            .await
            .keys()
            .any(|(repo, pr)| repo.eq_ignore_ascii_case(&m.repository) && Some(*pr) == m.number)
        {
            return Ok(false);
        }
        if target.role == UserRole::Navigator
            && navigator::Handoff::all(comments, &target.login)
                .iter()
                .any(|handoff| handoff.matches_request(&m.body))
        {
            return Ok(false);
        }

        Ok(true)
    }

    fn owns(&self, item: &Issue, target: &UserRuntime) -> bool {
        let request = &self.request;
        if item.closed || Some(item.number) != request.number {
            return false;
        }
        if request.is_pull_request {
            return crate::forge::forgejo_issue_ref(&item.body) == request.linked_issue
                && (item.assignees.is_empty() || item.assigned_to(&target.login));
        }
        // The reminder is a peer handoff. Never assign an unowned item here.
        item.assigned_to(&target.login)
    }

    fn authorized(&self, inner: &Inner, target: &UserRuntime) -> Result<bool> {
        let m = &self.request;
        let peer = inner
            .identities
            .by_login(&m.author)
            .is_some_and(|u| u.is_agent());
        Ok(target.is_agent()
            && !inner.policy.is_ignored(&target.login)
            && inner.policy.workflow_enabled(&m.repository)
            && inner.policy.authorize_with_agent(m, peer).is_ok()
            && inner
                .identities
                .recipient(&m.body)
                .is_ok_and(|user| user.id == self.user)
            && self.receipt.starts_with("handoff:") == peer
            && !inner.delivery_cancelled(&self.receipt)?)
    }

    fn current(&self, inner: &Inner, item: &Issue, comments: &[IssueComment]) -> bool {
        let m = &self.request;
        let newer = if m.review_id.is_some() || m.reply_target != ReplyTarget::Conversation {
            // The pull reader verified the original review separately.
            if !m.is_pull_request {
                return false;
            }
            // Inline comments share the chronological issue comment IDs.
            if let Some(id) = m.comment_id {
                &comments[comments.partition_point(|c| c.id.is_some_and(|other| other <= id))..]
            } else {
                // The pull reader compared the review and comment timestamps.
                comments
            }
        } else if let Some(id) = m.comment_id {
            let Some(i) = comments.iter().position(|c| {
                c.id == Some(id) && c.author.eq_ignore_ascii_case(&m.author) && c.body == m.body
            }) else {
                return false;
            };
            &comments[i + 1..]
        } else {
            if !item.author.eq_ignore_ascii_case(&m.author) || item.body != m.body {
                return false;
            }
            comments
        };
        // A newer request can appear on the forge before webhook admission.
        // An outstanding request for human help is also a legitimate wait.
        !newer.iter().any(|c| {
            let agent = inner
                .identities
                .by_login(&c.author)
                .is_some_and(|user| user.is_agent());
            if agent && !inner.identities.human_mentions(&c.body).is_empty() {
                return true;
            }
            if marked(&c.body) || !matches!(inner.parse_recipient(&c.body), Ok(Some(_))) {
                return false;
            }
            let mut next = m.clone();
            next.author.clone_from(&c.author);
            inner.policy.authorize_with_agent(&next, agent).is_ok()
        })
    }
}

pub(super) async fn monitor(dispatcher: std::sync::Weak<Dispatcher>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Some(dispatcher) = dispatcher.upgrade() else {
            break;
        };
        if let Err(error) = dispatcher.check_idle(Utc::now().timestamp_millis()).await {
            tracing::warn!(%error,"idle check deferred");
        }
    }
}

impl Dispatcher {
    async fn check_idle(&self, now: i64) -> Result<()> {
        let secs = self.inner.config.session.idle_timeout_secs;
        if secs == 0 {
            return Ok(());
        }
        let cutoff =
            now.saturating_sub(i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX));
        // Keep one confirmed post available until webhook or poll admission.
        // The final warning may fire independently and never consumes it.
        let due = self.database().write(|db| {
            let mut stmt = db.prepare(
                "UPDATE idle_receipts SET checked=?1 WHERE conversation IN
                (SELECT conversation FROM idle_receipts WHERE alerted=0 AND activity<=?2
                 AND checked<=?2 AND (posts=0 OR delivered=1 OR pending=1 OR posts>=?3)
                 ORDER BY checked,activity LIMIT 8)
                RETURNING cycle,user_id,request,receipt,activity,posts,pending,sender,body",
            )?;
            let mut rows = stmt.query(params![
                now,
                cutoff,
                self.inner.config.session.idle_mention_limit
            ])?;
            let mut due = Vec::new();
            while let Some(row) = rows.next()? {
                due.push(Candidate::read(row)?);
            }
            Ok(due)
        })?;
        for candidate in due {
            match tokio::time::timeout(Duration::from_secs(20), self.remind(&candidate, now)).await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error,cycle=candidate.cycle,"idle check deferred")
                }
                Err(_) => tracing::warn!(cycle = candidate.cycle, "idle check timed out"),
            }
        }
        Ok(())
    }

    fn confirm(&self, c: &Candidate, now: i64) -> Result<()> {
        self.database().write(|db| {
            db.execute(
                "UPDATE idle_receipts SET posts=posts+1,pending=0,activity=max(activity,?1)
                WHERE cycle=?2 AND posts=?3 AND pending=1",
                params![now, c.cycle, c.posts],
            )?;
            Ok(())
        })
    }

    async fn remind(&self, c: &Candidate, now: i64) -> Result<()> {
        let inner = &self.inner;
        let Some(target) = self.identities().get(&c.user) else {
            return Ok(());
        };
        let m = &c.request;
        let Some(forge) = &inner.config.forges.forgejo else {
            return Ok(());
        };
        if !inner.idle_credentials(target) || !c.authorized(inner, target)? || !c.quiet(inner)? {
            return Ok(());
        }
        let Some(number) = m.number else {
            return Ok(());
        };
        let Some(mut item) = inner.agent_message(&m.repository, number) else {
            return Ok(());
        };
        if m.is_pull_request {
            item.is_pull_request = true;
            item.location = format!(
                "{}/{}/pulls/{}",
                forge.web_base().trim_end_matches('/'),
                m.repository,
                number
            )
            .parse()
            .map_err(|e| BotError::Config(format!("invalid pull URL: {e}")))?;
            item.linked_issue.clone_from(&m.linked_issue);
        }
        let api = inner.api_for(Some(&target.id));
        let Some((first, comments)) = api.idle_snapshot(m, c.reviewer(target)).await? else {
            return Ok(());
        };
        if first.closed {
            self.database().write(|db| {
                db.execute("DELETE FROM idle_receipts WHERE cycle=?1", [&c.cycle])?;
                Ok(())
            })?;
            return Ok(());
        }
        if !c.owns(&first, target) {
            return Ok(());
        }
        if c.pending
            && comments.iter().any(|comment| {
                !comment.edited
                    && c.sender
                        .as_ref()
                        .is_some_and(|login| comment.author.eq_ignore_ascii_case(login))
                    && c.body.as_ref() == Some(&comment.body)
            })
        {
            return self.confirm(c, now);
        }
        if !c.current(inner, &first, &comments) || !c.quiet(inner)? {
            return Ok(());
        }
        if !c
            .actionable(inner, target, &comments, Some((self, &item)))
            .await?
        {
            return Ok(());
        }
        self.publish_idle(c, target, item, first, &comments, now)
            .await
    }

    async fn publish_idle(
        &self,
        c: &Candidate,
        target: &UserRuntime,
        mut item: ForgeMessage,
        first: Issue,
        comments: &[IssueComment],
        now: i64,
    ) -> Result<()> {
        let inner = &self.inner;
        let m = &c.request;
        let api = inner.api_for(Some(&target.id));
        let warn = c.posts >= inner.config.session.idle_mention_limit;
        let sender = self
            .identities()
            .users()
            .iter()
            .filter(|user| {
                user.is_agent()
                    && user.id != target.id
                    && inner.idle_credentials(user)
                    && !self.policy().is_ignored(&user.login)
                    && (!c.pending || c.sender.as_ref() == Some(&user.login))
            })
            .min_by_key(|user| {
                (
                    user.role == UserRole::Orchestrator,
                    user.role != UserRole::Default,
                )
            });
        if let Some(sender) = sender {
            item.author.clone_from(&sender.login);
        }
        if !warn && sender.is_none() {
            return Ok(());
        }
        if !warn
            && !m.is_pull_request
            && sender.is_some_and(|s| s.role == UserRole::Orchestrator)
            && !inner.has_coordination_parent(
                &inner.coordination_parents(api.as_ref(), &item).await?,
                &item,
                None,
            )
        {
            return Ok(());
        }
        let option = if target.role == UserRole::Navigator {
            " --follow-up"
        } else {
            ""
        };
        let body = format!(
            "{}{option} Please continue the unfinished work.\n\n{MARK}{}:{} -->",
            target.trigger(),
            c.cycle,
            u64::from(c.posts) + 1
        );
        if !matches!(inner.parse_recipient(&body)?, Some((user,_,options))
            if user.id == target.id && options.follow_up == (target.role == UserRole::Navigator))
        {
            return Ok(());
        }
        // Recheck the forge after all other I/O, then compare the original
        // receipt and queue snapshot before reserving a single side effect.
        if (!m.is_pull_request
            && !c
                .dependencies_ready(
                    inner,
                    target,
                    api.issues_for(&item, Issues::Dependencies).await?,
                )
                .await?)
            || !api
                .idle_snapshot(m, c.reviewer(target))
                .await?
                .is_some_and(|(last, latest)| {
                    c.owns(&last, target) && first.body == last.body && latest == comments
                })
        {
            return Ok(());
        }
        let now = now.max(Utc::now().timestamp_millis());
        let claimed = {
            // No admission can slip between the final busy check and claim.
            let admissions = inner.admissions.lock().unwrap();
            if !c.check_queue(inner, &admissions)? {
                return Ok(());
            }
            self.database().write(|db| {
                Ok(db.execute(
                    "UPDATE idle_receipts SET alerted=?1, pending=NOT ?1,
                     sender=CASE WHEN ?1 THEN sender ELSE ?2 END,
                     body=CASE WHEN ?1 THEN body ELSE ?3 END,
                     delivered=CASE WHEN ?1 THEN delivered ELSE 0 END,
                     activity=?4 WHERE cycle=?5 AND activity=?6 AND posts=?7
                     AND pending=?8 AND alerted=0",
                    params![
                        warn,
                        sender.map(|u| &u.login),
                        body,
                        now,
                        c.cycle,
                        c.activity,
                        c.posts,
                        c.pending
                    ],
                )? == 1)
            })?
        };
        if !claimed {
            return Ok(());
        }
        if warn {
            if let Some(pet) = self.pet() {
                pet.enqueue_idle(&item, &target.login, c.posts);
            }
        } else if let Some(sender) = sender {
            inner
                .api_for(Some(&sender.id))
                .post_issue_comment(&item, &body)
                .await?;
            self.confirm(c, now.max(Utc::now().timestamp_millis()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
