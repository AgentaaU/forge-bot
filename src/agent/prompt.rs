//! Select prompt instructions from the call context, then substitute literal values.

use crate::config::UserRole;
use crate::forge::{ReplyTarget, ReviewCommentTarget};
use crate::location::ForgeKind;

use super::{
    AgentContext, AgentRequest, ContextUsage, DependencyAction, NavigatorStep, NavigatorTask,
};

macro_rules! template {
    ($path:expr) => {
        include_str!(concat!("../../templates/prompt/", $path, ".txt"))
    };
}

fn is_human(context: &AgentContext, author: &str) -> bool {
    context
        .humans
        .iter()
        .any(|login| login.eq_ignore_ascii_case(author))
}

fn review_author(context: &AgentContext) -> Option<&str> {
    let author = if context.automatic_event {
        context.pull_request_author.as_deref()
    } else {
        Some(context.requester.as_str())
    };
    author.map(str::trim).filter(|login| !login.is_empty())
}

fn forge_cli(forge: Option<ForgeKind>) -> Option<&'static str> {
    match forge? {
        ForgeKind::Forgejo => Some("fj"),
        ForgeKind::Gitea => Some("tea"),
        ForgeKind::GitHub => Some("gh"),
        ForgeKind::GitLab => Some("glab"),
        ForgeKind::Unknown => None,
    }
}

// Choose one complete file. The macros expand only file paths at compile time.
fn select_template(context: &AgentContext, follow_up: bool) -> &'static str {
    if let Some(nav) = &context.navigator {
        return match nav.task {
            NavigatorTask::Research(NavigatorStep::ProjectStatus) => template!("navigator/step-1"),
            NavigatorTask::Research(NavigatorStep::ExpertResearch) => template!("navigator/step-2"),
            NavigatorTask::Research(NavigatorStep::FeedbackAndExercise) => {
                template!("navigator/step-3")
            }
            NavigatorTask::Verify(..) => template!("navigator/verify"),
        };
    }
    if let Some(action) = context.dependency_action {
        use DependencyAction::{Accept, Dispatch};
        return match (
            action,
            &context.planner_target,
            &context.orchestrator_targets,
        ) {
            (Dispatch, Some(_), _) => template!("planner/resume-issue"),
            (Accept, Some(_), _) => template!("planner/accept-issue"),
            (Dispatch, _, Some(_)) => unreachable!("only acceptance resumes an orchestrator"),
            (Accept, _, Some(_)) => template!("orchestrator/accept-issue"),
            // Navigator's work handoff belongs to the research sequence.
            (Dispatch, None, None) => template!("navigator/blocked"),
            (Accept, None, None) => template!("navigator/resume"),
        };
    }
    macro_rules! pr {
        ($role:literal, $suffix:literal) => {
            if inline_target(context).is_some() {
                template!(concat!($role, "/inline-pr", $suffix))
            } else {
                template!(concat!($role, "/initial-pr", $suffix))
            }
        };
    }
    // Research runs on separate issues. A discussion can be the first
    // prompt ever dispatched in the goal's own session.
    let follow_up = follow_up || context.navigator_follow_up;
    let human_reply = follow_up
        && !context.automatic_event
        && context.humans.first().is_some_and(|login| {
            !login.is_empty() && login.eq_ignore_ascii_case(context.requester.trim())
        });
    if context.is_reviewer && context.is_pull_request {
        macro_rules! review {
            ($route:literal) => {
                if !follow_up {
                    pr!("reviewer", $route)
                } else if context.first_pr_review {
                    template!(concat!("reviewer/first-pr-follow-up", $route))
                } else {
                    template!(concat!("reviewer/follow-up-pr", $route))
                }
            };
        }
        let author = review_author(context);
        let direct_reply =
            (context.requester_role.is_none() && !context.automatic_event && author.is_some())
                || context.requester_role == Some(UserRole::Navigator)
                || author.is_some_and(|login| is_human(context, login));
        return match (direct_reply, author) {
            _ if human_reply && context.first_pr_review => {
                template!("reviewer/first-pr-follow-up-human")
            }
            _ if human_reply => template!("reviewer/follow-up-pr-human"),
            (true, _) => review!("-direct"),
            (_, Some(_)) => review!("-agent"),
            (_, None) => review!("-lookup"),
        };
    }
    if follow_up {
        return match (context.issue_after_pr_review, human_reply) {
            (true, true) => template!("reviewer/follow-up-issue-human"),
            (true, false) => template!("reviewer/follow-up-issue"),
            (false, true) if inline_target(context).is_some() => {
                template!("follow-up-inline-human")
            }
            (false, true) => template!("follow-up-human"),
            (false, false) => template!("follow-up"),
        };
    }
    if context.is_reviewer {
        return template!("reviewer/initial-issue");
    }
    if context.orchestrator_targets.is_some() {
        return if context.is_pull_request {
            pr!("orchestrator", "")
        } else {
            template!("orchestrator/initial-issue")
        };
    }
    if context.planner_target.is_some() {
        return if context.is_pull_request {
            pr!("planner", "")
        } else {
            template!("planner/initial-issue")
        };
    }
    if context.is_pull_request {
        pr!("default", "")
    } else {
        template!("default/initial-issue")
    }
}

