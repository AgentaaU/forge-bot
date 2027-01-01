//! A read-only snapshot of every conversation the bot is tracking.
//!
//! Running and queued work takes priority. The dispatcher checks inactive
//! issue mentions against the forge before marking a responsible row zombie.

pub(crate) mod dependencies;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::Job;
use super::store::Session;
use crate::agent::{ContextUsage, LiveOutput, TokenUsage};

/// What a conversation is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    /// An agent is working on the thread.
    Running,
    /// A mention is waiting for a free worker or for the current run to end.
    Queued,
    /// A dispatched issue is still open with no work in flight.
    Zombie,
    /// No active work or verified outstanding issue mention.
    Idle,
}

impl ThreadState {
    /// Lower-case label used by the HTML page and the JSON payload.
    pub fn label(self) -> &'static str {
        match self {
            ThreadState::Running => "running",
            ThreadState::Queued => "queued",
            ThreadState::Zombie => "zombie",
            ThreadState::Idle => "idle",
        }
    }

    pub(crate) fn active(self) -> bool {
        matches!(self, Self::Running | Self::Queued)
    }

    /// Sort weight: active threads come before idle ones.
    fn rank(self) -> u8 {
        match self {
            ThreadState::Running => 0,
            ThreadState::Queued => 1,
            ThreadState::Zombie => 2,
            ThreadState::Idle => 3,
        }
    }
}

/// One row of the status page.
#[derive(Debug, Clone, Serialize)]
pub struct ThreadStatus {
    /// Stable conversation key, e.g. `forgejo:owner/repo:issue:12`.
    pub key: String,
    pub repository: String,
    /// Canonical forge URL of the issue or pull request.
    pub location: String,
    pub number: Option<u64>,
    /// `issue` or `pull_request`.
    pub thread_type: String,
    pub state: ThreadState,
    /// Agent currently running, next to run, or the one that ran last.
    pub agent: String,
    /// Forge account working on this conversation, when known.
    pub worker: Option<String>,
    /// Model reported by the active or most recent run, if known.
    pub model: Option<String>,
    /// Effective reasoning effort of the active or most recent run, if known.
    pub effort: Option<String>,
    /// Prompt-cache usage reported by the active or most recent run.
    pub cache: Option<TokenUsage>,
    /// Share of the model window occupied at the latest reported call.
    pub context_percent: Option<f64>,
    /// Completed context compressions in the same attempt.
    pub context_compressions: Option<u64>,
    /// Estimated share of that window used by the latest prompt's fixed text.
    pub preset_context_percent: Option<f64>,
    /// Follow-up mentions waiting behind the current run.
    pub queued: usize,
    /// Issue this queued delivery is waiting for, independent of native links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Total number of runs recorded for the conversation.
    pub runs: usize,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// When the in-flight run started, if any.
    pub running_since: Option<DateTime<Utc>>,
    /// Whether the most recent finished run succeeded.
    pub last_success: Option<bool>,
    pub last_summary: Option<String>,
    pub last_finished_at: Option<DateTime<Utc>>,
}

/// Build the status snapshot from persisted sessions and pending jobs.
///
/// `pending` is expected to be ordered oldest-first, as returned by
/// [`SessionStore::pending_jobs`](super::SessionStore::pending_jobs); the first
/// pending job of a conversation is the one a worker picks up next.
pub fn snapshot(sessions: Vec<Session>, pending: Vec<Job>) -> Vec<ThreadStatus> {
    let mut pending_by_key: HashMap<String, Vec<Job>> = HashMap::new();
    for job in pending {
        pending_by_key
            .entry(job.session_key())
            .or_default()
            .push(job);
    }

    let mut threads = Vec::with_capacity(sessions.len() + pending_by_key.len());
    let mut seen = HashSet::new();

    for session in sessions {
        seen.insert(session.key.clone());
        let waiting = pending_by_key.remove(&session.key).unwrap_or_default();
        threads.push(from_session(session, waiting));
    }

    // A mention can be queued before its session exists: the dispatcher only
    // creates the session when a worker picks the job up, so a thread can wait
    // in the queue with no run records at all.
    for (key, mut waiting) in pending_by_key {
        let first = waiting.remove(0);
        let canonical = first.message.conversation_message();
        let updated_at = waiting
            .last()
            .map_or(first.created_at, |job| job.created_at);
        threads.push(ThreadStatus {
            key,
            repository: canonical.repository,
            location: canonical.location.to_string(),
            number: canonical.number,
            thread_type: thread_type(canonical.is_pull_request).to_owned(),
            state: ThreadState::Queued,
            agent: first.agent.clone(),
            worker: first.user_id.clone(),
            model: None,
            effort: None,
            cache: None,
            context_percent: None,
            context_compressions: None,
            preset_context_percent: None,
            queued: waiting.len() + 1,
            after: first
                .after
                .or_else(|| waiting.iter().find_map(|job| job.after)),
            runs: 0,
            created_at: first.created_at,
            updated_at,
            running_since: None,
            last_success: None,
            last_summary: None,
            last_finished_at: None,
        });
    }

    sort_threads(&mut threads);
    threads
}

pub(super) fn sort_threads(threads: &mut [ThreadStatus]) {
    threads.sort_by(|a, b| {
        a.state
            .rank()
            .cmp(&b.state.rank())
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.key.cmp(&b.key))
    });
}

fn from_session(session: Session, waiting: Vec<Job>) -> ThreadStatus {
    let running = session.runs.last().filter(|run| run.finished_at.is_none());
    let last = session
        .runs
        .iter()
        .rev()
        .find(|run| run.finished_at.is_some());
    let latest = running.or(last);
    let (number, thread_type) = key_parts(&session.key);

    let (state, agent, running_since) = match running {
        Some(run) => (
            ThreadState::Running,
            run.agent.clone(),
            Some(run.started_at),
        ),
        None if !waiting.is_empty() => (ThreadState::Queued, waiting[0].agent.clone(), None),
        None => (
            ThreadState::Idle,
            last.map_or_else(|| session.agent.clone(), |run| run.agent.clone()),
            None,
        ),
    };

    // While a run is in flight its own job is still pending, so it must
    // not be counted as a follow-up waiting behind it.
    let queued = waiting.len().saturating_sub(usize::from(running.is_some()));

    ThreadStatus {
        worker: split_user_key(&session.key).map(|(user, _)| user.to_owned()),
        key: session.key,
        repository: session.repository,
        location: session.location,
        number,
        thread_type,
        state,
        agent,
        model: latest.and_then(|run| run.model.clone()),
        effort: latest.and_then(|run| run.effort.clone()),
        cache: latest.and_then(|run| run.cache),
        context_percent: latest.and_then(|run| run.context_usage?.percent()),
        context_compressions: latest.and_then(|run| run.context_compressions),
        preset_context_percent: latest.and_then(|run| {
            ContextUsage {
                used: run.preset_tokens?,
                capacity: run.context_usage?.capacity,
            }
            .percent()
        }),
        queued,
        after: waiting
            .iter()
            .filter(|job| running.is_none_or(|r| r.job_id != job.id))
            .find_map(|job| job.after),
        runs: session.runs.len(),
        created_at: session.created_at,
        updated_at: session.updated_at,
        running_since,
        last_success: last.and_then(|run| run.success),
        last_summary: last.and_then(|run| run.summary.clone()),
        last_finished_at: last.and_then(|run| run.finished_at),
    }
}

