//! `@agent` mention detection.
//!
//! Agent commands begin with a trigger and optional launch arguments.
//! Human notification handles can occur anywhere outside code.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};

/// The result of matching the configured trigger in a comment body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mention {
    /// Optional agent selected inline, e.g. `@agent --agent=codex`.
    pub agent: Option<String>,
    /// Explicit model; the dispatcher also snapshots an inherited conversation model here.
    #[serde(default)]
    pub model: Option<String>,
    /// Explicit effort; the dispatcher also snapshots an inherited conversation effort here.
    #[serde(default)]
    pub effort: Option<String>,
    /// Signed workflow offset. Admission snapshots the inherited value here.
    #[serde(default)]
    pub ascension: Option<i8>,
    /// The instruction left after removing the trigger.
    pub message: String,
}

impl Mention {
    /// The fallback instruction used when the mention carries no message.
    pub const DEFAULT_MESSAGE: &'static str =
        "Investigate the referenced issue or pull request and take the appropriate action.";

    /// The instruction, falling back to [`Mention::DEFAULT_MESSAGE`].
    pub fn message_or_default(&self) -> &str {
        let trimmed = self.message.trim();
        if trimmed.is_empty() {
            Self::DEFAULT_MESSAGE
        } else {
            trimmed
        }
    }
}

/// Only a leading trigger and the options immediately after it launch a task.
/// Later handles and option examples belong to the message.
pub fn extract_mention(body: &str, trigger: &str) -> Option<Mention> {
    let trigger = trigger.trim();
    if trigger.is_empty() {
        return None;
    }
    let start = body.len() - body.trim_start().len();
    let lower_trigger: String = trigger.chars().flat_map(char::to_lowercase).collect();
    let len = matching_prefix_len(&body[start..], &lower_trigger)?;
    let end = start + len;
    if body[end..].starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        || code_ranges(body).iter().any(|range| range.contains(&start))
    {
        return None;
    }
    extract_mention_at(body, start..end)
}

/// Parse launch arguments after an already resolved mention in the original body.
pub fn extract_mention_at(body: &str, range: Range<usize>) -> Option<Mention> {
    parse_options(body, range, false, &mut RequestOptions::default())
}

#[derive(Debug, Default)]
pub(crate) struct RequestOptions {
    pub after: Option<u64>,
    pub invalid_after: bool,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub follow_up: bool,
    pub repeat: bool,
    invalid: bool,
}

impl RequestOptions {
    pub fn allows_discussion(&self) -> bool {
        self.min.is_none() && self.max.is_none() && self.after.is_none() && !self.invalid_after
    }

    pub fn valid(&self) -> bool {
        !self.invalid
            && self.min.unwrap_or(1) <= self.max.unwrap_or(u32::MAX)
            && (!self.follow_up || self.allows_discussion())
    }
}

pub(crate) fn parse_options(
    body: &str,
    range: Range<usize>,
    navigator: bool,
    options: &mut RequestOptions,
) -> Option<Mention> {
    if !body[..range.start].trim().is_empty() {
        return None;
    }
    options_after_handle(&body[range.end..], navigator, options)
}