/// Render initial and follow-up prompts with synthetic inputs only, even on a live server.
pub(crate) fn role_prompts(role: UserRole) -> (String, String) {
    let is_reviewer = role == UserRole::Reviewer;
    let request = AgentRequest {
        location: if is_reviewer {
            "https://forge.example/owner/repo/pulls/1#issuecomment-2"
        } else {
            "https://forge.example/owner/repo/issues/1#issuecomment-2"
        }
        .parse()
        .expect("valid example comment URL"),
        message: "{message}".into(),
    };
    let mut context = AgentContext {
        forge: request.location.host_str().map(ForgeKind::from_host),
        title: Some("{title}".into()),
        workspace: "{working_directory}".into(),
        requester: "{caller}".into(),
        reviewer: Some("{reviewer}".into()),
        humans: vec!["{human}".into()],
        planner_target: (role == UserRole::Planner).then(|| "{default}".into()),
        orchestrator_targets: (role == UserRole::Orchestrator).then(|| {
            crate::identity::OrchestratorTargets {
                default: "{default}".into(),
                planner: "{planner}".into(),
                orchestrator: "{orchestrator}".into(),
            }
        }),
        navigator: (role == UserRole::Navigator).then(|| super::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            parent: "{parent}".into(),
            round: 1,
            task: NavigatorTask::Research(NavigatorStep::ProjectStatus),
            targets: crate::identity::NavigatorTargets {
                default: "{default}".into(),
                planner: "{planner}".into(),
                orchestrator: "{orchestrator}".into(),
            },
        }),
        is_reviewer,
        issue_number: Some(1),
        is_pull_request: is_reviewer,
        ..Default::default()
    };
    let initial = build_prompt(&request, &context);
    // The discussion is on the goal, outside the isolated step conversation.
    context.navigator_follow_up = context.navigator.take().is_some();
    (initial, build_follow_up_prompt(&request, &context))
}

// Only scan the template. Values can contain arbitrary braces and newlines.
fn render(mut template: &str, value: impl Fn(&str) -> String) -> String {
    let mut output = String::with_capacity(template.len());
    while let Some((prefix, tail)) = template.split_once("{{ ") {
        let (name, rest) = tail.split_once(" }}").expect("closed prompt field");
        output.push_str(prefix);
        output.push_str(&value(name));
        template = rest;
    }
    output.push_str(template);
    output
}

fn inline_target(context: &AgentContext) -> Option<&ReviewCommentTarget> {
    let ReplyTarget::ReviewComment(target) = &context.reply_target else {
        return None;
    };
    // Zero is unset. Negative lines anchor the old side of the diff.
    (context.is_pull_request
        && !context.automatic_event
        && target.review_id > 0
        && !target.path.is_empty()
        && target.line != 0)
        .then_some(target)
}

// Select existing context-dependent lines before literal substitution.
// Thread guidance is determined solely by the chosen file, never by missing fields.
fn context_lines(template: &str, context: &AgentContext) -> String {
    let issue = context.is_issue() && context.issue_number.is_some_and(|n| n > 0);
    let reviewer = context.reviewer.is_some();
    let optional = [
        ("{{ forge_cli }}", forge_cli(context.forge).is_some()),
        ("{{ title }}", context.title.is_some()),
        ("{{ human }}", !context.humans.is_empty()),
        ("{{ reviewer }}", reviewer),
        (
            "{{ ascension }}",
            !reviewer && context.ascension != 0 && context.linked_issue.is_none(),
        ),
        ("{{ issue_number }}", issue),
    ];
    template
        .split_inclusive('\n')
        .filter(|line| {
            optional
                .iter()
                .all(|(field, present)| *present || !line.contains(field))
        })
        .collect()
}

fn prompt_template(context: &AgentContext, follow_up: bool) -> String {
    context_lines(select_template(context, follow_up), context)
}

/// Estimate the percentage of a full context window used by one prompt's fixed text.
///
/// Set [`AgentContext::follow_up`] for both live and resumed follow-ups. Only
/// selected lines count, including whitespace but excluding all substitutions.
/// The estimate assumes four characters per token, rounded up. Supply the
/// window size in tokens or pass `None` if unknown. Missing or zero capacity
/// returns `None`.
///
/// ```
/// use forge_bot::agent::{AgentContext, estimate_preset_context_percent};
///
/// let mut context = AgentContext::default();
/// let window = Some(128_000);
/// let initial = estimate_preset_context_percent(&context, window).unwrap();
/// context.follow_up = true;
/// let follow_up = estimate_preset_context_percent(&context, window).unwrap();
/// assert!(follow_up < initial);
/// println!("Initial: {initial:.4}%, follow-up: {follow_up:.4}%");
/// ```
pub fn estimate_preset_context_percent(
    context: &AgentContext,
    window_tokens: Option<u64>,
) -> Option<f64> {
    let capacity = window_tokens?;
    ContextUsage {
        used: estimate_preset_tokens(context),
        capacity,
    }
    .percent()
}

// The window size may only become available after dispatch.
pub(crate) fn estimate_preset_tokens(context: &AgentContext) -> u64 {
    let template = prompt_template(context, context.follow_up);
    let preset = render(&template, |_| String::new());
    preset.chars().count().div_ceil(4) as u64
}

