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
orchestrator can delegate a ready task to the default agent, a planner
or an orchestrator, depending on its scope.

The examples use the [sample account names](README.md#agent-users). Exactly
one `default` is required. All other roles are optional. Use a new top-level
conversation comment for each handoff. Start it with the intended agent's
mention and any forge-bot options. Mention only that agent.
Agents have separate conversations, so link the plan, task or PR the next
agent needs.

## Issue and PR workflow

Agents follow the same workflow on every forge. The forge determines
the CLI and API used to carry out each step.

Use an issue as the durable task record. Keep the original request intact.
Post plans, checks, results and blockers in ordinary prose without mentions.
When replying to a follow-up from the first configured human, mention
that person in the reply. The agent posts each result directly, even when
`reply.result` is enabled. The queue records the run separately.

1. Keep the coordination issue assigned to the caller. Use one issue per
   distinct task. Record native dependencies before dispatch. Orchestrators
   and Navigator may add only issues created for the current call. Preserve
   existing dependencies and use ordinary links to reference other issues.
   Make each child depend on its direct prerequisites and the parent
   depend on the final outcomes only. For example, if #12 needs #11 and
   #13 is independent, parent #10 depends on #12 and #13. Only #12 needs
   a link to #11. Cite a related earlier issue #9 in the plan with an
   ordinary link.
2. Assign each ready issue to one agent. Check the conversation for an
   existing dispatch. Post a short top-level comment there mentioning
   only the recipient and linking the task or plan. End the turn after
   dispatching ready work. A single worker can now run the children.
3. The assignee posts evidence and closes verified work without a PR.
   For PRs, use the closing reference below. A blocker,
   denied assignment, failed dependency write or unconfirmed closure
   belongs on the issue. Leave it open. After resolving the problem,
   verify the state and dispatch outstanding work or retry closure.
4. When a dependency closes, the queue releases newly ready work for
   orchestrator parents. Planners still receive dispatch prompts.
   Once all dependencies close, the coordinator verifies the integrated
   result, posts acceptance checks and closes the parent.

### Forgejo queue integration

A signed issue close wakes the queue. It reads the issue, dependents,
assignments and prerequisites again. An authorized request to the sole
coordinator must be visible in the open parent issue or its comments.
For an orchestrator, the queue starts with the direct children of the plan.
It follows native dependencies the orchestrator recorded between its new
tasks before assigning them. Links added after assignment do not extend the
outer plan, even when the same account coordinates a nested plan. A shared
task counts once. External prerequisites still block their dependents but are
not dispatched as children. Existing plans with direct links to all tasks
need no edits.

For orchestrator parents the queue uses that account to assign each newly
ready child to the default agent, confirm the assignment and post one
top-level handoff linking the parent. Normal comment delivery checks the
assignment and prerequisites again. The queue skips existing handoffs
and checks assignment history before resuming an interrupted handoff.
Check the parent for blockers if ownership or delivery is uncertain.

New requests and plans must start with the agent handle. The queue can
resume a human request delivered before this rule if the author is still
authorized and the original delivery receipt matches. For an issue
description, the receipt covers the repository, issue number, author and
exact body. For a comment, the queue checks the Forgejo comment ID.
An edit keeps that ID even when it changes the recipient. If Forgejo
reports an update time, it must match the creation time for the queue
to recover a request with text before the handle. This check applies
to both the conversation and the assignment timeline.

An older worker request with text before the handle prevents a retry
only when the timeline shows the comment after the coordinator made the
current assignment. The queue checks the exact comment ID against the
human or agent delivery receipt according to who posted it. Status notes
and other runs with similar instructions cannot establish delivery.
Navigator can resume an existing delivery when its recorded hash matches
the original request and the author is still authorized.

When an orchestrator delegates an issue to a planner or an orchestrator,
the queue checks that issue’s timeline against its current dependencies.
For a pre-upgrade request with text before the handle, the queue matches
the coordinator’s comment after assignment to its agent delivery receipt.
Without that receipt, Forgejo can still establish a delegated plan. The
coordinator’s comment must reference the open parent, and the specialist
must have linked a child and directed its assigned worker back to the
plan in a leading command. This recovery preserves existing direct plans.
Links the specialist added after the handoff identify its own children,
including issues reused by older plans that still await dispatch. Other
dependencies are prerequisites. They must close and pass merge checks
before the nested plan can proceed. Closing the last prerequisite wakes
the plan even when polling is disabled. Only children can receive
assignments or count toward acceptance.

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
Even after a successful agent run, an open issue blocks its dependents
and final acceptance. Independent tasks can proceed. Conversation choices
still follow the agent user and its linked issue and PR.

The [Lean model](lean/README.md) checks when work finishes, even with a
single worker. It shows why a reviewed issue can stay open after the last
agent exits and which assumptions guarantee eventual closure.

### Idle reminders

The dispatcher checks retained Forgejo requests that reached an agent.
It waits for all users on the issue and linked PR to finish, including
queued requests, then allows a full idle interval. It verifies the original
request, current permissions, assignment and open state on the forge.
Cancelled work, requests for human help and coordinators waiting on children
stay quiet. Each dispatched child is checked independently. When dependencies
clear, normal dispatch, acceptance and Navigator verification take priority.

A separate permitted agent posts a top-level comment on the original issue
or PR addressing the last agent user. Navigator gets `--follow-up`. The
normal webhook or poller delivers the comment once with the conversation's
saved choices. A confirmed reminder stays available until delivery, even if
the final warning comes first. Later reminders wait for that delivery. Before
sending the prompt, the worker rechecks the original caller and the live issue
or PR. A failed forge read keeps the same job queued for retry. A newer
request invalidates an outstanding reminder, even during checkout.

Reviewers send findings to the original implementer. Automatic follow-ups
do not ask agents to mention a human. Requests for human help in the
conversation or the original review thread pause reminders and warnings.
Reviewers stay quiet after approving the current head while other approvals
are pending. Automatic comments cannot authorize a new coordination plan.

Under `[session]`, `idle_timeout_secs` defaults to 60 and `idle_mention_limit`
defaults to 3. A fresh authorized request starts a new count. Automatic
follow-ups and status replies preserve it. After the limit and one more
quiet interval, reminders stop even if the pet is unavailable. Configure
`[pet] url` and the optional token for [one warning](README.md#desktop-pet-alerts)
linking back to the open item.

### Sequential jobs

To run a chain without a coordinator, post `@forge-bot do it` on #1,
`@forge-bot --after=1 --ascension=+1 do it` on #2 and
`@forge-navigator --after=2 --effort=xhigh do it` on #3. Use one leading
`--after=N` per request on a Forgejo issue in the same repository. Direct
human requests can be unassigned. Agent handoffs still need their assignment.
The addressed account needs read access to both issues and the requesting
issue’s prerequisites. `--after` needs no permission to write dependencies.

Forge-bot stores the wait only on the original queued request. It neither
adds a Forgejo dependency nor requires a link to the named issue. Existing
dependencies still apply, and a scheduled follow-up does not hold up an
independent plan. The agent receives only the task text. A later request
without the flag follows ordinary routing.

Closing #1 releases #2 once the usual closure and reviewed merge checks
pass for #1 and any existing prerequisites of #2. Closing #2 then releases
Navigator. Agent success alone cannot release either job. Waiting consumes
no worker or checkout and starts no Navigator step.

Forge-bot checks a new wait for cycles using only queued waits, including
jobs it can replay after a restart. Before adding a native dependency it
checks only native dependencies. A path that needs both kinds of links to
form a loop passes both checks.

Self-references, wait cycles, invalid numbers and unverifiable issues prevent
admission. Correct the problem and post a fresh request after a rejection.
Closure events, poll passes and startup recovery recheck accepted jobs,
including those on unassigned issues. Before launch the bot checks the
original author, account, open destination, request text and prerequisites
again. A reopened prerequisite or failed check keeps the job queued. Restore
the required state and allow another close event, poll or restart with
recovery enabled to retry it.

### Upgrading in-flight work

Drain active jobs on the old instance before upgrading. Back up the session
directory. Finish pending returns there or record outstanding work on the
issues, including assignments, native dependencies, plan links and any
reviewed PR links. Keep existing `Implementation issue: #N` and
`Implementation PR: #P` pairs for work already dispatched under the old
protocol. The queue still verifies those links and the approved merge
before closing the issue as the reviewer. A merge before a reopen cannot
close the issue again. Once the forge confirms a later closure, the old
delivery no longer blocks dependent work. Check for an existing dispatch
before posting another.

Finish pending Navigator rounds and handoffs on the old instance before
switching from round synthesis to per-step handoffs.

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
2. Request review **immediately** after submitting a locally tested PR or
   pushing a new head, including fixes after review. Do not wait for remote CI.
   Post one new top-level PR conversation comment per head, mentioning only
   the selected reviewer. Include the head SHA, changes, local validation
   results and current CI status. Identify pending checks and link the run
   when available. End the turn after dispatch. CI completion alone is not
   a reason to request another review. Forge-bot selects the first eligible
   reviewer in user ID order, excluding the running account. With no reviewer
   configured, it skips this instruction.
3. The reviewer can inspect the diff while CI runs. Check automatic CI build
   and test results for the current head. Run local builds or tests, including
   the full suite, only to diagnose a CI failure on that head. Post actionable
   findings in a top-level PR comment mentioning only the implementing agent
   for fixes. The implementer requests fresh review on the updated head.
   For human submitters, post findings without mentions.
4. Once clean, the reviewer rebases onto the current base, squashes to one
   commit and rechecks the diff and CI results for that exact commit.
   Formally approve only if both pass. Report approval and checks without
   mentions. On every forge, all required checks and approvals must pass for
   the current head before merge.
5. Each signed Forgejo approval triggers a fresh check of the PR, base branch
   and formal reviews. The configured reviewer must approve the current head,
   even when the branch requires zero approvals. Once the branch threshold is
   met, forge-bot uses the reviewer's token to request an immediate
   fast-forward to that SHA. If required checks block the merge, it
   rechecks the target, branch rules and reviews before each retry.
   A replacement head needs fresh approval from the configured reviewer.

When a PR delivers issue #11, put `Closes #11` in the PR description
and keep it on updates, with or without a reviewer. Keep
validation results on the PR. Use ordinary links for parents, partial
work and issues awaiting acceptance.

The forge closes the issue on merge. Leave it open until the PR merges.
The [Forgejo queue](src/session/queue/issues.rs) uses the issue's state
to release dependent work. If the repository does not apply closing
references, the issue stays open until someone verifies the merge and
closes it.

See the [worker](templates/prompt/default/initial-issue.txt) and
[reviewer](templates/prompt/reviewer/initial-pr-agent.txt) prompts.

## Planner · prepare one task for implementation

Use the optional planner when the outcome is clear but the approach or
validation needs work.

```text
@forge-planner Add a quick-start test that passes on a fresh account with no saved credentials.
```

**Every planner request includes an implementation handoff.** The planner
posts a plan and validation steps without mentions and keeps the issue open.
When the issue is ready, the planner assigns it to the default agent and
links the plan in one new top-level comment, then ends the turn. It never
repeats an existing dispatch.

For a plan you want to inspect before implementation, ask the default
agent to plan only and stop.

## Orchestrator · coordinate dependent tasks

Use a parent issue to record the goal and acceptance checks.

```text
@forge-orchestrator Make the quick start reproducible. Verify the example
config first, then update the guide and test it from a clean checkout.
```

For initial work and fixes found during acceptance, forge-bot lists one
login for each of the default, planner and orchestrator roles. It prefers
the first eligible peer by configuration key. On Forgejo, planners and
orchestrators need their own tokens for issue handoffs so the queue can
verify assignments. If a role cannot be filled, forge-bot reports the
missing login in the conversation and run history and stops before
dispatch. For automatic acceptance, repeated polls suppress duplicate
errors for the same plan. Once the login is available, the next poll or
replayed close can resume acceptance. Ordinary follow-ups have no
delegation fields.

With no eligible peer orchestrator, the current orchestrator can coordinate
a separate Forgejo child issue. Keep both issues open and assigned solely
to that account. Make the parent depend on the child and verify the child’s
prerequisites. Start a new top-level comment on the child with the
orchestrator’s handle and link the parent by number or URL. For example,
on a child of #10, post the following comment.

```text
@forge-orchestrator Coordinate the migration and its validation for #10.
```

The child has its own conversation. The first verified handoff in the
current assignment marks the start of its nested plan. Earlier links
remain prerequisites and cannot trigger acceptance on their own. A peer
handoff requires an open parent assigned to the caller that depends on
this child. A request without that parent or from an earlier assignment
leaves a directly authorized plan intact.

A retry can change the effort offset, including
resetting it with `--ascension=+0`. PR handoffs stay on the same PR, so
they still require a different agent.

Give one role the complete outcome, acceptance checks and dependencies.
The assignee decides how to plan, implement, validate and hand off the work.
For example, delegate the quick-start test above to the planner once.
Do not create separate planning and implementation issues for that change.

Choose the default agent for simple, direct work or when no specialist fits.
Choose a planner for medium tasks that need a plan and validation steps.
The planner is responsible for completing the whole task, including
the implementation handoff.
Choose an orchestrator for large, long-running tasks that need subagents.

| Where | What happens |
| --- | --- |
| Parent | The orchestrator maintains the plan, acceptance checks and checklist. It creates one child issue per distinct outcome and links only the final outcomes directly to the parent. |
| Ready child | The orchestrator assigns and dispatches the initially ready children. The queue dispatches later children to the default agent as prerequisites and required merges are verified. |
| Child's PR | The worker records validation on the PR and requests review on each new head when configured. |
| Child result | The assignee posts checks and links. Verified closure unblocks the next task. |

For a follow-up, mention the orchestrator again on the same thread.
It receives the shared follow-up prompt. Dependency changes resume
it once for integrated acceptance when every child has closed and required
merges are verified. It updates the parent checklist against the original
checks and delegates any gaps as new children. During acceptance, it may
add only children it creates in that call as new dependencies. Completing
a new child or reclosing a reopened child allows another integrated check.
The parent stays open until acceptance passes.

## Navigator · decide what to improve

When the priority itself is uncertain, start on a Forgejo issue or PR that
records the goal.

```text
@forge-navigator --max_round=1 Find where first-time users get stuck during setup.
```

After Navigator has verified a delivery or discussed the goal on its issue
or PR, a comment like `@forge-navigator What's blocked?` continues the
conversation. Navigator receives the shared follow-up prompt without
starting a research issue or advancing the sequence. Verification and
discussion share the goal's backend conversation, so a question can
resume the verifier's thread even after forge-bot restarts.

A discussion can start on a PR before it links to the goal. If the link
appears during a run, a reply on that PR still follows the active prompt.
When rebuilding a plan without a recorded handoff, forge-bot counts a
plain Navigator comment as a research request only if Navigator posted
the first step report for that comment on the goal. A discussion
alone cannot authorize dependency acceptance.

Research steps run on separate issues. If the goal thread has no saved
Navigator prompt yet, a plain mention starts independent research. Use
`@forge-navigator --follow-up What's blocked?` to request discussion
regardless of thread history. Use `--follow-up` once in the option prefix.
Scheduling options (`--after`, `--min_round` or `--max_round`) start a new
sequence and cannot be combined with `--follow-up`.

Forge-bot [schedules each round](src/session/queue/navigator.rs) as three
sequential steps. Each starts in a fresh checkout and conversation with
its own issue and the original goal. Research prompts and issue bodies omit
earlier findings, recommendations, handoffs and verification evidence.

1. Compare project status, open issues, PRs and checks with the goal.
   For competitive product analysis, compare how this project and competing
   products support the same goal through their features and workflows.
   Cite primary sources, explain strengths, gaps and trade-offs, and flag
   missing evidence.
2. Research relevant agent skills, expert or academic work and cite original
   sources.
3. Search for public user comments about the product and comparable products.
   Cite the originals, summarize the feedback and split it into scenarios by
   user goal or problem. Give each scenario and its summary to a separate
   fresh subagent to act as that user. Each tries a safe, reproducible task
   through the product's normal interface. If the backend cannot delegate,
   Navigator acts as each user. If no relevant comments turn up, record the
   gap and use the parent goal to define a scenario.

The third report records the revision, environment and whether runs used
independent subagents or the fallback. Use distinct routes when relevant.
For each scenario, compare expected and observed behavior, attempts and
obstacles. Include reproducible inputs or durable links to evidence.
Separate public comments on the product, feedback on comparable products
and simulated observations with their limitations. Navigator assigns further
testing to agents unless the requester explicitly requires human feedback.

Each step returns findings, evidence, limitations, a prioritized next
action, `goal_status` and `scope`. Assess the parent and request together:
“do it” refers to the work described on the parent. Lead with the outcome.
Record assumptions in `limitations` when the goal is underspecified and keep
optional observations in `findings`. Include only required work and acceptance
checks in an actionable `next_action`. Blank fields, unknown recipients and
malformed output halt the sequence.

Forge-bot publishes each report on its own issue, closes that issue and
links a summary on the goal. Each preview of findings or next actions uses
up to 500 characters and ends at a sentence boundary when possible.
Full reports and verification evidence can include handles and long text.

* Use `goal_status: research_only` for an explicit research-only request or
  `satisfied` when the project already meets the goal. Set `scope` to `none`
  and explain why in `next_action`. Navigator advances to the next step or
  evaluates the round bounds after step three.
* Use `goal_status: unmet` as soon as the parent goal requires changes.
  Set `scope` to the implementing agent. Navigator creates a work issue
  linking the goal and report, with the full prioritized list. The original
  issue or PR shows the summary and a link to the waiting work issue.
  Research pauses until Navigator verifies the delivery.

Navigator dispatches each assignment in a top-level comment on the work issue.
It mentions one agent, choosing the first account in user ID order for
the first available role in the appropriate row.

| Remaining work | Role preference |
| --- | --- |
| Long or multi-task effort | Orchestrator → planner → default |
| One change needing design or validation planning | Planner → default |
| Straightforward change | Default |
| Goal satisfied or research only | No handoff |

Forge-bot resolves these choices before sending each research prompt.
Navigator returns a listed login without an at sign in `scope`, or `none`
to skip the handoff. An account named `none` appears as `user:none` to keep
that choice distinct. Only step three also returns `decision`, either
`enough` or `continue`. This controls further research, not goal completion.
Any work for step three still runs first. A missing goal status or a conflict
between status and scope halts the sequence and leaves the goal open, even
with `enough` or at the round limit.

For example, step one can reproduce a broken setup link and select the
default agent to fix and verify it. Step two starts after acceptance and
researches expert guidance against the updated project. It receives the
original setup goal in a fresh prompt.

The recipient uses its own agent and model settings and inherits the signed
effort offset. Navigator cites existing issues with ordinary links and
leaves dependency changes to forge-bot. Before dispatch, forge-bot adds
only the work issue created for that step to the goal's dependencies.
On recovery it checks the work issue's author and the original sequence,
round and step marker before linking it. Use an issue as the goal for
automatic acceptance and reassessment. A PR can receive research and a
work link.

### Reassessing a delivery

When the delegated work closes, forge-bot checks the goal assignment,
original request, dependencies and Navigator's handoff. Navigator verifies
the integrated result against the current step's work and cites the
evidence on the goal. A closed dependency or an unrelated commit alone
cannot advance the sequence.

* **Verified changes.** Navigator continues with the next step in the same
  round. On an uncapped run, once the minimum is met, step three can finish
  with `goal_status=satisfied`, `scope=none` and `decision=enough` even if
  step one or two delivered changes. The assessment covers the work verified
  before it began. Changes delivered by a step-three handoff or found on
  later verification require a fresh round.
* **Satisfied without changes.** Navigator continues with the next step.
  After step three it can close the goal if all deliveries are accepted,
  no changes still need assessment and no further round is due.
* **Blocked or uncertain.** The goal stays open and no further step starts.
  Check the work issue, merge evidence and verification report.

Forge-bot identifies a delivery by the work issue and its Forgejo closure
time. Duplicate events and restarts reuse that delivery. Reopening and
closing the work again with a later closure time triggers fresh verification,
even after a blocker. Each handoff links back to its preceding work issue.
Rechecking earlier work can release an existing assignment. Only the last
handoff in that chain can start the next step, and every preceding delivery
must have passed verification for its current closure. Navigator defers the
final verdict until every predecessor passes, so a blocker cannot hide a
change that requires another round.

A published final decision records which closures it relied on. While
the goal stays open, reopening and closing earlier work invalidates that
decision. Navigator verifies the new closure and reuses the last delivery’s
evidence and completed report to decide whether to close, reassess or
report a round limit. Other requests on the goal cannot close it while
that decision is pending.

After publishing a report, Navigator checks the goal and dependencies
again before starting another step or creating work. If a dependency
reopens during research, the goal records the pending action. After
verification, Navigator resumes from the completed report. It checks each
handoff in the chain for changes verified since the final assessment.
Any such change requires a fresh round, even if the work then reopens and
closes without further changes. Otherwise the assessment can be reused.
Before closing the goal, Navigator rechecks the assignment, closed reports
and verified dependencies.

The queue also checks dependencies before assignment and dispatch,
including when recovering an interrupted handoff. If earlier work
reopens between creation and assignment, Navigator records the completed
report and the unassigned work issue on the goal. If the dependency link
already exists, Navigator checks the original issue marker and the pause
on the goal before letting the predecessors proceed. It then assigns and
dispatches the same work issue after verification.

If earlier work reopens after assignment, Navigator records the pause
on the goal. It can then verify the earlier work while
the assigned issue remains open and dispatch that same issue once
verification passes. If publishing the work link was interrupted, Navigator
checks the dependency, assignee and issue markers, restores a missing link
and resumes the existing assignment.

When a discussion or verification starts without a saved conversation,
forge-bot restores the agent and model from authorized Navigator requests
on the goal issue in order. A newer explicit choice replaces the earlier
one. Naming the active adapter keeps its explicit model. Switching
adapters clears the previous model. An existing conversation keeps its
saved selection. Examples in prose and
commands selecting an unknown adapter cannot replace a valid choice. A
legacy request with a non-leading handle requires a delivery receipt or a
matching Navigator handoff. A queued discussion cannot run or steer another
role if the Navigator account changes roles before recovery.

When several Navigator requests share a goal, each handoff keeps its own
request and verification. The goal stays open until all deliveries and their
required reassessments are complete. After posting the verdict, forge-bot
checks ownership and the closed dependencies again before starting a step
or closing the goal. If a sibling reopens during publication, progress
waits. Once the dependencies are ready again, Navigator uses the original
request and the evidence on the goal to start the pending step exactly once.
The verified work itself must still have the same closure time.

Place round options before the request. Without a maximum, step three can
stop with `enough` once `--min_round` is met (default one), or choose
`continue`. Setting `--max_round=2` schedules exactly two rounds (six
research runs plus any delivery checks), even after an early `enough`.
With an explicit maximum, changes in the last round still require another
round. Navigator reports that the limit prevents reassessment and leaves the
goal open. Cancellation, failure, an invalid report or uncertain issue creation
can halt the sequence.

Give the Navigator account permission to list, read and create issues, close
research and original goal issues, and read and post comments on issues and
PRs. Each research issue closes after its report is confirmed, before the
next step or handoff. At the end of a research-only sequence, Navigator
verifies the published reports and closed research issues, posts the final
summary and closes the goal issue.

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
table above, link the relevant report and list the remaining tasks in priority
order. For two fixes, a request to the orchestrator might look like this.
Replace `REPORT_URL` with the link to the original report.

```text
@forge-orchestrator Use the findings in [the final report](REPORT_URL).
First fix the broken setup link, then correct the installation instructions.
Verify both fixes by following the setup guide from a fresh checkout.
```
