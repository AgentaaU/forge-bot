//! Human notifications for agent requests that need a person.
//!
//! An agent mentions a configured `human` login when it needs something only a
//! person can do: a privilege request, an account registration, a secret, and
//! so on. forge-bot records that mention as a [`Notification`]. The
//! `/notifications` registers a persistent Web Push subscription when configured;
//! a polling transport remains available for browsers without push support.
//!
//! Desktop browsers use the [`Notification`] constructor, but Android and iOS
//! browsers reject it and require
//! `ServiceWorkerRegistration.showNotification`, so the page registers a small
//! service worker and prefers `showNotification` when it is available. Service
//! workers need a secure context: serve forge-bot over HTTPS for a mobile
//! browser, and on iOS 16.4+ add the page to the Home Screen before granting
//! notification permission. See the WebKit web-push requirements:
//! <https://webkit.org/blog/13878/web-push-for-web-apps-on-ios-and-ipados/>.
//!
//! The log is deliberately in memory and bounded: a notification is a nudge,
//! not an audit trail, and the forge comment that mentioned the human remains
//! the durable record. Because ids restart at one when the process restarts,
//! the [`Notifier`] also carries a per-process `generation`; a page that sends
//! an older generation has its cursor reset so it does not skip the new
//! entries.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::forge::ForgeMessage;

/// The `/notifications` page script, kept in its own file so it can be
/// exercised directly and so it does not need brace-escaping inside the HTML
/// template.
const PAGE_SCRIPT: &str = include_str!("../web/notifications.js");

/// PNG used as the notification's large icon (and the web app/manifest icon).
const NOTIFICATION_ICON: &[u8] = include_bytes!("../web/notifications-icon.png");

/// Monochrome PNG used as the Android notification badge (status-bar icon).
const NOTIFICATION_BADGE: &[u8] = include_bytes!("../web/notifications-badge.png");

/// One pending human notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    /// Monotonic id used by the web page as a `since` cursor.
    pub id: u64,
    /// Process generation shared by push and polling for display deduplication.
    pub generation: String,
    /// Configured human login the notification is addressed to.
    pub recipient: String,
    /// Login of the agent that asked for help.
    pub author: String,
    /// Repository the request came from.
    pub repository: String,
    /// Canonical forge URL of the issue or pull request.
    pub location: String,
    /// The agent's comment body, trimmed to a readable length.
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// In-memory, bounded log of human notifications.
#[derive(Debug)]
pub struct Notifier {
    state: Mutex<NotifierState>,
}

struct NotifierState {
    /// Identifies this process instance. Ids restart at one on restart, so the
    /// page compares generations before trusting its cursor.
    generation: String,
    next_id: u64,
    log: VecDeque<Notification>,
}

impl std::fmt::Debug for NotifierState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NotifierState")
            .field("generation", &self.generation)
            .field("next_id", &self.next_id)
            .field("log_len", &self.log.len())
            .finish()
    }
}

impl Default for Notifier {
    fn default() -> Self {
        Self::new()
    }
}

/// How many unread notifications are kept. The oldest are dropped first, so a
/// page that has been away for a long time still sees the most recent nudges
/// instead of growing without bound.
const CAPACITY: usize = 1024;

/// Maximum length of the stored message snippet.
const MAX_MESSAGE: usize = 500;