fn prompt(request: &AgentRequest, context: &AgentContext, follow_up: bool) -> String {
    let template = prompt_template(context, follow_up);
    let working_directory = context
        .host_user
        .as_deref()
        .filter(|_| context.workspace.as_os_str().is_empty())
        .and_then(|user| context.executor.account(user))
        .map(|account| account.home.as_path())
        .unwrap_or(context.workspace.as_path());
    let targets = || {
        context
            .orchestrator_targets
            .as_ref()
            .expect("orchestrator template")
    };
    let navigator = || context.navigator.as_ref().expect("navigator template");
    let review = || inline_target(context).expect("inline instruction");
    render(&template, |name| match name {
        "title" => context.title.clone().expect("title header"),
        "source" => if context.automatic_event {
            "the PR submitter's login"
        } else {
            "the invoking comment author's login at the linked comment"
        }
        .into(),
        "forge" => match context.forge {
            Some(ForgeKind::Unknown) | None => "forge".into(),
            Some(forge) => forge.to_string(),
        },
        "forge_cli" => forge_cli(context.forge).expect("CLI instruction").into(),
        "working_directory" => working_directory.display().to_string(),
        "issue_number" => context
            .issue_number
            .expect("implementation issue")
            .to_string(),
        "reviewer" => context.reviewer.clone().expect("reviewer instruction"),
        "ascension" => format!("{:+}", context.ascension),
        "option" if context.ascension != 0 => format!(" --ascension={:+}", context.ascension),
        "option" => String::new(),
        "review_id" => review().review_id.to_string(),
        "path" => review().path.clone(),
        "line" => review().line.to_string(),
        "human" => context.humans[0].clone(),
        "location" => request.location.to_string(),
        "message" if context.navigator.is_some() => request.message.clone(),
        "message" => request.message.trim().into(),
        "parent" => navigator().parent.clone(),
        "prior_findings" => match &navigator().task {
            NavigatorTask::Verify(_, findings) => findings.clone(),
            _ => unreachable!("verification template"),
        },
        "round" => navigator().round.to_string(),
        "step" => match navigator().task {
            NavigatorTask::Research(step) | NavigatorTask::Verify(step, _) => {
                step.number().to_string()
            }
        },
        "steps" => NavigatorStep::COUNT.to_string(),
        "orchestrator" => navigator().targets.orchestrator.clone(),
        "planner" => navigator().targets.planner.clone(),
        "default" => navigator().targets.default.clone(),
        "event" => if context.automatic_event {
            "event"
        } else {
            "comment"
        }
        .into(),
        "target" => context.planner_target.clone().expect("planner template"),
        "default_login" => targets().default.clone(),
        "planner_login" => targets().planner.clone(),
        "orchestrator_login" => targets().orchestrator.clone(),
        "login" => review_author(context)
            .expect("agent review template")
            .into(),
        _ => panic!("unknown prompt field {name}"),
    })
}

pub fn build_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, context.follow_up)
}