/// Split a user-scoped session key into its agent user ID and conversation key.
pub(super) fn split_user_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("user:")?.split_once(':')
}

pub(crate) fn conversation_key(key: &str) -> &str {
    split_user_key(key).map_or(key, |(_, rest)| rest)
}

/// Recover the issue/PR number and kind from a session key, which is the only
/// place the persisted session keeps them. A per-user key is prefixed with
/// `user:<id>:`, which is stripped first. Falls back to a plain issue when the
/// key is not in the expected `forge:repository:kind:number` shape.
fn key_parts(key: &str) -> (Option<u64>, String) {
    let parts: Vec<&str> = conversation_key(key).splitn(4, ':').collect();
    match parts.as_slice() {
        [_, _, kind, number] => (number.parse().ok(), thread_type(*kind == "pr").to_owned()),
        _ => (None, "issue".to_owned()),
    }
}

fn thread_type(is_pull_request: bool) -> &'static str {
    if is_pull_request {
        "pull_request"
    } else {
        "issue"
    }
}

/// Point a status link at the public web base when the stored location was
/// built from an internal API base (for example loopback).
///
/// Locations captured from webhook payloads already carry the public
/// `html_url`; this rewrites the ones the bot built from `base_url` so every
/// row on the status page is clickable from a browser.
pub fn public_location(location: &str, api_base: &str, web_base: &str) -> String {
    let api = api_base.trim_end_matches('/');
    let web = web_base.trim_end_matches('/');
    if api.is_empty() || web == api {
        return location.to_owned();
    }
    match location.strip_prefix(api) {
        Some(rest) if rest.starts_with('/') => format!("{web}{rest}"),
        _ => location.to_owned(),
    }
}

/// Coordinates parsed from a comment or issue/PR URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRef {
    /// `owner/repo`.
    pub repository: String,
    pub number: u64,
    /// `issue` or `pull_request`.
    pub thread_type: String,
    /// Comment id from the URL fragment, when present.
    pub comment_id: Option<u64>,
}

/// Parse a comment or issue/PR URL into the coordinates of the thread it
/// belongs to.
///
/// Accepts full URLs (`https://forge/owner/repo/pulls/460#issuecomment-10561`),
/// GitHub (`/pull/460`), GitLab (`/-/merge_requests/460#note_105`), and the bare
/// path (`owner/repo/issues/12`). The host is ignored, so a URL copied from any
/// view of the same thread resolves correctly.
pub fn parse_thread_ref(query: &str) -> Option<ThreadRef> {
    let (head, fragment) = match query.split_once('#') {
        Some((head, fragment)) => (head.trim(), Some(fragment)),
        None => (query.trim(), None),
    };
    let path = url::Url::parse(head).map_or_else(|_| head.to_owned(), |url| url.path().to_owned());
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != "-")
        .collect();
    let marker = segments.iter().position(|segment| {
        matches!(
            *segment,
            "issues" | "pulls" | "pull" | "merge_requests" | "merge_request"
        )
    })?;
    if marker < 2 {
        return None;
    }
    let thread_type = match segments[marker] {
        "pulls" | "pull" | "merge_requests" | "merge_request" => "pull_request",
        _ => "issue",
    };
    let number = segments
        .get(marker + 1)?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some(ThreadRef {
        repository: format!("{}/{}", segments[marker - 2], segments[marker - 1]),
        number,
        thread_type: thread_type.to_owned(),
        comment_id: fragment.and_then(comment_id),
    })
}

/// Trailing digits of a URL fragment such as `issuecomment-10561` or
/// `note_10561`.
fn comment_id(fragment: &str) -> Option<u64> {
    fragment
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|digits| !digits.is_empty())
        .and_then(|digits| digits.parse().ok())
}

/// Filter `threads` to those named by a comment or issue/PR URL.
///
/// A blank query returns every thread. A query that cannot be parsed as a
/// thread reference returns no matches. The match ignores the forge host and
/// the comment fragment: a comment URL resolves to the thread it belongs to.
pub fn search<'a>(threads: &'a [ThreadStatus], query: Option<&str>) -> Vec<&'a ThreadStatus> {
    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return threads.iter().collect();
    };
    let Some(reference) = parse_thread_ref(query) else {
        return Vec::new();
    };
    threads
        .iter()
        .filter(|thread| {
            thread.repository == reference.repository
                && thread.number == Some(reference.number)
                && thread.thread_type == reference.thread_type
        })
        .collect()
}

/// Render the status snapshot as a self-contained HTML page.
///
/// When `query` names a thread (a comment or issue/PR URL), only matching rows
/// are shown and the search box keeps the query so the auto-refresh preserves
/// the filter.
pub fn render_html(threads: &[ThreadStatus], query: Option<&str>) -> String {
    let query = query.map(str::trim).filter(|query| !query.is_empty());
    let matched = search(threads, query);
    let running = matched
        .iter()
        .filter(|thread| thread.state == ThreadState::Running)
        .count();
    let queued = matched
        .iter()
        .filter(|thread| thread.state == ThreadState::Queued)
        .count();
    let zombie = matched
        .iter()
        .filter(|thread| thread.state == ThreadState::Zombie)
        .count();
    let now = Utc::now();

    let mut rows = String::new();
    if matched.is_empty() {
        let message = match query {
            Some(query) => format!("No thread matches “{}”.", escape_html(query)),
            None => "No threads yet.".to_owned(),
        };
        rows.push_str(&format!(
            include_str!("../../web/status-empty.html"),
            message = message
        ));
    }
    for thread in &matched {
        rows.push_str(&render_row(thread, now));
    }

    let (scope, count) = if query.is_some() {
        ("Matches", format!("{} of {}", matched.len(), threads.len()))
    } else {
        ("Threads", matched.len().to_string())
    };
    let search_value = escape_html(query.unwrap_or_default());
    let clear = if query.is_some() {
        include_str!("../../web/status-clear.html")
    } else {
        ""
    };

    format!(
        include_str!("../../web/status.html"),
        table_scroll_script = include_str!("../../web/table-scroll.js"),
        query = search_value,
        scope = scope,
        count = count,
        running = running,
        queued = queued,
        zombie = zombie,
        idle = matched.len() - running - queued - zombie,
        clear = clear,
        rows = rows,
    )
}

/// Short cache hit rate for the overview table.
fn cache_rate(cache: Option<TokenUsage>) -> String {
    cache
        .and_then(|cache| cache.hit_rate())
        .map(|hit| format!("{hit:.1}%"))
        .unwrap_or_else(|| "—".to_owned())
}