impl Notifier {
    /// Create an empty notifier with a fresh process generation.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(NotifierState {
                generation: Uuid::new_v4().to_string(),
                next_id: 0,
                log: VecDeque::new(),
            }),
        }
    }

    /// Identifier for this process's notification log.
    pub fn generation(&self) -> String {
        self.state
            .lock()
            .expect("notifier mutex poisoned")
            .generation
            .clone()
    }

    /// Record one notification and return its id.
    ///
    /// `body` is trimmed and truncated so a very long agent comment cannot
    /// make the page unwieldy. Returns `None` when the message is empty: an
    /// empty mention is not an actionable human request.
    pub fn record(
        &self,
        recipient: &str,
        author: &str,
        repository: &str,
        location: &str,
        body: &str,
    ) -> Option<u64> {
        let message = truncate(body.trim(), MAX_MESSAGE);
        if message.is_empty() {
            return None;
        }
        let mut state = self.state.lock().expect("notifier mutex poisoned");
        state.next_id += 1;
        let id = state.next_id;
        let generation = state.generation.clone();
        state.log.push_back(Notification {
            id,
            generation,
            recipient: recipient.to_owned(),
            author: author.to_owned(),
            repository: repository.to_owned(),
            location: location.to_owned(),
            message,
            created_at: Utc::now(),
        });
        while state.log.len() > CAPACITY {
            state.log.pop_front();
        }
        Some(id)
    }

    /// Notifications for `recipient` newer than `after`, oldest first.
    ///
    /// `generation` is the value the page last saw. When it names an earlier
    /// process, the cursor is reset to zero: ids began at one again, so an old
    /// cursor would hide every new notification.
    pub fn since(
        &self,
        recipient: &str,
        after: u64,
        generation: Option<&str>,
    ) -> Vec<Notification> {
        let state = self.state.lock().expect("notifier mutex poisoned");
        let after = match generation {
            Some(generation) if generation != state.generation => 0,
            _ => after,
        };
        state
            .log
            .iter()
            .filter(|n| n.id > after && n.recipient.eq_ignore_ascii_case(recipient))
            .cloned()
            .collect()
    }

    /// The highest id currently stored, so a fresh page can skip the backlog.
    pub fn latest_id(&self) -> u64 {
        self.state
            .lock()
            .expect("notifier mutex poisoned")
            .log
            .back()
            .map_or(0, |n| n.id)
    }
}

/// Truncate `value` to at most `limit` bytes on a character boundary.
fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_owned();
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// A small bounded set remembering recently seen keys.
pub(crate) struct RecentComments {
    order: VecDeque<String>,
    set: HashSet<String>,
    capacity: usize,
}

impl RecentComments {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            capacity,
        }
    }

    /// Returns true when the key was already present.
    pub(crate) fn insert(&mut self, key: &str) -> bool {
        if self.set.contains(key) {
            return true;
        }
        self.set.insert(key.to_owned());
        self.order.push_back(key.to_owned());
        while self.order.len() > self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        false
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }
}

/// A description version can be visible on the issue before the editor's
/// webhook arrives. Only a delivery by the expected author proves admission.
pub(crate) struct DescriptionKey {
    scope: String,
    version: String,
}

impl DescriptionKey {
    pub(crate) fn new(message: &ForgeMessage, event: &str, body: &str) -> Self {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(body.as_bytes()));
        Self {
            scope: format!("{}:{}:{event}:", message.forge, message.repository),
            version: format!("d{}:{digest}", message.number.unwrap_or_default()),
        }
    }

    pub(crate) fn for_author(&self, author: &str) -> String {
        format!("{}{author}:{}", self.scope, self.version)
    }

    pub(crate) fn matches_version(&self, key: &str) -> bool {
        key.strip_prefix(&self.scope)
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(_, version)| version == self.version)
    }
}

/// Stable key used to dedupe notifications for the same delivery. Comments use
/// their id; description events use the issue number plus a hash of the body,
/// so an edited description is a new delivery but a re-delivery is not.
pub(crate) fn delivery_key(message: &ForgeMessage) -> String {
    match (message.comment_id, message.review_id) {
        (Some(id), _) => format!("{}:{}:c{id}", message.forge, message.repository),
        (None, Some(id)) => format!("{}:{}:r{id}", message.forge, message.repository),
        (None, None) => {
            DescriptionKey::new(message, &message.event, &message.body).for_author(&message.author)
        }
    }
}

