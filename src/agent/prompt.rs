//! Select one complete prompt before substituting data. Files contain only
//! literal text and named fields. An absent optional value omits its line.

use crate::config::UserRole;
use crate::forge::ReplyTarget;
use crate::location::ForgeKind;

use super::{AgentContext, AgentRequest};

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

// Choose one complete file. The macros expand only file paths at compile time.
fn select_template(context: &AgentContext, follow_up: bool) -> &'static str {
    if context.navigator.is_some() {
        return template!("navigator");
    }
    if context.dependency_update && context.planner_target.is_some() {
        return template!("issue-workflow/resume-planner");
    }
    if context.dependency_update && context.orchestrator_target.is_none() {
        return template!("navigator-resume");
    }
    macro_rules! direct {
        ($role:literal, $suffix:literal) => {
            if follow_up {
                template!(concat!($role, "/follow-up", $suffix))
            } else {
                template!(concat!($role, "/initial", $suffix))
            }
        };
    }
    if context.uses_issue_workflow() {
        if context.orchestrator_target.is_some() {
            return direct!("issue-workflow", "-orchestrator");
        }
        if context.planner_target.is_some() {
            return direct!("issue-workflow", "-planner");
        }
        if !context.is_reviewer {
            return direct!("issue-workflow", "-worker");
        }
    }
    if context.orchestrator_target.is_some() {
        return direct!("orchestrator", "");
    }
    if context.planner_target.is_some() {
        return direct!("planner", "");
    }
    if context.is_reviewer {
        let author = review_author(context);
        let direct_reply = (context.uses_issue_workflow()
            && context.requester_role.is_none()
            && !context.automatic_event
            && author.is_some())
            || context.requester_role == Some(UserRole::Navigator)
            || author.is_some_and(|login| is_human(context, login));
        return match (context.is_issue(), direct_reply, author) {
            (true, true, _) => direct!("reviewer", "-issue-direct"),
            (false, true, _) => direct!("reviewer", "-pr-direct"),
            (true, _, Some(_)) => direct!("reviewer", "-issue-agent"),
            (false, _, Some(_)) => direct!("reviewer", "-pr-agent"),
            (true, _, None) => direct!("reviewer", "-issue-lookup"),
            (false, _, None) => direct!("reviewer", "-pr-lookup"),
        };
    }
    direct!("default", "")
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
fn render(template: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(template.len());
    'line: for mut line in template.split_inclusive('\n') {
        let start = output.len();
        while let Some((prefix, tail)) = line.split_once("{{ ") {
            let (name, rest) = tail.split_once(" }}").expect("closed prompt field");
            let Some(data) = value(name) else {
                output.truncate(start);
                continue 'line;
            };
            output.push_str(prefix);
            output.push_str(&data);
            line = rest;
        }
        output.push_str(line);
    }
    output
}

fn review_merge(forge: ForgeKind) -> String {
    render(
        template!("issue-workflow/review-merge").trim_end(),
        |name| match name {
            "forge_name" => Some(forge.display_name().into()),
            _ => panic!("unknown prompt field {name}"),
        },
    )
}