/// Full cache accounting for one run on the details page.
fn cache_text(cache: Option<TokenUsage>) -> String {
    match cache {
        Some(cache) => match cache.hit_rate() {
            Some(hit) => format!(
                "Cache {hit:.1}% ({}/{} prompt tokens)",
                cache.cached_tokens, cache.prompt_tokens
            ),
            None => format!("Cache: {} prompt tokens", cache.prompt_tokens),
        },
        None => "Cache: not reported".to_owned(),
    }
}

fn context_cell(thread: &ThreadStatus) -> String {
    let usage = thread
        .context_percent
        .map(|percent| format!("{percent:.1}%"))
        .unwrap_or_else(|| "—".to_owned());
    match thread.context_compressions {
        None => usage,
        Some(count) => format!("{usage} ({count} comp)"),
    }
}

fn duration_cell(thread: &ThreadStatus) -> String {
    let Some(end) = thread.last_finished_at else {
        return "—".to_owned();
    };
    if thread.state.active() || end < thread.created_at {
        return "—".to_owned();
    }
    let seconds = (end - thread.created_at).num_seconds();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!(
            "{}h {}m {}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
    }
}

fn thread_query(thread: &ThreadStatus) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("key", &thread.key)
        .finish()
}

fn render_row(thread: &ThreadStatus, now: DateTime<Utc>) -> String {
    let details_url = format!("/status/details?{}", thread_query(thread));
    let number = thread.number.map(|n| format!(" #{n}")).unwrap_or_default();
    let repository = escape_html(&thread.repository);
    let thread_cell = format!(
        include_str!("../../web/status-thread.html"),
        location = escape_html(&thread.location),
        repository = repository,
        number = number,
        kind = escape_html(&thread.thread_type.replace('_', " ")),
    );

    let agent = if thread.state == ThreadState::Running {
        match thread.running_since {
            Some(since) => format!(
                include_str!("../../web/status-running-agent.html"),
                escape_html(&thread.agent),
                escape_html(&humanize_age(now, since))
            ),
            None => escape_html(&thread.agent),
        }
    } else {
        escape_html(&thread.agent)
    };

    let last = match thread.last_success {
        Some(true) => format!(
            "✅ {}",
            escape_html(&humanize_age(
                now,
                thread.last_finished_at.unwrap_or(thread.updated_at)
            ))
        ),
        Some(false) => format!(
            "❌ {}",
            escape_html(&humanize_age(
                now,
                thread.last_finished_at.unwrap_or(thread.updated_at)
            ))
        ),
        None => "—".to_owned(),
    };

    format!(
        include_str!("../../web/status-row.html"),
        agent = agent,
        worker = thread
            .worker
            .as_deref()
            .map(escape_html)
            .unwrap_or_else(|| "—".to_owned()),
        details_url = details_url,
        repository = repository,
        number = number,
        last = last,
        thread_cell = thread_cell,
        state = thread.state.label(),
        label = thread.after.map_or_else(
            || thread.state.label().to_owned(),
            |n| format!("{} · after #{n}", thread.state.label())
        ),
        model = thread
            .model
            .as_deref()
            .map(escape_html)
            .unwrap_or_else(|| "—".to_owned()),
        effort = thread
            .effort
            .as_deref()
            .map(escape_html)
            .unwrap_or_else(|| "—".to_owned()),
        cache = cache_rate(thread.cache),
        context = context_cell(thread),
        preset = thread
            .preset_context_percent
            .map(|percent| format!("{percent:.4}%"))
            .unwrap_or_else(|| "—".to_owned()),
        queued = thread.queued,
        runs = thread.runs,
        duration = duration_cell(thread),
        updated = escape_html(&humanize_age(now, thread.updated_at)),
    )
}

fn live_output_html(output: &LiveOutput) -> String {
    let recent = output.recent();
    let mut html = String::new();
    let mut cursor = 0;
    for (range, at) in recent.times {
        html.push_str(&escape_html(&String::from_utf8_lossy(
            &recent.bytes[cursor..range.start],
        )));
        html.push_str(&format!(
            r#"<time datetime="{}">{}</time>"#,
            at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            at.with_timezone(&chrono::Local).format("%H:%M:%S %:z"),
        ));
        cursor = range.end;
    }
    html.push_str(&escape_html(&String::from_utf8_lossy(
        &recent.bytes[cursor..],
    )));
    html
}

/// Keep only the last `max` lines of `text`.
fn tail_lines(text: &str, max: usize) -> String {
    let start = LiveOutput::tail_start(text.as_bytes(), max);
    if start == 0 {
        return text.to_owned();
    }
    text[start..].lines().collect::<Vec<_>>().join("\n")
}

/// Render the persisted conversation history. A queued thread may have no
/// session yet, so its details page still renders with an empty run list.
pub fn render_details(
    thread: &ThreadStatus,
    session: Option<&Session>,
    live_output: Option<&str>,
) -> String {
    let output = live_output.map(|text| {
        let output = LiveOutput::default();
        output.append(text.as_bytes());
        output
    });
    render_live_details(thread, session, output.as_ref())
}

pub(crate) fn render_live_details(
    thread: &ThreadStatus,
    session: Option<&Session>,
    live_output: Option<&LiveOutput>,
) -> String {
    let title = format!(
        "{} #{}",
        thread.repository,
        thread.number.unwrap_or_default()
    );
    let mut runs = Vec::new();
    let mut follow_up_count = 0;
    if let Some(session) = session {
        let initial_job = session.initial_job_id();
        // Number inputs in delivery order before displaying the newest run first.
        for (index, run) in session.runs.iter().enumerate() {
            let result = match run.success {
                Some(true) => "Succeeded",
                Some(false) => "Failed",
                None => "Running",
            };
            let message = run
                .message
                .as_deref()
                .unwrap_or("Unavailable for this run.");
            let mut follow_up = |text: &str| {
                follow_up_count += 1;
                format!(
                    include_str!("../../web/details-follow-up.html"),
                    number = follow_up_count,
                    prompt = escape_html(text)
                )
            };
            let mut prompts = match run.prompt.as_deref() {
                Some(text) if !run.repeat && Some(run.job_id) != initial_job => follow_up(text),
                prompt => format!(
                    include_str!("../../web/details-final-prompt.html"),
                    prompt = escape_html(prompt.unwrap_or("Unavailable for this run."))
                ),
            };
            for text in &run.follow_up_prompts {
                prompts.push_str(&follow_up(text));
            }
            let summary = run.summary.as_deref().unwrap_or("No result yet.");
            let finished = run
                .finished_at
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| "In progress".to_owned());
            let live = if run.finished_at.is_none() {
                let output = live_output
                    .map(live_output_html)
                    .filter(|output| !output.is_empty())
                    .unwrap_or_else(|| "Waiting for agent output.".to_owned());
                format!(
                    include_str!("../../web/details-live.html"),
                    output,
                    script = include_str!("../../web/details-live.js"),
                )
            } else {
                String::new()
            };
            runs.push(format!(
                include_str!("../../web/details-run.html"),
                result = result,
                number = index + 1,
                agent = escape_html(&run.agent),
                started = escape_html(&run.started_at.to_rfc3339()),
                finished = escape_html(&finished),
                cache = escape_html(&cache_text(run.cache)),
                message = escape_html(message),
                prompts = prompts,
                summary = escape_html(summary),
                live = live,
            ));
        }
    }
    if runs.is_empty() {
        runs.push(include_str!("../../web/details-empty.html").to_owned());
    }
    let refresh = if thread.state == ThreadState::Running {
        include_str!("../../web/details-refresh.html")
    } else {
        ""
    };
    format!(
        include_str!("../../web/details.html"),
        refresh = refresh,
        query = thread_query(thread),
        runs = runs.into_iter().rev().collect::<String>(),
        follow_up_count = follow_up_count,
        title = escape_html(&title),
        location = escape_html(&thread.location),
        state = thread.state.label(),
        count = thread.runs,
    )
}

