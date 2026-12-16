//! Select a complete prompt before substituting any data. Files contain only
//! literal text and named fields. An absent optional value omits its line.

use crate::config::UserRole;
use crate::forge::ReplyTarget;

use super::{AgentContext, AgentRequest};

macro_rules! template {
    ($($part:expr),+) => {
        include_str!(concat!("../../templates/prompt/", $($part,)+ ".txt"))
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

fn agent_caller(context: &AgentContext) -> Option<&str> {
    let caller = context.requester.trim();
    (!context.automatic_event
        && !matches!(
            context.requester_role,
            Some(UserRole::Navigator | UserRole::Planner)
        )
        && !caller.is_empty()
        && !is_human(context, caller))
    .then_some(caller)
}

fn select_template(context: &AgentContext, follow_up: bool) -> &'static str {
    if let Some(nav) = &context.navigator {
        if nav.resume.is_some() {
            return template!("navigator-resume");
        }
        return template!("navigator");
    }
    macro_rules! phase {
        ($role:literal, $suffix:expr) => {
            if follow_up {
                template!($role, "/follow-up", $suffix)
            } else {
                template!($role, "/initial", $suffix)
            }
        };
    }
    if let Some(call) = &context.call {
        if call.caller.is_some() && context.is_reviewer && context.is_pull_request {
            return template!("reviewer/call");
        }
        if call.returned.is_some() {
            if context.planner_target.is_some() {
                return template!("planner/return");
            }
            if context.orchestrator_target.is_none() {
                return template!("default/return");
            }
        }
        if !matches!(
            context.requester_role,
            Some(UserRole::Planner | UserRole::Navigator | UserRole::Orchestrator)
        ) && !context.is_reviewer
            && context.planner_target.is_none()
            && context.orchestrator_target.is_none()
        {
            return if context.reviewer.is_some() {
                phase!("default", "-direct-with-reviewer")
            } else {
                phase!("default", "-direct")
            };
        }
    }
    if context.orchestrator_target.is_some() {
        return phase!("orchestrator", "");
    }
    if context.planner_target.is_some() {
        return phase!("planner", "");
    }
    if context.is_reviewer {
        if context.requester_role == Some(UserRole::Navigator) {
            return phase!("reviewer", "-navigator");
        }
        return match (context.is_issue(), review_author(context)) {
            (true, None) => phase!("reviewer", "-issue-lookup"),
            (false, None) => phase!("reviewer", "-pr-lookup"),
            (true, Some(login)) if is_human(context, login) => phase!("reviewer", "-issue-human"),
            (false, Some(login)) if is_human(context, login) => phase!("reviewer", "-pr-human"),
            (true, Some(_)) => phase!("reviewer", "-issue-agent"),
            (false, Some(_)) => phase!("reviewer", "-pr-agent"),
        };
    }
    macro_rules! task {
        ($route:literal) => {
            if context.reviewer.is_some() {
                phase!("default", concat!($route, "-with-reviewer"))
            } else {
                phase!("default", $route)
            }
        };
    }
    match (context.requester_role, agent_caller(context)) {
        (Some(UserRole::Navigator), _) => task!("-navigator"),
        (Some(UserRole::Planner), _) => task!("-planner"),
        (Some(UserRole::Orchestrator), Some(_)) => task!("-orchestrator"),
        (_, Some(_)) => task!("-caller"),
        _ if follow_up && !context.automatic_event && context.requester.trim().is_empty() => {
            if context.reviewer.is_some() {
                template!("default/follow-up-unknown-with-reviewer")
            } else {
                template!("default/follow-up-unknown")
            }
        }
        _ => task!("-direct"),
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
        forge: Some(crate::location::ForgeKind::Forgejo),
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
            resume: None,
            parent: "{parent}".into(),
            round: 1,
            step: 1,
            decisions: "{latest decisions}".into(),
        }),
        is_reviewer,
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
                // The review thread is a separate paragraph, including its separator.
                output.truncate(start);
                if name == "review_id" && output.ends_with("\n\n") {
                    output.pop();
                }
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

fn prompt(request: &AgentRequest, context: &AgentContext, follow_up: bool) -> String {
    let template = select_template(context, follow_up);
    let working_directory = context
        .host_user
        .as_deref()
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
            "call_id" => context.call.as_ref()?.id.to_string(),
            "result_example" if context.is_reviewer => {
                r#"{"status":"findings","summary":"Fix the failing regression test described in the review"}"#.into()
            }
            "result_example" => r#"{"status":"waiting","summary":"Requested review"}"#.into(),
            "returned" => context.call.as_ref()?.returned.clone()?,
            "root_result" => context.call.as_ref()?.caller.is_none().then(|| {
                concat!(
                    "At this human root, the queue posts your blocker, failure or final summary ",
                    "without mentions on the original thread. Put the full result and any action ",
                    "needed in the JSON summary. Leave these posts to the queue even if earlier ",
                    "instructions request a separate reply."
                )
                .to_owned()
            })?,
            "location" => request.location.to_string(),
            "message" if context.navigator.is_some() => request.message.clone(),
            "message" => request.message.trim().into(),
            "resume" => context.navigator.as_ref()?.resume.clone()?,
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
            "repository" => (!context.repository.is_empty()).then(|| context.repository.clone())?,
            "title" => context.title.clone()?,
            "working_directory" => working_directory.display().to_string(),
            "target" => context
                .orchestrator_target
                .as_ref()
                .or(context.planner_target.as_ref())?
                .clone(),
            "option" if context.ascension != 0 => format!(" --ascension={:+}", context.ascension),
            "option" => String::new(),
            "ascension" => (context.ascension != 0).then(|| format!("{:+}", context.ascension))?,
            "reviewer" => context.reviewer.clone()?,
            "login" if context.is_reviewer => review_author(context)?.into(),
            "login" => context.requester.trim().into(),
            "review_caller" => agent_caller(context).filter(|_| context.is_issue())?.into(),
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
    let mut output = render(template, value);
    if context.call.is_some() && context.navigator.is_none() {
        output.push_str(&render(template!("call"), value));
    }
    output
}

pub fn build_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, false)
}