/// Parse the suffix of a resolved handle. The caller checks its position
/// for new requests or verifies evidence of a pre-upgrade delivery.
pub(crate) fn options_after_handle(
    after: &str,
    navigator: bool,
    options: &mut RequestOptions,
) -> Option<Mention> {
    // Reject the old colon selector rather than treating it as a default-agent request.
    let after_spaces = after.trim_start_matches([' ', '\t']);
    if after_spaces
        .strip_prefix(':')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_'))
    {
        return None;
    }
    let mut agent = None;
    let mut model = None;
    let mut effort = None;
    let mut ascension = None;
    let mut rest = after;
    // Only consume a leading run of recognized, nonempty options. Once
    // prose (or an unknown/invalid option) starts, preserve it verbatim.
    while rest.starts_with([' ', '\t']) {
        let argument = rest.trim_start_matches([' ', '\t']);
        let end = argument.find(char::is_whitespace).unwrap_or(argument.len());
        let token = &argument[..end];
        let (key, value) = token.split_once('=').unwrap_or((token, ""));
        // Consume even malformed scheduling options so admission can reject
        // them after authorization instead of launching an unguarded request.
        if key == "--after" {
            let number = value.parse::<u64>().ok().filter(|n| *n > 0);
            options.invalid_after |=
                options.after.is_some() || number.is_none() || value.starts_with('+');
            options.after = number;
            rest = &argument[end..];
            continue;
        }
        if key == "--repeat" {
            options.invalid |= options.repeat || token != key;
            options.repeat = true;
            rest = &argument[end..];
            continue;
        }
        if navigator && key == "--follow-up" {
            options.invalid |= options.follow_up || token != key;
            options.follow_up = true;
            rest = &argument[end..];
            continue;
        }
        if navigator && matches!(key, "--min_round" | "--max_round") {
            let slot = if key == "--min_round" {
                &mut options.min
            } else {
                &mut options.max
            };
            let number = value.parse::<u32>().ok().filter(|v| *v != 0);
            options.invalid |= slot.is_some() || number.is_none() || value.starts_with('+');
            *slot = number;
            rest = &argument[end..];
            continue;
        }
        if value.is_empty() {
            break;
        }
        match key {
            "--agent"
                if value
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '-' || c == '_') =>
            {
                agent = Some(value.to_owned())
            }
            "--ascension" | "--ascention"
                if value.starts_with(['+', '-'])
                    && value.len() > 1
                    && value[1..].bytes().all(|b| b.is_ascii_digit()) =>
            {
                ascension = Some(value.parse().unwrap_or_else(|_| {
                    if value.starts_with('-') {
                        i8::MIN
                    } else {
                        i8::MAX
                    }
                }));
            }
            "--model" => model = Some(value.to_owned()),
            "--effort" if crate::agent::is_effort_level(value) => effort = Some(value.to_owned()),
            _ => break,
        }
        rest = &argument[end..];
    }

    let message = rest.trim_start_matches(|c: char| c == ':' || c == ',' || c.is_whitespace());
    Some(Mention {
        agent,
        model,
        effort,
        ascension,
        message: message.trim().to_owned(),
    })
}

/// Find a complete, non-code user handle in the original text. Keeping byte
/// offsets lets option extraction preserve code examples in the actual task.
pub fn find_user_mention(body: &str, login: &str) -> Option<Range<usize>> {
    if login.is_empty() {
        return None;
    }
    let ranges = code_ranges(body);
    let needle = login.as_bytes();
    for (at, _) in body.match_indices('@') {
        if body[..at]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        {
            continue;
        }
        let end = at + 1 + needle.len();
        let Some(candidate) = body.as_bytes().get(at + 1..end) else {
            continue;
        };
        if !candidate.eq_ignore_ascii_case(needle) || !body.is_char_boundary(end) {
            continue;
        }
        if body
            .as_bytes()
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            || ranges
                .iter()
                .any(|range| at < range.end && end > range.start)
        {
            continue;
        }
        return Some(at..end);
    }
    None
}

/// Match lowercase characters while retaining byte boundaries in the original
/// text. Unicode lowercasing can change both byte length and character count.
fn matching_prefix_len(body: &str, lower_trigger: &str) -> Option<usize> {
    let mut expected = lower_trigger.chars();
    for (idx, ch) in body.char_indices() {
        for lower in ch.to_lowercase() {
            if expected.next() != Some(lower) {
                return None;
            }
        }
        // Only accept a match after consuming a complete original character.
        if expected.as_str().is_empty() {
            return Some(idx + ch.len_utf8());
        }
    }
    None
}