/// Live follow-ups use the same template selection as resumed conversations.
pub(crate) fn build_follow_up_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::fixtures::orchestrator_targets;

    fn assert_preset_tokens(context: &AgentContext, tokens: u64) {
        assert_eq!(
            estimate_preset_context_percent(context, Some(128_000)),
            Some(100.0 * tokens as f64 / 128_000.0)
        );
    }

    #[test]
    fn preset_estimate_counts_only_selected_issue_lines() {
        let mut context = AgentContext::default();
        assert_preset_tokens(&context, 157);
        context.ascension = 2;
        assert_preset_tokens(&context, 180);

        context.forge = Some(ForgeKind::Forgejo);
        context.title = Some("Title".into());
        context.issue_number = Some(530);
        context.humans.push("human".into());
        context.reviewer = Some("reviewer".into());
        // A reviewer replaces the standalone ascension line. 1,127 fixed characters.
        assert_preset_tokens(&context, 282);
        let value = "測試🦀 {{ title }}\n{{ human }}".repeat(1024);
        context.repository = value.clone();
        context.title = Some(value.clone());
        context.workspace = value.clone().into();
        context.humans = vec![value.clone()];
        context.reviewer = Some(value);
        context.issue_number = Some(u64::MAX);
        assert_preset_tokens(&context, 282);
    }

    #[test]
    fn preset_estimate_preserves_small_follow_up_percentages() {
        let (request, mut context) = sample();
        let live = build_follow_up_prompt(&request, &context);
        context.follow_up = true;
        assert_eq!(build_prompt(&request, &context), live);
        // The shared follow-up has 51 fixed characters.
        assert_preset_tokens(&context, 13);
        let estimate = |window| estimate_preset_context_percent(&context, window);
        assert_eq!(estimate(None), None);
        assert_eq!(estimate(Some(0)), None);
        assert_eq!(estimate(Some(256_000)), Some(0.005078125));
        assert!(estimate(Some(u64::MAX)).unwrap() > 0.0);
    }

    #[test]
    fn preset_estimate_tracks_review_scenario() {
        let (_, mut context) = sample();
        context.is_reviewer = true;
        context.humans.push("human".into());
        assert_preset_tokens(&context, 203);
        context.requester = "reviewer🦀 {{ login }}".repeat(1024);
        assert_preset_tokens(&context, 203);
        context.reply_target = ReplyTarget::Conversation;
        assert_preset_tokens(&context, 168);
        context.follow_up = true;
        context.first_pr_review = true;
        assert_preset_tokens(&context, 139);
        context.first_pr_review = false;
        assert_preset_tokens(&context, 43);
    }

    #[test]
    fn preset_estimate_respects_follow_up_overrides() {
        let mut context = AgentContext {
            follow_up: true,
            planner_target: Some("worker".into()),
            dependency_action: Some(DependencyAction::Dispatch),
            ..Default::default()
        };
        assert_preset_tokens(&context, 96);
        context.navigator = Some(crate::agent::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            parent: "parent".into(),
            round: 1,
            task: NavigatorTask::Research(NavigatorStep::ProjectStatus),
            targets: Default::default(),
        });
        assert_preset_tokens(&context, 358);
        context.navigator.as_mut().unwrap().parent = "決定 {{ parent }}".repeat(1024);
        assert_preset_tokens(&context, 358);
    }

    #[test]
    fn workflow_links_show_the_reviewed_worker_and_reviewer_prompts() {
        let (mut request, mut context) = sample();
        context.reply_target = ReplyTarget::Conversation;
        context.is_pull_request = false;
        context.issue_number = Some(499);
        request.location = "https://forge.example/o/r/issues/499#issuecomment-9"
            .parse()
            .unwrap();
        let worker = template!("default/initial-issue");
        assert_eq!(select_template(&context, false), worker);
        context.reviewer = Some("reviewer".into());
        assert_eq!(select_template(&context, false), worker);

        insta::assert_snapshot!("workflow_worker", build_prompt(&request, &context));
        context.is_pull_request = true;
        request.location = "https://forge.example/o/r/pulls/500#issuecomment-10"
            .parse()
            .unwrap();
        context.is_reviewer = true;
        assert_eq!(
            select_template(&context, false),
            template!("reviewer/initial-pr-agent")
        );
        insta::assert_snapshot!("workflow_reviewer", build_prompt(&request, &context));
    }

    // Check the structural invariant separately from the wording so updating a
    // snapshot cannot silently introduce other differences in inline prompts.
    fn added_line<'a>(ordinary: &str, inline: &'a str) -> &'a str {
        let extra = inline
            .split_inclusive('\n')
            .find(|line| !ordinary.contains(line))
            .expect("one extra instruction");
        assert_eq!(inline.replacen(extra, "", 1), ordinary);
        extra
    }

    #[test]
    fn inline_templates_add_only_the_thread_instruction() {
        for (ordinary, inline) in [
            (
                template!("follow-up-human"),
                template!("follow-up-inline-human"),
            ),
            (
                template!("default/initial-pr"),
                template!("default/inline-pr"),
            ),
            (
                template!("planner/initial-pr"),
                template!("planner/inline-pr"),
            ),
            (
                template!("orchestrator/initial-pr"),
                template!("orchestrator/inline-pr"),
            ),
            (
                template!("reviewer/initial-pr-direct"),
                template!("reviewer/inline-pr-direct"),
            ),
            (
                template!("reviewer/initial-pr-agent"),
                template!("reviewer/inline-pr-agent"),
            ),
            (
                template!("reviewer/initial-pr-lookup"),
                template!("reviewer/inline-pr-lookup"),
            ),
        ] {
            insta::assert_snapshot!("inline_template_instruction", added_line(ordinary, inline));
        }
    }

    #[test]
    fn render_preserves_literal_text_around_empty_and_multiline_values() {
        let output = render(
            "[Note] Check this.\n[human] Contact {{ human }}.\nbefore {{ empty }} after\n{{ empty }}\n{{ message }}\n",
            |name| match name {
                "human" => "admin".into(),
                "empty" => String::new(),
                "message" => "{{ empty }}\nsecond line".into(),
                _ => unreachable!(),
            },
        );
        // Make the final newline visible to Insta, which trims trailing whitespace.
        insta::assert_snapshot!(format!("{output}<end>"));
    }

    #[test]
    fn human_instruction_is_selected_independently_of_request_text() {
        let (mut request, mut context) = sample();
        request.message = "[human] literal\n{{ human }}".into();
        insta::assert_snapshot!("without_human", build_prompt(&request, &context));
        context.humans.push("admin".into());
        insta::assert_snapshot!("with_human", build_prompt(&request, &context));
    }

    #[test]
    fn inline_prompts_add_only_the_thread_instruction() {
        let (request, mut context) = sample();
        context.humans = vec!["admin".into()];
        context.reviewer = Some("reviewer".into());
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for role in [
                UserRole::Default,
                UserRole::Reviewer,
                UserRole::Planner,
                UserRole::Orchestrator,
            ] {
                context.is_reviewer = role == UserRole::Reviewer;
                context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
                context.orchestrator_targets =
                    (role == UserRole::Orchestrator).then(orchestrator_targets);
                context.reply_target = ReplyTarget::Conversation;
                let ordinary = build_prompt(&request, &context);
                let follow_up = build_follow_up_prompt(&request, &context);
                context.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
                    review_id: 7,
                    path: "src/{{ line }}.rs".into(),
                    line: -42,
                    extra_lines_count: 0,
                });
                let inline = build_prompt(&request, &context);
                insta::assert_snapshot!("inline_instruction", added_line(&ordinary, &inline));
                assert_eq!(build_follow_up_prompt(&request, &context), follow_up);
                context.follow_up = true;
                assert_eq!(build_prompt(&request, &context), follow_up);
                context.follow_up = false;
            }
        }
    }

    #[test]
    fn inline_guidance_requires_a_pr_comment_with_review_coordinates() {
        let (request, mut context) = sample();
        let anchor = context.reply_target.clone();
        context.reply_target = ReplyTarget::Conversation;
        insta::assert_snapshot!("pr_conversation", build_prompt(&request, &context));
        context.humans.push(context.requester.clone());
        let ordinary = build_prompt(&request, &context);
        let follow_up = build_follow_up_prompt(&request, &context);
        assert_eq!(
            select_template(&context, true),
            template!("follow-up-human")
        );
        for (review_id, path, line) in [(7, "src/lib.rs", 0), (0, "src/lib.rs", 42), (7, "", 42)] {
            context.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id,
                path: path.into(),
                line,
                extra_lines_count: 0,
            });
            assert_eq!(build_prompt(&request, &context), ordinary);
            assert_eq!(build_follow_up_prompt(&request, &context), follow_up);
        }
        context.reply_target = anchor;
        context.is_pull_request = false;
        let issue = build_prompt(&request, &context);
        context.reply_target = ReplyTarget::Conversation;
        assert_eq!(build_prompt(&request, &context), issue);
    }

    #[test]
    fn reviewer_instructions_by_forge() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.reply_target = ReplyTarget::Conversation;
        for forge in [
            Some(ForgeKind::Forgejo),
            Some(ForgeKind::Gitea),
            Some(ForgeKind::GitHub),
            Some(ForgeKind::GitLab),
            Some(ForgeKind::Unknown),
            None,
        ] {
            context.forge = forge;
            let name = forge.map_or_else(|| "unspecified".into(), |kind| kind.to_string());
            snapshot_conversation(&format!("review_on_{name}"), &request, &context);
        }
    }

    #[test]
    fn omitted_fields_keep_paragraph_spacing_and_literal_message_lines() {
        let (mut request, _) = sample();
        request.message = "{{ title }}\n{{ human }}".into();
        let context = AgentContext {
            workspace: "/srv/worker/ws".into(),
            ..Default::default()
        };
        insta::assert_snapshot!("minimal", build_prompt(&request, &context));
    }

    #[test]
    fn substituted_values_are_literal_in_initial_and_follow_up_prompts() {
        let (mut request, mut context) = sample();
        request.message = "  Keep {title}, {{location}} and {caller}  ".into();
        context.title = Some("{message}".into());
        context.requester = " {human} ".into();
        context.humans = vec!["admin".into()];
        snapshot_conversation("literal_values", &request, &context);
    }

    fn snapshot_conversation(name: &str, request: &AgentRequest, context: &AgentContext) {
        let initial = build_prompt(request, context);
        let follow_up = build_follow_up_prompt(request, context);
        let mut resumed = context.clone();
        resumed.follow_up = true;
        assert_eq!(build_prompt(request, &resumed), follow_up);
        // Insta normalizes trailing whitespace. Keep the final newline exact.
        assert_eq!(follow_up.strip_suffix('\n'), Some(follow_up.trim_end()));
        insta::assert_snapshot!(name, format!("{initial}\n--- Follow-up ---\n{follow_up}"));
    }

    #[test]
    fn workflow_instructions_are_independent_of_forge() {
        let (request, mut context) = sample();
        context.issue_number = Some(4);
        context.reply_target = ReplyTarget::Conversation;
        context.reviewer = Some("reviewer".into());
        for role in [
            UserRole::Default,
            UserRole::Planner,
            UserRole::Orchestrator,
            UserRole::Reviewer,
        ] {
            context.is_reviewer = role == UserRole::Reviewer;
            context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
            context.orchestrator_targets =
                (role == UserRole::Orchestrator).then(orchestrator_targets);
            for pr in [false, true] {
                context.is_pull_request = pr;
                for caller in [None, Some(UserRole::Default)] {
                    context.requester_role = caller;
                    context.forge = Some(ForgeKind::Forgejo);
                    let instructions = |context: &AgentContext| {
                        let prompt = build_prompt(&request, context);
                        prompt.split_once("Requested work:\n").unwrap().1.to_owned()
                    };
                    let expected = instructions(&context);
                    for forge in [
                        Some(ForgeKind::Gitea),
                        Some(ForgeKind::GitHub),
                        Some(ForgeKind::GitLab),
                        Some(ForgeKind::Unknown),
                        None,
                    ] {
                        context.forge = forge;
                        assert_eq!(instructions(&context), expected, "{role:?} {forge:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn orchestrator_offers_the_same_roles_by_task_size_on_every_route() {
        let (request, mut context) = sample();
        context.orchestrator_targets = Some(orchestrator_targets());
        let check = |prompt: String| {
            assert!(prompt.contains("@worker (default) for simple, direct work"));
            assert!(prompt.lines().any(|line| {
                line.contains(
                    "@planner (planner) for medium tasks that need a plan and validation steps",
                ) && line.contains("responsible for completing the whole task")
            }));
            assert!(prompt.contains("@other-lead (orchestrator) for large, long-running tasks"));
        };

        check(build_prompt(&request, &context)); // Inline PR comment.
        context.reply_target = ReplyTarget::Conversation;
        check(build_prompt(&request, &context));
        context.is_pull_request = false;
        context.issue_number = Some(4);
        check(build_prompt(&request, &context));
        context.dependency_action = Some(DependencyAction::Accept);
        check(build_follow_up_prompt(&request, &context));
    }

    #[test]
    fn delegation_fields_are_required_only_for_orchestrator_handoffs() {
        let (mut request, mut context) = sample();
        request.message = "Keep {{ planner_login }} and {{ orchestrator_login }} literal.".into();
        context.is_orchestrator = true;
        context.orchestrator_targets = Some(orchestrator_targets());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains(&request.message));
        assert!(prompt.contains("@worker"));
        assert!(prompt.contains("@other-lead"));
        assert!(prompt.contains("@planner"));
        let follow_up = build_follow_up_prompt(&request, &context);
        context.orchestrator_targets = None;
        assert_eq!(follow_up, build_follow_up_prompt(&request, &context));
    }

    #[test]
    fn worker_and_coordinator_prompts() {
        let (mut request, mut context) = sample();
        request.message = "  {{ context.title }} <test> & {% endif %}  ".into();
        context.title = Some("A < B & C".into());
        context.humans = vec!["admin".into()];

        let check_roles = |name: &str, request: &AgentRequest, mut context: AgentContext| {
            snapshot_conversation(&format!("{name}_worker"), request, &context);
            context.planner_target = Some("worker".into());
            snapshot_conversation(&format!("{name}_planner"), request, &context);
            context.planner_target = None;
            context.orchestrator_targets = Some(orchestrator_targets());
            snapshot_conversation(&format!("{name}_orchestrator"), request, &context);
        };

        context.automatic_event = true;
        request.location.set_fragment(None);
        check_roles("automatic", &request, context.clone());

        context.automatic_event = false;
        context.is_pull_request = false;
        context.issue_number = Some(4);
        context.reply_target = ReplyTarget::Conversation;
        context.ascension = -2;
        context.reviewer = Some("review-bot".into());
        for (forge, host) in [
            (ForgeKind::Forgejo, "forge.example"),
            (ForgeKind::GitHub, "github.com"),
        ] {
            context.forge = Some(forge);
            request.location = format!("https://{host}/o/r/issues/4#issuecomment-9")
                .parse()
                .unwrap();
            check_roles(&forge.to_string(), &request, context.clone());
        }
    }

    #[test]
    fn reviewer_prompts() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.reply_target = ReplyTarget::Conversation;
        for (recipient, caller, role) in [
            ("direct", "human", None),
            ("agent", "bot", Some(UserRole::Default)),
            ("lookup", "", None),
        ] {
            context.requester = caller.into();
            context.requester_role = role;
            snapshot_conversation(&format!("reviewer_pr_{recipient}"), &request, &context);
        }
    }

    #[test]
    fn issue_review_ignores_pr_links_and_findings_recipients() {
        let (mut request, mut context) = sample();
        request.message =
            "Review https://forge.example/o/r/pulls/9 {{ login }} {{ source }}".into();
        context.is_reviewer = true;
        context.is_pull_request = false;
        context.humans = vec!["human".into()];
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (origin, automatic) in [("event", true), ("comment", false)] {
                context.automatic_event = automatic;
                insta::allow_duplicates! {
                    for (caller, role) in [("bot", Some(UserRole::Default)), ("other", None), ("", None)] {
                        context.requester = caller.into();
                        context.requester_role = role;
                        snapshot_conversation(&format!("{forge}_issue_review_{origin}"), &request, &context);
                    }
                }
            }
        }
    }

    #[test]
    fn human_replies_on_live_and_resumed_follow_ups() {
        let (request, mut context) = sample();
        context.humans = vec!["alice".into(), "bob".into()];
        for (caller, role, automatic, mention) in [
            ("Alice", UserRole::Human, false, true),
            ("bob", UserRole::Human, false, false),
            ("planner", UserRole::Planner, false, false),
            ("alice", UserRole::Human, true, false),
        ] {
            context.requester = caller.into();
            context.requester_role = Some(role);
            context.automatic_event = automatic;
            context.pull_request_author = Some("alice".into());
            for (reviewer, pr, first, returning) in [
                (false, false, false, false),
                (false, true, false, false),
                (true, false, false, false),
                (true, false, false, true),
                (true, true, true, false),
                (true, true, false, false),
            ] {
                context.is_reviewer = reviewer;
                context.is_pull_request = pr;
                context.first_pr_review = first;
                context.issue_after_pr_review = returning;
                context.follow_up = false;
                let live = build_follow_up_prompt(&request, &context);
                context.follow_up = true;
                assert_eq!(live, build_prompt(&request, &context));
                assert_eq!(live.contains("@alice"), mention);
                assert_eq!(
                    live.contains("review id 7, file `src/lib.rs`, line 42"),
                    mention && pr && !reviewer
                );
                assert_eq!(
                    live.contains("Run local builds or tests only to diagnose a CI failure"),
                    first
                );
                if first {
                    assert!(live.contains("formally approve the final head without mentions"));
                }
                if reviewer && pr && role == UserRole::Planner {
                    assert!(live.contains("@planner"));
                }
            }
        }
    }

    #[test]
    fn coordinator_follow_ups_use_the_shared_templates_without_delegation_targets() {
        for navigator in [true, false] {
            let (mut request, mut context) = sample();
            request.message = "Status?\n{{ human }}".into();
            context.navigator_follow_up = navigator;
            context.is_orchestrator = !navigator;
            context.humans = vec!["alice".into(), "bob".into()];
            context.ascension = 2;
            assert_eq!(context.effort_offset(), 0);
            for (author, automatic, pr, expected) in [
                ("Alice", false, true, template!("follow-up-inline-human")),
                ("alice", false, false, template!("follow-up-human")),
                ("bob", false, true, template!("follow-up")),
                ("alice", true, true, template!("follow-up")),
            ] {
                context.requester = author.into();
                context.automatic_event = automatic;
                context.is_pull_request = pr;
                context.follow_up = false;
                let live = build_follow_up_prompt(&request, &context);
                if navigator {
                    assert_eq!(live, build_prompt(&request, &context));
                }
                context.follow_up = true;
                assert_eq!(live, build_prompt(&request, &context));
                assert_eq!(select_template(&context, true), expected);
                assert!(live.contains("Status?\n{{ human }}"));
            }
        }
    }

    #[test]
    fn first_pr_review_in_an_existing_conversation() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.follow_up = true;
        context.humans = vec!["admin".into(), "human".into()];
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (route, automatic, login) in [
                ("direct", false, "human"),
                ("agent", false, "bot"),
                ("lookup", false, ""),
                ("event_agent", true, "bot"),
                ("event_lookup", true, ""),
            ] {
                context.automatic_event = automatic;
                context.requester = login.into();
                context.pull_request_author = Some(login.into());
                context.first_pr_review = false;
                let later = build_prompt(&request, &context);
                context.first_pr_review = true;
                let first = build_prompt(&request, &context);
                assert_eq!(first, build_follow_up_prompt(&request, &context));
                insta::assert_snapshot!(
                    format!("{forge}_first_pr_{route}"),
                    format!("{first}\n--- Later review ---\n{later}")
                );
            }
        }
    }

    #[test]
    fn dependency_resume_prompts() {
        let (mut request, mut context) = sample();
        request.location = "https://forge.example/o/r/issues/4".parse().unwrap();
        request.message = "Dependency #5 closed.".into();
        context.issue_number = Some(4);
        context.is_pull_request = false;
        context.reply_target = ReplyTarget::Conversation;
        context.ascension = 2;
        for (name, role) in [
            ("planner", UserRole::Planner),
            ("orchestrator", UserRole::Orchestrator),
            ("navigator", UserRole::Navigator),
        ] {
            context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
            context.orchestrator_targets =
                (role == UserRole::Orchestrator).then(orchestrator_targets);
            for (stage, action) in [
                ("dispatch", DependencyAction::Dispatch),
                ("accept", DependencyAction::Accept),
            ] {
                if role == UserRole::Orchestrator && action == DependencyAction::Dispatch {
                    continue;
                }
                context.dependency_action = Some(action);
                let prompt = build_prompt(&request, &context);
                assert_eq!(prompt, build_follow_up_prompt(&request, &context));
                insta::assert_snapshot!(format!("{name}_{stage}"), prompt);
            }
        }
    }

    #[test]
    fn ascension_on_pr_handoffs() {
        let (request, mut context) = sample();
        context.ascension = -2;
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (name, role) in [
                ("planner", UserRole::Planner),
                ("orchestrator", UserRole::Orchestrator),
            ] {
                context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
                context.orchestrator_targets =
                    (role == UserRole::Orchestrator).then(orchestrator_targets);
                context.reviewer = None;
                let initial = build_prompt(&request, &context);
                context.reviewer = Some("reviewer".into());
                assert_eq!(initial, build_prompt(&request, &context));
                snapshot_conversation(&format!("{forge}_pr_{name}"), &request, &context);
            }
        }
        let (request, mut context) = sample();
        context.ascension = -2;
        insta::assert_snapshot!("unlinked_pr", build_prompt(&request, &context));
        context.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        insta::assert_snapshot!("linked_pr", build_prompt(&request, &context));
        context.reviewer = Some("reviewer".into());
        insta::assert_snapshot!("linked_pr_reviewed", build_prompt(&request, &context));
    }

    #[test]
    fn worker_requests_review_before_ci_finishes_only_with_a_reviewer() {
        let (request, mut context) = sample();
        let check = |context: &mut AgentContext, trigger: &str| {
            context.reviewer = None;
            let unreviewed = build_prompt(&request, context);
            context.reviewer = Some("review-bot".into());
            let reviewed = build_prompt(&request, context);
            let handoff = added_line(&unreviewed, &reviewed);
            assert!(handoff.starts_with(trigger));
            assert!(handoff.contains("including review fixes. Do not wait for remote CI."));
            assert!(handoff.contains("one new top-level PR conversation comment per head"));
            assert!(handoff.contains("Start with @review-bot and mention no one else"));
            assert!(handoff.ends_with("End the turn after dispatch.\n"));
        };

        let update = "Request review immediately after pushing each locally tested PR head";
        check(&mut context, update); // Inline PR comment.
        context.reply_target = ReplyTarget::Conversation;
        check(&mut context, update);
        context.is_pull_request = false;
        context.issue_number = Some(4);
        check(
            &mut context,
            "Request review immediately after submitting a locally tested PR and after pushing each new head",
        );
    }

    #[test]
    fn worker_routing_is_independent_of_the_caller() {
        let (mut request, mut context) = sample();
        context.issue_number = Some(467);
        context.reply_target = ReplyTarget::Conversation;
        context.humans = vec!["admin".into(), "human".into()];
        context.ascension = -2;
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (route, path) in [("issue", "issues"), ("pr", "pulls")] {
                context.is_pull_request = route == "pr";
                request.location = format!("https://forge.example/o/r/{path}/467#issuecomment-9")
                    .parse()
                    .unwrap();
                for (review, reviewer) in [("reviewed", Some("review-bot")), ("unreviewed", None)] {
                    context.reviewer = reviewer.map(str::to_owned);
                    context.requester.clear();
                    context.requester_role = None;
                    snapshot_conversation(&format!("{forge}_{route}_{review}"), &request, &context);
                    let initial = build_prompt(&request, &context);
                    let follow_up = build_follow_up_prompt(&request, &context);
                    for (caller, role) in [
                        ("human", None),
                        ("unknown", None),
                        ("worker", Some(UserRole::Default)),
                        ("planner", Some(UserRole::Planner)),
                        ("navigator", Some(UserRole::Navigator)),
                        ("orchestrator", Some(UserRole::Orchestrator)),
                        ("reviewer", Some(UserRole::Reviewer)),
                    ] {
                        context.requester = caller.into();
                        context.requester_role = role;
                        assert_eq!(build_prompt(&request, &context), initial, "{caller}");
                        assert_eq!(
                            build_follow_up_prompt(&request, &context),
                            follow_up,
                            "{caller}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reviewer_routes_findings_to_the_caller_or_automatic_submitter() {
        let (mut request, mut context) = sample();
        context.humans = vec!["admin".into(), "Alice".into()];
        context.is_reviewer = true;
        context.pull_request_author = Some("submitter-bot".into());
        for (route, caller, role) in [
            ("human", "alice", Some(UserRole::Default)),
            ("navigator", "nav", Some(UserRole::Navigator)),
            ("agent", "caller-bot", Some(UserRole::Default)),
            ("lookup", "", None),
        ] {
            context.requester = caller.into();
            context.requester_role = role;
            snapshot_conversation(&format!("inline_review_{route}"), &request, &context);
        }

        context.automatic_event = true;
        context.requester = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        request.location.set_fragment(None);
        for (route, submitter) in [
            ("human", Some("alice")),
            ("agent", Some("submitter-bot")),
            ("lookup", None),
        ] {
            context.pull_request_author = submitter.map(str::to_owned);
            snapshot_conversation(&format!("automatic_review_{route}"), &request, &context);
            let expected = build_follow_up_prompt(&request, &context);
            context.requester = "caller-bot".into();
            assert_eq!(build_follow_up_prompt(&request, &context), expected);
            context.requester = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        }
    }

    #[test]
    fn automatic_worker_handoffs() {
        let (mut request, mut context) = sample();
        request.location.set_fragment(None);
        context.reply_target = ReplyTarget::Conversation;
        context.automatic_event = true;
        context.requester = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
        context.reviewer = Some("review-bot".into());
        context.humans = vec!["human".into()];
        for event in ["action_run_failure", "merge_conflict"] {
            request.message = event.into();
            snapshot_conversation(event, &request, &context);
        }
    }

    #[test]
    fn navigator_preserves_literal_inputs_for_each_step() {
        let (mut request, mut context) = sample();
        request.message = "  {{ reports }}  ".into();
        context.navigator = Some(crate::agent::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            parent: "parent".into(),
            round: 3,
            task: NavigatorTask::Research(NavigatorStep::ProjectStatus),
            targets: crate::identity::NavigatorTargets {
                orchestrator: "lead-bot".into(),
                planner: "plan-bot".into(),
                default: "worker-bot".into(),
            },
        });
        for step in [
            NavigatorStep::ProjectStatus,
            NavigatorStep::ExpertResearch,
            NavigatorStep::FeedbackAndExercise,
        ] {
            context.navigator.as_mut().unwrap().task = NavigatorTask::Research(step);
            let prompt = build_prompt(&request, &context);
            assert_eq!(prompt, build_follow_up_prompt(&request, &context));
            insta::assert_snapshot!(
                format!("navigator_step_{}", step.number()),
                prompt.replace(" \n", "␠\n")
            );
        }
    }

    fn sample() -> (AgentRequest, AgentContext) {
        (
            AgentRequest {
                location: "https://forge.example/o/r/pulls/4#issuecomment-9"
                    .parse()
                    .unwrap(),
                message: " fix this ".into(),
            },
            AgentContext {
                forge: Some(ForgeKind::Forgejo),
                repository: "o/r".into(),
                title: Some("A title".into()),
                workspace: "/srv/worker/ws".into(),
                host_user: Some("worker".into()),
                executor: std::sync::Arc::new(crate::executor::Executor::with_accounts_for_tests(
                    std::collections::BTreeMap::from([(
                        "worker".into(),
                        crate::executor::HostAccount {
                            name: "worker".into(),
                            uid: 1000,
                            gid: 1000,
                            home: "/srv/worker".into(),
                        },
                    )]),
                )),
                requester: "alice".into(),
                requester_role: Some(UserRole::Default),
                is_pull_request: true,
                reply_target: ReplyTarget::ReviewComment(ReviewCommentTarget {
                    review_id: 7,
                    path: "src/lib.rs".into(),
                    line: 42,
                    extra_lines_count: 0,
                }),
                ..Default::default()
            },
        )
    }

    #[test]
    fn model_and_effort_settings_do_not_change_the_task_prompt() {
        let (request, mut context) = sample();
        let prompt = build_prompt(&request, &context);

        insta::assert_snapshot!("inline_worker", prompt);
        context.model = Some("provider/requested-model".into());
        context.effort = Some("high".into());
        assert_eq!(build_prompt(&request, &context), prompt);

        context.explicit_model = true;
        context.explicit_effort = true;
        assert_eq!(build_prompt(&request, &context), prompt);
    }

    #[test]
    fn prompt_falls_back_to_host_home_when_workspace_is_empty() {
        let (request, mut context) = sample();
        context.workspace.clear();
        insta::assert_snapshot!(build_prompt(&request, &context));
    }
}