/// Render the `/notifications` page.
///
/// `humans` is every configured `human` login. The page asks for browser
/// notification permission, then polls [`Notifier::since`] and raises a system
/// notification for each new entry. `ca_cert` adds a download link for the
/// private CA a mobile device must trust before it will register the service
/// worker.
pub fn render_html(humans: &[String], ca_cert: bool) -> String {
    let mut options = String::new();
    for (index, login) in humans.iter().enumerate() {
        let selected = if index == 0 { " selected" } else { "" };
        options.push_str(&format!(
            include_str!("../web/notification-option.html"),
            login = login,
            selected = selected,
        ));
    }
    let empty_hint = if humans.is_empty() {
        "No `human` users are configured. Add `[users.<id>] role = \"human\"` to \
         receive notifications."
    } else {
        ""
    };
    let ca_cert_button = if ca_cert {
        include_str!("../web/notification-ca.html")
    } else {
        ""
    };

    format!(
        include_str!("../web/notifications.html"),
        PAGE_SCRIPT = PAGE_SCRIPT,
        ca_cert_button = ca_cert_button,
        empty_hint = empty_hint,
        options = options,
    )
}

/// The service worker backing `/notifications`.
///
/// Handles background pushes and opens the forge location on notification clicks.
pub fn service_worker_js() -> &'static str {
    include_str!("../web/notifications-sw.js")
}

/// Web app manifest so "Add to Home Screen" installs a notification-capable
/// standalone app instead of an ordinary browser bookmark.
///
/// iOS only treats a Home Screen item as a web app when the page declares a
/// manifest with a non-`browser` display mode (or the legacy
/// `apple-mobile-web-app-capable` meta tag); otherwise the saved item reopens
/// in the default browser, where these notifications are unavailable.
pub fn manifest_json() -> &'static str {
    include_str!("../web/notifications.webmanifest")
}

/// The PNG used as the notification's large icon and the web app icon.
pub fn notification_icon_png() -> &'static [u8] {
    NOTIFICATION_ICON
}

