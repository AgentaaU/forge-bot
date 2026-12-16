# Agent workflow

Start with the smallest scope that fits the request. For a clear fix, mention
the default agent directly. For a larger goal, choose a role based on the
decision you need help with.

```text
                              navigator
                       What should we improve?
                   ┌──────────────┴──────────────┐
             Several tasks                   One task
                   │                             │
             orchestrator                        │
          What can start now?                    │
         ┌─────────┴─────────┐           planner (optional)
      Child A             Child B      How do we build and test it?
         │                   │                   │
 default ⇄ reviewer  default ⇄ reviewer  default ⇄ reviewer
```

The tree shows how a goal breaks down. **You choose where to start.**
Navigator automatically hands off actionable recommendations. The
orchestrator dispatches ready tasks directly to the
default agent, even when a planner is configured.

The examples use the [sample account names](README.md#agent-users). Exactly
one `default` is required. All other roles are optional. Use a new top-level
conversation comment for each handoff and mention only the intended agent.
Agents have separate conversations, so link the plan, task or PR the next
agent needs.

## Returning to the caller

On Forgejo, each configured agent returns to the agent that called it.
For example, a worker returns to its planner, then the planner returns to
Navigator. Each caller reconciles its own work before returning upstream.
At the original human request, put the final result in the JSON summary.
The queue posts it without mentions on the original thread. Do not send a
separate completion comment.

Each tracked prompt supplies a `<!-- forge-bot:parent:UUID -->` line, as in
the [delegated worker prompt](templates/prompt/default/delegated/initial-direct.txt).
End every assignment, including each PR review request, with that exact
line once. Omit it from reports.
Each accepted dispatch has a separate call ID. The saved parent identifies
the caller conversation even when several children finish out of order.
An untagged agent assignment returns to the author on the dispatch thread
and has no inferred upstream caller.

Dispatch all ready work and end the turn to release the worker. The queue
resumes you on each result. Report blockers and their later resolutions
through the queue without a separate callback. Return only JSON, for example
`{"status":"waiting","summary":"Requested review of PR #42"}`.
Use `waiting` only while a child you dispatched is working. Use `findings`
for changes requested, `approved` for a verified review, `blocked` or `failed`
for problems and `complete` for verified completion. Approval includes the PR
number in `pr` and full reviewed commit SHA in `head`. A delegated PR
review that returns `complete` stays open as a blocker. The reviewer can
resolve it by returning findings or approval on the original call.
The queue records the approved PR and head on the implementing call even
if the worker tries to finish early. The resumed worker returns `wait_merge`
with those same fields, without requesting another review. Findings require
fixes and a fresh review of the updated head. A different merged head blocks
completion. Approval,
auto-merge enablement and closing without merge leave the requirement
outstanding. Forge-bot checks the PR immediately, on PR events, on poll
passes and after restart.

The queue saves the result and caller wake-up together under the session
directory. Each caller must process every reply from its direct children
and confirm required merges before it can finish. This includes reviews
and explicit returns. Waiting calls occupy no worker.

If an agent reports `waiting` without a registered child, queued reply,
pending wake-up or required merge, the queue allows 30 seconds for delayed
delivery plus one poll interval when polling is enabled. Restarting preserves
the deadline. If the wait still has no dependency at expiry, the queue sends
one blocker to the immediate caller and keeps the call open for resolution.
A reviewer should return the review outcome or a concrete blocker.

At a human root, `blocked` and `failed` publish a mention-free notice on
the original thread and keep the call open. Include what needs to change
in the JSON summary. Each turn can report a different action, even when
consecutive turns return the same status. Replaying a turn does not send
another notice. The queue confirms each notice and the later final
reply separately, even with `reply.result` off. If a POST response is lost,
the queue checks the posting account and the marker for that specific
reply before retrying, including after restart. The queue saves confirmation
of the reply and finishes pending issue closure before archiving the call.

### Issue ownership

Each account needs permission to read and close its assigned Forgejo issues.
The queue closes issues on `complete` after acceptance. This includes direct
requests to a lone default agent, work without review or a PR, and explicit
returns.
The queue reserves the issue for the first accepted request before sending
its acknowledgement. Another account can answer a status request first
without gaining permission to close the issue.
A separate child belongs to the worker. On a shared planner and worker issue
the planner verifies delivery against the plan before accepting it. The
orchestrator owns its parent through integrated acceptance. Follow-ups and
subtasks that return to the same issue through another issue or PR can
report their own results. Only the original owner can close the issue through
the queue. A PR delivering the worker’s own issue or the owning planner’s
implementation issue can close it on merge. The queue recognizes an already
closed issue and still verifies completion.

To retry a failed or blocked standalone request, mention the same agent
again on the issue. The new request takes ownership once the previous
attempt has no caller, children, outstanding replies, reviews, merges or
pending writes. For Navigator, a fresh goal can replace a halted research
sequence. Use `resume` for a pending handoff. The queue remembers the
failed delivery across restarts so replaying its comment cannot retry it.

The queue checks the original repository, issue number, type and state using
the owning account. A PR is never an issue target. Automatic closure counts
once verified. If a close fails or its response is lost, the queue waits for
confirmation before returning success to the caller.
Restore issue permissions and enable session recovery to resume unfinished
steps after restart. Confirmed replies, dispatches and reviews stay recorded.

Missing or invalid output, failure and cancellation surface a blocker
even with `reply.result` off. At a human root, invalid output marks the run
unsuccessful and posts a mention-free blocker on the original thread.

For manual recovery of a previously reported blocker, the callee can
post a top-level comment on the original dispatch thread
using `@caller return <call-id> {"status":"complete","summary":"Checks passed"}`.
Use the caller's login and the original call ID. The queue checks the
author, recipient, repository and thread and ignores duplicate completions.

### Calls without queue tracking

When the prompt has no call ID, agents report directly on the forge.
Reviewers who find no PR post their assessment on the original issue.
Planners and orchestrators end the turn after dispatching ready work.
When resumed, they post blockers and verified results without mentions.
Planners use the original issue or PR and orchestrators use the parent
thread. Navigator research uses its own reporting protocol.

## Adjust reasoning effort across a workflow

Put a signed offset immediately after the mention or among the other leading
options. For example, `@forge-planner --ascension=+1 plan the migration`
raises a medium planning run to high. A worker with a low baseline runs at
medium, including on retries. Each role uses its own explicit or remembered
effort first, then admin settings, recovered effort or a known adapter default.

The setting follows the issue and linked PRs. Orchestrator and Navigator keep
their own effort and pass the offset to child issues. For a manual dispatch
or a handoff to an unlinked PR, include the option in the new comment, as in
`@forge-bot --ascension=+1 implement the first step`. Later changes apply to
that conversation. Use `@forge-bot --ascension=-1 retry` to replace the shift
or `@forge-bot --ascension=+0 retry` to restore normal effort.

## Default and reviewer · implement and check one change

On an issue or PR, give the default agent a change and a way to verify it.

```text
@forge-bot Fix the broken quick-start link and check every link in that section.
```

1. The default agent inspects the repository, makes the change, runs checks
   and opens or updates a PR as needed. If the PR delivers issue 42, include
   `Closes #42` as plain text in the PR description and keep it on updates.
   This includes implementation delegated by the planner who owns issue 42.
   For an unrelated nested task on the same issue, use `Addresses #42` to
   link the conversation without closing it. Use non-closing links for
   parents and partial work too. Across repositories,
   qualify the issue number with the source repository, as in
   `Closes owner/repo#42`.
2. On submission and **every PR update**, the default agent requests review
   of the current head in a new top-level PR comment. It includes the changes
   and validation results and mentions only the selected reviewer. Forge-bot
   picks the first eligible reviewer in user ID order, excluding the running
   account. With no reviewer configured, it skips this instruction.
3. The reviewer checks the diff and runs relevant tests. If changes are
   needed, it posts actionable findings without mentions. The queue resumes
   the worker for fixes and another review of the updated head. For an automatic
   event, feedback goes to the PR author. Configured humans receive routine
   feedback without mentions.
4. Once findings are resolved and checks pass, the reviewer rebases onto the
   current base, squashes to one commit and verifies the final diff and
   checks again. Only then does it enable fast-forward-only auto-merge and
   approve the final head. Approval and completion carry no mentions.
   The worker resumes to finish its assignment without another review request.

See the [review request](templates/prompt/default/root/initial-direct.txt) and
[reviewer duties](templates/prompt/reviewer/delegated/initial-pr.txt). The reviewer
needs permission to update the branch, enable auto-merge and approve the PR.

## Planner · prepare one task for implementation

Use the optional planner when the outcome is clear but the approach or
validation needs work.

```text
@forge-planner Plan a quick-start test for a fresh account with no saved credentials.
```

On the same issue or PR, the planner posts an implementation plan with
validation steps and no mentions. It then posts a second comment linking
the plan and asking only the default agent to implement and test it. The
planner releases the worker. The default agent follows the usual PR review
process and returns to the planner. The planner checks delivery against
the plan, validation evidence and required merges before returning the
result or blocker, even if the forge already closed the issue on merge.

**A planner request includes the handoff.** For a plan you want to inspect
before implementation, ask the default agent to plan only and stop.

## Orchestrator · coordinate dependent tasks

Use a parent issue or PR to record the goal and acceptance checks.

```text
@forge-orchestrator Make the quick start reproducible. Verify the example
config first, then update the guide and test it from a clean checkout.
```

| Where | What happens |
| --- | --- |
| Parent | The orchestrator maintains the plan, acceptance checks and checklist. It creates or reuses linked child issues with scope, validation steps, prerequisite numbers and native dependencies where available. |
| Ready child | Once prerequisites and required merges are confirmed, the orchestrator assigns the issue to the default agent. It dispatches once on the child, linking the parent and mentioning only that agent. |
| Child's PR | The worker records validation on the PR and requests review on each new head when configured. |
| Child result | The worker returns status, links, checks and blockers in JSON. On verified completion the queue confirms closure of the worker's issue before returning success. |

The queue resumes the orchestrator on the original parent to update the
checklist. The orchestrator resolves blockers and checks only
the status needed for coordination. It skips individual reviews, diffs,
logs and child check reruns. For example, if the guide needs a config fix
on the default branch, passing checks on an open PR leave the guide task
waiting. After confirming the merge, the orchestrator dispatches the
guide update once.

After all required work and merges are complete, the orchestrator verifies
the combined result against the original acceptance checks on the parent.
If a check fails, it creates or reuses a focused follow-up issue, delegates
the fix and checks the combined result again when ready. When all checks
pass, it returns a summary with links and validation results. The queue
confirms the final summary without mentions on the original human request
and closes the parent issue.

After dispatching every ready child, record what remains and what would
unblock it on the parent checklist. End the turn as soon as only external
work remains so the next child can use the same worker. No polling or timed
retry is needed. The worker returns after any required merge. The queue
resumes coordination for each child result. After integrated acceptance or
a blocker, return to the caller even without explicit reporting instructions.

## Navigator · decide what to improve

When the priority itself is uncertain, start on a Forgejo issue or PR that
records the goal.

```text
@forge-navigator --max_round=1 Find where first-time users get stuck during setup.
```

Forge-bot [schedules each round](src/session/queue/navigator.rs) as four
successive runs. Each step has its own linked issue, history and report.
All four steps use the same checkout and resume the same backend conversation
when supported. The next round starts fresh with the goal and up to four
recent decision summaries.

1. Compare project status, open issues, PRs and checks with the goal.
2. Research public user feedback on comparable products and cite sources.
3. Research relevant expert or academic work and cite sources.
4. Ask a fresh agent to act as a user and try a safe, reproducible task
   through the product's normal interface. If the backend cannot delegate,
   Navigator acts as the user. Compare expected and observed behavior and
   decide whether the evidence is sufficient.

Navigator labels these observations as simulated user feedback and records
what the agent could not assess. It assigns further user testing to agents
unless the original requester explicitly requires human feedback.

Navigator returns findings, evidence, limitations and a next action.
Forge-bot publishes the full report on each child and links a summary on
the parent. For actionable work, Navigator creates one work issue linking the
goal, final reports and full prioritized list. The original issue or PR
shows the research summary and a link to the waiting work issue.
Navigator dispatches the work in a top-level comment on the work issue.
It mentions one agent, choosing the first account in user ID order for
the first available role in the appropriate row.

| Remaining work | Role preference |
| --- | --- |
| Long or multi-task effort | Orchestrator → planner → default |
| One change needing design or validation planning | Planner → default |
| Straightforward change | Default |
| Goal satisfied or research only | No handoff |

For example, Navigator can reproduce a broken setup link and report
`decision: enough` with `scope: default`. It has enough evidence to stop
researching once the round bounds allow it. The default agent still needs
to fix the link and verify the setup instructions.

The recipient uses its own agent and model settings and inherits the signed
Ascension offset. Navigator saves the waiting sequence and releases the worker.
The agent Navigator called returns its completion or blocker report.
A planner verifies implementation before returning to Navigator.
An orchestrator returns after integrated validation or when blocked.

For manual recovery, use a separate top-level comment on that exact work issue.
Mention only the waiting Navigator and copy its `resume` command exactly,
then link the handoff and describe the result. For example, replace the
placeholders below with the sequence ID and comment URL.

```text
@forge-navigator resume <sequence-id> [handoff](URL) Merged and verified.
```

An authorized user can also resume this way after an unreported merge.
The sequence selects one handoff even when several goals share the thread.
Navigator checks the goal, checklist, required merges and validation.
A partial report, blocker or unverifiable result leaves the sequence
waiting. Once Navigator posts a pending update, the assigned reporter can
send fresh evidence in a new comment on the work issue using either
`resume` or the original call ID with `return`. Replaying a comment or
reporting to a finished sequence has no effect.
The assigned role owns the work issue. Navigator requires its successful
return and verified closure of that marked issue in either order. A human
resume can supply evidence but cannot replace the assigned role’s result.
If closure needs a retry, the queue delivers the role’s result after
confirmation, even if a human requested a check during the delay.
Enable Forgejo issue webhooks for prompt wake-up on closure. A signed event
triggers a fresh check against Forgejo. Navigator verifies delivery and each
round’s marked reports and closed research issues, confirms a single final
summary on the original goal and closes that issue. A recovered final
marker still leaves closure to finish.
Waiting survives restart without polling or scheduling another round. A request without the
leading `resume` command starts new research.

Place round options before the request. Without a maximum, step four can
stop with `enough` once `--min_round` is met (default one), or choose
`continue`. Setting `--max_round=2` schedules exactly two rounds (eight
runs), even after an early `enough`. Cancellation, failure, an invalid report
or uncertain issue creation can halt the sequence.

Give the Navigator account permission to list, read and create issues, close
research and original goal issues, and read and post comments on issues and
PRs. Each research issue closes after its report is confirmed. The final
research issue closes before the handoff. With `scope: none`, Navigator
verifies all published reports and closed research issues, posts the final
summary and closes the goal issue without creating work.

When a run fails, returns invalid output or is cancelled, Navigator records
the halt on the parent and the known child. Unfinished issues stay open.
Cleanup checks the repository, issue number, author and
sequence, round and step marker. It skips ambiguous creations, the original
issue or PR and past sequences. If a close fails, follow the parent link to
check the child and permissions. On restart with session recovery enabled,
forge-bot checks the saved child and resumes from the pending close without
repeating research or a confirmed handoff. For a halted child, recovery
checks Navigator’s own comments on the parent and child for each notice’s
marker, even if the original reason was lost. If saving the halt fails,
forge-bot renames the pending file to `.halt` so recovery can only finish
cleanup. If creation was the last saved step, recovery looks up the child by
its marker. Without a unique match, it leaves the issues untouched and
retains the checkpoint for another recovery attempt.

### Acting on a report from before the upgrade

Older handoffs dispatched on the parent still accept callbacks there.
Completed Navigator runs stay archived. Upgrading does not replay them.
To act on an earlier report, check the original issue or PR for existing
work, then post a new top-level comment there. Mention one agent from the
table above, link the final report and list the remaining tasks in priority
order. For two fixes, a request to the orchestrator might look like this.
Replace `REPORT_URL` with the link to the original report.

```text
@forge-orchestrator Use the findings in [the final report](REPORT_URL).
First fix the broken setup link, then correct the installation instructions.
Verify both fixes by following the setup guide from a fresh checkout.
```
