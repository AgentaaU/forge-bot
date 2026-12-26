//! A request-local snapshot. Keep only the public fields used by the page.
use std::collections::{BTreeMap, BTreeSet};

use super::{ThreadState, ThreadStatus, conversation_key, escape_html, thread_query};
use crate::forge::ForgeMessage;
use crate::forge_api::Issue;
use crate::session::SessionStore;

pub(crate) enum Unavailable {
    Unsupported,
    Unlinked,
    Lookup,
}

pub(crate) type RunningAgents = BTreeMap<String, Vec<String>>;

/// Cross-repository PR links can spell the issue repository differently.
/// Fold only that part for graph lookups, leaving session keys intact.
fn agent_key(key: &str) -> String {
    let key = conversation_key(key);
    match key
        .strip_prefix("forgejo:")
        .and_then(|rest| rest.split_once(':'))
    {
        Some((repo, object)) => format!("forgejo:{}:{object}", repo.to_ascii_lowercase()),
        None => key.to_owned(),
    }
}

/// Users have separate sessions, but linked PRs share the issue's conversation.
pub(crate) fn running_agents(threads: &[ThreadStatus]) -> RunningAgents {
    let mut running = RunningAgents::new();
    for thread in threads.iter().filter(|t| t.state == ThreadState::Running) {
        let label = match &thread.worker {
            Some(worker) => format!("@{worker} ({})", thread.agent),
            None => thread.agent.clone(),
        };
        running
            .entry(agent_key(&thread.key))
            .or_default()
            .push(label);
    }
    running
}

pub(crate) struct Node {
    key: String,
    title: String,
    location: String,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Graph {
    pub nodes: BTreeMap<u64, Node>,
    /// (dependent, prerequisite)
    pub edges: BTreeSet<(u64, u64)>,
    pub incomplete: bool,
}

impl Graph {
    pub fn add_issue(&mut self, issue: Issue, message: &ForgeMessage) {
        self.nodes.insert(
            issue.number,
            Node {
                key: agent_key(&SessionStore::key(message, None)),
                title: issue.title.unwrap_or_default(),
                location: message.location.to_string(),
                closed: issue.closed,
            },
        );
    }

    fn cards(&self, selected: Option<u64>, running: &RunningAgents) -> String {
        // Place parents above prerequisites. If a cycle prevents progress,
        // start a row with one remaining issue and keep the back edge.
        let mut remaining: BTreeSet<_> = self.nodes.keys().copied().collect();
        let mut html = String::new();
        while let Some(&first) = remaining.first() {
            let mut row = remaining.clone();
            for &(from, to) in &self.edges {
                if remaining.contains(&from) {
                    row.remove(&to);
                }
            }
            if row.is_empty() {
                row.insert(first);
            }
            html.push_str("<div class=\"dependency-row\">");
            for number in row {
                remaining.remove(&number);
                let node = &self.nodes[&number];
                let agents = running
                    .get(&node.key)
                    .map(|labels| format!("Running · {}", labels.join(", ")))
                    .unwrap_or_default();
                let targets: Vec<_> = self
                    .edges
                    .range((number, 0)..=(number, u64::MAX))
                    .map(|(_, to)| format!("#{to}"))
                    .collect();
                let depends = if targets.is_empty() {
                    String::new()
                } else {
                    format!("Depends on {}", targets.join(", "))
                };
                html.push_str(&format!(
                    include_str!("../../../web/dependency-node.html"),
                    number = number,
                    targets = targets.join(" "),
                    current = if selected == Some(number) {
                        " aria-current=\"true\""
                    } else {
                        ""
                    },
                    location = escape_html(&node.location),
                    title = escape_html(&node.title),
                    state = if node.closed { "closed" } else { "open" },
                    agents = escape_html(&agents),
                    depends = depends,
                ));
            }
            html.push_str("</div>");
        }
        html
    }
}

pub(crate) fn render(
    thread: &ThreadStatus,
    result: Result<Graph, Unavailable>,
    running: &RunningAgents,
) -> String {
    let message = match &result {
        Err(Unavailable::Unsupported) => "This forge does not support issue dependency graphs.",
        Err(Unavailable::Unlinked) => "This pull request has no linked issue.",
        Err(Unavailable::Lookup) => "Could not load the issue for this thread.",
        Ok(graph) if graph.incomplete => {
            "Incomplete graph. Some relationships could not be loaded or exceeded the graph limits."
        }
        Ok(graph) if graph.edges.is_empty() => "This issue has no dependencies or dependents.",
        Ok(_) => "",
    };
    let cards = result
        .map(|graph| graph.cards(thread.number, running))
        .unwrap_or_default();
    format!(
        include_str!("../../../web/dependencies.html"),
        repository = escape_html(&thread.repository),
        query = thread_query(thread),
        message = message,
        cards = cards,
        script = include_str!("../../../web/dependencies.js"),
    )
}
