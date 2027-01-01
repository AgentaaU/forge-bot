# Prompt templates

[forge-bot selects one complete prompt](../../src/agent/prompt.rs) for each
call. Use lowercase, hyphen-separated names with a `.txt` extension. The
directory identifies the role. Only shared follow-ups live at the top level.
The filename identifies the scenario. Reuse the same file for optional settings.

## Ordinary follow-ups

Use [`follow-up.txt`](follow-up.txt) for comments and automatic events in
both live and resumed conversations. Workers, planners, orchestrators and
navigators share it across issues and PRs. Reviewers use it for issue
assessments until the conversation includes a PR review. See
[reviewer routes](#reviewer-routes) for the exceptions.

A PR comment anchored to a diff continues its review thread, even when
it starts the agent's session. Select the usual follow-up for the role
and caller. A valid anchor has a positive review ID, a file path and a
nonzero line number. Automatic events and comments without a valid anchor
use the normal session history to select the prompt.

For a follow-up comment from the first configured human, use
`follow-up-human.txt` to mention that person in the reply. If that comment
is anchored to a PR diff, use `follow-up-inline-human.txt` to keep discussion
in its review thread and agent handoffs in top-level PR comments.
For PR reviews and assessments returning to an issue, use the corresponding
reviewer `-human` template. Automatic events never use this route.

Navigator's `--follow-up` uses the shared templates even for the first
message in the goal's own session. Navigator steps, verification and
dependency actions take precedence over ordinary follow-ups.
The planner uses `resume-issue.txt` to dispatch newly ready work. The queue
handles later orchestrator handoffs directly. Both roles use
`accept-issue.txt` to verify the integrated result.

## Initial prompts

All forges use the same issue and PR templates. The forge name and CLI
in the prompt header come from the call context.

| Role | Issue | PR |
| --- | --- | --- |
| `default/`, `planner/` and `orchestrator/` | `initial-issue.txt` | `initial-pr.txt` |
| `reviewer/` | `initial-issue.txt` | `initial-pr-<route>.txt` |

A default worker's `--repeat` issue comment starts a new conversation with
`default/repeat-issue.txt`. It keeps the issue open with or without a PR.
Later comments use the ordinary follow-up templates.

When a worker has a nonzero effort offset, no reviewer and no linked issue,
use the `-ascension.txt` variant of `initial-issue`, `repeat-issue` or
`initial-pr` to explain how to forward the offset on an unlinked PR. With a
reviewer, the ordinary review request already includes the offset.

Only top-level worker prompts for PRs linked to issues in another repository
use `default/initial-pr-cross-issue.txt` to ask for qualified references.

## Reviewer routes

Replace `<route>` in every reviewer PR filename with the route for actionable
findings. The reviewer always posts findings in a new top-level PR comment,
including when a review starts with an inline comment.

| Route | Who to mention |
| --- | --- |
| `direct` | Mention no one. |
| `human` | Mention only the first configured human on follow-ups from that account. |
| `agent` | Mention only the known agent and ask for fixes and a fresh review request. |
| `lookup` | Look up the comment author or, for an automatic event, the PR submitter. If confirmed as an agent, mention only that agent for fixes and re-review. Otherwise, mention no one. |

Use `first-pr-follow-up-<route>.txt` when the first PR review arrives in an
existing conversation, for example after an issue assessment. It includes
the full review instructions. Later reviews use `follow-up-pr-<route>.txt`
to select the findings recipient again from the current caller or automatic
event's PR author. Issue follow-ups after a PR review use
`reviewer/follow-up-issue.txt` to direct the assessment back to the issue
without mentions, except for replies using `reviewer/follow-up-issue-human.txt`.

## Navigator

Navigator prompts live in [`navigator/`](navigator/). The number in
`step-<n>.txt` identifies the step within each research round. Each step
independently assesses the parent goal and calls the implementing role by
returning its login in `scope`. Only an explicit research-only request or
an already satisfied goal permits `none`. Step three also decides whether
more research is needed.

| File | When to use it |
| --- | --- |
| `step-1.txt` | Assess project status against the goal and conduct competitive product analysis using primary sources. |
| `step-2.txt` | Cite original sources for relevant agent skills, expert or academic work. |
| `step-3.txt` | Search and cite public user comments, summarize them by scenario and give each summary to a fresh subagent acting as a user. Separate public evidence from simulated observations. |
| `blocked.txt` | Check the work handoff for blockers without dispatching again. |
| `verify.txt` | Verify the current step’s delegated work and report changes, satisfaction or blockers. |
| `resume.txt` | Resume acceptance for goals without a recorded handoff. |

## Estimating preset context

Use [`estimate_preset_context_percent`](../../src/agent/prompt.rs) with the
prompt's `AgentContext` and a supplied or reported window size in tokens.
Set `follow_up` to `true` for live and resumed follow-ups. An unknown or zero
window size yields `None`. The helper never chooses a model.

The estimate counts literal characters, including whitespace, after optional
lines have been selected. Each field contributes zero characters, regardless
of its name or value. Divide the count by four and round up to estimate tokens.
For example, the shared follow-up has 19 fixed characters, about 5 tokens
or 0.0039% of a 128,000-token window.

Punctuation, non-English text and differences between tokenizers can change
the actual token count. This percentage covers one prompt's fixed text only.
It cannot tell you how much conversation history remains after compaction
or how many tokens were cached.
