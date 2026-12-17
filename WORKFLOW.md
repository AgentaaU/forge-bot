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

## Forgejo issue workflow

Use an issue as the durable task record. Keep the original request intact.
Post plans, checks, results and blockers in ordinary prose without mentions.
Mention a human only for a required action or verification. Explain what's
needed and why. The agent posts each result directly, even when
`reply.result` is enabled. The queue records the run separately.

1. Keep the coordination issue assigned to the caller. Create or reuse one
   issue per distinct task. Record native dependencies before dispatch.
   For example, if #10 needs both #11 and #12, and #12 needs #11, add #11
   and #12 to the dependencies of #10 and #11 to the dependencies of #12.
2. Assign each ready issue to one agent. Check the conversation for an
   existing dispatch. Post a short top-level comment there mentioning
   only the recipient and linking the task or plan. End the turn after
   dispatching ready work. A single worker can now run the children.
3. The assignee posts evidence and closes the issue after verification.
   Reviewed implementations follow the merge rule below. A blocker,
   denied assignment, failed dependency write or unconfirmed closure
   belongs on the issue. Leave it open. After resolving the problem,
   verify the state and dispatch outstanding work or retry closure.
4. A signed issue close wakes the queue. It reads the issue, dependents,
   assignments and prerequisites again. It resumes the assigned coordinator
   on the parent when more work is ready or all dependencies have closed.
   An authorized request to that coordinator must be visible in the issue
   or its comments. The coordinator verifies the integrated result before
   posting acceptance checks and closing the parent.

Enable Forgejo issue, PR and comment events. Give the participating accounts
[issue write access](README.md#forgejo-issue-dependencies). The default
account must be able to read the graph. Keep dependencies in one repository.
Use ordinary links to parents and other issues awaiting acceptance.
A closed PR without a merge leaves the implementation open.

On restart with session recovery enabled, forge-bot checks open assigned
issues in repositories named by policy, polling configuration and retained
Forgejo sessions. Poll passes repeat the check in their repository scope.
The same scheduler handles dependency updates, webhooks and polled comments.
The queue retains recent delivery receipts across restarts for human
requests and agent handoffs. Before starting a queued dependency update,
it checks the assignment, original authorization and graph again. A new
ready task can trigger dispatch even after a previous acceptance check.
An unverified merge blocks its dependents and final acceptance while
independent tasks can proceed. Conversation choices still follow the
agent user and its linked issue and PR.

The [Lean model](lean/README.md) checks when work finishes, even with a
single worker. It shows why a reviewed issue can stay open after the last
agent exits and which assumptions guarantee eventual closure.

### Upgrading in-flight work

Drain active jobs on the old instance before upgrading. Back up the session
directory. Finish pending returns there or record outstanding work on the
issues, including assignments, native dependencies, plan links and any
reviewed PR links. Check for an existing dispatch before posting another.
Old call files and waiting Navigator callbacks no longer advance work.
Do not replay old return commands. For work missing a visible handoff,
post a fresh assignment on the correct issue. Keep completed research
reports and reuse their links. Ordinary pending jobs and interrupted
Navigator research steps still use the job directory.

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

## Implementation and review

On an issue or PR, give the default agent a change and a way to verify it.

```text
@forge-bot Fix the broken quick-start link and check every link in that section.
```

1. The default agent inspects the repository, makes the change, runs checks
   and opens or updates a PR as needed.
2. On submission and **every PR update**, the default agent requests review
   of the current head in a new top-level PR comment. It includes the changes
   and validation results and mentions only the selected reviewer. Forge-bot
   picks the first eligible reviewer in user ID order, excluding the running
   account. With no reviewer configured, it skips this instruction.
3. For actionable findings, the reviewer posts one new top-level PR
   conversation comment. Start with the login of the agent that requested
   this review as the only mention, even when someone else opened the PR.
   List the fixes and ask the agent to request fresh review on the updated
   head. A formal review, inline reply or final summary alone cannot
   dispatch the fixes. Leave the issue open and stop without approving
   or enabling auto-merge. For automatic events, use the PR submitter
   instead of the event author. Post findings without mentions for human
   or unconfirmed recipients.
4. Once clean, the reviewer rebases onto the current base, squashes to one
   commit, verifies the final diff and checks, enables fast-forward-only
   auto-merge and submits a formal approval on that exact commit. Report
   approval and checks without mentions.

For reviewed work, put `Implementation issue: #11` on its own line in PR #13's
description. The assigned default agent posts `Implementation PR: #13`
on its own line with the checks in a comment on #11. These non-closing
links distinguish implementation from other referenced issues. When
replacing a PR, post the new link in a fresh comment.

[The queue](src/session/queue/issues.rs) uses the configured reviewer's
account to check the PR author, both links, assignment, dependencies and
latest formal decision. Only a current, undismissed approval for the
fast-forwarded head qualifies. It verifies closure through the issue API.
Pending approval, auto-merge alone, a different head and a closed unmerged
PR all leave work open. Reopening invalidates earlier merges, even if
the links and assignment are unchanged. The next reviewed delivery must
merge after the reopen. A denied close gets a visible blocker. Restore
access and retry via a poll or restart. If the issue closed before the
resolution was posted, issue and PR events can repair the comment.
Recovery and polling also search closed issues for outstanding blockers.

Without a configured reviewer, keep a closing reference such as
`Closes #11` in the PR description when it delivers the assigned issue.
The assignee verifies the merge and closes the issue if still open.
Work without a PR ends with the assignee's checks, result and verified
issue closure. Use ordinary links for parents and partial work.

See the [worker](templates/prompt/issue-workflow/initial-worker.txt) and
[reviewer](templates/prompt/reviewer/initial-pr-agent.txt) prompts.

## Planner · prepare one task for implementation

Use the optional planner when the outcome is clear but the approach or
validation needs work.

```text
@forge-planner Plan a quick-start test for a fresh account with no saved credentials.
```

The planner posts the plan and validation steps without mentions. For a
single implementation, it assigns the same issue to the default agent,
links the plan in a separate top-level dispatch and ends the turn. For
separate acceptance, keep the planner on the parent and use child issues.

**A planner request includes the handoff.** For a plan you want to inspect
before implementation, ask the default agent to plan only and stop.

## Orchestrator · coordinate dependent tasks

Use a parent issue to record the goal and acceptance checks.

```text
@forge-orchestrator Make the quick start reproducible. Verify the example
config first, then update the guide and test it from a clean checkout.
```

| Where | What happens |
| --- | --- |
| Parent | The orchestrator maintains the plan, acceptance checks and checklist. It creates or reuses linked child issues with scope, validation steps, prerequisite numbers and native dependencies. |
| Ready child | Once prerequisites and required merges are confirmed, the orchestrator assigns the issue to the default agent. It dispatches once on the child, linking the parent and mentioning only that agent. |
| Child's PR | The worker records validation on the PR and requests review on each new head when configured. |
| Child result | The assignee posts checks and links. Verified closure unblocks the next task. |

After each wave, the orchestrator checks the parent checklist and dispatches
newly ready work once. It verifies the combined result against the original
acceptance checks after all children close. It delegates gaps and repeats
verification before closing the parent.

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
effort offset. Navigator assigns the work issue and records the goal
issue's dependency before dispatch. On work closure it resumes on the
goal for acceptance using the visible reports. It does not need a private
callback. A PR can receive research and a work link, but cannot serve as
an issue for dependency-based acceptance. Use an issue for that purpose.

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
