//! Select one complete prompt before substituting data. Files contain only
//! literal text and named fields. An absent optional value omits its line.

use crate::config::UserRole;
use crate::forge::ReplyTarget;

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
    if let Some(nav) = &context.navigator {
        return if nav.resume.is_some() {
            template!("navigator-resume")
        } else {
            template!("navigator")
        };
    }

    // A follow-up steers the current turn. It must not replay an earlier return
    // or change the reply route to the follow-up author.
    if let Some(call) = &context.call {
        macro_rules! tracked {
            ($role:literal, $file:expr) => {
                if call.caller.is_some() {
                    template!(concat!($role, "/delegated/", $file))
                } else {
                    template!(concat!($role, "/root/", $file))
                }
            };
        }
        macro_rules! phase {
            ($role:literal, $suffix:literal) => {
                if follow_up {
                    tracked!($role, concat!("follow-up", $suffix))
                } else if call.returned.is_some() {
                    tracked!($role, concat!("return", $suffix))
                } else {
                    tracked!($role, concat!("initial", $suffix))
                }
            };
        }
        if context.orchestrator_target.is_some() {
            return phase!("orchestrator", "");
        }
        if context.planner_target.is_some() {
            return phase!("planner", "");
        }
        if context.is_reviewer {
            return if context.is_issue() {
                phase!("reviewer", "-issue")
            } else {
                phase!("reviewer", "-pr")
            };
        }
        if !follow_up && call.returned.is_some() {
            return if call.approved_head().is_some() {
                tracked!("default", "return-approved")
            } else if call.has_review_findings() {
                tracked!("default", "return-findings")
            } else {
                tracked!("default", "return")
            };
        }
        macro_rules! worker {
            ($suffix:literal) => {
                if follow_up {
                    tracked!("default", concat!("follow-up-", $suffix))
                } else {
                    tracked!("default", concat!("initial-", $suffix))
                }
            };
        }
        return match context.requester_role {
            Some(UserRole::Planner) => worker!("planner"),
            Some(UserRole::Navigator) => worker!("navigator"),
            Some(UserRole::Orchestrator) => worker!("orchestrator"),
            _ => worker!("direct"),
        };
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
    if context.orchestrator_target.is_some() {
        return direct!("orchestrator", "");
    }
    if context.planner_target.is_some() {
        return direct!("planner", "");
    }
    if context.is_reviewer {
        let author = review_author(context);
        let direct_reply = context.requester_role == Some(UserRole::Navigator)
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
    let caller = context.requester.trim();
    match context.requester_role {
        Some(UserRole::Planner) => direct!("default", "-planner"),
        Some(UserRole::Navigator) => direct!("default", "-navigator"),
        Some(UserRole::Orchestrator) => direct!("default", "-orchestrator"),
        _ if !context.automatic_event && !caller.is_empty() && !is_human(context, caller) => {
            direct!("default", "-caller")
        }
        _ if follow_up && !context.automatic_event && caller.is_empty() => {
            template!("default/follow-up-unknown")
        }
        _ => direct!("default", "-direct"),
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
            "pr_issue" => {
                let number = context
                    .issue_number
                    .filter(|&n| context.is_issue() && n > 0)?;
                if context.non_closing_issue {
                    format!("Addresses #{number}")
                } else {
                    format!("Closes #{number}")
                }
            }
            "pr" => context.call.as_ref()?.approved_head()?.0.to_string(),
            "head" => context.call.as_ref()?.approved_head()?.1.to_owned(),
            "returned" => context.call.as_ref()?.returned.clone()?,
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
            "ascension" => (context.reviewer.is_none() && context.ascension != 0)
                .then(|| format!("{:+}", context.ascension))?,
            "option" if context.ascension != 0 => format!(" --ascension={:+}", context.ascension),
            "option" => String::new(),
            "reviewer" => context.reviewer.clone()?,
            "login" if context.is_reviewer => review_author(context)?.into(),
            "login" => context.requester.trim().into(),
            "review_caller" => (!follow_up && context.is_issue() && context.reviewer.is_none())
                .then(|| context.requester.trim().into())?,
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
                    assert_eq!(text.contains("Post actionable findings"), is_reviewer);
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
        assert!(next.contains("Reply to the caller (@{human})"));
        assert!(next.contains("mentioning only @admin"));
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
            "Repository: o/r\nTitle: A < B & C\nYour working directory: /srv/worker\n",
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
            for text in [initial, follow_up] {
                if planner {
                    assert!(!text.contains("Navigator"));
                }
                assert!(text.contains("@worker"));
                assert_eq!(text.matches("{%").count(), 1); // Only the supplied message.
            }
        }
    }

    fn call(caller: Option<&str>) -> crate::session::queue::calls::Call {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::nil(),
            "caller": caller,
        }))
        .unwrap()
    }

    fn assert_contract(text: &str, root: bool) {
        let marker = format!("<!-- forge-bot:parent:{} -->", uuid::Uuid::nil());
        assert_eq!(text.matches("forge-bot:parent:").count(), 1);
        assert!(text.lines().any(|l| l == marker));
        for rule in [
            "fresh top-level comment mentioning only the recipient",
            "End it with this exact line once, never on reports",
            "end the turn to release the worker",
            "resumes you on each result",
            "Before complete, approved or findings",
            "process every direct reply and confirm required merges",
            "waiting only for pending children you dispatched",
            "blocked for an obstacle, failed for failure",
            "Return later resolutions",
            "even without review or a PR",
            "ordinary links to parents and shared issues",
        ] {
            assert!(text.contains(rule), "{rule} missing from {text}");
        }
        assert_eq!(text.matches("Return only a JSON object").count(), 1);
        assert_eq!(text.contains("human root"), root);
        assert_eq!(text.contains("Do not post it yourself"), root);
        assert_eq!(text.contains("Never send a separate callback"), !root);
        assert!(!text.contains("Reply on the forge"));
        assert!(!text.contains("Reply to the caller"));
    }

    #[test]
    fn complete_templates_share_the_same_queue_rules_for_each_reply_route() {
        let (request, mut context) = sample();
        for caller in [None, Some("alice")] {
            context.call = Some(call(caller));
            let mut contract = None;
            for role in [
                UserRole::Default,
                UserRole::Planner,
                UserRole::Orchestrator,
                UserRole::Reviewer,
            ] {
                context.planner_target = (role == UserRole::Planner).then(|| "worker".into());
                context.orchestrator_target =
                    (role == UserRole::Orchestrator).then(|| "worker".into());
                context.is_reviewer = role == UserRole::Reviewer;
                for is_pr in [false, true] {
                    context.is_pull_request = is_pr;
                    for returned in [None, Some("Child result")] {
                        context.call.as_mut().unwrap().returned = returned.map(str::to_owned);
                        for follow_up in [false, true] {
                            let template = select_template(&context, follow_up);
                            assert_eq!(template.matches("{{ message }}").count(), 1);
                            let (_, rules) = template.split_once("\nCall ID ").unwrap();
                            assert_eq!(rules, *contract.get_or_insert(rules));
                            let text = prompt(&request, &context, follow_up);
                            assert_contract(&text, caller.is_none());
                            assert_eq!(
                                text.contains("Child result"),
                                returned.is_some() && !follow_up
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn worker_pr_description_targets_only_the_implementation_issue() {
        let (request, mut context) = sample();
        context.issue_number = Some(467);
        for caller in [None, Some("agent")] {
            for tracked in [false, true] {
                context.call = tracked.then(|| call(caller));
                for role in [
                    None,
                    Some(UserRole::Planner),
                    Some(UserRole::Navigator),
                    Some(UserRole::Orchestrator),
                ] {
                    context.requester_role = role;
                    context.requester = caller.unwrap_or_default().into();
                    for follow_up in [false, true] {
                        context.is_pull_request = false;
                        let text = prompt(&request, &context, follow_up);
                        assert!(text.contains("Closes #467"), "{text}");
                        assert!(!text.contains("Addresses #467"), "{text}");
                        assert!(text.contains("PR description"));

                        context.is_pull_request = true;
                        let text = prompt(&request, &context, follow_up);
                        assert!(!text.contains("#467"), "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn queue_workers_have_one_return_route_with_or_without_review() {
        let (request, mut context) = sample();
        context.ascension = 1;
        for (role, guidance) in [
            (None, "verified completion"),
            (Some(UserRole::Default), "immediate caller"),
            (Some(UserRole::Planner), "planner owns the shared issue"),
            (
                Some(UserRole::Navigator),
                "Navigator waits for verified delivery and closure",
            ),
            (Some(UserRole::Orchestrator), "You own this child issue"),
        ] {
            context.requester_role = role;
            context.call = Some(call(role.map(|_| "alice")));
            for reviewer in [None, Some("reviewer")] {
                context.reviewer = reviewer.map(str::to_owned);
                for follow_up in [false, true] {
                    let text = prompt(&request, &context, follow_up);
                    assert_contract(&text, role.is_none());
                    assert!(text.contains(guidance));
                    assert!(!text.contains("@alice"));
                    assert_eq!(
                        text.contains("@reviewer --ascension=+1"),
                        reviewer.is_some()
                    );
                    assert_eq!(
                        text.contains("On PR submission and every update"),
                        !follow_up && reviewer.is_some()
                    );
                    assert_eq!(text.contains("Follow-up at"), follow_up);
                    assert!(!text.contains("Post results or blockers"));
                }
            }
        }
    }

    #[test]
    fn worker_resumes_only_the_current_review_step() {
        let (request, mut context) = sample();
        context.reviewer = Some("reviewer".into());
        context.ascension = -1;
        let head = "a".repeat(40);
        for (findings, approval, result) in [
            (Some(4), None, "Return from reviewer: fix {{ title }}"),
            (
                None,
                Some(serde_json::json!({"pr":4, "head":head})),
                "Return from reviewer: approved",
            ),
            (None, None, "Confirmed merge of PR #4"),
        ] {
            context.call = Some(
                serde_json::from_value(serde_json::json!({
                    "id": uuid::Uuid::nil(), "caller":"alice", "returned":result,
                    "approval":approval, "findings_pr":findings,
                }))
                .unwrap(),
            );
            let text = build_prompt(&request, &context);
            assert_contract(&text, false);
            assert!(text.contains(result));
            assert!(!text.contains("On PR submission"));
            assert_eq!(text.contains("request re-review"), findings.is_some());
            assert_eq!(
                text.contains("@reviewer --ascension=-1"),
                findings.is_some()
            );
            assert_eq!(
                text.contains("do not request review again"),
                approval.is_some()
            );
            assert_eq!(
                text.contains(&format!(r#""pr":4,"head":"{head}""#)),
                approval.is_some()
            );
            assert_eq!(text.contains("wait_merge"), approval.is_some());
            let next = build_follow_up_prompt(&request, &context);
            assert!(!next.contains(result));
            assert!(!next.contains("wait_merge"));
        }
        context.reviewer = None;
        let text = build_prompt(&request, &context);
        assert!(text.contains("Finish acceptance checks"));
        assert!(!text.contains("request re-review"));
    }

    #[test]
    fn queue_review_has_no_implementation_or_separate_callback() {
        let (request, mut context) = sample();
        context.is_reviewer = true;
        context.humans = vec!["admin".into()];
        for caller in [Some("alice"), None] {
            context.call = Some(call(caller));
            for returned in [None, Some("Return from helper")] {
                context.call.as_mut().unwrap().returned = returned.map(str::to_owned);
                let text = build_prompt(&request, &context);
                assert_contract(&text, caller.is_none());
                assert_eq!(text.contains("Return from helper"), returned.is_some());
                assert!(text.contains("enable fast-forward-only auto-merge, then approve"));
                assert!(text.contains("numeric \"pr\""));
                assert!(text.contains("full final reviewed SHA"));
                assert!(text.contains("without mentions and return findings"));
                assert!(text.contains("mentioning only @admin"));
                assert!(!text.contains("@alice"));
                assert!(!text.contains("make the needed changes"));
                assert!(!text.contains("completion comment"));
            }
        }
        context.is_pull_request = false;
        let issue = build_prompt(&request, &context);
        assert!(issue.contains("skip all PR steps"));
        assert!(!issue.contains("return approved"));
        assert!(!issue.contains("@alice"));
    }

    #[test]
    fn untracked_coordinators_release_the_worker_and_report_on_their_own_thread() {
        let (request, mut context) = sample();
        for (planner, thread) in [(true, "this issue or PR"), (false, "the parent thread")] {
            context.planner_target = planner.then(|| "worker".into());
            context.orchestrator_target = (!planner).then(|| "worker".into());
            for follow_up in [false, true] {
                let text = prompt(&request, &context, follow_up);
                assert!(text.contains("end the turn to release the worker"));
                assert!(text.contains(&format!(
                    "post blockers and verified results without mentions on {thread}"
                )));
                assert!(!text.contains("forge-bot:parent:"));
                assert!(!text.contains("JSON"));
            }
        }
    }

    #[test]
    fn coordination_dispatches_once_and_accepts_after_verification() {
        let (request, mut context) = sample();
        context.call = Some(call(None));
        context.reviewer = Some("reviewer".into());
        context.ascension = 1;
        for planner in [true, false] {
            context.planner_target = planner.then(|| "worker".into());
            context.orchestrator_target = (!planner).then(|| "worker".into());
            context.call.as_mut().unwrap().returned = None;
            let initial = build_prompt(&request, &context);
            let follow_up = build_follow_up_prompt(&request, &context);
            context.call.as_mut().unwrap().returned = Some("Return from worker".into());
            let resumed = build_prompt(&request, &context);
            assert!(resumed.contains("Return from worker"));
            assert!(!resumed.contains("post an actionable implementation plan"));
            assert!(!follow_up.contains("post an actionable implementation plan"));
            for text in [&initial, &follow_up, &resumed] {
                assert_contract(text, true);
                assert!(!text.contains("post blockers and verified results"));
                assert!(!text.contains("@reviewer"));
                assert!(!text.contains("make the needed changes"));
                assert_eq!(
                    text.contains("mentioning only @worker --ascension=+1"),
                    !planner || text != &resumed
                );
                if !planner {
                    assert!(text.contains("native dependencies"));
                    assert!(text.contains("prerequisites and required merges"));
                    assert!(
                        text.contains("assign each ready issue to worker and dispatch it once")
                    );
                    assert!(
                        text.contains(
                            "After all dependencies finish, verify the integrated result"
                        )
                    );
                }
            }
            if planner {
                assert!(initial.contains("validation steps here without mentions"));
                assert!(initial.contains("separate top-level comment here, link the plan"));
                assert!(resumed.contains("Verify the worker's result against the plan"));
                assert!(resumed.contains("before accepting the shared issue"));
            } else {
                assert!(initial.contains("Create or reuse linked child issues"));
                assert!(resumed.contains("Update the parent checklist"));
            }
        }
    }

    #[test]
    fn legacy_orchestrator_reports_stay_on_the_child() {
        let (request, mut context) = sample();
        context.requester_role = Some(UserRole::Orchestrator);
        for follow_up in [false, true] {
            let text = prompt(&request, &context, follow_up);
            assert!(
                text.contains("without mentions in a new top-level comment on this dispatch issue")
            );
            assert!(!text.contains("@alice"));
            assert!(!text.contains("Call ID"));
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
        for prompt in [
            build_prompt(&request, &context),
            build_follow_up_prompt(&request, &context),
        ] {
            assert!(prompt.contains("@worker --ascension=-2"));
        }
        context.orchestrator_target = None;
        assert!(build_prompt(&request, &context).contains("put --ascension=-2 immediately after"));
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
        let mut context = AgentContext {
            is_reviewer: true,
            is_pull_request: false,
            requester: "alice".into(),
            ..Default::default()
        };

        for tracked in [false, true] {
            context.call = tracked.then(|| call(None));
            for follow_up in [false, true] {
                let text = prompt(&request, &context, follow_up);
                assert!(text.contains("Review the proposed plan"));
                if !follow_up {
                    assert!(text.contains("Inspect the PR diff"));
                }
                assert!(text.contains("If no PR is identified"));
                assert!(text.contains("skip all PR steps"));
                assert_eq!(
                    text.contains("post your assessment on the original issue"),
                    !tracked
                );
                if tracked {
                    assert_contract(&text, true);
                } else {
                    assert!(!text.contains("forge-bot:parent:"));
                    assert!(!text.contains("JSON"));
                }
            }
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
        assert!(prompt.contains(
            "Only if both pass, enable fast-forward-only auto-merge, then approve the final head"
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
            assert!(prompt.contains("Only if a check or action requires a human"));
            assert!(!prompt.contains("@alice"));
            assert!(prompt.contains("mentioning only @admin"));
        }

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
            for prompt in [
                build_prompt(&request, &context),
                build_follow_up_prompt(&request, &context),
            ] {
                assert!(prompt.contains("Post actionable findings"));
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
        assert!(prompt.contains("mentioning only @alice"));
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
                    assert!(prompt.contains("Report approval and validation without mentions"));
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
        assert!(!prompt.contains("Requested work:"));
    }

    #[test]
    fn prompt_includes_request_context_and_reply_guidance() {
        let (request, context) = sample();
        let text = build_prompt(&request, &context);
        for detail in [
            "invoked from a forge comment",
            "Forge: forgejo\nLocation: https://forge.example/o/r/pulls/4#issuecomment-9",
            "Repository: o/r\nTitle: A title\nYour working directory: /srv/worker",
            "Use \"$TMPDIR\"",
            "Requested work:\nfix this",
            "Reply to the caller (@alice)",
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
        assert!(!prompt.contains("Reply on the forge without mentions"));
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
