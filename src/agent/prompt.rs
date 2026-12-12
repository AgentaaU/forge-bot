//! Prompt text shared by every agent adapter.

use crate::config::UserRole;
use crate::forge::ReplyTarget;

use super::{AgentContext, AgentRequest};

fn is_human(context: &AgentContext, author: &str) -> bool {
    context
        .humans
        .iter()
        .any(|login| login.eq_ignore_ascii_case(author))
}

fn review_findings_guidance(context: &AgentContext, comment_source: &str) -> String {
    let (login, source) = if context.automatic_event {
        (
            context.pull_request_author.as_deref(),
            "the PR submitter's login from the forge PR author",
        )
    } else {
        (Some(context.requester.as_str()), comment_source)
    };
    match login.map(str::trim).filter(|login| !login.is_empty()) {
        Some(login) if is_human(context, login) => {
            "If changes are needed, post actionable findings in a top-level PR conversation comment without mentions.".into()
        }
        Some(login) => format!(
            "If changes are needed, post an actionable top-level PR conversation comment mentioning only '@{login}', asking them to fix the findings and mention you again after updating."
        ),
        None => format!(
            "If changes are needed, look up {source}. \
             Only if you can confirm the account is an agent, mention that agent in a top-level PR conversation comment and ask them to fix the findings and mention you again after updating. \
             Otherwise post actionable findings in a top-level PR conversation comment without mentions."
        ),
    }
}

fn append_human_guidance(prompt: &mut String, context: &AgentContext) {
    if let Some(human) = context.humans.first() {
        prompt.push_str(&format!(
            "\nDo not mention a human for progress updates, test results, or completion reports, even if they called you. \
             Only contact a human when required verification or an operation cannot be completed without them \
             (for example, granting access or registering an account). \
             In that case, post a comment mentioning only @{human} and say exactly what you need and why. \
             Continue all unblocked work.\n"
        ));
    }
}

fn append_inline_guidance(prompt: &mut String, context: &AgentContext) {
    if let ReplyTarget::ReviewComment(target) = &context.reply_target {
        prompt.push_str(&format!(
            "\nThis mention is an inline pull-request review comment. Post your response to the caller in \
             the same review thread (review id {}, file `{}`, line {}) instead of \
             opening a new top-level comment. Agent handoffs, including review requests and requests to fix findings, \
             must instead be new top-level PR conversation comments (POST /repos/{{owner}}/{{repo}}/issues/{{index}}/comments). \
             Forgejo 16.0.6 does not emit a webhook for replies created through the review-comment API; \
             an inline agent mention may never invoke the recipient.\n",
            target.review_id, target.path, target.line
        ));
    }
}

fn planner_guidance(target: &str) -> String {
    format!(
        "You are acting as a planner. Inspect the request and repository, then post an actionable implementation plan with validation steps on this issue or PR without mentions. \
         After posting the plan, add a separate top-level conversation comment on the same issue or PR mentioning only @{target}, linking to the plan and asking them to implement it and run the checks. \
         Stop after the handoff. Do not implement changes, commit, push, or open a pull request.\n"
    )
}

const HANDOFF_GUIDANCE: &str = "Read the planner's linked plan and implement it. Report results without mentioning the planner or requesting their review.\n\n";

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
        is_reviewer,
        is_pull_request: is_reviewer,
        ..Default::default()
    };
    (
        build_prompt(&request, &context),
        build_follow_up_prompt(&request, &context),
    )
}

