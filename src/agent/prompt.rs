//! Select prompt instructions from the call context, then substitute literal values.

use crate::config::UserRole;
use crate::forge::{ReplyTarget, ReviewCommentTarget};
use crate::location::ForgeKind;

use super::{AgentContext, AgentRequest, DependencyAction};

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
        return match nav.step {
            1 => template!("navigator-step-1"),
            2 => template!("navigator-step-2"),
            3 => template!("navigator-step-3"),
            4 => template!("navigator-step-4"),
            _ => unreachable!("invalid Navigator step"),
        };
    }
    if let Some(action) = context.dependency_action {
        use DependencyAction::{Accept, Dispatch};
        return match (
            action,
            &context.planner_target,
            &context.orchestrator_target,
        ) {
            (Dispatch, Some(_), _) => template!("issue-workflow/resume-planner"),
            (Accept, Some(_), _) => template!("issue-workflow/accept-planner"),
            (Dispatch, _, Some(_)) => template!("issue-workflow/resume-orchestrator"),
            (Accept, _, Some(_)) => template!("issue-workflow/accept-orchestrator"),
            // Navigator's work handoff belongs to the research sequence.
            (Dispatch, None, None) => template!("navigator-blocked"),
            (Accept, None, None) => template!("navigator-resume"),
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
    if context.is_reviewer {
        if context.is_issue() {
            return if follow_up {
                template!("reviewer/follow-up-issue")
            } else {
                template!("reviewer/initial-issue")
            };
        }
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
        let direct_reply = (context.uses_issue_workflow()
            && context.requester_role.is_none()
            && !context.automatic_event
            && author.is_some())
            || context.requester_role == Some(UserRole::Navigator)
            || author.is_some_and(|login| is_human(context, login));
        return match (direct_reply, author) {
            (true, _) => review!("-direct"),
            (_, Some(_)) => review!("-agent"),
            (_, None) => review!("-lookup"),
        };
    }
    if context.orchestrator_target.is_some() {
        return match (follow_up, context.is_pull_request) {
            (true, true) => template!("orchestrator/follow-up-pr"),
            (true, false) => template!("orchestrator/follow-up"),
            (false, true) => pr!("orchestrator", ""),
            _ if context.uses_issue_workflow() => template!("issue-workflow/initial-orchestrator"),
            _ => template!("orchestrator/initial"),
        };
    }
    if context.planner_target.is_some() {
        return if follow_up {
            template!("planner/follow-up")
        } else if context.is_pull_request {
            pr!("planner", "")
        } else if context.uses_issue_workflow() {
            template!("issue-workflow/initial-planner")
        } else {
            template!("planner/initial")
        };
    }
    if follow_up {
        template!("default/follow-up")
    } else if context.is_pull_request {
        pr!("default", "")
    } else if !context.uses_issue_workflow() {
        template!("default/initial")
    } else if context.reviewer.is_some() {
        template!("issue-workflow/initial-worker")
    } else {
        template!("issue-workflow/initial-worker-unreviewed")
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
    let context = AgentContext {
        forge: request.location.host_str().map(ForgeKind::from_host),
        repository: "{repository}".into(),
        title: Some("{title}".into()),
        workspace: "{working_directory}".into(),
        requester: "{caller}".into(),
        reviewer: Some("{reviewer}".into()),
        humans: vec!["{human}".into()],
        planner_target: (role == UserRole::Planner).then(|| "{default}".into()),
        orchestrator_target: (role == UserRole::Orchestrator).then(|| "{default}".into()),
        navigator: (role == UserRole::Navigator).then(|| super::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            parent: "{parent}".into(),
            round: 1,
            step: 1,
            decisions: "{latest decisions}".into(),
        }),
        is_reviewer,
        issue_number: Some(1),
        is_pull_request: is_reviewer,
        ..Default::default()
    };
    (
        build_prompt(&request, &context),
        build_follow_up_prompt(&request, &context),
    )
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
    let workflow = context.uses_issue_workflow();
    let optional = [
        ("{{ forge }}", context.forge.is_some()),
        ("{{ forge_cli }}", forge_cli(context.forge).is_some()),
        ("{{ repository }}", !context.repository.is_empty()),
        ("{{ title }}", context.title.is_some()),
        ("{{ human }}", !context.humans.is_empty()),
        ("{{ reviewer }}", reviewer),
        (
            "{{ ascension }}",
            !reviewer && context.ascension != 0 && context.linked_issue.is_none(),
        ),
        ("{{ issue_number }}", issue),
        ("{{ forge_name }}", workflow),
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

fn prompt(request: &AgentRequest, context: &AgentContext, follow_up: bool) -> String {
    let template = context_lines(select_template(context, follow_up), context);
    let working_directory = context
        .host_user
        .as_deref()
        .filter(|_| context.workspace.as_os_str().is_empty())
        .and_then(|user| context.executor.account(user))
        .map(|account| account.home.as_path())
        .unwrap_or(context.workspace.as_path());
    let navigator = || context.navigator.as_ref().expect("navigator template");
    let review = || inline_target(context).expect("inline instruction");
    render(&template, |name| match name {
        "origin" => if context.automatic_event {
            "by an automatic forge event"
        } else {
            "from a forge comment"
        }
        .into(),
        "repository" => context.repository.clone(),
        "title" => context.title.clone().expect("title header"),
        "source" => if context.automatic_event {
            "the PR submitter's login"
        } else {
            "the invoking comment author's login at the linked comment"
        }
        .into(),
        "forge" => context.forge.expect("forge header").to_string(),
        "forge_name" => context
            .forge
            .expect("issue workflow forge")
            .display_name()
            .into(),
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
        "decisions" => navigator().decisions.clone(),
        "round" => navigator().round.to_string(),
        "step" => navigator().step.to_string(),
        "event" => if context.automatic_event {
            "event"
        } else {
            "comment"
        }
        .into(),
        "target" => context
            .orchestrator_target
            .as_ref()
            .or(context.planner_target.as_ref())
            .expect("delegation template")
            .clone(),
        "login" => review_author(context)
            .expect("agent review template")
            .into(),
        _ => panic!("unknown prompt field {name}"),
    })
}

pub fn build_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, context.follow_up)
}

/// Live follow-ups reuse the initial workflow and keep role-specific updates and routing.
pub(crate) fn build_follow_up_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_links_show_the_reviewed_worker_and_reviewer_prompts() {
        let (_, mut context) = sample();
        context.reply_target = ReplyTarget::Conversation;
        context.is_pull_request = false;
        context.issue_number = Some(499);
        context.reviewer = Some("reviewer".into());
        assert_eq!(
            select_template(&context, false),
            template!("issue-workflow/initial-worker")
        );

        context.is_pull_request = true;
        context.is_reviewer = true;
        assert_eq!(
            select_template(&context, false),
            template!("reviewer/initial-pr-agent")
        );
    }

    #[test]
    fn inline_templates_add_only_the_thread_instruction() {
        let instruction = "For inline discussion reply in the same review thread (review id {{ review_id }}, file `{{ path }}`, line {{ line }}). Use top-level PR conversation comments for agent handoffs.\n";
        for (ordinary, inline) in [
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
            assert!(!ordinary.contains("For inline discussion"));
            assert_eq!(inline.matches(instruction).count(), 1);
            assert_eq!(inline.replace(instruction, ""), ordinary);
        }
    }

    #[test]
    fn human_instruction_is_selected_independently_of_request_text() {
        let (mut request, mut context) = sample();
        request.message = "[human] literal\n{{ human }}".into();
        context.humans.clear();
        let ordinary = build_prompt(&request, &context);
        assert!(ordinary.contains(&request.message));
        assert!(!ordinary.contains("Only if a check or action requires a human"));
        context.humans.push("admin".into());
        let with_human = build_prompt(&request, &context);
        assert_eq!(
            with_human,
            format!(
                "{ordinary}Only if a check or action requires a human, explain what you need and why in a comment mentioning only @admin. Continue unblocked work.\n"
            )
        );
    }

    #[test]
    fn inline_follow_ups_keep_the_short_prompt_for_live_and_resumed_sessions() {
        let (request, mut context) = sample();
        context.humans.push("admin".into());
        context.reviewer = Some("reviewer".into());
        for reviewer in [false, true] {
            context.is_reviewer = reviewer;
            context.follow_up = false;
            assert!(build_prompt(&request, &context).contains("same review thread"));
            let live = build_follow_up_prompt(&request, &context);
            assert!(!live.contains("same review thread"));
            assert!(!live.contains("requires a human"));
            assert_eq!(live.contains("Post actionable findings"), reviewer);
            context.follow_up = true;
            assert_eq!(build_prompt(&request, &context), live);
        }
    }

    #[test]
    fn bracketed_template_prose_is_literal() {
        let template = "[Note] Check this.\n[human] Contact {{ human }}.\n";
        assert_eq!(
            render(template, |_| "admin".into()),
            "[Note] Check this.\n[human] Contact admin.\n"
        );
    }

    #[test]
    fn coordinator_human_instruction_immediately_precedes_dispatch() {
        let (request, mut context) = sample();
        context.forge = Some(ForgeKind::GitHub);
        for planner in [true, false] {
            context.planner_target = planner.then(|| "worker".into());
            context.orchestrator_target = (!planner).then(|| "worker".into());
            context.humans.clear();
            let ordinary = build_prompt(&request, &context);
            let (before, dispatch) = ordinary.rsplit_once("\nAfter dispatching").unwrap();
            assert!(!before.ends_with('\n'));
            assert!(!before.contains("requires a human"));
            assert_eq!(dispatch.lines().count(), 1);
            context.humans.push("admin".into());
            let with_human = build_prompt(&request, &context);
            assert_eq!(
                with_human,
                format!(
                    "{before}\nOnly if a check or action requires a human, explain what you need and why in a comment mentioning only @admin. Continue unblocked work.\nAfter dispatching{dispatch}"
                )
            );
        }
    }

    #[test]
    fn render_preserves_literal_text_around_empty_and_multiline_values() {
        let output = render(
            "before {{ empty }} after\n{{ empty }}\n{{ message }}\n",
            |name| match name {
                "empty" => String::new(),
                "message" => "{{ empty }}\nsecond line".into(),
                _ => unreachable!(),
            },
        );
        assert_eq!(output, "before  after\n\n{{ empty }}\nsecond line\n");
    }

    #[test]
    fn only_the_inline_instruction_changes_between_pr_conversation_and_thread() {
        let (request, mut context) = sample();
        let instruction = "For inline discussion reply in the same review thread (review id 7, file `src/{{ line }}.rs`, line -42). Use top-level PR conversation comments for agent handoffs.\n";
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
                context.orchestrator_target =
                    (role == UserRole::Orchestrator).then(|| "worker".into());
                context.reply_target = ReplyTarget::Conversation;
                let ordinary = build_prompt(&request, &context);
                assert!(!ordinary.contains("For inline discussion"));
                assert!(!ordinary.contains("agent handoffs"));
                assert!(!ordinary.ends_with("\n\n"));
                context.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
                    review_id: 7,
                    path: "src/{{ line }}.rs".into(),
                    line: -42,
                    extra_lines_count: 0,
                });
                let inline = build_prompt(&request, &context);
                assert_eq!(inline.matches(instruction).count(), 1);
                assert_eq!(inline.replace(instruction, ""), ordinary);
            }
        }
    }

    #[test]
    fn every_reply_route_uses_only_plain_fields_for_its_role() {
        let (request, mut context) = sample();
        context.humans = vec!["human".into()];
        context.ascension = 1;
        for (role, caller) in [
            (None, "agent"),
            (None, "human"),
            (None, ""),
            (Some(UserRole::Navigator), "nav"),
            (Some(UserRole::Planner), "planner"),
            (Some(UserRole::Orchestrator), "orchestrator"),
        ] {
            context.requester_role = role;
            context.requester = caller.into();
            for (is_reviewer, is_pr, reviewer) in [
                (false, true, None),
                (false, false, Some("reviewer")),
                (true, true, Some("reviewer")),
                (true, false, None),
            ] {
                context.is_reviewer = is_reviewer;
                context.is_pull_request = is_pr;
                context.reviewer = reviewer.map(str::to_owned);
                for follow_up in [false, true] {
                    let text = prompt(&request, &context, follow_up);
                    assert!(!text.contains("{%") && !text.contains("{{"));
                    assert_eq!(
                        text.contains("acting as a reviewer"),
                        is_reviewer && !follow_up
                    );
                    assert_eq!(
                        text.contains("On PR submission"),
                        !is_reviewer && !follow_up && reviewer.is_some()
                    );
                    assert_eq!(
                        text.contains("Post actionable findings"),
                        is_reviewer && is_pr
                    );
                    assert_eq!(text.contains("Follow-up at"), follow_up);
                }
            }
        }
    }

    #[test]
    fn initial_prompts_recommend_the_cli_for_the_context_forge() {
        let (request, mut context) = sample();
        for (forge, instruction) in [
            (ForgeKind::Forgejo, "Use fj to access forgejo."),
            (ForgeKind::Gitea, "Use tea to access gitea."),
            (ForgeKind::GitHub, "Use gh to access github."),
            (ForgeKind::GitLab, "Use glab to access gitlab."),
        ] {
            context.forge = Some(forge);
            assert!(build_prompt(&request, &context).contains(instruction));
            assert!(!build_follow_up_prompt(&request, &context).contains(instruction));
        }
        for forge in [None, Some(ForgeKind::Unknown)] {
            context.forge = forge;
            let text = build_prompt(&request, &context);
            assert!(!text.contains(" to access "));
            assert!(text.contains(r#"Use "$TMPDIR" for scratch files"#));
        }
    }

    #[test]
    fn omitted_fields_keep_paragraph_spacing_and_literal_message_lines() {
        let (mut request, _) = sample();
        request.message = "{{ title }}\n{{ human }}".into();
        let text = build_prompt(&request, &AgentContext::default());
        assert!(text.contains(
            "Location: https://forge.example/o/r/pulls/4#issuecomment-9\nYour working directory:"
        ));
        assert!(text.contains("Requested work:\n{{ title }}\n{{ human }}\n\nInspect the request"));
    }

    #[test]
    fn substituted_values_are_literal_in_initial_and_follow_up_prompts() {
        let (mut request, mut context) = sample();
        request.message = "  Keep {title}, {{location}} and {caller}  ".into();
        context.title = Some("{message}".into());
        context.requester = " {human} ".into();
        context.humans = vec!["admin".into()];
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Title: {message}\n"));
        assert!(prompt.contains("Requested work:\nKeep {title}, {{location}} and {caller}\n\n"));
        let next = build_follow_up_prompt(&request, &context);
        assert!(next.contains("Keep {title}, {{location}} and {caller}\n"));
        assert!(!next.contains("@{human}"));
        assert!(prompt.contains("mentioning only @admin"));
    }

    #[test]
    fn coordination_preserves_plain_text_and_shared_request_details() {
        let (mut request, mut context) = sample();
        request.message = "  {{ context.title }} <test> & {% endif %}  ".into();
        context.title = Some("A < B & C".into());
        context.automatic_event = true;
        context.humans = vec!["admin".into()];
        let header = concat!(
            "Agent invoked by an automatic forge event.\n",
            "Forge: forgejo\nLocation: https://forge.example/o/r/pulls/4#issuecomment-9\n",
            "Repository: o/r\nTitle: A < B & C\nYour working directory: /srv/worker/ws\n",
        );
        assert!(build_prompt(&request, &context).starts_with(header));
        for planner in [true, false] {
            context.planner_target = planner.then(|| "worker".into());
            context.orchestrator_target = (!planner).then(|| "worker".into());
            let initial = build_prompt(&request, &context);
            assert!(initial.starts_with(header));
            assert!(initial.contains("mentioning only @admin"));
            assert!(!initial.contains("reply in the same review thread"));
            assert!(!initial.contains("make the needed changes"));
            let follow_up = build_follow_up_prompt(&request, &context);
            assert!(follow_up.contains("{{ context.title }} <test> & {% endif %}\n"));
            assert!(!follow_up.contains("same review thread"));
            assert!(!follow_up.contains("Use the available tools"));
            assert_eq!(initial.contains("acting as a planner"), planner);
            assert_eq!(initial.contains("acting as an orchestrator"), !planner);
            assert!(initial.contains("@worker"));
            for text in [initial, follow_up] {
                if planner {
                    assert!(!text.contains("Navigator"));
                }
                assert_eq!(text.matches("{%").count(), 1); // Only the supplied message.
            }
        }
    }

    #[test]
    fn worker_pr_description_targets_only_the_implementation_issue() {
        let (request, mut context) = sample();
        context.issue_number = Some(467);
        for role in [
            None,
            Some(UserRole::Planner),
            Some(UserRole::Navigator),
            Some(UserRole::Orchestrator),
        ] {
            context.requester_role = role;
            for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
                context.forge = Some(forge);
                for reviewed in [false, true] {
                    context.reviewer = reviewed.then(|| "review-bot".into());
                    context.is_pull_request = false;
                    let text = build_prompt(&request, &context);
                    let reviewer_closes = reviewed && forge == ForgeKind::Forgejo;
                    assert_eq!(text.contains("Closes #467"), !reviewer_closes, "{text}");
                    assert_eq!(
                        text.contains("Implementation issue: #467"),
                        reviewer_closes,
                        "{text}"
                    );
                    assert!(text.contains("PR description"));
                    assert_eq!(
                        text.contains("request review of the current head"),
                        reviewed
                    );
                    assert_eq!(
                        text.contains("Verify any required PR actually merged"),
                        forge == ForgeKind::Forgejo && !reviewed
                    );
                    assert_eq!(text.contains("Leave reviewed work open"), reviewer_closes);
                    assert!(!text.contains("Without a reviewer"));
                    context.is_pull_request = true;
                    assert!(!build_prompt(&request, &context).contains("#467"));
                }
            }
        }
    }

    #[test]
    fn pr_work_and_coordination_stay_on_the_pr() {
        let (request, mut context) = sample();
        context.issue_number = Some(17);
        context.ascension = -1;
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for role in [UserRole::Default, UserRole::Planner, UserRole::Orchestrator] {
                context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
                context.orchestrator_target =
                    (role == UserRole::Orchestrator).then(|| "worker".into());
                for reviewed in [true, false] {
                    context.reviewer = reviewed.then(|| "review-bot".into());
                    let initial = build_prompt(&request, &context);
                    assert!(initial.contains("this PR"));
                    assert_eq!(
                        initial.contains("@worker --ascension=-1"),
                        role != UserRole::Default
                    );
                    let review = role == UserRole::Default && reviewed;
                    assert_eq!(initial.contains("@review-bot --ascension=-1"), review);
                    assert_eq!(initial.contains("request review"), review);
                    for text in [initial, build_follow_up_prompt(&request, &context)] {
                        for excluded in [
                            "assign",
                            "close",
                            "parent",
                            "Closes #",
                            "Implementation issue:",
                            "issue or PR",
                            "open or update a PR",
                            "PR submission",
                        ] {
                            assert!(!text.contains(excluded), "{text}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review_merge_substitutes_the_forge_name_only_for_the_issue_workflow() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        for (forge, name) in [
            (ForgeKind::Forgejo, "Forgejo"),
            (ForgeKind::Gitea, "Gitea"),
            (ForgeKind::GitHub, "GitHub"),
            (ForgeKind::GitLab, "GitLab"),
        ] {
            let instruction = format!("Submit a formal {name} review on the exact tested head.");
            context.forge = Some(forge);
            for follow_up in [false, true] {
                let text = prompt(&request, &context, follow_up);
                let include_merge = forge == ForgeKind::Forgejo && !follow_up;
                assert_eq!(text.contains(&instruction), include_merge);
                assert_eq!(text.contains("Submit a formal "), include_merge);
            }
        }
    }

    #[test]
    fn forgejo_roles_use_visible_issue_state() {
        for (role, instruction) in [
            (UserRole::Planner, "assign"),
            (UserRole::Orchestrator, "parent depends on"),
            (UserRole::Default, "Implementation issue: #"),
            (UserRole::Reviewer, "after that head merges"),
        ] {
            let (first, next) = role_prompts(role);
            assert!(first.contains("Use fj to access forgejo."));
            assert!(first.contains(instruction), "{first}");
            assert!(!next.contains(instruction), "{next}");
            for text in [first, next] {
                for old in [
                    "Call ID",
                    "forge-bot:parent:",
                    "JSON",
                    "return through",
                    "Reply to the caller",
                ] {
                    assert!(!text.contains(old), "{text}");
                }
            }
        }
    }

    #[test]
    fn dependency_resumes_only_request_the_refreshed_action() {
        let (request, mut context) = sample();
        context.is_pull_request = false;
        context.ascension = 2;
        for role in [
            UserRole::Planner,
            UserRole::Orchestrator,
            UserRole::Navigator,
        ] {
            context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
            context.orchestrator_target = (role == UserRole::Orchestrator).then(|| "worker".into());
            for follow_up in [false, true] {
                context.dependency_action = Some(DependencyAction::Accept);
                let accept = prompt(&request, &context, follow_up);
                assert!(accept.contains("integrated result"));
                assert!(accept.contains("close this parent only after acceptance"));
                for excluded in ["dispatch", "@worker", "assign", "Return only JSON"] {
                    assert!(!accept.contains(excluded), "{accept}");
                }
                context.dependency_action = Some(DependencyAction::Dispatch);
                let dispatch = prompt(&request, &context, follow_up);
                for excluded in ["integrated result", "close this parent", "Return only JSON"] {
                    assert!(!dispatch.contains(excluded), "{dispatch}");
                }
                if role == UserRole::Navigator {
                    assert!(dispatch.contains("leave the parent open"));
                    assert!(!dispatch.contains("@worker"));
                } else {
                    assert!(dispatch.contains("Check existing dispatch comments"));
                    assert!(dispatch.contains("mentioning only @worker --ascension=+2"));
                    assert!(dispatch.contains("End the turn after dispatch"));
                }
            }
        }
    }

    #[test]
    fn navigator_preserves_untrimmed_input_and_decisions_for_both_prompts() {
        let (mut request, mut context) = sample();
        request.message = "  {decisions}  ".into();
        context.navigator = Some(crate::agent::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            parent: "parent".into(),
            round: 3,
            step: 4,
            decisions: "{message}".into(),
        });
        let tasks = [
            "Compare project status",
            "Research public user feedback",
            "Research relevant expert",
            "Call a fresh agent to act as a user",
        ];
        for step in 1..=4 {
            context.navigator.as_mut().unwrap().step = step;
            let text = build_prompt(&request, &context);
            assert_eq!(text, build_follow_up_prompt(&request, &context));
            assert!(text.contains(&format!(
                "Requested work:\n  {{decisions}}  \n\nLatest decisions: {{message}}\nRound 3, step {step} of 4."
            )));
            for (index, task) in tasks.iter().enumerate() {
                assert_eq!(text.contains(task), index + 1 == usize::from(step));
            }
            for field in ["findings", "evidence", "limitations", "next_action"] {
                assert!(text.contains(&format!("\"{field}\"")));
            }
            for field in ["\"decision\"", "\"scope\"", "simulated user feedback"] {
                assert_eq!(text.contains(field), step == 4);
            }
        }
        let testing = build_prompt(&request, &context);
        assert!(testing.contains("act as the user yourself"));
        assert!(testing.contains("Use agents for further testing"));
        assert!(testing.contains("unless the requester explicitly requires humans"));
    }

    #[test]
    fn ascension_follows_later_dispatches_and_separate_pr_handoffs() {
        let (request, mut context) = sample();
        context.ascension = -2;
        context.orchestrator_target = Some("worker".into());
        assert!(build_prompt(&request, &context).contains("@worker --ascension=-2"));
        context.orchestrator_target = None;
        assert!(build_prompt(&request, &context).contains("put --ascension=-2 immediately after"));
        context.linked_issue = Some(crate::forge::IssueRef {
            repository: None,
            number: 3,
        });
        assert!(!build_prompt(&request, &context).contains("--ascension"));
        context.reviewer = Some("reviewer".into());
        assert!(build_prompt(&request, &context).contains("@reviewer --ascension=-2"));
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

        context.model = Some("provider/requested-model".into());
        context.effort = Some("high".into());
        assert_eq!(build_prompt(&request, &context), prompt);

        context.explicit_model = true;
        context.explicit_effort = true;
        assert_eq!(build_prompt(&request, &context), prompt);
    }

    #[test]
    fn issue_review_ignores_pr_links_and_findings_recipients() {
        let (mut request, mut context) = sample();
        // Even a PR URL, anchor and apparent template fields are just input.
        request.message =
            "Review https://forge.example/o/r/pulls/9 {{ login }} {{ source }}".into();
        context.is_reviewer = true;
        context.is_pull_request = false;
        context.humans = vec!["human".into()];
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (caller, role) in [
                ("bot", Some(UserRole::Default)),
                ("human", None),
                ("", None),
            ] {
                context.requester = caller.into();
                context.requester_role = role;
                for automatic in [true, false] {
                    context.automatic_event = automatic;
                    context.follow_up = false;
                    let initial = build_prompt(&request, &context);
                    let live = build_follow_up_prompt(&request, &context);
                    context.follow_up = true;
                    assert_eq!(live, build_prompt(&request, &context));
                    for text in [initial, live] {
                        assert!(text.contains(&request.message));
                        assert!(text.contains("assessment on the original issue without mentions"));
                        for excluded in [
                            "PR",
                            "Look up",
                            "diff",
                            "rebase",
                            "squash",
                            "approv",
                            "merge",
                            "fixes",
                            "findings",
                            "review thread",
                            "@bot",
                        ] {
                            assert!(!text.contains(excluded), "{text}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn submitter_and_reviewer_get_handoff_instructions() {
        let (request, mut context) = sample();
        context.reviewer = Some("review-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("On every PR update"));
        assert!(prompt.contains("mentioning only @review-bot"));
        assert!(prompt.contains("new top-level PR conversation comment"));
        assert!(prompt.contains("top-level PR conversation comments for agent handoffs"));
        context.is_reviewer = true;
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Mention only @alice"));
        assert!(prompt.contains("actionable findings in a new top-level PR comment"));
        assert!(prompt.contains("squash to one commit"));
        assert!(prompt.contains("Only if both pass, formally approve the final head"));
        assert!(!prompt.contains("mentioning only @review-bot"));
    }

    #[test]
    fn human_caller_only_gets_mentioned_for_required_verification_or_action() {
        let (request, mut context) = sample();
        context.is_pull_request = false;
        context.reply_target = ReplyTarget::Conversation;
        context.humans = vec!["admin".into(), "Alice".into()];
        context.reviewer = Some("review-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("mentioning only @review-bot"));
        assert!(!prompt.contains("request a review from the caller"));
        assert!(!prompt.contains("Reply to the caller"));
        assert!(prompt.contains("Only if a check or action requires a human"));
        assert!(!prompt.contains("@alice"));
        assert!(prompt.contains("mentioning only @admin"));

        context.humans.clear();
        assert!(!build_prompt(&request, &context).contains("requires a human"));
    }

    #[test]
    fn reviewer_avoids_routine_mentions_of_human_callers_and_submitters() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.humans = vec!["admin".into(), "alice".into()];
        for automatic in [false, true] {
            context.automatic_event = automatic;
            if automatic {
                context.requester.clear();
                context.pull_request_author = Some("alice".into());
            }
            for follow_up in [false, true] {
                let text = prompt(&request, &context, follow_up);
                assert!(text.contains("Post actionable findings"));
                assert!(!text.contains("@alice"));
                assert_eq!(text.contains("mentioning only @admin"), !follow_up);
            }
        }
    }

    #[test]
    fn reviewer_prompt_addresses_caller_instead_of_pr_author_or_human() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.requester = "caller-bot".into();
        context.humans = vec!["alice".into()];
        context.pull_request_author = Some("submitter-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Mention only @caller-bot"));
        assert!(!prompt.contains("Reply to the caller"));
        assert!(prompt.contains("formally approve the final head without mentions"));
        assert!(prompt.contains("mentioning only @alice"));
        assert!(!prompt.contains("Look up the PR submitter"));
        assert!(!prompt.contains("Mention only @submitter-bot"));
    }

    #[test]
    fn reviewer_follow_ups_keep_findings_routing_without_repeating_approval() {
        let (request, mut context) = sample();
        context.forge = Some(ForgeKind::Forgejo);
        context.is_reviewer = true;
        for (caller, role, routing) in [
            ("human", None, "without mentions."),
            ("bot", Some(UserRole::Default), "Mention only @bot"),
            ("", None, "Look up the invoking comment author's login"),
        ] {
            context.requester = caller.into();
            context.requester_role = role;
            context.follow_up = false;
            let initial = build_prompt(&request, &context);
            let live = build_follow_up_prompt(&request, &context);
            context.follow_up = true;
            assert_eq!(live, build_prompt(&request, &context));
            for text in [&initial, &live] {
                let findings = text
                    .lines()
                    .find(|line| line.starts_with("Post actionable findings"))
                    .unwrap();
                assert!(findings.contains(routing), "{text}");
                assert!(!text.contains("assessment on the original issue"));
                assert!(!text.contains("If no PR"));
                assert!(!text.contains("auto-merge"));
            }
            assert!(
                live.lines()
                    .last()
                    .unwrap()
                    .starts_with("Post actionable findings")
            );
            for instruction in [
                "squash to one commit",
                "Recheck the final diff and tests",
                "formally approve the final head",
                "formal Forgejo review on the exact tested head",
                "same review thread",
            ] {
                assert!(initial.contains(instruction));
                assert!(!live.contains(instruction));
            }
        }
    }

    #[test]
    fn first_pr_follow_up_keeps_the_findings_route_without_initial_or_inline_headers() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.follow_up = true;
        context.humans.push("human".into());
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for (automatic, login) in [
                (false, "human"),
                (false, "bot"),
                (false, ""),
                (true, "bot"),
                (true, ""),
            ] {
                context.automatic_event = automatic;
                context.requester = login.into();
                context.pull_request_author = Some(login.into());
                context.first_pr_review = false;
                let short = build_prompt(&request, &context);
                context.first_pr_review = true;
                let first = build_prompt(&request, &context);
                assert_eq!(first, build_follow_up_prompt(&request, &context));
                assert!(first.contains(short.lines().last().unwrap()));
                assert!(first.starts_with("A follow-up"));
                assert!(first.contains("formally approve the final head"));
                assert_eq!(
                    first.contains("after that head merges"),
                    forge == ForgeKind::Forgejo
                );
                for excluded in [
                    "same review thread",
                    "Your working directory",
                    "assessment on the original issue",
                    "requires a human",
                ] {
                    assert!(!first.contains(excluded), "{first}");
                }
            }
        }
    }

    #[test]
    fn reviewer_routes_findings_by_event_and_requester() {
        for automatic in [false, true] {
            for requester in ["caller-bot", ""] {
                let (request, mut context) = sample();
                context.is_reviewer = true;
                context.automatic_event = automatic;
                context.requester = requester.into();
                for prompt in [
                    build_prompt(&request, &context),
                    build_follow_up_prompt(&request, &context),
                ] {
                    assert!(prompt.contains("Post actionable findings"));
                    assert!(!prompt.contains("Reply to the caller"));
                    assert!(!prompt.contains("Reply to the author"));
                }
                let follow_up = build_follow_up_prompt(&request, &context);
                if automatic {
                    assert!(follow_up.contains("Look up the PR submitter's login"));
                } else if requester.is_empty() {
                    assert!(follow_up.contains("invoking comment author's login"));
                } else {
                    assert!(follow_up.contains("Mention only @caller-bot"));
                }
            }
        }
    }

    #[test]
    fn default_prompts_are_independent_of_the_caller() {
        let (request, mut context) = sample();
        context.humans = vec!["admin".into(), "human".into()];
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for follow_up in [false, true] {
                context.requester.clear();
                context.requester_role = None;
                let expected = prompt(&request, &context, follow_up);
                assert_eq!(expected.contains("mentioning only @admin"), !follow_up);
                assert_eq!(
                    expected.contains("Post results or blockers once without mentions"),
                    !follow_up && forge == ForgeKind::Forgejo
                );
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
                    assert_eq!(prompt(&request, &context, follow_up), expected, "{caller}");
                }
            }
        }
    }

    #[test]
    fn unresolved_review_targets_require_a_confirmed_agent_for_mentions() {
        let (request, mut context) = sample();
        context.humans = vec!["admin".into(), "alice".into()];
        context.is_reviewer = true;
        context.requester.clear();
        for automatic in [false, true] {
            context.automatic_event = automatic;
            if automatic {
                context.requester = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
                context.pull_request_author = None;
            }
            for follow_up in [false, true] {
                let text = prompt(&request, &context, follow_up);
                assert!(text.contains("a confirmed agent"));
                assert!(text.contains("Otherwise use no mentions"));
                assert_eq!(text.contains("mentioning only @admin"), !follow_up);
                assert!(!text.contains("@forgejo-event"));
                assert!(!text.contains("mention only the PR submitter"));
            }
        }
    }

    #[test]
    fn reviewer_without_requester_resolves_invoking_comment_author() {
        let (request, mut context) = sample();
        context.requester.clear();
        context.is_reviewer = true;
        context.pull_request_author = Some("submitter-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("invoking comment author's login"));
        assert!(!prompt.contains("@submitter-bot"));
        assert!(!prompt.contains("Reply to the caller (@)"));
    }

    #[test]
    fn automatic_prompts_omit_caller_guidance_and_keep_handoffs() {
        for event in ["action_run_failure", "merge_conflict"] {
            let (mut request, mut context) = sample();
            request.location.set_fragment(None);
            request.message = event.into();
            context.reply_target = ReplyTarget::Conversation;
            context.automatic_event = true;
            context.requester = crate::auto_trigger::AUTO_TRIGGER_AUTHOR.into();
            context.reviewer = Some("review-bot".into());
            context.humans = vec!["human".into()];
            let prompt = build_prompt(&request, &context);
            assert!(!prompt.contains("@forgejo-event"));
            assert!(!prompt.contains("Reply to the caller"));
            assert!(prompt.contains("mentioning only @review-bot"));
            assert!(prompt.contains("mentioning only @human"));
            let follow_up = build_follow_up_prompt(&request, &context);
            assert!(follow_up.contains("follow-up event arrived"));
            assert!(!follow_up.contains("author"));
            assert!(!follow_up.contains("caller"));
            assert!(!follow_up.contains("login"));
            context.is_reviewer = true;
            context.pull_request_author = Some("submitter-bot".into());
            for prompt in [
                build_prompt(&request, &context),
                build_follow_up_prompt(&request, &context),
            ] {
                assert!(prompt.contains("Mention only @submitter-bot"));
                assert!(!prompt.contains("@forgejo-event"));
            }
        }
    }

    #[test]
    fn coordination_follow_ups_only_add_the_update_for_the_current_role() {
        let (request, mut context) = sample();
        context.humans = vec!["admin".into()];
        context.ascension = -2;
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            context.forge = Some(forge);
            for automatic in [false, true] {
                context.automatic_event = automatic;
                let worker = build_follow_up_prompt(&request, &context);
                context.planner_target = Some("worker".into());
                assert_eq!(
                    build_follow_up_prompt(&request, &context),
                    format!(
                        "{worker}\nUpdate the existing plan and checks as needed. Delegate only outstanding, undispatched work.\n"
                    )
                );
                context.planner_target = None;
                context.orchestrator_target = Some("worker".into());
                assert_eq!(
                    build_follow_up_prompt(&request, &context),
                    format!("{worker}\nUpdate the existing PR checklist and resolve blockers.\n")
                );
                context.orchestrator_target = None;
            }
        }
    }

    #[test]
    fn worker_follow_ups_end_with_the_new_instruction() {
        for forge in [ForgeKind::Forgejo, ForgeKind::GitHub] {
            let (mut request, mut context) = sample();
            context.forge = Some(forge);
            context.humans = vec!["admin".into()];
            context.ascension = -2;
            context.issue_number = Some(4);
            context.reply_target = ReplyTarget::Conversation;
            for reviewer in [None, Some("review-bot")] {
                context.reviewer = reviewer.map(str::to_owned);
                for (automatic, event, path) in [
                    (false, "comment", "issues/4#issuecomment-11"),
                    (true, "event", "pulls/4"),
                ] {
                    context.automatic_event = automatic;
                    context.is_pull_request = automatic;
                    request.location = format!("https://forge.example/o/r/{path}").parse().unwrap();
                    assert_eq!(
                        build_follow_up_prompt(&request, &context),
                        format!(
                            "A follow-up {event} arrived. Apply it to the current task.\n\
                             Follow-up at https://forge.example/o/r/{path}:\nfix this\n"
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn prompt_falls_back_to_host_home_when_workspace_is_empty() {
        let (request, mut context) = sample();
        context.workspace.clear();
        assert!(build_prompt(&request, &context).contains("Your working directory: /srv/worker\n"));
    }

    #[test]
    fn prompt_includes_request_context_and_reply_guidance() {
        let (request, context) = sample();
        let text = build_prompt(&request, &context);
        for detail in [
            "invoked from a forge comment",
            "Forge: forgejo\nLocation: https://forge.example/o/r/pulls/4#issuecomment-9",
            "Repository: o/r\nTitle: A title\nYour working directory: /srv/worker/ws",
            "Use \"$TMPDIR\"",
            "Requested work:\nfix this",
            "Inspect this PR",
            "same review thread (review id 7, file `src/lib.rs`, line 42)",
            "top-level PR conversation comments for agent handoffs",
        ] {
            assert!(text.contains(detail));
        }
    }

    #[test]
    fn inline_guidance_requires_a_pr_comment_with_review_coordinates() {
        let (request, mut context) = sample();
        context.is_pull_request = false;
        assert!(!build_prompt(&request, &context).contains("For inline discussion"));

        context.is_pull_request = true;
        for (review_id, path, line, expected) in [
            (7, "src/lib.rs", -42, true),
            (7, "src/lib.rs", 0, false),
            (0, "src/lib.rs", 42, false),
            (7, "", 42, false),
        ] {
            context.reply_target = ReplyTarget::ReviewComment(ReviewCommentTarget {
                review_id,
                path: path.into(),
                line,
                extra_lines_count: 0,
            });
            let text = build_prompt(&request, &context);
            assert_eq!(text.contains("For inline discussion"), expected, "{text}");
        }
    }

    #[test]
    fn pull_request_conversation_omits_review_request_and_thread_guidance() {
        let request = AgentRequest {
            location: "https://forge.example/o/r/pulls/4".parse().unwrap(),
            message: "fix this".into(),
        };
        let context = AgentContext {
            repository: "o/r".into(),
            requester: "alice".into(),
            is_pull_request: true,
            ..Default::default()
        };

        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Repository: o/r"));
        assert!(prompt.contains("fix this"));
        assert!(!prompt.contains("request a review from the caller"));
        assert!(prompt.contains("push updates to this PR"));
        assert!(!prompt.contains("request review of the current head"));
        assert!(!prompt.contains('@'));
        assert!(!prompt.contains("same review thread"));
    }

    #[test]
    fn issue_without_a_reviewer_skips_review_requests() {
        let request = AgentRequest {
            location: "https://forge.example/o/r/issues/4#issuecomment-9"
                .parse()
                .unwrap(),
            message: "fix this".into(),
        };
        let context = AgentContext {
            repository: "o/r".into(),
            requester: "alice".into(),
            is_pull_request: false,
            ..Default::default()
        };

        let prompt = build_prompt(&request, &context);
        assert!(!prompt.contains("review"));
        assert!(!prompt.contains("@alice"));
    }
}