pub(crate) fn recent_live_output(output: &str) -> String {
    tail_lines(output, LiveOutput::VISIBLE_LINES)
}

/// Escape an arbitrary string for safe interpolation into HTML text or a
/// double-quoted attribute.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render a timestamp as roughly how long ago it was, e.g. `3m ago`.
pub fn humanize_age(now: DateTime<Utc>, then: DateTime<Utc>) -> String {
    let seconds = (now - then).num_seconds().max(0);
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 60 * 60 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 24 * 60 * 60 {
        format!("{}h ago", seconds / (60 * 60))
    } else {
        format!("{}d ago", seconds / (24 * 60 * 60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::ForgeKind;
    use crate::mention::Mention;
    use crate::session::store::{RunRecord, Session};
    use url::Url;

    fn session(key: &str, runs: Vec<RunRecord>) -> Session {
        let now = Utc::now();
        Session {
            key: key.to_owned(),
            repository: "owner/repo".into(),
            location: "http://forge.local/owner/repo/issues/1".into(),
            agent: "codex".into(),
            created_at: now,
            updated_at: now,
            runs,
        }
    }

    fn job(number: u64, is_pr: bool, agent: &str) -> Job {
        let path = if is_pr { "pulls" } else { "issues" };
        Job {
            after: None,
            navigator: None,
            navigator_follow_up: false,
            repeat: false,
            auto_key: None,
            recovered_effort: None,
            model_agent: None,
            configured_model_agent: None,
            id: uuid::Uuid::new_v4(),
            message: crate::forge::ForgeMessage {
                forge: ForgeKind::Forgejo,
                location: Url::parse(&format!("http://forge.local/owner/repo/{path}/{number}"))
                    .unwrap(),
                body: "@agent go".into(),
                author: "alice".into(),
                repository: "owner/repo".into(),
                comment_id: Some(1),
                review_id: None,
                number: Some(number),
                is_pull_request: is_pr,
                linked_issue: None,
                event: "issue_comment".into(),
                title: None,
                reply_target: Default::default(),
            },
            mention: Mention {
                ascension: None,
                model: None,
                effort: None,
                agent: None,
                message: "go".into(),
            },
            agent: agent.into(),
            user_id: None,
            created_at: Utc::now(),
            status_comment: None,
            waiting: false,
        }
    }

    fn finished(success: bool) -> RunRecord {
        RunRecord {
            job_id: uuid::Uuid::new_v4(),
            agent: "codex".into(),
            message: Some("fix the issue".into()),
            prompt: None,
            follow_up_prompts: Vec::new(),
            preset_tokens: None,
            issue_mention: None,
            repeat: false,
            pr_review_job: None,
            started_at: Utc::now() - chrono::Duration::seconds(30),
            finished_at: Some(Utc::now() - chrono::Duration::seconds(10)),
            success: Some(success),
            summary: Some("done".into()),
            model: Some("openai/test-model".into()),
            effort: Some("high".into()),
            context_compressions: None,
            context_usage: Some(crate::agent::ContextUsage {
                used: 1005,
                capacity: 4000,
            }),
            cache: Some(TokenUsage {
                prompt_tokens: 10_000,
                cached_tokens: 9_000,
            }),
        }
    }

    fn running() -> RunRecord {
        RunRecord {
            job_id: uuid::Uuid::new_v4(),
            agent: "pi-rpc".into(),
            message: Some("continue".into()),
            prompt: None,
            follow_up_prompts: Vec::new(),
            preset_tokens: None,
            issue_mention: None,
            repeat: false,
            pr_review_job: None,
            started_at: Utc::now() - chrono::Duration::seconds(5),
            finished_at: None,
            success: None,
            summary: None,
            model: None,
            effort: None,
            cache: None,
            context_usage: None,
            context_compressions: None,
        }
    }

    #[test]
    fn linked_pr_queued_before_first_run_uses_issue_status() {
        let mut pr = job(4, true, "codex");
        pr.message.linked_issue = Some(crate::forge::IssueRef {
            repository: Some("other/repo".into()),
            number: 3,
        });
        let threads = snapshot(vec![], vec![pr]);
        assert_eq!(threads.len(), 1);
        let thread = &threads[0];
        assert_eq!(thread.key, "forgejo:other/repo:issue:3");
        assert_eq!(thread.repository, "other/repo");
        assert_eq!(thread.number, Some(3));
        assert_eq!(thread.thread_type, "issue");
        assert_eq!(thread.location, "http://forge.local/other/repo/issues/3");
        assert!(
            render_details(thread, None, None)
                .contains("/status/dependencies?key=forgejo%3Aother%2Frepo%3Aissue%3A3")
        );
        assert_eq!(thread.state, ThreadState::Queued);
    }

    #[test]
    fn idle_session_reports_last_result() {
        let key = "forgejo:owner/repo:issue:1";
        let threads = snapshot(vec![session(key, vec![finished(true)])], vec![]);
        assert_eq!(threads.len(), 1);
        let thread = &threads[0];
        assert_eq!(thread.state, ThreadState::Idle);
        assert_eq!(thread.agent, "codex");
        assert_eq!(thread.model.as_deref(), Some("openai/test-model"));
        assert_eq!(thread.effort.as_deref(), Some("high"));
        assert_eq!(serde_json::to_value(thread).unwrap()["effort"], "high");
        assert_eq!(
            thread.cache,
            Some(TokenUsage {
                prompt_tokens: 10_000,
                cached_tokens: 9_000,
            })
        );
        assert_eq!(thread.number, Some(1));
        assert_eq!(thread.thread_type, "issue");
        assert_eq!(thread.runs, 1);
        assert_eq!(thread.last_success, Some(true));
        assert_eq!(thread.queued, 0);
    }

    #[test]
    fn duration_spans_the_thread_until_its_last_finish() {
        let key = "forgejo:owner/repo:issue:1";
        let mut first = finished(true);
        let last = finished(false);
        let start = last.finished_at.unwrap() - chrono::Duration::seconds(3723);
        first.started_at = start;
        first.finished_at = Some(start + chrono::Duration::seconds(10));
        let mut thread = session(key, vec![first, last]);
        thread.created_at = start;
        let threads = snapshot(vec![thread], vec![]);
        let html = render_html(&threads, None);
        assert!(html.contains("<th>Runs</th><th>Duration</th><th>Updated</th>"));
        assert!(html.contains("<td>2</td><td>1h 2m 3s</td>"));
    }

    #[test]
    fn duration_requires_an_inactive_thread_with_a_valid_finish() {
        let key = "forgejo:owner/repo:issue:1";
        let mut thread = from_session(session(key, vec![]), vec![]);
        assert_eq!(duration_cell(&thread), "—");
        for (seconds, expected) in [(-1, "—"), (0, "0s"), (59, "59s"), (90, "1m 30s")] {
            thread.last_finished_at = Some(thread.created_at + chrono::Duration::seconds(seconds));
            assert_eq!(duration_cell(&thread), expected);
        }
        for state in [ThreadState::Running, ThreadState::Queued] {
            thread.state = state;
            assert_eq!(duration_cell(&thread), "—");
        }
    }

    #[test]
    fn context_matches_in_html_and_json() {
        let key = "forgejo:owner/repo:issue:1";
        let queued = || vec![job(1, false, "codex")];
        for threads in [
            snapshot(vec![], queued()),
            snapshot(vec![session(key, vec![finished(true), running()])], vec![]),
        ] {
            let json = serde_json::to_value(&threads[0]).unwrap();
            assert_eq!(json.get("context_percent"), Some(&serde_json::Value::Null));
            assert_eq!(
                json.get("context_compressions"),
                Some(&serde_json::Value::Null)
            );
            assert_eq!(
                json.get("preset_context_percent"),
                Some(&serde_json::Value::Null)
            );
            assert!(render_html(&threads, None).contains("<td>—</td><td>—</td><td>"));
        }
        for pending in [vec![], queued()] {
            let threads = snapshot(vec![session(key, vec![finished(true)])], pending);
            assert_eq!(threads.len(), 1);
            assert_eq!(
                serde_json::to_value(&threads[0]).unwrap()["context_percent"],
                25.125
            );
            let html = render_html(&threads, None);
            assert!(html.contains("<th>Cache</th><th>Context</th>"));
            assert!(html.contains("<td>90.0%</td><td>25.1%</td><td>—</td>"));
        }
        let mut active = running();
        active.context_usage = Some(crate::agent::ContextUsage {
            used: 0,
            capacity: 4000,
        });
        let threads = snapshot(vec![session(key, vec![finished(true), active])], vec![]);
        assert_eq!(
            serde_json::to_value(&threads[0]).unwrap()["context_percent"],
            0.0
        );
        assert!(render_html(&threads, None).contains("<td>—</td><td>0.0%</td>"));
    }

    #[test]
    fn context_compressions_follow_the_current_run_even_without_a_window() {
        let key = "forgejo:owner/repo:issue:1";
        let mut previous = finished(true);
        previous.context_compressions = Some(2);
        for pending in [vec![], vec![job(1, false, "codex")]] {
            let threads = snapshot(vec![session(key, vec![previous.clone()])], pending);
            let json = serde_json::to_value(&threads[0]).unwrap();
            assert_eq!(json["context_compressions"], 2);
            assert_eq!(json["context_percent"], 25.125);
            assert!(render_html(&threads, None).contains("<td>25.1% (2 comp)</td>"));
        }

        for (count, expected) in [
            (None, "—"),
            (Some(0), "— (0 comp)"),
            (Some(1), "— (1 comp)"),
        ] {
            let mut active = running();
            active.context_compressions = count;
            let threads = snapshot(vec![session(key, vec![previous.clone(), active])], vec![]);
            assert_eq!(threads[0].context_compressions, count);
            assert_eq!(context_cell(&threads[0]), expected);
        }
    }

    #[test]
    fn preset_uses_the_same_run_as_context_and_keeps_small_percentages_visible() {
        let key = "forgejo:owner/repo:issue:1";
        let mut run = finished(true);
        run.preset_tokens = Some(17);
        run.context_usage = Some(ContextUsage {
            used: 32_000,
            capacity: 128_000,
        });
        for pending in [vec![], vec![job(1, false, "codex")]] {
            let threads = snapshot(vec![session(key, vec![run.clone()])], pending);
            let json = serde_json::to_value(&threads[0]).unwrap();
            assert_eq!(json["preset_context_percent"], 0.01328125);
            let html = render_html(&threads, None);
            assert!(html.contains(">Preset</th><th>Queued</th>"));
            assert!(html.contains("<td>25.0%</td><td>0.0133%</td>"));
        }

        let mut active = running();
        active.preset_tokens = Some(300);
        let threads = snapshot(vec![session(key, vec![run, active])], vec![]);
        assert_eq!(threads[0].preset_context_percent, None);
    }

    #[test]
    fn active_run_does_not_reuse_previous_effort() {
        let key = "forgejo:owner/repo:issue:1";
        let threads = snapshot(vec![session(key, vec![finished(true), running()])], vec![]);
        assert_eq!(threads[0].effort, None);
        let html = render_html(&threads, None);
        assert!(html.contains("<th>Effort</th>"));
        assert!(html.contains("<td>—</td><td>—</td>"));
        let mut active = running();
        active.effort = Some("low".into());
        let threads = snapshot(vec![session(key, vec![finished(true), active])], vec![]);
        assert_eq!(threads[0].effort.as_deref(), Some("low"));
        assert!(render_html(&threads, None).contains("<td>low</td>"));
    }

    #[test]
    fn formats_cache_usage() {
        assert_eq!(cache_rate(None), "—");
        assert_eq!(
            cache_rate(Some(TokenUsage {
                prompt_tokens: 100,
                cached_tokens: 90,
            })),
            "90.0%"
        );
        assert_eq!(cache_text(None), "Cache: not reported");
        assert!(
            cache_text(Some(TokenUsage {
                prompt_tokens: 100,
                cached_tokens: 90,
            }))
            .contains("90.0% (90/100 prompt tokens)")
        );
    }

    #[test]
    fn running_session_does_not_count_its_own_job_as_queued() {
        let key = "forgejo:owner/repo:issue:1";
        let threads = snapshot(
            vec![session(key, vec![finished(false), running()])],
            vec![job(1, false, "pi-rpc"), job(1, false, "codex")],
        );
        let thread = &threads[0];
        assert_eq!(thread.state, ThreadState::Running);
        assert_eq!(thread.agent, "pi-rpc");
        assert!(thread.running_since.is_some());
        // Two pending jobs: the running one, plus one follow-up.
        assert_eq!(thread.queued, 1);
        assert_eq!(thread.runs, 2);
        // The last *finished* run is reported, not the in-flight one.
        assert_eq!(thread.last_success, Some(false));
    }

    #[test]
    fn stale_older_run_does_not_make_a_thread_running() {
        let key = "forgejo:owner/repo:issue:1";
        // A record left open by an earlier process must not shadow the fact
        // that the newest run finished (issue #110).
        let threads = snapshot(vec![session(key, vec![running(), finished(true)])], vec![]);
        let thread = &threads[0];
        assert_eq!(thread.state, ThreadState::Idle);
        assert_eq!(thread.agent, "codex");
        assert_eq!(thread.last_success, Some(true));
        assert!(thread.running_since.is_none());
    }

    #[test]
    fn queued_session_without_running_job_names_next_agent() {
        let key = "forgejo:owner/repo:pr:7";
        let threads = snapshot(
            vec![session(key, vec![finished(true)])],
            vec![job(7, true, "agy")],
        );
        let thread = &threads[0];
        assert_eq!(thread.state, ThreadState::Queued);
        assert_eq!(thread.agent, "agy");
        assert_eq!(thread.thread_type, "pull_request");
        assert_eq!(thread.number, Some(7));
        assert_eq!(thread.queued, 1);
        assert_eq!(thread.last_success, Some(true));
    }

    #[test]
    fn queued_thread_without_session_is_listed() {
        let mut first = job(9, false, "codex");
        first.created_at = Utc::now() - chrono::Duration::seconds(60);
        let mut second = job(9, false, "pi-rpc");
        second.created_at = Utc::now();
        let threads = snapshot(vec![], vec![first, second]);
        assert_eq!(threads.len(), 1);
        let thread = &threads[0];
        assert_eq!(thread.state, ThreadState::Queued);
        assert_eq!(thread.agent, "codex");
        assert_eq!(thread.queued, 2);
        assert_eq!(thread.runs, 0);
        assert_eq!(thread.last_success, None);
    }

    #[test]
    fn worker_is_preserved_for_each_users_sessions_and_queued_jobs() {
        for runs in [vec![running()], vec![finished(true)], vec![]] {
            let threads = snapshot(
                vec![session("user:reviewer:forgejo:owner/repo:issue:1", runs)],
                vec![],
            );
            assert_eq!(threads[0].worker.as_deref(), Some("reviewer"));
            assert_eq!(
                serde_json::to_value(&threads[0]).unwrap()["worker"],
                "reviewer"
            );
            assert!(render_html(&threads, None).contains("<td>reviewer</td>"));
        }
        let mut queued = job(1, false, "codex");
        queued.user_id = Some("other-bot".into());
        let threads = snapshot(vec![], vec![queued]);
        assert_eq!(threads[0].worker.as_deref(), Some("other-bot"));
        let legacy = snapshot(vec![session("forgejo:owner/repo:issue:1", vec![])], vec![]);
        assert!(legacy[0].worker.is_none());
        let html = render_html(&legacy, None);
        assert!(html.contains("<th>Worker</th>"));
        assert!(html.contains("<td>—</td>"));
        assert!(render_html(&[], None).contains("colspan=\"15\""));
    }

    #[test]
    fn active_threads_sort_before_idle_ones() {
        let running_key = "forgejo:owner/repo:issue:1";
        let idle_key = "forgejo:owner/repo:issue:2";
        let threads = snapshot(
            vec![
                session(idle_key, vec![finished(true)]),
                session(running_key, vec![running()]),
            ],
            vec![],
        );
        assert_eq!(threads[0].state, ThreadState::Running);
        assert_eq!(threads[1].state, ThreadState::Idle);
    }

    #[test]
    fn zombie_sorts_between_queued_and_idle_and_keeps_result_and_duration() {
        let mut threads = snapshot(
            vec![
                session("forgejo:owner/repo:issue:1", vec![finished(false)]),
                session("forgejo:owner/repo:issue:2", vec![finished(true)]),
                session("forgejo:owner/repo:issue:3", vec![running()]),
            ],
            vec![job(4, false, "codex")],
        );
        let zombie = threads.iter_mut().find(|t| t.number == Some(1)).unwrap();
        zombie.state = ThreadState::Zombie;
        zombie.created_at = zombie.last_finished_at.unwrap() - chrono::Duration::seconds(90);
        sort_threads(&mut threads);
        assert_eq!(
            threads.iter().map(|t| t.state.label()).collect::<Vec<_>>(),
            ["running", "queued", "zombie", "idle"]
        );
        let html = render_html(&threads, Some("/owner/repo/issues/1"));
        assert!(html.contains(r#"<dt class="zombie">Zombie</dt><dd>1</dd>"#));
        assert!(html.contains(r#"<dt class="idle">Idle</dt><dd>0</dd>"#));
        assert!(html.contains("<td>1m 30s</td>"));
        let json = serde_json::to_value(&threads[2]).unwrap();
        assert_eq!(json["state"], "zombie");
        assert_eq!(json["last_success"], false);
        assert_eq!(json["last_summary"], "done");
    }

    #[test]
    fn unexpected_key_shape_still_renders() {
        let (number, kind) = key_parts("malformed");
        assert_eq!(number, None);
        assert_eq!(kind, "issue");
        assert_eq!(
            key_parts("forgejo:o/r:pr:3"),
            (Some(3), "pull_request".into())
        );
    }

    #[test]
    fn humanizes_age_buckets() {
        let now = Utc::now();
        let ago = |secs| now - chrono::Duration::seconds(secs);
        assert_eq!(humanize_age(now, ago(5)), "5s ago");
        assert_eq!(humanize_age(now, ago(90)), "1m ago");
        assert_eq!(humanize_age(now, ago(3 * 60 * 60)), "3h ago");
        assert_eq!(humanize_age(now, ago(2 * 24 * 60 * 60)), "2d ago");
        // A clock skew must not produce a negative age.
        assert_eq!(
            humanize_age(now, now + chrono::Duration::seconds(5)),
            "0s ago"
        );
    }

    #[test]
    fn html_escapes_untrusted_text() {
        assert_eq!(
            escape_html(r#"<b>"x"&'</b>"#),
            "&lt;b&gt;&quot;x&quot;&amp;&#39;&lt;/b&gt;"
        );
    }

    #[test]
    fn html_page_lists_threads_and_states() {
        let key = "forgejo:owner/repo:issue:1";
        let threads = snapshot(vec![session(key, vec![running()])], vec![]);
        let html = render_html(&threads, None);
        assert!(html.contains("forge-bot — thread status"));
        assert!(html.contains("state running"));
        assert!(html.contains(r#"<dt class="running">Running</dt><dd>1</dd>"#));
        assert!(html.contains(r#"<dt class="idle">Idle</dt><dd>0</dd>"#));
        assert!(html.contains("owner/repo"));
        assert!(html.contains("pi-rpc"));
        assert!(html.contains("http://forge.local/owner/repo/issues/1"));
        assert!(html.contains("<th>Details</th>"));
        assert!(html.contains("/status/details?key=forgejo%3Aowner%2Frepo%3Aissue%3A1"));
    }

    #[test]
    fn dependency_graph_keeps_the_running_agent_when_the_account_is_unknown() {
        let key = "forgejo:owner/repo:issue:1";
        let threads = snapshot(vec![session(key, vec![running()])], vec![]);
        assert_eq!(dependencies::running_agents(&threads)[key], ["pi-rpc"]);
    }

    #[test]
    fn dependency_links_preserve_the_exact_user_key_on_live_details() {
        let stored = session("user:a+b&c:forgejo:owner/repo:issue:1", vec![running()]);
        let threads = snapshot(vec![stored.clone()], vec![]);
        let query = "key=user%3Aa%2Bb%26c%3Aforgejo%3Aowner%2Frepo%3Aissue%3A1";
        let thread = &threads[0];
        let details = render_details(thread, Some(&stored), None);
        assert!(details.contains(&format!("/status/dependencies?{query}")));
        assert!(details.contains("http-equiv=\"refresh\""));
        let html = dependencies::render(
            thread,
            Err(dependencies::Unavailable::Lookup),
            &dependencies::running_agents(&threads),
        );
        assert!(html.contains(&format!("/status/details?{query}")));
        assert!(!html.contains("http-equiv=\"refresh\""));
    }

    #[test]
    fn details_show_run_history_and_escape_content() {
        let key = "forgejo:owner/repo:issue:1";
        let mut record = finished(true);
        record.message = Some("<script>alert(1)</script>".into());
        record.prompt = Some("Task:\n</pre><script>run()</script>".into());
        record.follow_up_prompts = vec!["one & two".into(), "<script>three</script>".into()];
        record.summary = Some("<img src=x>".into());
        let stored = session(key, vec![record]);
        let threads = snapshot(vec![stored.clone()], vec![]);
        let html = render_details(&threads[0], Some(&stored), None);
        assert!(html.contains("Run 1: codex · Succeeded"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("Task:\n&lt;/pre&gt;&lt;script&gt;run()&lt;/script&gt;"));
        assert!(html.contains("Follow-up prompt 1</h3>\n<pre>one &amp; two</pre>"));
        assert!(html.contains("Follow-up prompt 2</h3>\n<pre>&lt;script&gt;three&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x&gt;"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
    }

    #[test]
    fn details_number_follow_ups_across_new_runs_and_live_inputs() {
        let mut first = finished(false);
        first.prompt = Some("start".into());
        first.follow_up_prompts = vec!["steer".into()];
        let mut retry = finished(true);
        retry.job_id = first.job_id;
        retry.prompt = Some("replay".into());
        let mut next = finished(true);
        next.prompt = Some("continue <here>".into());
        next.follow_up_prompts = vec!["one".into(), "two".into()];
        let mut active = running();
        active.prompt = Some("last".into());
        active.follow_up_prompts = vec!["live".into()];
        let stored = session(
            "forgejo:owner/repo:issue:1",
            vec![finished(false), first, retry, next, active],
        );
        let threads = snapshot(vec![stored.clone()], vec![]);
        let html = render_details(&threads[0], Some(&stored), None);
        let prompts: Vec<_> = html
            .split("<h3>Follow-up prompt ")
            .skip(1)
            .map(|part| part.split_once("</pre>").unwrap().0)
            .collect();
        assert_eq!(
            prompts,
            [
                "5</h3>\n<pre>last",
                "6</h3>\n<pre>live",
                "2</h3>\n<pre>continue &lt;here&gt;",
                "3</h3>\n<pre>one",
                "4</h3>\n<pre>two",
                "1</h3>\n<pre>steer",
            ]
        );
        assert!(html.contains("Follow-ups <strong>6</strong>"));
        assert!(html.contains("Final prompt</h3>\n<pre>start</pre>"));
        assert!(html.contains("Final prompt</h3>\n<pre>replay</pre>"));
    }

    #[test]
    fn details_show_escaped_live_output_and_refresh() {
        let stored = session("forgejo:owner/repo:issue:1", vec![running()]);
        let threads = snapshot(vec![stored.clone()], vec![]);
        let html = render_details(&threads[0], Some(&stored), Some("<script>live</script>"));
        assert!(html.contains("http-equiv=\"refresh\" content=\"2\""));
        assert!(html.contains("<h3>Final prompt</h3>\n<pre>Unavailable for this run.</pre>"));
        assert!(html.contains("<h3>Live output</h3>"));
        assert!(html.contains("class=\"live-output\""));
        assert!(html.contains("&lt;script&gt;live&lt;/script&gt;"));
        assert_eq!(html.matches("<script>").count(), 1);
        assert!(html.contains(include_str!("../../web/details-live.js")));
    }

    #[test]
    fn details_mark_only_generated_activity_times_in_the_live_tail() {
        let output = LiveOutput::default();
        let at = "2026-01-01T06:58:06Z".parse::<DateTime<Utc>>().unwrap();
        for _ in 0..LiveOutput::VISIBLE_LINES + 1 {
            output.activity(at, "old activity");
        }
        output.append(b"\xff[06:58:06 UTC] Command finished\n");
        output.activity(at, "Command finished");
        output.append(b"</pre><script>quoted</script>");
        let html = live_output_html(&output);
        assert_eq!(
            html.matches("<time ").count(),
            LiveOutput::VISIBLE_LINES - 2
        );
        let fallback = at.with_timezone(&chrono::Local).format("%H:%M:%S %:z");
        assert!(html.contains("\u{fffd}[06:58:06 UTC] Command finished\n"));
        assert!(html.contains(&format!(
            r#"[<time datetime="2026-01-01T06:58:06Z">{fallback}</time>] Command finished"#
        )));
        assert!(html.ends_with("&lt;/pre&gt;&lt;script&gt;quoted&lt;/script&gt;"));
        assert_eq!(
            recent_live_output(&output.text())
                .matches("[06:58:06 UTC] Command finished")
                .count(),
            2
        );
    }

    #[test]
    fn details_show_only_the_latest_live_output_lines() {
        let stored = session("forgejo:owner/repo:issue:1", vec![running()]);
        let threads = snapshot(vec![stored.clone()], vec![]);
        let output = LiveOutput::default();
        for index in 0..LiveOutput::VISIBLE_LINES + 5 {
            output.append(format!("line-{index}\n").as_bytes());
        }
        let html = render_live_details(&threads[0], Some(&stored), Some(&output));
        assert!(!html.contains("line-4\n"), "old lines must be dropped");
        assert!(html.contains("line-5\n"), "the tail must be kept");
        assert!(
            html.contains(&format!("line-{}", LiveOutput::VISIBLE_LINES + 4)),
            "the newest line must be kept"
        );
    }

    #[test]
    fn tail_lines_handles_short_and_empty_output() {
        assert_eq!(tail_lines("", 3), "");
        assert_eq!(tail_lines("one", 0), "");
        assert_eq!(tail_lines("one\ntwo", 3), "one\ntwo");
        assert_eq!(tail_lines("one\ntwo\nthree\nfour", 2), "three\nfour");
    }

    #[test]
    fn html_page_handles_no_threads() {
        let html = render_html(&[], None);
        assert!(html.contains("No threads yet."));
        assert!(html.contains("<dt>Threads</dt><dd>0</dd>"));
    }

    #[test]
    fn html_row_escapes_dynamic_fields() {
        let now = Utc::now();
        let thread = ThreadStatus {
            key: "k".into(),
            repository: "<script>alert(1)</script>".into(),
            location: "http://x/\" onmouseover=\"evil()".into(),
            number: None,
            thread_type: "issue".into(),
            state: ThreadState::Idle,
            agent: "<img src=x>".into(),
            worker: Some("<script>worker</script>".into()),
            model: Some("<script>model</script>".into()),
            effort: Some("<script>effort</script>".into()),
            cache: None,
            context_percent: None,
            context_compressions: None,
            preset_context_percent: None,
            queued: 0,
            after: None,
            runs: 0,
            created_at: now,
            updated_at: now,
            running_since: None,
            last_success: Some(false),
            last_summary: None,
            last_finished_at: Some(now),
        };
        let html = render_row(&thread, now);
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("<script>model"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("&lt;script&gt;model&lt;/script&gt;"));
        assert!(html.contains("&lt;script&gt;effort&lt;/script&gt;"));
        assert!(html.contains("&lt;script&gt;worker&lt;/script&gt;"));
        assert!(html.contains("&quot; onmouseover=&quot;"));
        assert!(html.contains("❌"));
    }

    #[test]
    fn parses_forgejo_comment_urls() {
        let reference = parse_thread_ref(
            "https://forgejo.shylockhg.me/shylock/stock-analysis/pulls/460#issuecomment-10561",
        )
        .unwrap();
        assert_eq!(reference.repository, "shylock/stock-analysis");
        assert_eq!(reference.number, 460);
        assert_eq!(reference.thread_type, "pull_request");
        assert_eq!(reference.comment_id, Some(10561));
    }

    #[test]
    fn parses_github_gitlab_and_bare_paths() {
        let github = parse_thread_ref("https://github.com/o/r/pull/7#issuecomment-9").unwrap();
        assert_eq!(github.repository, "o/r");
        assert_eq!(github.number, 7);
        assert_eq!(github.thread_type, "pull_request");
        assert_eq!(github.comment_id, Some(9));

        let gitlab = parse_thread_ref("https://gitlab.com/o/r/-/issues/3#note_42").unwrap();
        assert_eq!(gitlab.repository, "o/r");
        assert_eq!(gitlab.number, 3);
        assert_eq!(gitlab.thread_type, "issue");
        assert_eq!(gitlab.comment_id, Some(42));

        let bare = parse_thread_ref("o/r/issues/12").unwrap();
        assert_eq!(bare.repository, "o/r");
        assert_eq!(bare.number, 12);
        assert_eq!(bare.thread_type, "issue");
        assert_eq!(bare.comment_id, None);
    }

    #[test]
    fn unparseable_search_returns_nothing() {
        assert_eq!(parse_thread_ref("not a thread"), None);
        assert_eq!(parse_thread_ref("https://forge/o/r"), None);
        assert_eq!(parse_thread_ref(""), None);
    }

    #[test]
    fn search_matches_the_comment_thread() {
        let threads = snapshot(
            vec![],
            vec![job(460, true, "pi-rpc"), job(12, false, "codex")],
        );
        let matched = search(
            &threads,
            Some("https://forgejo.shylockhg.me/owner/repo/pulls/460#issuecomment-10561"),
        );
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].number, Some(460));
        assert_eq!(matched[0].thread_type, "pull_request");

        // The wrong kind for the same number matches nothing.
        assert!(search(&threads, Some("https://forge/owner/repo/issues/460")).is_empty());
        // A blank query returns every thread.
        assert_eq!(search(&threads, Some("  ")).len(), 2);
        assert_eq!(search(&threads, None).len(), 2);
    }

    #[test]
    fn html_search_filters_rows_and_keeps_the_query() {
        let threads = snapshot(
            vec![],
            vec![job(460, true, "pi-rpc"), job(12, false, "codex")],
        );
        let html = render_html(
            &threads,
            Some("https://forgejo.shylockhg.me/owner/repo/pulls/460#issuecomment-10561"),
        );
        assert!(html.contains("<dt>Matches</dt><dd>1 of 2</dd>"), "{html}");
        assert!(html.contains(r#"<dt class="queued">Queued</dt><dd>1</dd>"#));
        assert!(html.contains("pulls/460#issuecomment-10561"), "{html}");
        assert!(html.contains("pi-rpc"), "{html}");
        assert!(!html.contains("codex"), "{html}");
        assert!(html.contains("href=\"/status\">Clear</a>"), "{html}");
    }

    #[test]
    fn html_search_without_matches_says_so() {
        let threads = snapshot(vec![], vec![job(12, false, "codex")]);
        let html = render_html(&threads, Some("https://forge/owner/repo/issues/999"));
        assert!(html.contains("No thread matches"), "{html}");
        assert!(html.contains(r#"colspan="15""#));
        assert!(html.contains("<dt>Matches</dt><dd>0 of 1</dd>"), "{html}");
    }

    #[test]
    fn public_location_rewrites_the_internal_api_base() {
        assert_eq!(
            public_location(
                "http://127.0.0.1:3000/shylock/stock-analysis/pulls/499",
                "http://127.0.0.1:3000",
                "https://forgejo.shylockhg.me/",
            ),
            "https://forgejo.shylockhg.me/shylock/stock-analysis/pulls/499"
        );
        // A location already on the public base is not touched.
        assert_eq!(
            public_location(
                "https://forgejo.shylockhg.me/a/b/pulls/1",
                "http://127.0.0.1:3000",
                "https://forgejo.shylockhg.me",
            ),
            "https://forgejo.shylockhg.me/a/b/pulls/1"
        );
        // No override (web == api) keeps the stored location.
        assert_eq!(
            public_location(
                "http://127.0.0.1:3000/a/b/pulls/1",
                "http://127.0.0.1:3000",
                "http://127.0.0.1:3000",
            ),
            "http://127.0.0.1:3000/a/b/pulls/1"
        );
        // A host that merely shares the prefix is not rewritten.
        assert_eq!(
            public_location(
                "http://127.0.0.1:30001/a/b/pulls/1",
                "http://127.0.0.1:3000",
                "https://forgejo.shylockhg.me",
            ),
            "http://127.0.0.1:30001/a/b/pulls/1"
        );
    }
}
