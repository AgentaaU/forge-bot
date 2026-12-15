//! Prompt text shared by every agent adapter.
//!
//! Templates in `prompt/` own their spacing, including final newlines.
//! Rust checks the named substitutions at compile time and never interprets
//! braces in the supplied values.

use crate::config::UserRole;
use crate::forge::ReplyTarget;

use super::{AgentContext, AgentRequest};

fn is_human(context: &AgentContext, author: &str) -> bool {
    context
        .humans
        .iter()
        .any(|login| login.eq_ignore_ascii_case(author))
}

fn review_feedback(context: &AgentContext) -> String {
    let login = if context.automatic_event {
        context.pull_request_author.as_deref()
    } else {
        Some(context.requester.as_str())
    };
    let recipient = match login.map(str::trim).filter(|login| !login.is_empty()) {
        Some(login) if is_human(context, login) => include_str!("prompt/reply/human.txt").into(),
        Some(login) => format!(include_str!("prompt/reply/agent.txt"), login = login),
        None if context.automatic_event => include_str!("prompt/reply/lookup-submitter.txt").into(),
        None => include_str!("prompt/reply/lookup-author.txt").into(),
    };
    format!(
        include_str!("prompt/reply/reviewer.txt"),
        issue = if context.is_issue() {
            include_str!("prompt/reply/reviewer-issue.txt")
        } else {
            ""
        },
        recipient = recipient,
    )
}

fn reply_guidance(context: &AgentContext, follow_up: bool) -> String {
    if context.requester_role == Some(UserRole::Navigator) {
        return include_str!("prompt/reply/navigator.txt").into();
    }
    let from_planner = context.requester_role == Some(UserRole::Planner);
    let caller = context.requester.trim();
    let mention_caller = !from_planner
        && !context.automatic_event
        && !caller.is_empty()
        && !is_human(context, caller);
    let reply = if context.is_reviewer {
        review_feedback(context)
    } else if from_planner {
        format!("{}\n", include_str!("prompt/reply/planner.txt"))
    } else if mention_caller && context.requester_role == Some(UserRole::Orchestrator) {
        return format!(
            include_str!("prompt/reply/orchestrator.txt"),
            caller = caller
        );
    } else if mention_caller {
        format!(include_str!("prompt/reply/caller.txt"), caller = caller)
    } else if follow_up && !context.automatic_event && caller.is_empty() {
        include_str!("prompt/reply/unknown.txt").into()
    } else {
        String::new()
    };
    if !follow_up && context.is_issue() && mention_caller {
        format!(
            include_str!("prompt/reply/issue-review.txt"),
            reply = reply,
            caller = caller
        )
    } else {
        reply
    }
}

fn human_guidance(context: &AgentContext) -> String {
    context
        .humans
        .first()
        .map(|human| format!(include_str!("prompt/human.txt"), human = human))
        .unwrap_or_default()
}

fn inline_guidance(context: &AgentContext) -> String {
    let ReplyTarget::ReviewComment(target) = &context.reply_target else {
        return String::new();
    };
    format!(
        include_str!("prompt/inline.txt"),
        review_id = target.review_id,
        path = target.path,
        line = target.line,
    )
}

fn pr_handoff(context: &AgentContext) -> String {
    if context.ascension == 0 || context.is_reviewer {
        return String::new();
    }
    let ascension = context.ascension;
    match &context.reviewer {
        Some(reviewer) => format!(
            include_str!("prompt/handoff-reviewer.txt"),
            reviewer = reviewer,
            ascension = ascension,
        ),
        None => format!(include_str!("prompt/handoff.txt"), ascension = ascension),
    }
}

fn coordination_guidance(context: &AgentContext) -> Option<String> {
    if let Some(target) = &context.orchestrator_target {
        let dispatch = if context.ascension == 0 {
            format!(include_str!("prompt/dispatch.txt"), target = target)
        } else {
            format!(
                include_str!("prompt/dispatch-ascension.txt"),
                target = target,
                ascension = context.ascension,
            )
        };
        return Some(format!(
            include_str!("prompt/orchestrator.txt"),
            dispatch = dispatch,
        ));
    }
    context
        .planner_target
        .as_ref()
        .map(|target| format!(include_str!("prompt/planner.txt"), target = target))
}