/// The monochrome PNG used as the Android notification badge.
pub fn notification_badge_png() -> &'static [u8] {
    NOTIFICATION_BADGE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_filters_by_recipient_and_cursor() {
        let notifier = Notifier::new();
        let first = notifier
            .record("alice", "bot", "o/r", "http://f/o/r/issues/1", "need a key")
            .unwrap();
        let second = notifier
            .record("bob", "bot", "o/r", "http://f/o/r/issues/2", "need access")
            .unwrap();

        assert_eq!(notifier.since("alice", 0, None).len(), 1);
        assert_eq!(notifier.since("alice", 0, None)[0].id, first);
        assert_eq!(notifier.since("ALICE", 0, None).len(), 1);
        assert!(notifier.since("alice", first, None).is_empty());
        assert_eq!(notifier.since("bob", 0, None)[0].id, second);
        assert_eq!(notifier.latest_id(), second);
    }

    #[test]
    fn an_old_generation_resets_the_cursor() {
        let notifier = Notifier::new();
        notifier.record("alice", "bot", "o/r", "http://f", "need a key");
        let generation = notifier.generation();

        // The current generation keeps the cursor, so the entry is not redelivered.
        assert!(notifier.since("alice", 1, Some(&generation)).is_empty());
        // A cursor from a previous process must not hide the restart's entries.
        assert_eq!(
            notifier.since("alice", 1, Some("previous-process")).len(),
            1
        );
        // A fresh page with no generation still honours its explicit cursor.
        assert!(notifier.since("alice", 1, None).is_empty());

        // A second process mints a different generation.
        assert_ne!(generation, Notifier::new().generation());
    }

    #[test]
    fn empty_messages_are_not_recorded() {
        let notifier = Notifier::new();
        assert_eq!(
            notifier.record("alice", "bot", "o/r", "http://f", "   "),
            None
        );
        assert!(notifier.since("alice", 0, None).is_empty());
    }

    #[test]
    fn message_is_truncated_on_a_char_boundary() {
        let notifier = Notifier::new();
        let body = "é".repeat(MAX_MESSAGE);
        notifier.record("alice", "bot", "o/r", "http://f", &body);
        let message = &notifier.since("alice", 0, None)[0].message;
        assert!(message.len() <= MAX_MESSAGE + '…'.len_utf8());
        assert!(message.ends_with('…'));
    }

    #[test]
    fn ring_buffer_keeps_the_newest_notifications() {
        let notifier = Notifier::new();
        for index in 0..(CAPACITY + 5) {
            notifier.record("alice", "bot", "o/r", "http://f", &format!("n{index}"));
        }
        let all = notifier.since("alice", 0, None);
        assert_eq!(all.len(), CAPACITY);
        assert!(all.first().unwrap().message.starts_with("n5"));
    }

    #[test]
    fn page_renders_humans_and_empty_hint() {
        let html = render_html(&["alice".into(), "bob".into()], false);
        assert!(html.contains("value=\"alice\""));
        assert!(html.contains("value=\"bob\""));
        assert!(html.contains("/notifications.json"));

        let empty = render_html(&[], false);
        assert!(empty.contains("No `human` users are configured"));
    }

    #[test]
    fn page_uses_a_service_worker_and_per_recipient_cursors() {
        let html = render_html(&["alice".into(), "bob".into()], false);
        // Mobile browsers reject `new Notification`, so the supported path is
        // `ServiceWorkerRegistration.showNotification`.
        assert!(
            html.contains(
                "navigator.serviceWorker.register('/notifications/sw.js', { scope: '/' })"
            )
        );
        assert!(html.contains("registration.showNotification"));
        // The worker must be active before the first poll so mobile browsers do
        // not fall back to the unsupported constructor on initial load.
        assert!(html.contains("setupServiceWorker().then(async function () {"));
        // Cursors are per recipient and reset when the process generation
        // changes.
        assert!(html.contains("const cursors = {}"));
        assert!(html.contains("data.generation !== generation"));
        // A stale response is rejected, and an in-flight old-generation batch
        // is abandoned after each awaited display.
        assert!(html.contains("function isCurrent(seq, recipient)"));
        assert!(html.contains("seq === requestSeq"));
        assert!(html.contains("generation !== batchGeneration"));
        // Deleting (not clearing) the maps stops an in-flight old-generation
        // display from writing back into the fresh state.
        assert!(
            html.contains("for (const key of Object.keys(delivered)) { delete delivered[key]; }")
        );
        assert!(
            html.contains("for (const key of Object.keys(displaying)) { delete displaying[key]; }")
        );
        assert!(!html.contains("let after = 0"));
    }

    #[test]
    fn page_is_installable_as_a_standalone_web_app() {
        let html = render_html(&["alice".into()], false);
        // Without these declarations iOS saves a plain bookmark that reopens
        // in the default browser, where notifications are unavailable.
        assert!(html.contains("rel=\"manifest\""), "{html}");
        assert!(html.contains("/notifications.webmanifest"), "{html}");
        assert!(html.contains("apple-touch-icon"), "{html}");
        assert!(
            html.contains("name=\"apple-mobile-web-app-capable\" content=\"yes\""),
            "{html}"
        );
        assert!(
            html.contains("name=\"mobile-web-app-capable\" content=\"yes\""),
            "{html}"
        );

        let manifest = manifest_json();
        assert!(
            manifest.contains("\"display\": \"standalone\""),
            "{manifest}"
        );
        assert!(
            manifest.contains("\"start_url\": \"/notifications\""),
            "{manifest}"
        );
        assert!(manifest.contains("\"scope\": \"/\""), "{manifest}");
        assert!(manifest.contains("/notifications/icon.png"), "{manifest}");
    }

    #[test]
    fn notification_options_include_an_icon_and_badge() {
        let html = render_html(&["alice".into()], false);
        assert!(html.contains("/notifications/icon.png"), "{html}");
        assert!(html.contains("/notifications/badge.png"), "{html}");

        // The served images are real PNGs (the mobile notification APIs need a
        // bitmap icon/badge, not an SVG).
        for image in [notification_icon_png(), notification_badge_png()] {
            assert_eq!(&image[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
        }
    }

    #[test]
    fn page_waits_for_an_active_service_worker() {
        let html = render_html(&["alice".into()], false);
        assert!(html.contains("function activeRegistration"), "{html}");
        assert!(html.contains("await activeRegistration(pending)"), "{html}");
        assert!(
            html.contains("worker.addEventListener('statechange'"),
            "{html}"
        );
        assert!(html.contains("'activated'"), "{html}");
        // The broad scope is what lets `navigator.serviceWorker.ready` resolve
        // on both `/notifications` and `/notify`.
        assert!(html.contains("{ scope: '/' }"), "{html}");
    }

    #[test]
    fn page_only_consumes_a_notification_once_it_is_displayed() {
        let html = render_html(&["alice".into()], false);
        // A rejected display (for example permission not yet granted on a new
        // Android install) must not advance the cursor past the entry.
        assert!(
            html.contains("await handle(recipient, notification)"),
            "{html}"
        );
        assert!(
            html.contains("await registration.showNotification(title, options)"),
            "{html}"
        );
        assert!(html.contains("rendered.has(notification.id)"), "{html}");
        assert!(html.contains("permission !== 'granted'"), "{html}");
        assert!(html.contains("Click \"Enable notifications\""), "{html}");
        // Granting permission re-polls immediately instead of losing the batch.
        assert!(
            html.contains("if (permission === 'granted') { permissionGranted(); await syncPush(false, true); await poll(); }"),
            "{html}"
        );
        // Only a contiguous handled prefix may advance the cursor, so a later
        // success never consumes an earlier failure.
        assert!(
            html.contains("if (handled) { committed = notification.id; }"),
            "{html}"
        );
        // A successfully displayed entry is remembered separately so retrying
        // an earlier failure does not raise the later entry a second time, and
        // overlapping polls share one in-flight display per id.
        assert!(html.contains("const delivered = {}"), "{html}");
        assert!(html.contains("deliveredSet.has(notification.id)"), "{html}");
        assert!(html.contains("inFlight.get(notification.id)"), "{html}");
    }

    #[test]
    fn page_can_upload_diagnostics() {
        let html = render_html(&["alice".into()], false);
        // The page can self-test the browser/OS notification path and upload
        // the report, because the Android failure is invisible to the server.
        assert!(html.contains("id=\"diagnostics-button\""), "{html}");
        assert!(html.contains("id=\"diagnostics\""), "{html}");
        assert!(
            html.contains("async function collectDiagnostics()"),
            "{html}"
        );
        assert!(html.contains("async function runDiagnostics()"), "{html}");
        assert!(
            html.contains("fetch('/notifications/diagnostics'"),
            "{html}"
        );
        // The report covers the state that decides whether the OS shows it.
        assert!(html.contains("notificationPermission"), "{html}");
        assert!(html.contains("getRegistrations()"), "{html}");
        assert!(html.contains("displayTest"), "{html}");
        // Registration failures must remain available in diagnostics even
        // though setup catches the error and polling continues.
        assert!(html.contains("serviceWorkerError"), "{html}");
        assert!(
            html.contains("serviceWorkerError = error.name + ': ' + error.message"),
            "{html}"
        );
    }

    #[test]
    fn page_offers_the_ca_certificate_when_configured() {
        // No configured CA: no download link, so the page never links to a 404.
        let without = render_html(&["alice".into()], false);
        assert!(!without.contains("/notifications/ca.crt"), "{without}");

        let with = render_html(&["alice".into()], true);
        assert!(with.contains("/notifications/ca.crt"), "{with}");
        assert!(with.contains("Download CA certificate"), "{with}");
        assert!(with.contains("download=\"forge-bot-ca.crt\""), "{with}");
    }
}