/// Return `body` with Markdown code spans and fenced blocks removed.
///
/// The forge does not linkify a login inside code, so a quoted `@user` in an
/// agent's report is not an addressed recipient. Removing code before mention
/// detection keeps such a quote from making an otherwise unambiguous comment
/// look like it addresses several users (issue #196).
///
/// A CommonMark parser identifies the code ranges, so inline spans, indented
/// blocks, fenced blocks, escapes, and paragraph interrupts follow the same
/// rules the forge's renderer uses.
pub fn strip_code(body: &str) -> String {
    let mut ranges = code_ranges(body);
    if ranges.is_empty() {
        return body.to_owned();
    }
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut out = String::with_capacity(body.len());
    let mut cursor = 0;
    for range in ranges {
        // Code ranges do not nest, but skip any that start inside a span
        // already removed.
        if range.start < cursor {
            continue;
        }
        out.push_str(&body[cursor..range.start]);
        // Keep a separator so words on either side do not concatenate.
        out.push(' ');
        cursor = range.end;
    }
    out.push_str(&body[cursor..]);
    out
}

/// The byte ranges of every inline code span and code block in `body`.
fn code_ranges(body: &str) -> Vec<Range<usize>> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    Parser::new_ext(body, options)
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => Some(range),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_is_a_single_positive_issue_number_in_the_option_prefix() {
        for navigator in [false, true] {
            for prefix in [
                "--after=17 --agent=codex --model=m --effort=high --ascension=+1",
                "--ascension=+1 --model=m --agent=codex --effort=high --after=17",
            ] {
                let mut options = RequestOptions::default();
                let task = "keep --after=9 and `--after=0`\n```\n--after=1\n```";
                let body = format!("@bot {prefix} {task}");
                let m = parse_options(&body, 0..4, navigator, &mut options).unwrap();
                assert_eq!(options.after, Some(17));
                assert!(!options.invalid_after);
                assert_eq!(m.message, task);
                assert_eq!(
                    m,
                    extract_mention(&body.replace(" --after=17", ""), "@bot").unwrap()
                );
            }
            for bad in [
                "--after",
                "--after=",
                "--after=0",
                "--after=-1",
                "--after=+1",
                "--after=１",
                "--after=#1",
                "--after=1.5",
                "--after=18446744073709551616",
                "--after=2 --after=2",
                "--after=x --after=1",
            ] {
                let mut options = RequestOptions::default();
                parse_options(&format!("@bot {bad} task"), 0..4, navigator, &mut options).unwrap();
                assert!(options.invalid_after, "{bad}");
            }
        }
    }

    #[test]
    fn ascention_alias_shares_the_ascension_option() {
        let body = "@planner --ascension=-1 --ascention=+1 --effort=medium do it";
        let mention = extract_mention(body, "@planner").unwrap();
        assert_eq!(mention.ascension, Some(1));
        assert_eq!(mention.effort.as_deref(), Some("medium"));
        assert_eq!(mention.message, "do it");
    }

    #[test]
    fn ascension_requires_signed_decimal_prefix_options() {
        for (value, expected) in [
            ("+2", 2),
            ("-3", -3),
            ("-0", 0),
            ("+0", 0),
            ("+99999999999999999999999", i8::MAX),
            ("-99999999999999999999999", i8::MIN),
        ] {
            let body =
                format!("@agent --ascension=-1 --model=x --ascension={value} do --ascension=-1");
            let m = extract_mention(&body, "@agent").unwrap();
            assert_eq!(m.ascension, Some(expected));
            assert_eq!(m.message, "do --ascension=-1");
        }
        for value in ["", "2", "+", "-", "-+1", "+2a", "+1.5", "−2"] {
            let instruction = format!("--ascension={value} --model=x do");
            let m = extract_mention(&format!("@agent {instruction}"), "@agent").unwrap();
            assert_eq!(m.ascension, None);
            assert_eq!(m.message, instruction);
        }
    }

    #[test]
    fn extracts_inline_launch_options() {
        for body in [
            "@agent --agent=codex --model=gpt-6.1-sol --effort=high fix it",
            "@agent\t--effort=high --model=gpt-6.1-sol --agent=codex fix it",
        ] {
            let m = extract_mention(body, "@agent").unwrap();
            assert_eq!(m.agent.as_deref(), Some("codex"));
            assert_eq!(m.model.as_deref(), Some("gpt-6.1-sol"));
            assert_eq!(m.effort.as_deref(), Some("high"));
            assert_eq!(m.message, "fix it");
        }
        let m = extract_mention(
            "@agent --model=old --model=provider/model.v2 --effort=low",
            "@agent",
        )
        .unwrap();
        assert_eq!(m.model.as_deref(), Some("provider/model.v2"));
        assert_eq!(m.message_or_default(), Mention::DEFAULT_MESSAGE);
    }

    #[test]
    fn launch_options_stop_at_instruction_or_invalid_option() {
        for instruction in [
            "fix --model=x",
            "--model= fix",
            "--effort=invalid fix",
            "--unknown=x --model=y",
            "\n--model=x fix",
        ] {
            let m = extract_mention(&format!("@agent {instruction}"), "@agent").unwrap();
            assert_eq!(m.model, None);
            assert_eq!(m.effort, None);
            assert_eq!(m.message, instruction.trim());
        }
    }

    #[test]
    fn old_serialized_mentions_keep_agent_defaults() {
        let m: Mention = serde_json::from_str(r#"{"agent":null,"message":"go"}"#).unwrap();
        assert_eq!(m.model, None);
        assert_eq!(m.effort, None);
    }

    #[test]
    fn extracts_simple_mention() {
        let m = extract_mention("@agent investigate this test failure", "@agent").unwrap();
        assert_eq!(m.agent, None);
        assert_eq!(m.message, "investigate this test failure");
    }

    #[test]
    fn rejects_old_colon_selectors() {
        assert!(extract_mention("@agent:codex fix it", "@agent").is_none());
        assert!(extract_mention("@agent :pi-rpc fix it", "@agent").is_none());
        assert!(extract_mention("@agent\t:codex fix it", "@agent").is_none());
    }

    #[test]
    fn extracts_agent_argument_after_clickable_mention() {
        let m = extract_mention("@agent --agent=pi-rpc review the diff", "@agent").unwrap();
        assert_eq!(m.agent.as_deref(), Some("pi-rpc"));
        assert_eq!(m.message, "review the diff");

        let m = extract_mention("@agent\t--agent=codex fix it", "@agent").unwrap();
        assert_eq!(m.agent.as_deref(), Some("codex"));
        assert_eq!(m.message, "fix it");
    }

    #[test]
    fn agent_argument_only_selects_at_start_after_whitespace() {
        let m = extract_mention("@agent fix --agent=pi-rpc", "@agent").unwrap();
        assert_eq!(m.agent, None);
        assert_eq!(m.message, "fix --agent=pi-rpc");

        assert!(extract_mention("@agent--agent=pi-rpc fix it", "@agent").is_none());
    }

    #[test]
    fn is_case_insensitive() {
        let m = extract_mention("  @Agent please review", "@agent").unwrap();
        assert_eq!(m.message, "please review");
    }

    #[test]
    fn only_leading_commands_launch_tasks() {
        for body in [
            "Hey @agent please review",
            "İİ @agent fix it",
            "Result.\n@agent --model=other fix",
            "    @agent code",
            "@agent.other",
        ] {
            assert!(extract_mention(body, "@agent").is_none(), "{body}");
        }
        let task = format!("{}\n@agent --model=other", "語".repeat(3000));
        let m = extract_mention(&format!("@agent --model=chosen {task}"), "@agent").unwrap();
        assert_eq!(m.model.as_deref(), Some("chosen"));
        assert_eq!(m.message, task);
    }

    #[test]
    fn keeps_unicode_message_at_a_character_boundary() {
        let m = extract_mention("\u{3000}@agent中文", "@agent").unwrap();
        assert_eq!(m.message, "中文");
    }

    #[test]
    fn matches_unicode_trigger_with_different_byte_lengths() {
        let m = extract_mention("@ⱥgent --agent=codex fix it", "@Ⱥgent").unwrap();
        assert_eq!(m.agent.as_deref(), Some("codex"));
        assert_eq!(m.message, "fix it");
    }

    #[test]
    fn checks_original_boundary_after_unicode_lowercase_expansion() {
        assert!(extract_mention("İ@agent ignore this; @agent do this", "@agent").is_none());
    }

    #[test]
    fn matches_complete_unicode_lowercase_expansions() {
        let m = extract_mention("@İ --agent=codex fix it", "@i\u{307}").unwrap();
        assert_eq!(m.agent.as_deref(), Some("codex"));
        assert_eq!(m.message, "fix it");

        assert!(extract_mention("@İ fix it", "@i").is_none());
    }

    #[test]
    fn ignores_email_and_substring() {
        assert!(extract_mention("mail me at foo@agent.com", "@agent").is_none());
        assert!(extract_mention("super@agentfoo", "@agent").is_none());
    }

    #[test]
    fn empty_message_uses_default() {
        let m = extract_mention("@agent", "@agent").unwrap();
        assert!(m.message.is_empty());
        assert_eq!(m.message_or_default(), Mention::DEFAULT_MESSAGE);
    }

    #[test]
    fn strips_leading_separators() {
        let m = extract_mention("@agent: do X", "@agent").unwrap();
        assert_eq!(m.message, "do X");
        let m = extract_mention("@agent, do Y", "@agent").unwrap();
        assert_eq!(m.message, "do Y");
    }

    #[test]
    fn matches_custom_trigger() {
        let m = extract_mention("@forge-bot build it", "@forge-bot").unwrap();
        assert_eq!(m.message, "build it");
    }

    #[test]
    fn strips_inline_code_spans() {
        let body = "review `@shylock-bot` / `@shylock-reviewer` now";
        let stripped = strip_code(body);
        assert!(!stripped.contains("@shylock-bot"));
        assert!(!stripped.contains("@shylock-reviewer"));
        assert!(stripped.contains("review"));
        assert!(stripped.contains("now"));
    }

    #[test]
    fn strips_fenced_code_blocks() {
        let body = "@agent look\n```\n@other ping\n```\nafter";
        let stripped = strip_code(body);
        assert!(stripped.contains("@agent"));
        assert!(!stripped.contains("@other"));
        assert!(stripped.contains("after"));
    }

    #[test]
    fn keeps_unmatched_backticks_and_multibyte_text() {
        let stripped = strip_code("café ` open @user");
        assert!(stripped.contains("café"));
        assert!(stripped.contains("@user"));
    }

    #[test]
    fn unequal_backtick_runs_stay_literal() {
        // One opening backtick but a two-backtick "closer" is literal text in
        // CommonMark, so both mentions remain visible to routing.
        let stripped = strip_code("@a review `literal @b please``now");
        assert!(stripped.contains("@a"));
        assert!(stripped.contains("@b"));
    }

    #[test]
    fn strips_inline_code_across_lines() {
        // Forgejo renders a code span that spans the line break, hiding @b.
        let stripped = strip_code("@a review `quoted\n@b`");
        assert!(stripped.contains("@a"));
        assert!(!stripped.contains("@b"));
    }

    #[test]
    fn blank_line_ends_a_pending_inline_span() {
        // A code span cannot cross a blank line, so @b is literal text.
        let stripped = strip_code("@a review `quoted\n\n@b`");
        assert!(stripped.contains("@a"));
        assert!(stripped.contains("@b"));
    }

    #[test]
    fn fence_closer_must_match_the_opening_run() {
        // A shorter run is content, not a closer, so @b stays inside code.
        let stripped = strip_code("@a review\n````\n```\n@b\n````");
        assert!(stripped.contains("@a"));
        assert!(!stripped.contains("@b"));

        // A run followed by non-whitespace is content, not a closer.
        let stripped = strip_code("@a review\n```\n```example\n@b\n```");
        assert!(stripped.contains("@a"));
        assert!(!stripped.contains("@b"));
    }

    #[test]
    fn invalid_fence_openers_do_not_swallow_the_rest() {
        // An info string may not contain backticks, so this is an inline code
        // span followed by the reviewer mention.
        let stripped = strip_code("```@b```\n@a review");
        assert!(stripped.contains("@a"));
        assert!(!stripped.contains("@b"));

        // Four spaces of indentation start an indented code block, not a fence;
        // the mention after it is a normal paragraph.
        let stripped = strip_code("    ```\n@a review");
        assert!(stripped.contains("@a"));
    }

    #[test]
    fn escaped_backticks_are_not_code_delimiters() {
        // Backslash escapes (and their parity) keep both mentions outside code.
        let stripped = strip_code("@a review \\`literal @b please\\`");
        assert!(stripped.contains("@a"));
        assert!(stripped.contains("@b"));

        // An even number of backslashes leaves the backtick unescaped.
        let stripped = strip_code("@a review \\\\`@b`");
        assert!(stripped.contains("@a"));
        assert!(!stripped.contains("@b"));
    }

    #[test]
    fn block_interrupts_stop_inline_spans() {
        // A thematic break ends the paragraph, so the backticks do not pair.
        let stripped = strip_code("@a review `quoted\n***\n@b please`");
        assert!(stripped.contains("@a"));
        assert!(stripped.contains("@b"));
    }
}