pub fn build_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    let mut prompt = String::new();
    prompt.push_str(if context.automatic_event {
        "You are an autonomous coding agent invoked by an automatic forge event.\n\n"
    } else {
        "You are an autonomous coding agent invoked from a forge comment.\n\n"
    });

    if let Some(forge) = context.forge {
        prompt.push_str(&format!("Forge: {forge}\n"));
    }
    prompt.push_str(&format!("Location: {}\n", request.location));
    if !context.repository.is_empty() {
        prompt.push_str(&format!("Repository: {}\n", context.repository));
    }
    if let Some(title) = &context.title {
        prompt.push_str(&format!("Title: {title}\n"));
    }
    let working_directory = context
        .host_user
        .as_deref()
        .and_then(|user| context.executor.account(user))
        .map(|account| account.home.as_path())
        .unwrap_or(context.workspace.as_path());
    prompt.push_str(&format!(
        "Your working directory: {}\n\n",
        working_directory.display()
    ));
    prompt.push_str("Requested work:\n");
    prompt.push_str(request.message.trim());
    prompt.push('\n');

    if let Some(target) = &context.planner_target {
        prompt.push_str("\nUse the available tools and forge credentials in the environment to gather context. ");
        prompt.push_str(&planner_guidance(target));
        append_human_guidance(&mut prompt, context);
        append_inline_guidance(&mut prompt, context);
        return prompt;
    }

    let from_planner = context.requester_role == Some(UserRole::Planner);
    if from_planner && !context.is_reviewer {
        prompt.push_str(HANDOFF_GUIDANCE);
    }
    let mention_caller = !from_planner
        && !context.automatic_event
        && !context.requester.trim().is_empty()
        && !is_human(context, &context.requester);
    if !context.is_reviewer && mention_caller {
        prompt.push_str(&format!(
            "\nReply to the caller (@{}) when reporting results or asking for task changes. \
             Mention only the caller in that reply, even when the caller is an agent.\n",
            context.requester
        ));
    }

    if context.is_issue() && mention_caller {
        prompt.push_str(&format!(
            "\nIf you create a pull request, request a review from the caller (@{}) on that pull request.\n",
            context.requester
        ));
    }

    if context.is_reviewer {
        let findings = review_findings_guidance(
            context,
            "the invoking comment author's login from the forge comment at Location",
        );
        prompt.push_str(&format!(
            "\nYou are acting as a reviewer. On a pull request, inspect the current diff and run relevant checks. \
             {findings} \
             When the review is OK, rebase the branch onto the current base and squash it to one commit, \
             verify the final diff and checks, then approve the final head and enable auto-merge using fast-forward only. \
             Do not approve or enable auto-merge while findings or checks remain unresolved. \
             When approving, do not mention the caller or any other user in the review body or completion comment; \
             report approval and validation results without mentions to avoid invoking another agent.\n",
        ));
    } else if let Some(reviewer) = &context.reviewer {
        prompt.push_str(&format!(
            "\nWhenever you submit or update a pull request, post a separate top-level conversation comment on that PR \
             mentioning only @{reviewer} and asking them to review the current head. Include the changes \
             and validation results. Use a new comment after each update so the reviewer is invoked again.\n"
        ));
    }

    append_human_guidance(&mut prompt, context);

    append_inline_guidance(&mut prompt, context);
    prompt.push_str(
        "\nUse the tools available to you (forge CLI/API, git, shell, filesystem) to \
         gather context, make changes, run tests, and commit/push when appropriate. \
         Reply on the forge when you are done. Forge credentials are available in \
         the environment.\n",
    );

    prompt
}