/// Render both comment templates with synthetic inputs only, even on a live server.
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

fn navigation_prompt(request: &AgentRequest, nav: &super::NavigatorContext) -> String {
    format!(
        include_str!("prompt/navigator.txt"),
        parent = nav.parent,
        location = request.location,
        message = request.message,
        decisions = nav.decisions,
        round = nav.round,
        step = nav.step,
    )
}

fn initial_guidance(context: &AgentContext) -> String {
    if let Some(role) = coordination_guidance(context) {
        return format!(
            include_str!("prompt/coordination.txt"),
            role = role,
            human = human_guidance(context),
            inline = inline_guidance(context),
        );
    }

    let review = if context.is_reviewer {
        include_str!("prompt/reviewer.txt").into()
    } else if let Some(reviewer) = &context.reviewer {
        format!(
            include_str!("prompt/request-review.txt"),
            reviewer = reviewer
        )
    } else {
        String::new()
    };
    format!(
        include_str!("prompt/task.txt"),
        review = review,
        handoff = pr_handoff(context),
        reply = reply_guidance(context, false),
        human = human_guidance(context),
        inline = inline_guidance(context),
    )
}

pub fn build_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    if let Some(nav) = &context.navigator {
        return navigation_prompt(request, nav);
    }
    let working_directory = context
        .host_user
        .as_deref()
        .and_then(|user| context.executor.account(user))
        .map(|account| account.home.as_path())
        .unwrap_or(context.workspace.as_path());
    format!(
        include_str!("prompt/initial.txt"),
        invocation = if context.automatic_event {
            include_str!("prompt/event.txt")
        } else {
            include_str!("prompt/comment.txt")
        },
        forge = context
            .forge
            .map(|forge| format!(include_str!("prompt/forge.txt"), forge = forge))
            .unwrap_or_default(),
        location = request.location,
        repository = if context.repository.is_empty() {
            String::new()
        } else {
            format!(
                include_str!("prompt/repository.txt"),
                repository = context.repository
            )
        },
        title = context
            .title
            .as_ref()
            .map(|title| format!(include_str!("prompt/title.txt"), title = title))
            .unwrap_or_default(),
        working_directory = working_directory.display(),
        message = request.message.trim(),
        guidance = initial_guidance(context),
    )
}

/// A same-thread follow-up only needs the new instruction and where it came from.
pub(super) fn build_follow_up_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    if let Some(nav) = &context.navigator {
        return navigation_prompt(request, nav);
    }
    let (handoff, reply) = match coordination_guidance(context) {
        Some(role) => (String::new(), role),
        None => (pr_handoff(context), reply_guidance(context, true)),
    };
    format!(
        include_str!("prompt/follow-up.txt"),
        invocation = if context.automatic_event {
            include_str!("prompt/follow-up-event.txt")
        } else {
            include_str!("prompt/follow-up-comment.txt")
        },
        handoff = handoff,
        reply = reply,
        human = human_guidance(context),
        location = request.location,
        message = request.message.trim(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ReviewCommentTarget;
    use crate::location::ForgeKind;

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
        assert!(prompt.ends_with("Omit both decision and scope on earlier steps."));
    }

    #[test]
    fn navigator_handoff_never_requests_a_callback() {
        let (request, mut context) = sample();
        context.requester = "nav".into();
        context.requester_role = Some(UserRole::Navigator);
        context.reviewer = Some("reviewer".into());
        assert!(build_prompt(&request, &context).contains("@reviewer"));
        for prompt in [
            build_prompt(&request, &context),
            build_follow_up_prompt(&request, &context),
        ] {
            assert!(prompt.contains("without mentioning Navigator"));
            assert!(!prompt.contains("@nav"));
        }
    }

    #[test]
    fn planner_handoff_during_a_run_does_not_reinvoke_the_planner() {
        let (request, mut context) = sample();
        context.requester = "plan-bot".into();
        context.requester_role = Some(UserRole::Planner);
        let prompt = build_follow_up_prompt(&request, &context);
        assert!(prompt.contains(
            "Read the planner's linked plan and implement it. Report results without mentioning the planner or requesting their review.\n\n"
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