#[cfg(test)]
mod navigator_tests {
    use super::*;

    #[test]
    fn bounds_mix_with_launch_options_only_in_the_navigator_prefix() {
        for prefix in [
            "--min_round=2 --agent=codex --max_round=3 --model=m --effort=high",
            "--effort=high --max_round=3 --model=m --min_round=2 --agent=codex",
        ] {
            let body = format!("@nav --ascension=-1 --after=2 {prefix} do this --max_round=0");
            let mut options = RequestOptions::default();
            let mention = parse_options(&body, 0..4, true, &mut options).unwrap();
            assert_eq!(mention.ascension, Some(-1));
            assert!(options.valid());
            assert_eq!(options.after, Some(2));
            assert_eq!((options.min, options.max), (Some(2), Some(3)));
            assert_eq!(mention.message, "do this --max_round=0");
            assert_eq!(mention.agent.as_deref(), Some("codex"));
            assert_eq!(mention.model.as_deref(), Some("m"));
            assert_eq!(mention.effort.as_deref(), Some("high"));
            assert!(
                extract_mention_at(&body, 0..4)
                    .unwrap()
                    .message
                    .contains("--max_round=3")
            );
        }
    }

    #[test]
    fn navigator_follow_up_is_a_standalone_mode_in_the_option_prefix() {
        let body = "@nav --model=m --follow-up --agent=codex explain --follow-up";
        let mut options = RequestOptions::default();
        let mention = parse_options(body, 0..4, true, &mut options).unwrap();
        assert!(options.valid() && options.follow_up);
        assert_eq!(mention.model.as_deref(), Some("m"));
        assert_eq!(mention.agent.as_deref(), Some("codex"));
        assert_eq!(mention.message, "explain --follow-up");
        assert!(
            extract_mention_at(body, 0..4)
                .unwrap()
                .message
                .starts_with("--follow-up")
        );
        for option in [
            "--follow-up=1",
            "--follow-up --follow-up",
            "--after=2 --follow-up",
            "--follow-up --max_round=1",
            "--min_round=2 --follow-up",
        ] {
            let mut options = RequestOptions::default();
            parse_options(&format!("@nav {option} go"), 0..4, true, &mut options);
            assert!(!options.valid(), "{option}");
        }
    }

    #[test]
    fn malformed_or_repeated_bounds_are_invalid() {
        for option in [
            "--min_round",
            "--max_round=",
            "--min_round=-1",
            "--max_round=+1",
            "--min_round=abc",
            "--max_round=0",
            "--min_round=4294967296",
            "--min_round=2 --min_round=2",
            "--max_round=5 --max_round=4",
            "--max_round=1 --min_round=2",
        ] {
            let mut bounds = RequestOptions::default();
            parse_options(&format!("@nav {option} go"), 0..4, true, &mut bounds);
            assert!(!bounds.valid(), "{option}");
        }
    }
}
