//! Follow the native task graph without crossing into a delegated plan.
use super::*;

impl Inner {
    fn graph_task(&self, repo: &str, number: u64) -> Result<ForgeMessage> {
        self.agent_message(repo, number)
            .ok_or_else(|| BotError::ForgeApi("cannot verify task graph".into()))
    }

    // Forgejo relation listings can omit the author. Never treat an incomplete
    // listing as proof that a task is outside the plan.
    async fn task_author(&self, api: &dyn ForgeApi, repo: &str, issue: &mut Issue) -> Result<()> {
        if issue.author.is_empty() {
            *issue = api
                .issue(&self.graph_task(repo, issue.number)?)
                .await?
                .filter(|full| !full.author.is_empty())
                .ok_or_else(|| BotError::ForgeApi("missing task author".into()))?;
        }
        Ok(())
    }

    // Begin with the direct children authorized by the coordinator's timeline.
    // Walk through closed tasks too: acceptance must verify indirect merges.
    pub(in crate::session::queue) async fn expand_children(
        &self,
        api: &dyn ForgeApi,
        parent: &ForgeMessage,
        owner: &str,
        children: &mut Vec<Issue>,
        prerequisites: &[Issue],
    ) -> Result<()> {
        let Some(root) = parent.number else {
            return Ok(());
        };
        let repo = &parent.repository;
        let mut seen: HashSet<_> = children
            .iter()
            .chain(prerequisites)
            .map(|i| i.number)
            .collect();
        let mut index = 0;
        while index < children.len() {
            let child = &mut children[index];
            index += 1;
            self.task_author(api, repo, child).await?;
            if child.number <= root || !child.author.eq_ignore_ascii_case(owner) {
                continue;
            }
            let task = self.graph_task(repo, child.number)?;
            let mut links = None;
            for mut next in api.issues_for(&task, Issues::Dependencies).await? {
                if next.number <= root || seen.contains(&next.number) {
                    continue;
                }
                self.task_author(api, repo, &mut next).await?;
                if !next.author.eq_ignore_ascii_case(owner) {
                    continue;
                }
                let owned = match &links {
                    Some(links) => links,
                    None => links.insert(api.task_prerequisites(&task, owner).await?),
                };
                if owned.contains(&next.number) {
                    seen.insert(next.number);
                    children.push(next);
                }
            }
        }
        Ok(())
    }

    // A sibling on a path is not itself a coordination parent, even when it
    // happens to be assigned to the same account. Only return the endpoints.
    pub(in crate::session::queue) async fn coordination_parents(
        &self,
        api: &dyn ForgeApi,
        task: &ForgeMessage,
    ) -> Result<Vec<Issue>> {
        self.upstream(api, task, false).await
    }

    // A close also wakes direct dependents: a delegated task can be waiting
    // on a sibling without being authorized to dispatch that sibling.
    pub(super) async fn upstream(
        &self,
        api: &dyn ForgeApi,
        task: &ForgeMessage,
        wake: bool,
    ) -> Result<Vec<Issue>> {
        let repo = &task.repository;
        let mut direct = api.issues_for(task, Issues::Dependents).await?;
        for issue in &mut direct {
            self.task_author(api, repo, issue).await?;
        }
        if !direct.iter().any(|issue| {
            self.identities
                .by_login(&issue.author)
                .is_some_and(|u| u.role == UserRole::Orchestrator)
        }) {
            return Ok(direct);
        }
        let child = api
            .issue(task)
            .await?
            .filter(|issue| !issue.author.is_empty())
            .ok_or_else(|| BotError::ForgeApi("missing task author".into()))?;
        let owner = &child.author;
        let Some(coordinator) = self
            .identities
            .by_login(owner)
            .filter(|u| u.role == UserRole::Orchestrator)
        else {
            return Ok(direct);
        };
        let mut parents = Vec::new();
        let mut pending = vec![(child.number, direct)];
        let mut visited = HashSet::from([child.number]);
        let mut links = HashMap::new();
        let mut checked = HashSet::new();
        while let Some((number, dependents)) = pending.pop() {
            for mut dependent in dependents {
                self.task_author(api, repo, &mut dependent).await?;
                let next = self.graph_task(repo, dependent.number)?;
                if dependent.author.eq_ignore_ascii_case(owner) {
                    let owned = match links.entry(dependent.number) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(api.task_prerequisites(&next, owner).await?)
                        }
                    };
                    if owned.contains(&number) {
                        if visited.insert(dependent.number) {
                            pending.push((
                                dependent.number,
                                api.issues_for(&next, Issues::Dependents).await?,
                            ));
                        }
                        if wake && number == child.number {
                            parents.push(dependent);
                        }
                        continue;
                    }
                }
                if number == child.number {
                    parents.push(dependent);
                    continue;
                }
                if dependent.number >= child.number
                    || dependent.closed
                    || !dependent.assigned_to(owner)
                    || !checked.insert(dependent.number)
                {
                    continue;
                }
                // A live path can now start at an external prerequisite. Rebuild
                // the coordinator's current plan just as we do before dispatch.
                // Nested checks recurse only to strictly older issue numbers.
                if wake
                    || Box::pin(self.handoff_authority(&next, coordinator, task))
                        .await?
                        .is_some()
                {
                    parents.push(dependent);
                }
            }
        }
        Ok(parents)
    }
}