/// Prompt injected into a live run for a same-thread follow-up.
///
/// Deliberately short: the agent already has the workspace and its earlier
/// context, so a follow-up only needs the new instruction and where it came
/// from.
pub(super) fn build_follow_up_prompt(request: &AgentRequest, context: &AgentContext) -> String {
    let origin = if context.automatic_event {
        "event"
    } else {
        "comment"
    };
    let mut prompt = format!(
        "A follow-up {origin} arrived in this thread while you were working. Treat it \
         as a continuation of the same task and act on it before you finish.\n\n"
    );
    if let Some(target) = &context.planner_target {
        prompt.push_str(&planner_guidance(target));
    } else if context.is_reviewer {
        prompt.push_str("When approving, do not mention the caller or any other user in the review body or completion comment; \
            report approval and validation results without mentions to avoid invoking another agent.\n\n");
        prompt.push_str(&review_findings_guidance(
            context,
            "the comment author's login from the follow-up location",
        ));
        prompt.push_str("\n\n");
    } else if context.requester_role == Some(UserRole::Planner) {
        prompt.push_str(HANDOFF_GUIDANCE);
    } else if !context.automatic_event && !is_human(context, &context.requester) {
        if context.requester.trim().is_empty() {
            prompt.push_str("Reply to the author of this follow-up comment when reporting its results or asking for task changes. \
                Read their login from the forge comment at the follow-up location. \
                Only if you can confirm the account is an agent, mention that agent. Otherwise reply without mentions.\n\n");
        } else {
            prompt.push_str(&format!("Reply to the caller (@{}) of this follow-up comment when reporting its results or asking for task changes. \
                Mention only them, even if they are an agent.\n\n", context.requester));
        }
    }
    append_human_guidance(&mut prompt, context);
    prompt.push_str(&format!(
        "Follow-up at {}:\n{}",
        request.location,
        request.message.trim()
    ));
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::ReviewCommentTarget;
    use crate::location::ForgeKind;

    #[test]
    fn planner_handoff_during_a_run_does_not_reinvoke_the_planner() {
        let (request, mut context) = sample();
        context.requester = "plan-bot".into();
        context.requester_role = Some(UserRole::Planner);
        let prompt = build_follow_up_prompt(&request, &context);
        assert!(prompt.contains(HANDOFF_GUIDANCE));
        assert!(!prompt.contains("@plan-bot"));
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
    fn submitter_and_reviewer_get_handoff_instructions() {
        let (request, mut context) = sample();
        context.reviewer = Some("review-bot".into());
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("Whenever you submit or update a pull request"));
        assert!(prompt.contains("mentioning only @review-bot"));
        assert!(prompt.contains("separate top-level conversation comment"));
        assert!(prompt.contains(
            "Agent handoffs, including review requests and requests to fix findings, must instead"
        ));
        context.is_reviewer = true;
        let prompt = build_prompt(&request, &context);
        assert!(prompt.contains("mentioning only '@alice'"));
        assert!(prompt.contains("actionable top-level PR conversation comment"));
        assert!(prompt.contains("squash it to one commit"));
        assert!(prompt.contains("approve the final head"));
        assert!(prompt.contains("fast-forward only"));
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
            assert!(prompt.contains(
                "Do not mention a human for progress updates, test results, or completion reports"
            ));
            assert!(prompt.contains(
                "required verification or an operation cannot be completed without them"
            ));
            assert!(prompt.contains("mentioning only @admin"));
        }

        context.humans.clear();
        assert!(!build_prompt(&request, &context).contains("Do not mention a human"));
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
        assert!(prompt.contains("mentioning only '@caller-bot'"));
        assert!(!prompt.contains("Reply to the caller"));
        assert!(prompt.contains("When approving, do not mention the caller or any other user"));
        assert!(prompt.contains("mentioning only @alice and say exactly what you need"));
        assert!(!prompt.contains("read it from the forge PR author"));
        assert!(!prompt.contains("mentioning only '@submitter-bot'"));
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
                    assert!(prompt.contains("When approving, do not mention the caller or any other user in the review body or completion comment"));
                    assert!(prompt.contains("If changes are needed"));
                    assert!(!prompt.contains("Reply to the caller"));
                    assert!(!prompt.contains("Reply to the author"));
                }
                let follow_up = build_follow_up_prompt(&request, &context);
                if automatic {
                    assert!(follow_up.contains("look up the PR submitter's login"));
                } else if requester.is_empty() {
                    assert!(
                        follow_up.contains("comment author's login from the follow-up location")
                    );
                } else {
                    assert!(follow_up.contains("mentioning only '@caller-bot'"));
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
        assert!(prompt.contains("Only if you can confirm the account is an agent"));
        assert!(prompt.contains("Otherwise reply without mentions"));
        assert!(!prompt.contains("and mention only them"));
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
                assert!(prompt.contains("Only if you can confirm the account is an agent"));
                assert!(prompt.contains("Otherwise post actionable findings in a top-level PR conversation comment without mentions"));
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
                assert!(prompt.contains("mentioning only '@submitter-bot'"));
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
        assert!(!prompt.contains("Read their login"));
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
        assert!(prompt.contains("Reply to the author of this follow-up comment"));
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
                "Requested work:\nfix this\n",
                "\nReply to the caller (@alice) when reporting results or asking for task changes. Mention only the caller in that reply, even when the caller is an agent.\n",
                "\nThis mention is an inline pull-request review comment. Post your response to the caller in the same review thread (review id 7, file `src/lib.rs`, line 42) instead of opening a new top-level comment. Agent handoffs, including review requests and requests to fix findings, must instead be new top-level PR conversation comments (POST /repos/{owner}/{repo}/issues/{index}/comments). Forgejo 16.0.6 does not emit a webhook for replies created through the review-comment API; an inline agent mention may never invoke the recipient.\n",
                "\nUse the tools available to you (forge CLI/API, git, shell, filesystem) to gather context, make changes, run tests, and commit/push when appropriate. Reply on the forge when you are done. Forge credentials are available in the environment.\n",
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
        assert!(!prompt.contains("inline pull-request review comment"));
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
