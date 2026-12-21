//! A request-local snapshot. Keep only the public fields used by the page.
use std::collections::{BTreeMap, BTreeSet};

use super::{ThreadStatus, escape_html, thread_query};
use crate::forge_api::Issue;

pub(crate) enum Unavailable {
    Unsupported,
    Unlinked,
    Lookup,
}

pub(crate) struct Node {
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
    pub fn add_issue(&mut self, issue: Issue, location: &url::Url) {
        self.nodes.insert(
            issue.number,
            Node {
                title: issue.title.unwrap_or_default(),
                location: location.to_string(),
                closed: issue.closed,
            },
        );
    }

    fn cards(&self, selected: Option<u64>) -> String {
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
                    depends = depends,
                ));
            }
            html.push_str("</div>");
        }
        html
    }
}

pub(crate) fn render(thread: &ThreadStatus, result: Result<Graph, Unavailable>) -> String {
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
        .map(|graph| graph.cards(thread.number))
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
