//! Reconstruct work from Forgejo. Events only select what to read again.
//! A dependency snapshot is an ordinary deduplicated queue delivery.
use super::*;
use crate::agent::DependencyAction;
use crate::forge::reference;
use crate::forge_api::{
    Issue, IssueComment, Issues, MergeCheck, MergeEvent, MergeTarget, PullDecision,
};
use crate::identity::UserRuntime;
use crate::location::ForgeKind;
use crate::session::status::dependencies::{Graph, Unavailable};

mod handoff;
mod sequential;

const MAX_GRAPH_ISSUES: usize = 32;
// Bound requests independently of node count. A page can contain only
// duplicates or issues outside the authorized repository.
const MAX_GRAPH_PAGES: usize = 2 * MAX_GRAPH_ISSUES;

pub(super) const UPDATE: &str = "issue_dependencies";

enum Recheck<'a> {
    Dependencies(Option<u64>),
    Queued(&'a str),
    DeferredChild(u64),
}

impl Dispatcher {
    fn reader(&self) -> &dyn ForgeApi {
        self.inner
            .api_for(Some(&self.identities().default_user().id))
            .as_ref()
    }

    /// Read only the connected component of the tracked conversation. Linked
    /// PRs already have an issue key, even when the first job is still queued.
    pub(crate) async fn dependency_graph(
        &self,
        thread: &ThreadStatus,
    ) -> std::result::Result<Graph, Unavailable> {
        let key = status::conversation_key(&thread.key);
        if !key.starts_with("forgejo:") {
            return Err(Unavailable::Unsupported);
        }
        if thread.thread_type == "pull_request" {
            return Err(Unavailable::Unlinked);
        }
        let repo = &thread.repository;
        let number = thread.number.ok_or(Unavailable::Lookup)?;
        let root = self
            .inner
            .issue_message(repo, number)
            .filter(|message| SessionStore::key(message, None) == key)
            .ok_or(Unavailable::Lookup)?;

        let mut graph = Graph::default();
        let read = self.read_dependency_graph(root, &mut graph);
        // A single deadline covers the root, both directions and all pages.
        if tokio::time::timeout(Duration::from_secs(8), read)
            .await
            .is_err()
        {
            graph.incomplete = true;
        }
        if graph.nodes.is_empty() {
            Err(Unavailable::Lookup)
        } else {
            Ok(graph)
        }
    }

    async fn read_dependency_graph(&self, root: ForgeMessage, graph: &mut Graph) {
        let api = self.reader();
        let Ok(Some(issue)) = api.issue(&root).await else {
            return;
        };
        graph.add_issue(issue, &root);
        let mut pages_left = MAX_GRAPH_PAGES;
        let mut queue = VecDeque::from([root]);
        while let Some(message) = queue.pop_front() {
            let current = message.number.expect("authorized issue");
            for relation in [Issues::Dependencies, Issues::Dependents] {
                // Forgejo counts rows, but overlapping pages can reach that
                // total while omitting issues. Check uniqueness per list.
                let mut rows_read = 0;
                let mut numbers = HashSet::new();
                for page in 1.. {
                    if pages_left == 0 {
                        graph.incomplete = true;
                        return;
                    }
                    pages_left -= 1;
                    let Ok(related) = api.graph_page(&message, relation, page, rows_read).await
                    else {
                        graph.incomplete = true;
                        break;
                    };
                    rows_read += related.issues.len();
                    for row in related.issues {
                        let Ok(issue) = row else {
                            graph.incomplete = true;
                            continue;
                        };
                        let other = issue.number;
                        if !numbers.insert(other) {
                            graph.incomplete = true;
                            continue;
                        }
                        if !graph.nodes.contains_key(&other) {
                            if graph.nodes.len() == MAX_GRAPH_ISSUES {
                                graph.incomplete = true;
                                return;
                            }
                            let Some(next) = self.inner.issue_message(&message.repository, other)
                            else {
                                graph.incomplete = true;
                                continue;
                            };
                            graph.add_issue(issue, &next);
                            queue.push_back(next);
                        }
                        let edge = if matches!(relation, Issues::Dependencies) {
                            (current, other)
                        } else {
                            (other, current)
                        };
                        graph.edges.insert(edge);
                    }
                    if !related.has_more {
                        break;
                    }
                    if graph.nodes.len() == MAX_GRAPH_ISSUES {
                        graph.incomplete = true;
                        return;
                    }
                }
            }
        }
    }

    pub(super) async fn recover_issues(&self) {
        let config = &self.inner.config;
        let mut repos: HashSet<_> = config
            .policy
            .allowed_repos
            .iter()
            .chain(&config.poller.repositories)
            .cloned()
            .collect();
        match self.inner.sessions.forgejo_repositories() {
            Ok(stored) => repos.extend(stored),
            Err(error) => tracing::warn!(%error,"could not recover repositories"),
        }
        for repo in repos {
            self.reconcile_repo(&repo).await;
        }
    }