fn prompt(request: &AgentRequest, context: &AgentContext, follow_up: bool) -> String {
    let template = select_template(context, follow_up);
    let working_directory = context
        .host_user
        .as_deref()
        .filter(|_| context.workspace.as_os_str().is_empty())
        .and_then(|user| context.executor.account(user))
        .map(|account| account.home.as_path())
        .unwrap_or(context.workspace.as_path());
    let inline = match &context.reply_target {
        ReplyTarget::ReviewComment(target) => Some(target),
        _ => None,
    };
    let automatic = context.automatic_event;
    let value = |name: &str| {
        Some(match name {
            "pr_issue" => {
                let n = context
                    .issue_number
                    .filter(|&n| context.is_issue() && n > 0)?;
                if context.uses_issue_workflow() && context.reviewer.is_some() {
                    return None;
                }
                format!("Closes #{n}")
            }
            "reviewed_issue" => {
                context.reviewer.as_ref()?;
                let n = context
                    .issue_number
                    .filter(|&n| context.is_issue() && n > 0)?;
                format!("Implementation issue: #{n}")
            }
            "no_review" => context
                .reviewer
                .is_none()
                .then_some(template!("issue-workflow/no-review").trim_end())?
                .into(),
            "review_merge" if context.uses_issue_workflow() => review_merge(context.forge?),
            "review_merge" => return None,
            "location" => request.location.to_string(),
            "message" if context.navigator.is_some() => request.message.clone(),
            "message" => request.message.trim().into(),
            "parent" => context.navigator.as_ref()?.parent.clone(),
            "decisions" => context.navigator.as_ref()?.decisions.clone(),
            "round" => context.navigator.as_ref()?.round.to_string(),
            "step" => context.navigator.as_ref()?.step.to_string(),
            "origin" => if automatic {
                "by an automatic forge event"
            } else {
                "from a forge comment"
            }
            .into(),
            "event" => if automatic { "event" } else { "comment" }.into(),
            "forge" => context.forge?.to_string(),
            "forge_cli" => match context.forge? {
                ForgeKind::Forgejo => "fj",
                ForgeKind::Gitea => "tea",
                ForgeKind::GitHub => "gh",
                ForgeKind::GitLab => "glab",
                ForgeKind::Unknown => return None,
            }
            .into(),
            "repository" => (!context.repository.is_empty()).then(|| context.repository.clone())?,
            "title" => context.title.clone()?,
            "working_directory" => working_directory.display().to_string(),
            "target" => context
                .orchestrator_target
                .as_ref()
                .or(context.planner_target.as_ref())?
                .clone(),
            "ascension" => (context.reviewer.is_none() && context.ascension != 0)
                .then(|| format!("{:+}", context.ascension))?,
            "option" if context.ascension != 0 => format!(" --ascension={:+}", context.ascension),
            "option" => String::new(),
            "reviewer" => context.reviewer.clone()?,
            "login" => review_author(context)?.into(),
            "source" => if automatic {
                "the PR submitter's login"
            } else {
                "the invoking comment author's login at the linked comment"
            }
            .into(),
            "human" => context.humans.first()?.clone(),
            "review_id" => inline?.review_id.to_string(),
            "path" => inline?.path.clone(),
            "line" => inline?.line.to_string(),
            _ => panic!("unknown prompt field {name}"),
        })
    };
    render(template, value)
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
    use crate::forge::ReviewCommentTarget;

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
                    assert_eq!(text.contains("Post actionable findings"), is_reviewer);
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
            assert!(initial.contains("reply in the same review thread"));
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
                    context.is_pull_request = true;
                    assert!(!build_prompt(&request, &context).contains("#467"));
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
            let instruction = review_merge(forge);
            assert!(instruction.starts_with(&format!("Submit a formal {name} review")));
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
        let (request, mut context) = sample();
        context.dependency_update = true;
        assert!(build_prompt(&request, &context).contains("integrated result"));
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
        let prompt = build_prompt(&request, &context);
        assert_eq!(prompt, build_follow_up_prompt(&request, &context));
        assert!(prompt.contains(
            "Requested work:\n  {decisions}  \n\nLatest decisions: {message}\nRound 3, step 4 of 4."
        ));
        assert!(prompt.contains("Only on step 4 add \"decision\""));
    }

    #[test]
    fn navigator_assigns_user_testing_to_agents_including_in_handoffs() {
        let (initial, follow_up) = role_prompts(UserRole::Navigator);
        for prompt in [initial, follow_up] {
            assert!(prompt.contains("4. Call a fresh agent to act as a user"));
            assert!(prompt.contains("act as the user yourself"));
            assert!(prompt.contains("simulated user feedback"));
            assert!(prompt.contains("Use agents for further testing"));
            assert!(prompt.contains("unless the requester explicitly requires humans"));
        }
    }

    #[test]
    fn ascension_follows_later_dispatches_and_separate_pr_handoffs() {
        let (request, mut context) = sample();
        context.ascension = -2;
        context.orchestrator_target = Some("worker".into());
        assert!(build_prompt(&request, &context).contains("@worker --ascension=-2"));
        context.orchestrator_target = None;
        assert!(build_prompt(&request, &context).contains("put --ascension=-2 immediately after"));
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
    fn issue_review_requires_a_pull_request_for_the_pr_workflow() {
        let request = AgentRequest {
            location: "https://forge.example/o/r/issues/4#issuecomment-9"
                .parse()
                .unwrap(),
            message: "Review the proposed plan".into(),
        };
        let mut context = AgentContext {
            is_reviewer: true,
            is_pull_request: false,
            requester: "alice".into(),
            ..Default::default()
        };

        context.forge = Some(ForgeKind::Forgejo);
        for follow_up in [false, true] {
            let text = prompt(&request, &context, follow_up);
            assert!(text.contains("Review the proposed plan"));
            assert!(text.contains("If no PR is identified"));
            assert!(text.contains("skip all PR steps"));
            assert!(text.contains("post your assessment on the original issue"));
        }
    }

    #[test]
    fn submitter_and_reviewer_get_handoff_instructions() {
        let (request, mut context) = sample();
        context.reviewer = Some("review-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("On PR submission and every update"));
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
        assert!(prompt.contains("Report approval and validation without mentions"));
        assert!(prompt.contains("mentioning only @alice"));
        assert!(!prompt.contains("Look up the PR submitter"));
        assert!(!prompt.contains("Mention only @submitter-bot"));
    }

    #[test]
    fn reviewer_follow_ups_keep_findings_routing_without_repeating_approval() {
        let (request, mut context) = sample();
        context.forge = Some(ForgeKind::Forgejo);
        context.is_reviewer = true;
        for is_pr in [true, false] {
            context.is_pull_request = is_pr;
            for (caller, role) in [
                ("human", None),
                ("bot", Some(UserRole::Default)),
                ("", None),
            ] {
                context.requester = caller.into();
                context.requester_role = role;
                for resumed in [false, true] {
                    let text = prompt(&request, &context, resumed);
                    assert_eq!(text.contains("squash to one commit"), !resumed);
                    assert_eq!(text.contains("Recheck the final diff and tests"), !resumed);
                    assert_eq!(text.contains("formally approve the final head"), !resumed);
                    assert!(text.contains("Post actionable findings"));
                    assert_eq!(
                        text.contains("formal Forgejo review on the exact tested head"),
                        !resumed
                    );
                    assert_eq!(
                        text.contains("Report approval and validation without mentions"),
                        !resumed
                    );
                    assert_eq!(text.contains("If no PR is identified"), !is_pr);
                    if resumed {
                        let routing = match caller {
                            "human" => "without mentions.",
                            "bot" => "Mention only @bot",
                            _ => "Look up the invoking comment author's login",
                        };
                        let last = text.lines().last().unwrap();
                        assert!(
                            last.starts_with("Post actionable findings") && last.contains(routing),
                            "{text}"
                        );
                    }
                    assert!(!text.contains("auto-merge"));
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
                if !follow_up {
                    assert!(expected.contains("without mentions"));
                    assert!(expected.contains("mentioning only @admin"));
                }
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
                    format!(
                        "{worker}\nUpdate the existing parent checklist and resolve blockers.\n"
                    )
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
            "without mentions",
            "same review thread (review id 7, file `src/lib.rs`, line 42)",
            "top-level PR conversation comments for agent handoffs",
        ] {
            assert!(text.contains(detail));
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
        assert!(prompt.contains("Reply on the forge without mentions"));
        assert!(!prompt.contains("@alice"));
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
