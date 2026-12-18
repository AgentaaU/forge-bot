# Prompt templates

[forge-bot selects one complete prompt](../../src/agent/prompt.rs) for each
call. Use lowercase, hyphen-separated names with a `.txt` extension. The
directory identifies the role, except for Navigator files at the top level.
The filename identifies the scenario. Reuse the same file for optional
settings.

## Issues

| Role | Initial Forgejo issue | Initial issue on other forges | Follow-up on any forge |
| --- | --- | --- | --- |
| `default/` | `initial-issue-reviewed.txt` with a configured reviewer, otherwise `initial-issue-unreviewed.txt` | `initial.txt` | `follow-up.txt` |
| `planner/` | `initial-issue.txt` | `initial.txt` | `follow-up.txt` |
| `orchestrator/` | `initial-issue.txt` | `initial.txt` | `follow-up.txt` |
| `reviewer/` | `initial-issue.txt` | `initial-issue.txt` | `follow-up-issue.txt` |

Forgejo dependency actions take precedence over ordinary follow-ups.
Both `planner/` and `orchestrator/` use `resume-issue.txt` to dispatch newly
ready work and `accept-issue.txt` to verify the integrated result.

## Pull requests

| Role | Initial | Initial anchored review comment | Follow-up |
| --- | --- | --- | --- |
| `default/` and `planner/` | `initial-pr.txt` | `inline-pr.txt` | `follow-up.txt` |
| `orchestrator/` | `initial-pr.txt` | `inline-pr.txt` | `follow-up-pr.txt` |
| `reviewer/` | `initial-pr-<route>.txt` | `inline-pr-<route>.txt` | `first-pr-follow-up-<route>.txt` or `follow-up-pr-<route>.txt` |

Add an `inline-pr` counterpart only for an initial PR prompt that can receive
an anchored comment. It differs from `initial-pr` only by the instruction to
reply in the same review thread. Automatic events use the ordinary initial
file when starting a conversation. Follow-ups never include thread guidance.

### Reviewer PR routes

Replace `<route>` in every reviewer PR filename with the route for actionable
findings. The reviewer always posts findings in a new top-level PR comment,
even for `inline-pr-direct.txt`.

| Route | Who to mention |
| --- | --- |
| `direct` | Mention no one. |
| `agent` | Mention only the known agent and ask for fixes and a fresh review request. |
| `lookup` | Look up the comment author or, for an automatic event, the PR submitter. If confirmed as an agent, mention only that agent for fixes and re-review. Otherwise, mention no one. |

Use `first-pr-follow-up-<route>.txt` when the first PR review arrives in an
existing conversation, for example after an issue assessment. It includes
the full review instructions. Later reviews use `follow-up-pr-<route>.txt`
and omit those instructions.

## Navigator

Navigator files use the `navigator-` prefix in this directory. The number
in `navigator-step-<n>.txt` identifies the step within each research round.

| File | When to use it |
| --- | --- |
| `navigator-step-1.txt` | Compare project status with the goal. |
| `navigator-step-2.txt` | Research public user feedback on comparable products. |
| `navigator-step-3.txt` | Research expert or academic work. |
| `navigator-step-4.txt` | Test as a user and decide whether the evidence suffices. |
| `navigator-blocked.txt` | Check the work handoff for blockers without dispatching again. |
| `navigator-resume.txt` | Resume acceptance of the integrated result. |