    pub(crate) async fn reconcile_repo(&self, repo: &str) {
        let _ = self.inner.wake_after.send(repo.to_lowercase());
        let Some(scope) = self.inner.issue_message(repo, 1) else {
            return;
        };
        let _guard = self.inner.reconciliation.lock().await;
        // A crash can separate the close from the resolution comment.
        // Search the forge for candidates even with no retained sessions.
        if self
            .identities()
            .reviewer_for(&self.identities().default_user().login)
            .is_some()
        {
            match self
                .reader()
                .issues_for(&scope, Issues::ClosureBlockers)
                .await
            {
                Ok(issues) => {
                    for issue in issues.into_iter().filter(|i| i.closed) {
                        if let Some(message) = self.inner.issue_message(repo, issue.number)
                            && let Err(error) = self.repair_resolution(&message).await
                        {
                            tracing::warn!(%error,repo,number=issue.number,"closure resolution pending");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error,repo,"cannot search for closure blockers"),
            }
        }
        let open = match self.reader().issues_for(&scope, Issues::Open).await {
            Ok(issues) => issues,
            Err(error) => {
                tracing::warn!(%error, repo, "cannot list open workflow issues");
                return;
            }
        };
        for issue in open {
            if issue.closed {
                continue;
            }
            let [login] = issue.assignees.as_slice() else {
                continue;
            };
            let Some(user) = self.identities().by_login(login) else {
                continue;
            };
            let Some(message) = self.inner.issue_message(repo, issue.number) else {
                continue;
            };
            let result = match user.role {
                UserRole::Default if self.identities().reviewer_for(login).is_some() => {
                    match self.reader().conversation(&message).await {
                        Ok(comments) => {
                            if let Some(pr) = implementation_pr(&comments, login) {
                                self.check_merge(&message, pr).await
                            } else {
                                Ok(())
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                UserRole::Planner | UserRole::Orchestrator | UserRole::Navigator => {
                    self.resume_parent(message, None).await
                }
                _ => continue,
            };
            if let Err(error) = result {
                tracing::warn!(%error,repo,number=issue.number,"issue reconciliation pending");
            }
        }
    }

    pub(crate) async fn issue_closed(&self, repo: &str, number: u64) {
        if let Some(message) = self.inner.agent_message(repo, number) {
            for user in self.inner.identities.users() {
                self.inner
                    .check_thread_tmp(SessionStore::key(&message, Some(&user.id)));
            }
        }
        let Some(message) = self.inner.issue_message(repo, number) else {
            return;
        };
        let _guard = self.inner.reconciliation.lock().await;
        if let Err(error) = self.wake_dependents(&message).await {
            tracing::warn!(%error,repo,number,"dependency check pending");
        }
        if let Err(error) = self.repair_resolution(&message).await {
            tracing::warn!(%error,repo,number,"closure resolution pending");
        }
    }

    async fn wake_dependents(&self, message: &ForgeMessage) -> Result<()> {
        // Direct requests need no coordinator, assignment or reverse lookup.
        let _ = self
            .inner
            .wake_after
            .send(message.repository.to_lowercase());
        let Some(child) = self.reader().issue(message).await? else {
            return Ok(());
        };
        if !child.closed {
            return Ok(());
        }
        let mut parents = Vec::new();
        for dependent in self
            .reader()
            .issues_for(message, Issues::Dependents)
            .await?
        {
            if dependent.closed {
                continue;
            }
            if dependent.assignees.is_empty()
                || dependent.assigned_to(&self.identities().default_user().login)
            {
                // A prerequisite can be outside the parent's own list.
                // Follow the link even after a partial handoff assigned the worker.
                if let Some(task) = self
                    .inner
                    .issue_message(&message.repository, dependent.number)
                {
                    parents.extend(self.reader().issues_for(&task, Issues::Dependents).await?);
                }
            } else {
                parents.push(dependent);
            }
        }
        let mut visited = HashSet::new();
        for parent in parents {
            if !parent.closed
                && visited.insert(parent.number)
                && let Some(target) = self.inner.issue_message(&message.repository, parent.number)
                && let Err(error) = self.resume_parent(target, Some(child.number)).await
            {
                tracing::warn!(%error, parent=parent.number, "could not resume parent");
            }
        }
        Ok(())
    }

    pub(super) async fn resume_parent(
        &self,
        message: ForgeMessage,
        changed: Option<u64>,
    ) -> Result<()> {
        for update in self
            .inner
            .parent_updates(message, Recheck::Dependencies(changed))
            .await?
        {
            if !self.inner.auto.is_seen(&update.key)?
                && let Some((mut mention, agent)) = self.route(&update.message)?
            {
                mention.agent = update.selection.agent;
                mention.model = update.selection.model;
                self.enqueue(update.message, mention, &agent, None, Some(update.key))
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn notify_ci_failure(
        &self,
        repo: &str,
        pr: u64,
        creator: &str,
        run_id: i64,
        run_url: &str,
    ) -> Result<()> {
        let Some(message) = self.inner.agent_message(repo, pr) else {
            return Ok(());
        };
        // Reuse the pre-upgrade CI key, independent of the posting account.
        // Record completion only after the comment is confirmed on the PR.
        let _guard = self.inner.reconciliation.lock().await;
        let key = format!("ci:{repo}:{run_id}:{pr}");
        if self.inner.auto.is_seen(&key)? {
            return Ok(());
        }

        // A previous sender can still be trusted even if its token has changed.
        // Self-mentions and ignored accounts cannot deliver a request.
        let users = self.identities();
        let peers = users.users().iter().filter(|user| {
            user.is_agent()
                && !user.login.eq_ignore_ascii_case(creator)
                && !self.policy().is_ignored(&user.login)
        });
        let logins: Vec<_> = peers.clone().map(|user| user.login.as_str()).collect();
        let default = users.default_user();
        let sender = if default.login.eq_ignore_ascii_case(creator) {
            peers
                .filter(|user| user.token.is_some())
                .min_by_key(|user| user.role != UserRole::Reviewer)
                .ok_or_else(|| {
                    BotError::Config(
                        "CI notifications for the default agent need another agent with a Forgejo token".into(),
                    )
                })?
        } else {
            default
        };

        let api = self.inner.api_for(Some(&sender.id));
        let marker = format!("<!-- forge-bot:ci:{run_id} -->");
        if !api
            .has_issue_comment_from(&message, &logins, &marker)
            .await?
        {
            let body = format!(
                "@{creator} Please investigate the failed [Forgejo Actions run {run_id}]({run_url}) on this PR.\n\n{marker}"
            );
            api.post_issue_comment(&message, &body).await?;
        }
        self.inner.auto.remember(&key)?;
        Ok(())
    }

    pub(crate) async fn check_pull(
        &self,
        repo: &str,
        pr: u64,
        event: MergeEvent<'_>,
    ) -> Result<()> {
        let Some(message) = self.inner.agent_message(repo, pr) else {
            return Ok(());
        };
        // Outside the workflow scope, only check for a rebase request.
        // A peer mention must never grant permission to merge.
        let event = match event {
            MergeEvent::Approval if !self.policy().workflow_enabled(repo) => {
                MergeEvent::Refresh(None)
            }
            other => other,
        };
        let Some(reviewer) = self
            .identities()
            .reviewer_for(&self.identities().default_user().login)
        else {
            return Ok(());
        };
        if self.policy().is_ignored(&reviewer.login) {
            return Ok(());
        }
        let mut pending = self.inner.reconciliation.lock().await;
        let api = self.inner.api_for(Some(&reviewer.id));
        let stale = match api
            .check_approved_pull(&message, pr, &reviewer.login, event)
            .await?
        {
            PullDecision::Done => return Ok(()),
            PullDecision::WaitingForChecks(target) => {
                let key = (repo.to_owned(), pr);
                if pending.get(&key) != Some(&target) {
                    pending.insert(key, target.clone());
                    tokio::spawn(Self::retry_merge(
                        self.inner.clone(),
                        message,
                        pr,
                        reviewer.clone(),
                        target,
                    ));
                }
                return Ok(());
            }
            PullDecision::Stale(stale) => stale,
        };
        if self.authorize_pr_author(repo, &stale.author).is_err()
            || reviewer.login.eq_ignore_ascii_case(&stale.author)
        {
            return Ok(());
        }
        let marker = format!("<!-- forge-bot:stale:{}:{} -->", stale.head, stale.base);
        if api
            .has_issue_comment(&message, &reviewer.login, &marker)
            .await?
        {
            return Ok(());
        }
        let body = format!(
            "@{} This approved PR is behind its target branch. Please rebase it, resolve any conflicts and rerun local checks. Push the updated head and request fresh review immediately, without waiting for remote CI.\n\n{marker}",
            stale.author
        );
        api.post_issue_comment(&message, &body).await
    }

    // Forgejo 17 has no general commit-status webhook. Retry only a
    // previously approved target, releasing the reconciliation lock while
    // waiting. The timer grants no authority: every attempt reads the PR,
    // branch permissions and all reviews again before a pinned write.
    async fn retry_merge(
        inner: Arc<Inner>,
        message: ForgeMessage,
        pr: u64,
        reviewer: Arc<crate::identity::UserRuntime>,
        target: MergeTarget,
    ) {
        let repo = &message.repository;
        let key = (repo.clone(), pr);
        let api = inner.api_for(Some(&reviewer.id));
        let mut delay = Duration::from_secs(15);
        loop {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(300));
            let mut pending = inner.reconciliation.lock().await;
            if pending.get(&key) != Some(&target) {
                return;
            }
            match api
                .check_approved_pull(&message, pr, &reviewer.login, MergeEvent::Retry(&target))
                .await
            {
                Ok(PullDecision::WaitingForChecks(_)) => continue,
                Ok(_) => (),
                Err(error) => {
                    tracing::warn!(%error, repo, pr, "could not recheck approved merge");
                    if let BotError::Http(err) = &error
                        && (err.is_timeout()
                            || err.is_connect()
                            || err.status().is_some_and(|s| s.is_server_error()))
                    {
                        continue;
                    }
                }
            }
            pending.remove(&key);
            return;
        }
    }

    pub(crate) async fn pull_changed(&self, repo: &str, pr: u64) {
        let Some(message) = self.inner.issue_message(repo, pr) else {
            return;
        };
        let _guard = self.inner.reconciliation.lock().await;
        if let Err(error) = self.check_merge(&message, pr).await {
            tracing::warn!(%error,repo,pr,"merge check pending");
        }
    }

    async fn check_merge(&self, scope: &ForgeMessage, pr: u64) -> Result<()> {
        let worker = self.identities().default_user();
        let Some(reviewer) = self.identities().reviewer_for(&worker.login) else {
            return Ok(());
        };
        if self.policy().is_ignored(&reviewer.login) {
            return Ok(());
        }
        let api = self.inner.api_for(Some(&reviewer.id));
        let Some((number, author)) = api
            .approved_merge(scope, pr, &reviewer.login, MergeCheck::CurrentDelivery)
            .await?
        else {
            return Ok(());
        };
        if !worker.login.eq_ignore_ascii_case(&author) {
            return Ok(());
        }
        let Some(message) = self.inner.issue_message(&scope.repository, number) else {
            return Ok(());
        };
        let Some(issue) = api.issue(&message).await? else {
            return Ok(());
        };
        let comments = api.conversation(&message).await?;
        if implementation_pr(&comments, &author) != Some(pr) {
            return Ok(());
        }
        let notice = ClosureNotice::new(pr, &reviewer.login, &comments);
        if !issue.closed {
            if !issue.assigned_to(&author)
                || !self
                    .inner
                    .prerequisites_met(
                        &message.repository,
                        &api.issues_for(&message, Issues::Dependencies).await?,
                    )
                    .await?
            {
                return Ok(());
            }
            if let Err(error) = api.close_dispatch(&message, None).await
                && !api
                    .issue(&message)
                    .await
                    .is_ok_and(|state| state.is_some_and(|issue| issue.closed))
            {
                if !notice.outstanding {
                    api.post_issue_comment(&message, &notice.blocker).await?;
                }
                return Err(error);
            }
        }
        // A comment failure must never suppress the next ready tasks, nor
        // should a graph read failure prevent the resolution from being sent.
        let wake = self.wake_dependents(&message).await;
        if notice.outstanding {
            api.post_issue_comment(&message, &notice.resolution).await?;
        }
        wake
    }

    /// An issue event or search hit is never authority to close anything.
    /// Only repair the comment on this exact, already closed delivery.
    async fn repair_resolution(&self, message: &ForgeMessage) -> Result<()> {
        let worker = self.identities().default_user();
        let Some(reviewer) = self.identities().reviewer_for(&worker.login) else {
            return Ok(());
        };
        if self.policy().is_ignored(&reviewer.login) {
            return Ok(());
        }
        let api = self.inner.api_for(Some(&reviewer.id));
        let comments = api.conversation(message).await?;
        let Some(pr) = implementation_pr(&comments, &worker.login) else {
            return Ok(());
        };
        let notice = ClosureNotice::new(pr, &reviewer.login, &comments);
        if notice.outstanding
            && api
                .approved_merge(message, pr, &reviewer.login, MergeCheck::CurrentDelivery)
                .await?
                .is_some_and(|(number, author)| {
                    Some(number) == message.number && worker.login.eq_ignore_ascii_case(&author)
                })
            && api.issue(message).await?.is_some_and(|issue| issue.closed)
        {
            api.post_issue_comment(message, &notice.resolution).await?;
        }
        Ok(())
    }
}

struct ClosureNotice {
    blocker: String,
    resolution: String,
    outstanding: bool,
}

impl ClosureNotice {
    fn new(pr: u64, reviewer: &str, comments: &[(String, String)]) -> Self {
        let blocker = format!(
            "The reviewed head of PR #{pr} merged, but issue closure could not be confirmed. Check reviewer permissions and retry."
        );
        let resolution = format!("Closure confirmed after the reviewed merge of PR #{pr}.");
        let outstanding = comments
            .iter()
            .rev()
            .filter(|(login, _)| login.eq_ignore_ascii_case(reviewer))
            .find(|(_, body)| body == &blocker || body == &resolution)
            .is_some_and(|(_, body)| body == &blocker);
        Self {
            blocker,
            resolution,
            outstanding,
        }
    }
}

fn implementation_pr(comments: &[(String, String)], login: &str) -> Option<u64> {
    comments
        .iter()
        .rev()
        .filter(|(author, _)| author.eq_ignore_ascii_case(login))
        .find_map(|(_, body)| reference(body, "Implementation PR: #"))
}

pub(super) type Closure = (u64, Option<String>);

fn actionable(
    closed: &[Closure],
    prerequisites: &[Closure],
    ready: &[u64],
    pending: &[u64],
    changed: Option<u64>,
) -> bool {
    let relevant = closed
        .iter()
        .chain(prerequisites)
        .any(|(n, _)| changed.is_none_or(|id| id == *n));
    relevant && (!ready.is_empty() || pending.is_empty())
}

pub(super) struct RecordedMention<'a> {
    target: &'a UserRuntime,
    leading: bool,
    pub(super) mention: Mention,
    pub(super) bounds: RequestOptions,
}

#[derive(Clone, Default)]
pub(super) struct NavigatorSelection {
    agent: Option<String>,
    model: Option<String>,
}

impl NavigatorSelection {
    // Apply history as a fallback, not as an explicit adapter on this comment.
    pub(super) fn seed_discussion(self, job: &mut Job) {
        if let Some(agent) = self.agent {
            if job.mention.agent.as_ref().is_some_and(|new| new != &agent) {
                return; // A different adapter cannot inherit this model.
            }
            job.agent = agent;
        }
        if job.mention.model.is_none() {
            job.mention.model = self.model;
        }
    }
}

struct ParentUpdate {
    action: DependencyAction,
    ascension: Option<i8>,
    message: ForgeMessage,
    snapshot: String,
    key: String,
    owner: String,
    verification: Option<Box<Navigation>>,
    selection: NavigatorSelection,
}

impl Inner {
    async fn ready_prerequisites(
        &self,
        api: &dyn ForgeApi,
        task: &ForgeMessage,
    ) -> Result<Option<Vec<Issue>>> {
        let blockers = api.issues_for(task, Issues::Dependencies).await?;
        Ok(self
            .prerequisites_met(&task.repository, &blockers)
            .await?
            .then_some(blockers))
    }

    pub(super) async fn discussion_selection(
        &self,
        job: &Job,
        owner: &UserRuntime,
    ) -> Result<Option<NavigatorSelection>> {
        if !job.navigator_follow_up
            || self
                .sessions
                .try_conversation_selection(&job.message, Some(&owner.id))?
                .is_some()
        {
            return Ok(None);
        }
        let goal = job.message.conversation_message();
        if goal.forge != ForgeKind::Forgejo || goal.is_pull_request {
            return Ok(None);
        }
        let Some(goal) = goal
            .number
            .and_then(|n| self.issue_message(&goal.repository, n))
        else {
            return Ok(None);
        };
        let api = self.api_for(Some(&owner.id));
        let Some(parent) = api.issue(&goal).await? else {
            return Ok(None);
        };
        let request = IssueComment {
            id: None,
            edited: false,
            author: parent.author,
            body: parent.body,
        };
        let comments = api.issue_comments(&goal).await?;
        let handoffs = navigator::Handoff::all(&comments, &owner.login);
        Ok(Some(self.navigator_selection(
            &goal, owner, &request, &comments, &handoffs,
        )?))
    }

    // Replay only authorized, explicit selections. Changing adapters
    // clears the previous adapter's model, just as live admission does.
    fn navigator_selection(
        &self,
        message: &ForgeMessage,
        owner: &UserRuntime,
        request: &IssueComment,
        comments: &[IssueComment],
        handoffs: &[navigator::Handoff],
    ) -> Result<NavigatorSelection> {
        // The first request can select a model without naming its adapter.
        // Compare subsequent explicit choices against that effective adapter.
        let initial = self.initial_agent(&message.repository, owner)?;
        let mut selection = NavigatorSelection::default();
        let mut source = message.clone();
        for comment in std::iter::once(request).chain(comments) {
            let Some(recorded) = self.recorded_comment(&mut source, comment) else {
                continue;
            };
            if recorded.target.id != owner.id || !recorded.bounds.valid() {
                continue;
            }
            // Both legacy mentions and scheduled requests need evidence
            // of admission before they can change the recovered selection.
            if (!recorded.leading || recorded.bounds.after.is_some())
                && !handoffs.iter().any(|h| h.matches_request(&comment.body))
                && !self.delivered_request(&source, comment)?
            {
                continue;
            }
            if let Some(agent) = recorded.mention.agent {
                // Admission rejects the entire request for an unknown adapter,
                // including any accompanying model selection.
                if self.agents.get(&agent).is_err() {
                    continue;
                }
                if selection.agent.as_ref().unwrap_or(&initial) != &agent {
                    selection.model = None;
                }
                selection.agent = Some(agent);
            }
            if let Some(model) = recorded.mention.model {
                selection.model = Some(model);
            }
        }
        // Bind a model-only request to the adapter it selected, even when
        // a discussion names a different adapter before its comment is visible.
        if selection.model.is_some() && selection.agent.is_none() {
            selection.agent = Some(initial);
        }
        Ok(selection)
    }

    async fn parent_updates(
        &self,
        mut message: ForgeMessage,
        reason: Recheck<'_>,
    ) -> Result<Vec<ParentUpdate>> {
        let (changed, refresh, retry_child) = match reason {
            Recheck::Dependencies(changed) => (changed, None, None),
            Recheck::Queued(key) => (None, Some(key), None),
            Recheck::DeferredChild(number) => (None, None, Some(number)),
        };
        let Some(parent) = self
            .api_for(Some(&self.identities.default_user().id))
            .issue(&message)
            .await?
        else {
            return Ok(vec![]);
        };
        let [login] = parent.assignees.as_slice() else {
            return Ok(vec![]);
        };
        let Some(owner) = self.identities.by_login(login) else {
            return Ok(vec![]);
        };
        if parent.closed
            || (retry_child.is_some() && owner.role != UserRole::Orchestrator)
            || !matches!(
                owner.role,
                UserRole::Orchestrator | UserRole::Planner | UserRole::Navigator
            )
            || self.policy.is_ignored(login)
        {
            return Ok(vec![]);
        }
        // A live turn may be between assigning a gap and posting its
        // comment. Re-read the whole parent once that turn has settled.
        // The turn's own queued job refresh must still run immediately.
        if owner.role == UserRole::Orchestrator && refresh.is_none() {
            let key = SessionStore::key(&message, Some(&owner.id));
            let mut active = self.active.lock().expect("active run mutex poisoned");
            if let Some(run) = active.get_mut(&key) {
                if let Some(recheck) = run.recheck_parent.take() {
                    let _ = recheck.send(message);
                }
                return Ok(vec![]);
            }
        }
        let api = self.api_for(Some(&owner.id));
        let dependencies = api.issues_for(&message, Issues::Dependencies).await?;
        if dependencies.is_empty() {
            return Ok(vec![]);
        }
        let comments = api.issue_comments(&message).await?;
        let handoffs = if owner.role == UserRole::Navigator {
            navigator::Handoff::all(&comments, login)
        } else {
            vec![]
        };
        let plan = if handoffs.is_empty() {
            let Some(plan) = self
                .ready_plan(&message, &parent, owner, &comments, dependencies)
                .await?
            else {
                return Ok(vec![]);
            };
            plan
        } else {
            // Recorded Navigator work can only resume verification. Check the
            // original request against each delivery below, even on refresh.
            handoff::Plan {
                children: dependencies,
                prerequisites: vec![],
                ascension: self.sessions.workflow_ascension(&message)?,
            }
        };
        // Closing a prerequisite can unblock the entire nested plan. Recheck
        // all children, without counting the prerequisite as completed work
        // or changing the deduplication key for the same set of children.
        let changed = changed.filter(|n| !plan.prerequisites.iter().any(|p| p.number == *n));
        // Only reconciliation releases children. Refreshing a queued job
        // (including a pre-upgrade dispatch) must never perform forge writes.
        if owner.role == UserRole::Orchestrator && plan.children.iter().any(|d| !d.closed) {
            if refresh.is_none() {
                self.release_children(&message, owner, &plan.children, changed, retry_child)
                    .await;
            }
            return Ok(vec![]);
        }
        if retry_child.is_some() {
            return Ok(vec![]);
        }
        let mut closed = Vec::new();
        let mut ready = Vec::new();
        let mut pending = Vec::new();
        let mut prerequisites = Vec::new();
        let mut paused = None;
        let mut awaiting_assignment = None;
        for child in plan.children {
            if child.closed {
                // A failed review holds this branch and final acceptance.
                // Independent children can still become ready.
                match self.verified_dependency(&message.repository, &child).await {
                    Ok(true) => {
                        closed.push((child.number, child.closed_at));
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(%error, number=child.number, "unverified dependency")
                    }
                    Ok(false) => {}
                }
            } else if let Some(handoff) = handoffs.iter().find(|h| h.work == child.number)
                && let Some(work) = self.issue_message(&message.repository, child.number)
                && handoff
                    .paused(api.as_ref(), &work, login, &comments)
                    .await?
            {
                // The assigned successor cannot close until its dispatch.
                // Only its own predecessors may verify through this pause.
                if paused.replace(handoff).is_some() {
                    return Ok(vec![]);
                }
                continue;
            } else if child.assignees.is_empty()
                && let Some(task) = self.issue_message(&message.repository, child.number)
            {
                for h in &handoffs {
                    if !navigator::Handoff::superseded(h.work, &handoffs)
                        && h.awaiting_assignment(api.as_ref(), &message, &task, login, &comments)
                            .await?
                    {
                        if awaiting_assignment.replace((h, child.number)).is_some() {
                            return Ok(vec![]);
                        }
                        break;
                    }
                }
                if awaiting_assignment.is_some_and(|(_, work)| work == child.number) {
                    continue;
                }
                match self.ready_prerequisites(api.as_ref(), &task).await {
                    Ok(Some(blockers)) => {
                        prerequisites.extend(blockers.into_iter().map(|d| (d.number, d.closed_at)));
                        ready.push(child.number);
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(%error, number=child.number, "cannot verify prerequisites")
                    }
                    Ok(None) => {}
                }
            }
            pending.push(child.number);
        }
        if !actionable(&closed, &prerequisites, &ready, &pending, changed) {
            return Ok(vec![]);
        }
        closed.sort_unstable();
        prerequisites.sort_unstable();
        ready.sort_unstable();
        pending.sort_unstable();
        let (action, label) = if ready.is_empty() {
            (DependencyAction::Accept, "accept")
        } else {
            (DependencyAction::Dispatch, "dispatch")
        };
        message.title = parent.title;
        let done: Vec<_> = closed.iter().map(|(n, _)| *n).collect();
        let update = |mut message: ForgeMessage, key, snapshot: String, verification| {
            message.author = AUTO_TRIGGER_AUTHOR.into();
            message.body = format!("{} {snapshot}", owner.trigger());
            ParentUpdate {
                action,
                ascension: plan.ascension,
                message,
                snapshot,
                key,
                owner: owner.id.clone(),
                verification,
                selection: NavigatorSelection::default(),
            }
        };
        if !handoffs.is_empty() {
            // Assignment alone is not authorization. Require the exact request
            // and recheck its author and recipient under the current policy.
            let request = IssueComment {
                id: None,
                edited: false,
                author: parent.author,
                body: parent.body,
            };
            let mut updates = Vec::new();
            if !ready.is_empty() {
                return Ok(updates);
            }
            let selection = if refresh.is_none()
                && self
                    .sessions
                    .try_conversation_selection(&message, Some(&owner.id))?
                    .is_none()
            {
                self.navigator_selection(&message, owner, &request, &comments, &handoffs)?
            } else {
                NavigatorSelection::default()
            };
            let (pending_work, chain) = match (paused, awaiting_assignment) {
                (Some(_), Some(_)) => return Ok(updates),
                (Some(h), None) => (Some(h.work), h.predecessors(&handoffs).unwrap_or_default()),
                (None, Some((h, number))) => {
                    let mut chain = h.predecessors(&handoffs).unwrap_or_default();
                    chain.push(h);
                    (Some(number), chain)
                }
                (None, None) => (None, vec![]),
            };
            for mut handoff in handoffs.iter().cloned() {
                let work = handoff.work;
                let dispatch = paused.is_some_and(|h| h.work == work);
                let snapshot = handoff.snapshot(&handoffs, &closed);
                let delivery = if dispatch {
                    format!("dispatch:{work}:{closed:?}")
                } else if let Some(snapshot) = &snapshot
                    && (pending_work.is_none() || chain.iter().any(|h| h.work == work))
                {
                    format!("{work}:{}", snapshot.stamp)
                } else {
                    continue;
                };
                let key = format!(
                    "navigator:{}:{}:{}:{delivery}",
                    message.repository.to_lowercase(),
                    parent.number,
                    owner.id
                );
                // A queued check can only run for the same chain of closures.
                // Leave siblings and newer closures to their own jobs.
                if refresh.is_some_and(|expected| expected != key) {
                    continue;
                }
                let Some((body, recorded)) = std::iter::once(&request)
                    .chain(comments.iter())
                    .filter(|comment| handoff.matches_request(&comment.body))
                    .find_map(|IssueComment { author, body, .. }| {
                        let recorded = self.recorded_mention(&mut message, author, body)?;
                        (recorded.target.id == owner.id).then_some((body, recorded))
                    })
                else {
                    continue;
                };
                message.body.clone_from(body);
                let offset = recorded.mention.ascension;
                // Refresh runs in handoff order on the parent queue. Defer
                // even the verdict until all predecessors pass, since a
                // satisfied final step can otherwise close a changed round.
                if refresh.is_some() && !handoff.reconcile(&handoffs, &comments, login, &closed) {
                    continue;
                }
                let superseded = navigator::Handoff::superseded(work, &handoffs);
                let nav = if dispatch {
                    let Some(nav) =
                        handoff.resume_dispatch(message.clone(), recorded.bounds, closed.clone())
                    else {
                        continue;
                    };
                    nav
                } else if let Some(snapshot) = snapshot {
                    match handoff
                        .verification(api.as_ref(), login, &message, &comments, snapshot, recorded)
                        .await
                    {
                        Ok(Some(mut nav)) => {
                            nav.paused_successor = pending_work;
                            nav
                        }
                        Ok(None) => continue,
                        Err(error) => {
                            tracing::warn!(%error, work, "cannot verify Navigator handoff");
                            continue;
                        }
                    }
                } else {
                    continue;
                };
                if nav.resuming() && superseded {
                    continue;
                }
                let snapshot = format!("Delegated work #{work}. Closed dependencies {done:?}.");
                let mut delivery = update(message.clone(), key, snapshot, Some(Box::new(nav)));
                delivery.ascension = delivery.ascension.or(offset);
                delivery.selection = selection.clone();
                updates.push(delivery);
            }
            return Ok(updates);
        }
        // A missing handoff must not downgrade verification to a legacy
        // acceptance prompt that allows the agent to close the goal itself.
        if refresh.is_some_and(|key| key.starts_with("navigator:")) {
            return Ok(vec![]);
        }
        let mut key = format!(
            "dependencies:{}:{}:{}:{label}:{closed:?}:{prerequisites:?}:{ready:?}:{pending:?}",
            message.repository.to_lowercase(),
            parent.number,
            owner.id
        );
        if owner.role == UserRole::Orchestrator {
            // A setup error gets one report per graph, without consuming
            // acceptance. A queued job can switch receipts after a restart
            // only if the underlying graph still matches.
            const MISSING_TARGETS: &str = ":missing-targets";
            if refresh.is_some_and(|expected| {
                expected.strip_suffix(MISSING_TARGETS).unwrap_or(expected) != key
            }) {
                return Ok(vec![]);
            }
            if self.identities.orchestrator_targets(owner, true).is_err() {
                // Losing a target after acceptance needs no new report.
                if refresh.is_none() && self.auto.is_seen(&key)? {
                    return Ok(vec![]);
                }
                key.push_str(MISSING_TARGETS);
            }
        }
        let snapshot = match action {
            DependencyAction::Accept => format!("Closed dependencies {done:?}."),
            DependencyAction::Dispatch => format!(
                "Closed dependencies {done:?}. Ready and unassigned {ready:?}. Still pending {pending:?}."
            ),
        };
        Ok(vec![update(message, key, snapshot, None)])
    }

    /// Regenerate the snapshot after a queue hold or restart. Never
    /// transfer a persisted job's credentials or model to another owner.
    pub(super) async fn refresh_update(&self, job: &mut Job) -> Result<Option<DependencyAction>> {
        let Some(message) = job
            .message
            .number
            .and_then(|n| self.issue_message(&job.message.repository, n))
        else {
            return Ok(None);
        };
        let Some(update) = self
            .parent_updates(
                message,
                Recheck::Queued(job.auto_key.as_deref().unwrap_or_default()),
            )
            .await?
            .pop()
        else {
            return Ok(None);
        };
        if job.user_id.as_ref() != Some(&update.owner) {
            return Ok(None);
        }
        job.message = update.message;
        job.mention.message = update.snapshot;
        // Recover from the fresh graph without saving a historical offset as
        // a new conversation preference when the automatic job is enqueued.
        if let Some(offset) = update.ascension {
            job.mention.ascension = Some(offset).filter(|n| *n != 0);
        }
        if job.auto_key.as_ref() != Some(&update.key) {
            // Serialize the replacement with admission. A poll may already
            // have queued this snapshot, in which case its job wins.
            let _accepted = self.accepted.lock().expect("delivery mutex poisoned");
            if self.auto.is_seen(&update.key)? {
                return Ok(None);
            }
            let mut refreshed = job.clone();
            refreshed.auto_key = Some(update.key);
            self.sessions
                .refresh_job(&refreshed, job.auto_key.as_deref())?;
            *job = refreshed;
        }
        if let Some(nav) = update.verification {
            nav.attach_verification(job);
        }
        Ok(Some(update.action))
    }

    fn issue_message(&self, repo: &str, number: u64) -> Option<ForgeMessage> {
        if !self.policy.workflow_enabled(repo) {
            return None;
        }
        self.agent_message(repo, number)
    }

    pub(super) fn agent_message(&self, repo: &str, number: u64) -> Option<ForgeMessage> {
        let mut parts = repo.split('/');
        for part in [parts.next()?, parts.next()?] {
            if matches!(part, "" | "." | "..")
                || !part
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_.".contains(c))
            {
                return None;
            }
        }
        if parts.next().is_some() || number == 0 {
            return None;
        }
        let base = self
            .config
            .forges
            .forgejo
            .as_ref()?
            .web_base()
            .trim_end_matches('/');
        let message = ForgeMessage {
            repository: repo.into(),
            number: Some(number),
            location: format!("{base}/{repo}/issues/{number}").parse().ok()?,
            forge: ForgeKind::Forgejo,
            author: self.identities.default_user().login.clone(),
            body: String::new(),
            event: UPDATE.into(),
            is_pull_request: false,
            comment_id: None,
            review_id: None,
            linked_issue: None,
            title: None,
            reply_target: Default::default(),
        };
        self.policy.authorize_with_agent(&message, true).ok()?;
        Some(message)
    }

    // Outstanding legacy work still requires a verified reviewed merge.
    async fn verified_dependency(&self, repo: &str, child: &Issue) -> Result<bool> {
        let worker = self.identities.default_user();
        let Some(reviewer) = self.identities.reviewer_for(&worker.login) else {
            return Ok(true);
        };
        // A peer handoff can require this read even outside the scope of
        // automatic issue reconciliation. Reassignment does not erase evidence.
        let Some(message) = self.agent_message(repo, child.number) else {
            return Ok(false);
        };
        let api = self.api_for(Some(&reviewer.id));
        let Some(pr) = implementation_pr(&api.conversation(&message).await?, &worker.login) else {
            return Ok(true);
        };
        Ok(api
            .approved_merge(&message, pr, &reviewer.login, MergeCheck::ClosedDependency)
            .await?
            .is_some_and(|(number, author)| {
                number == child.number && worker.login.eq_ignore_ascii_case(&author)
            }))
    }

    pub(super) async fn prerequisites_met(
        &self,
        repo: &str,
        dependencies: &[Issue],
    ) -> Result<bool> {
        self.prerequisites_met_except(repo, dependencies, &HashSet::new())
            .await
    }

    async fn prerequisites_met_except(
        &self,
        repo: &str,
        dependencies: &[Issue],
        deferred: &HashSet<u64>,
    ) -> Result<bool> {
        for dependency in dependencies {
            if deferred.contains(&dependency.number) {
                continue;
            }
            if !dependency.closed || !self.verified_dependency(repo, dependency).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn check_assignment_parent(&self, job: &Job, user: &UserRuntime) -> Result<()> {
        let api = self.api_for(job.user_id.as_deref());
        let same_account = user.login.eq_ignore_ascii_case(&job.message.author);
        if self.requester_role(&job.message) == Some(UserRole::Orchestrator)
            && !self.has_coordination_parent(
                &api.issues_for(&job.message, Issues::Dependents).await?,
                &job.message,
                same_account.then_some(job.message.body.as_str()),
            )
        {
            return Err(BotError::ForgeApi(
                "missing coordination parent dependency".into(),
            ));
        }
        Ok(())
    }

    /// Check the actual destination just before a queued handoff runs. A
    /// delayed delivery may now point to a closed or reassigned issue.
    pub(super) async fn assignment_ready(&self, job: &Job, user: &UserRuntime) -> Result<bool> {
        let api = self.api_for(job.user_id.as_deref());
        let same_account = user.login.eq_ignore_ascii_case(&job.message.author);
        if same_account && (user.role != UserRole::Orchestrator || user.token.is_none()) {
            return Ok(false);
        }
        let Some(issue) = api.issue(&job.message).await? else {
            return Ok(!same_account && job.after.is_none());
        };
        if issue.closed {
            return Ok(false);
        }
        self.check_assignment_parent(job, user).await?;
        let dependencies = api.issues_for(&job.message, Issues::Dependencies).await?;
        if !issue.assigned_to(&user.login)
            || !self
                .prerequisites_met(&job.message.repository, &dependencies)
                .await?
        {
            return Err(BotError::ForgeApi(
                "incorrect assignment or incomplete prerequisites".into(),
            ));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{dispatcher_for, explicit_config};
    use super::*;

    #[test]
    fn only_relevant_closures_release_a_wave_or_final_acceptance() {
        let closed = [(2, Some("2026-12-16T00:00:00Z".into()))];
        assert!(!actionable(&[], &[], &[3], &[], None));
        assert!(!actionable(&closed, &[], &[], &[3], Some(2)));
        assert!(!actionable(&closed, &[], &[3], &[], Some(4)));
        assert!(actionable(&[], &closed, &[3], &[4], Some(2)));
        assert!(actionable(&closed, &[], &[], &[], None));
    }

    #[test]
    fn only_reviewer_comments_on_the_matching_delivery_settle_a_blocker() {
        let current = ClosureNotice::new(7, "review", &[]);
        let other = ClosureNotice::new(8, "review", &[]);
        let mut comments = vec![("other".into(), current.blocker.clone())];
        assert!(!ClosureNotice::new(7, "review", &comments).outstanding);
        comments.extend([
            ("Review".into(), current.blocker),
            ("review".into(), other.resolution),
            ("other".into(), current.resolution.clone()),
        ]);
        assert!(ClosureNotice::new(7, "review", &comments).outstanding);
        comments.push(("review".into(), current.resolution));
        assert!(!ClosureNotice::new(7, "review", &comments).outstanding);
    }

    #[test]
    fn latest_worker_link_is_distinct_from_comments_and_parent_links() {
        let comments = [
            ("worker".into(), "Implementation PR: #5".into()),
            (
                "WORKER".into(),
                "Checks passed.\nImplementation PR: #8".into(),
            ),
            ("human".into(), "Implementation PR: #9".into()),
            ("worker".into(), "See parent #12".into()),
        ];
        assert_eq!(implementation_pr(&comments, "worker"), Some(8));
        assert_eq!(implementation_pr(&comments, "unknown"), None);
        assert_eq!(
            reference(
                "Implementation issue: #3\nImplementation issue: #4",
                "Implementation issue: #"
            ),
            None
        );
        assert_eq!(
            reference("Implementation issue: #0", "Implementation issue: #"),
            None
        );
    }

    #[tokio::test]
    async fn restrict_graph_reads_to_valid_allowed_repository_and_issue() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = explicit_config(dir.path());
        cfg.forges.forgejo.as_mut().unwrap().base_url = "https://forge.test".into();
        cfg.policy.allow_all = false;
        cfg.policy.allowed_repos = vec!["o/r".into()];
        let dispatcher = dispatcher_for(cfg, dir.path());
        for repo in [
            "other/repo",
            "o/r/other",
            "o/..",
            "o/%2f",
            "o/r?x=1",
            "o",
            "/r",
        ] {
            assert!(dispatcher.inner.issue_message(repo, 7).is_none(), "{repo}");
        }
        assert!(dispatcher.inner.issue_message("o/r", 0).is_none());
        let target = dispatcher.inner.issue_message("o/r", 7).unwrap();
        assert_eq!(target.location.as_str(), "https://forge.test/o/r/issues/7");
        assert!(!target.is_pull_request);
    }
}