/// A same-thread follow-up only needs the new instruction and where it came from.
pub(crate) fn build_follow_up_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    prompt(request, context, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ReviewCommentTarget;
    use crate::location::ForgeKind;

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
                        text.contains("post actionable findings"),
                        is_reviewer && role != Some(UserRole::Navigator)
                    );
                    assert_eq!(text.contains("Follow-up at"), follow_up);
                }
            }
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
        assert!(text.contains("Requested work:\n{{ title }}\n{{ human }}\n\n\nGather context"));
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
        assert_eq!(
            build_follow_up_prompt(&request, &context),
            concat!(
                "A follow-up comment arrived in this thread. Handle it as part of the current task before finishing.\n\n",
                "Reply to the caller (@{human}) for results or task changes. Mention only them.\n",
                "Do not mention humans for progress, tests or completion, even if they called you. If required verification or action needs human help, post a comment mentioning only @admin explaining what you need and why. Continue unblocked work.\n\n",
                "Follow-up at https://forge.example/o/r/pulls/4#issuecomment-9:\n",
                "Keep {title}, {{location}} and {caller}",
            )
        );
    }

    #[test]
    fn coordination_preserves_plain_text_and_shared_request_details() {
        let (mut request, mut context) = sample();
        request.message = "  {{ context.title }} <test> & {% endif %}  ".into();
        context.title = Some("A < B & C".into());
        context.automatic_event = true;
        context.humans = vec!["admin".into()];
        let header = concat!(
            "You are an autonomous coding agent invoked by an automatic forge event.\n\n",
            "Forge: forgejo\nLocation: https://forge.example/o/r/pulls/4#issuecomment-9\n",
            "Repository: o/r\nTitle: A < B & C\nYour working directory: /srv/worker\n\n",
            "Use \"$TMPDIR\" for scratch files. Keep work needed by later runs in the checkout.\n\n",
            "Requested work:\n{{ context.title }} <test> & {% endif %}\n\n",
        );
        assert!(build_prompt(&request, &context).starts_with(header));
        for planner in [true, false] {
            context.planner_target = planner.then(|| "worker".into());
            context.orchestrator_target = (!planner).then(|| "worker".into());
            let initial = build_prompt(&request, &context);
            assert!(initial.starts_with(header));
            assert!(initial.contains("mentioning only @admin"));
            assert!(initial.contains("Reply in the same review thread"));
            assert!(!initial.contains("Gather context, make changes"));
            let follow_up = build_follow_up_prompt(&request, &context);
            assert!(follow_up.ends_with("{{ context.title }} <test> & {% endif %}"));
            assert!(!follow_up.contains("same review thread"));
            assert!(!follow_up.contains("Use the available tools"));
            for text in [initial, follow_up] {
                assert_eq!(text.contains("acting as a planner"), planner);
                assert_eq!(text.contains("acting as an orchestrator"), !planner);
                if planner {
                    assert!(!text.contains("Navigator"));
                }
                assert!(text.contains("@worker"));
                assert_eq!(text.matches("{%").count(), 1); // Only the supplied message.
            }
        }
    }

    #[test]
    fn orchestrator_handoffs_keep_reports_on_the_dispatch_issue() {
        let dispatch = "https://forge.example/o/r/issues/6#issuecomment-9";
        let request = AgentRequest {
            location: dispatch.parse().unwrap(),
            message: "Implement the task for https://forge.example/o/r/issues/1".into(),
        };
        let mut worker = AgentContext {
            requester: "lead".into(),
            requester_role: Some(UserRole::Orchestrator),
            ..Default::default()
        };
        let lead = AgentContext {
            orchestrator_target: Some("worker".into()),
            ..Default::default()
        };
        let report = concat!(
            "task status, a PR link if any, a brief check outcome and any blockers or remaining work. ",
            "Keep detailed validation on the PR."
        );
        for follow_up in [false, true] {
            let text = prompt(&request, &lead, follow_up);
            assert!(text.contains("For a direct goal, use this thread as the parent"));
            assert!(text.contains("follow its parent link"));
            assert!(text.contains("Reconcile the existing checklist on the parent"));
            assert!(text.contains(concat!(
                "report results or blockers in a new top-level comment ",
                "on that same child issue without mentions"
            )));
            assert!(!text.contains("report back to you on the parent"));
            assert!(text.contains(report));
            assert!(!text.contains("Check progress against child issues, PRs and checks"));
            assert!(text.contains(
                "Do not review individual results, inspect diffs, read logs or rerun child checks"
            ));
            assert!(text.contains("Dispatch every ready, undispatched child once"));
            assert!(text.contains("end the turn immediately to release the worker"));
            assert!(text.contains("Never poll, set timers or schedule retries"));
            assert!(text.contains("Resume on a child report or a parent mention"));
            assert!(text.contains(concat!(
                "After integrated acceptance or an unresolved blocker, return the result ",
                "to your caller even without explicit instructions. If you reported a blocker, ",
                "report the verified result when it clears. Avoid duplicate reports."
            )));
            assert!(!text.contains("Navigator"));
            assert!(text.contains("Only after all required work and merges are complete"));
            assert!(
                text.contains(
                    "verify the integrated result against the original acceptance checks"
                )
            );
            assert!(text.contains("delegate it and recheck the integrated result"));
            assert!(
                text.contains("final summary with links and validation results without mentions")
            );

            for reviewer in [None, Some("reviewer")] {
                worker.reviewer = reviewer.map(str::to_owned);
                let text = prompt(&request, &worker, follow_up);
                assert!(text.contains(&format!(
                    "Report results or blockers in a new top-level comment in the conversation \
                     containing the dispatch at {dispatch} without mentions"
                )));
                assert!(!text.contains("on the linked parent thread"));
                assert!(text.contains("Implement and validate the dispatched task"));
                assert!(text.contains(report));
                assert!(text.contains("Do not request review from the orchestrator"));
                assert_eq!(
                    text.contains("mentioning only @reviewer"),
                    reviewer.is_some()
                );
            }
        }
    }

    #[test]
    fn navigator_preserves_untrimmed_input_and_decisions_for_both_prompts() {
        let (mut request, mut context) = sample();
        request.message = "  {decisions}  ".into();
        context.navigator = Some(crate::agent::NavigatorContext {
            sequence_id: uuid::Uuid::nil(),
            resume: None,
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
        assert!(prompt.ends_with("Omit both decision and scope on earlier steps."));
    }

    #[test]
    fn navigator_assigns_user_testing_to_agents_including_in_handoffs() {
        let (initial, follow_up) = role_prompts(UserRole::Navigator);
        for prompt in [initial, follow_up] {
            assert!(prompt.contains("4. Call a fresh agent to act as a user"));
            assert!(prompt.contains("act as the user yourself"));
            assert!(prompt.contains("simulated user feedback"));
            assert!(prompt.contains("ask the recipient to use an agent as the user"));
            assert!(prompt.contains("Do not request human feedback or make it a prerequisite"));
        }
    }

    #[test]
    fn navigator_handoff_returns_through_queue() {
        let (request, mut context) = sample();
        context.requester = "nav".into();
        context.requester_role = Some(UserRole::Navigator);
        context.reviewer = Some("reviewer".into());
        assert!(build_prompt(&request, &context).contains("@reviewer"));
        for prompt in [
            build_prompt(&request, &context),
            build_follow_up_prompt(&request, &context),
        ] {
            assert!(prompt.contains("Return the result to Navigator through the queue"));
            assert!(prompt.contains("Your role owns the work issue"));
            assert!(!prompt.contains("@nav"));
        }
    }

    #[test]
    fn planner_handoff_returns_to_planner() {
        let (request, mut context) = sample();
        context.requester = "plan-bot".into();
        context.requester_role = Some(UserRole::Planner);
        let prompt = build_follow_up_prompt(&request, &context);
        assert!(prompt.contains(
            "Read the planner's linked plan and implement it. Return results to the planner through the queue. Do not bypass the planner or request their review.\n\n"
        ));
        assert!(!prompt.contains("@plan-bot"));
    }

    #[test]
    fn ascension_follows_later_dispatches_and_separate_pr_handoffs() {
        let (request, mut context) = sample();
        context.ascension = -2;
        context.orchestrator_target = Some("worker".into());
        for prompt in [
            build_prompt(&request, &context),
            build_follow_up_prompt(&request, &context),
        ] {
            assert!(prompt.contains("@worker --ascension=-2"));
        }
        context.orchestrator_target = None;
        context.reviewer = Some("reviewer".into());
        assert!(build_follow_up_prompt(&request, &context).contains("@reviewer --ascension=-2"));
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
                workspace: "/tmp/ws".into(),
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
        let context = AgentContext {
            is_reviewer: true,
            is_pull_request: false,
            requester: "alice".into(),
            ..Default::default()
        };

        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Review the proposed plan"));
        assert!(prompt.contains("When reviewing a pull request, inspect the current diff"));
        for prompt in [prompt, build_follow_up_prompt(&request, &context)] {
            assert!(prompt.contains(
                "If no pull request is identified, reply on the issue and skip all PR steps."
            ));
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
        assert!(prompt.contains("actionable findings in a new top-level PR conversation comment"));
        assert!(prompt.contains("squash it to one commit"));
        assert!(prompt.contains(
            "Only if both pass, enable auto-merge using fast-forward only, then approve the final head."
        ));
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
        for prompt in [prompt, build_follow_up_prompt(&request, &context)] {
            assert!(!prompt.contains("Reply to the caller"));
            assert!(prompt.contains("Do not mention humans for progress, tests or completion"));
            assert!(prompt.contains("required verification or action needs human help"));
            assert!(prompt.contains("mentioning only @admin"));
        }

        context.humans.clear();
        assert!(!build_prompt(&request, &context).contains("Do not mention humans"));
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
            for prompt in [
                build_prompt(&request, &context),
                build_follow_up_prompt(&request, &context),
            ] {
                assert!(prompt.contains("post actionable findings"));
                assert!(!prompt.contains("@alice"));
                assert!(prompt.contains("mentioning only @admin"));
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
        assert!(prompt.contains("mentioning only @alice explaining what you need"));
        assert!(!prompt.contains("Look up the PR submitter"));
        assert!(!prompt.contains("Mention only @submitter-bot"));
    }

    #[test]
    fn reviewer_approval_avoids_mentions_for_initial_and_follow_up_prompts() {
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
                    assert!(prompt.contains("Report approval and validation without mentions in both the review and completion comment"));
                    assert!(prompt.contains("If changes are needed"));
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
    fn missing_follow_up_caller_requires_a_confirmed_agent_for_mentions() {
        let (request, mut context) = sample();
        context.humans = vec!["admin".into(), "alice".into()];
        context.requester.clear();
        let prompt = build_follow_up_prompt(&request, &context);
        assert!(prompt.contains("a confirmed agent"));
        assert!(prompt.contains("Otherwise reply without mentions"));
        assert!(!prompt.contains("Reply to the caller"));
        assert!(prompt.contains("mentioning only @admin"));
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
            for prompt in [
                build_prompt(&request, &context),
                build_follow_up_prompt(&request, &context),
            ] {
                assert!(prompt.contains("a confirmed agent"));
                assert!(prompt.contains("Otherwise use no mentions"));
                assert!(prompt.contains("mentioning only @admin"));
                assert!(!prompt.contains("@forgejo-event"));
                assert!(!prompt.contains("mention only the PR submitter"));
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
    fn real_follow_up_names_its_own_caller() {
        let (request, mut context) = sample();
        context.requester = "other-bot".into();
        let prompt = build_follow_up_prompt(&request, &context);
        assert!(prompt.contains("Reply to the caller (@other-bot)"));
        assert!(!prompt.contains("Look up the follow-up"));
        assert!(!prompt.contains("@alice"));
    }

    #[test]
    fn follow_up_prompt_carries_only_the_new_instruction() {
        let request = AgentRequest {
            location: "https://forge.example/o/r/issues/4#issuecomment-11"
                .parse()
                .unwrap(),
            message: "  also run the linter ".into(),
        };
        let prompt = build_follow_up_prompt(&request, &AgentContext::default());
        assert!(prompt.contains("follow-up comment arrived"));
        assert!(prompt.contains("https://forge.example/o/r/issues/4#issuecomment-11"));
        assert!(prompt.contains("also run the linter"));
        assert!(prompt.contains("Look up the follow-up comment's author"));
        // It must not repeat the full initial prompt.
        assert!(!prompt.contains("You are an autonomous coding agent"));
    }

    #[test]
    fn prompt_includes_request_context_and_reply_guidance() {
        let (request, context) = sample();
        assert_eq!(
            build_prompt(&request, &context),
            concat!(
                "You are an autonomous coding agent invoked from a forge comment.\n\n",
                "Forge: forgejo\n",
                "Location: https://forge.example/o/r/pulls/4#issuecomment-9\n",
                "Repository: o/r\n",
                "Title: A title\n",
                "Your working directory: /srv/worker\n\n",
                "Use \"$TMPDIR\" for scratch files. Keep work needed by later runs in the checkout.\n\n",
                "Requested work:\nfix this\n",
                "\nReply to the caller (@alice) for results or task changes. Mention only them.\n",
                "\nReply in the same review thread (review id 7, file `src/lib.rs`, line 42). Use new top-level PR conversation comments for agent handoffs (POST /repos/{owner}/{repo}/issues/{index}/comments).\n",
                "\nGather context, make changes, run tests and commit/push as appropriate. Reply on the forge when you are done. Forge credentials are in the environment.\n",
            )
        );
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
        assert!(prompt.contains("Reply on the forge"));
        assert!(prompt.contains("Reply to the caller (@alice)"));
        assert!(!prompt.contains("same review thread"));
    }

    #[test]
    fn issue_mention_requests_review_from_caller() {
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
        assert!(prompt.contains("request a review from the caller (@alice)"));
        assert!(prompt.contains("Reply to the caller (@alice)"));
    }
}
