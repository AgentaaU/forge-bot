# When does a Forgejo workflow finish?

[Workflow.lean](Workflow.lean) models one request in the
[issue workflow](../WORKFLOW.md#forgejo-issue-workflow). Run the proof
from the repository root with Lean 4.36.0 (or Elan with the pinned
[toolchain](lean-toolchain)). It uses only the Lean standard library.

```sh
cd lean
lean -DwarningAsError=true Workflow.lean
```

## Results

| Question | What Lean checks |
| --- | --- |
| Can an agent wait forever? | In a fair run every open issue advances (`noAgentBlockedForever`), every queued job starts (`queuedStarts`) and each running turn releases its slot (`runningExits`). |
| Are issues still open after all agents exit? | In a fair run, once no agent will ever run again, every child is closed (`childrenClosedAfterExit`). A separate coordination issue is also closed (`noPendingAfterCoordinatorExit`). A reviewed root can still await merge or closure (`afterLastExit`, `noPendingAfterExit`). |
| Does the initial call finish? | In a fair run the root eventually stays closed (`initialCallFinishes`). Even without fairness the root cannot close before all children (`rootClosedIff`), and a state with no possible transition has no open issues (`noPendingAtRest`). |

All workers can be idle while a review job waits in the queue. Even
**permanent** worker exit can precede closure. In the checked one-worker
example `Example.exitBeforeClosure`, the reviewer exits at tick 5, the
approved head merges at tick 6 and the queue confirms closure at tick 7.
No agent runs after approval.

## What the proof assumes

- Planning produces a fixed finite acyclic graph. The root is the initial
  issue and depends on every other issue in this request. A single task can
  be its own root. New work, changed dependencies and reopens need a new
  analysis from a stable plan.
- At least one worker is available. Only a running job occupies a slot.
  A handoff releases the slot even when the next turn belongs to a reviewer
  or an implementer addressing findings.
- Each reviewed task has some finite bound on further rounds of findings.
  The proof uses this bound to exclude endless rework. Forge-bot imposes
  no such retry limit. At zero remaining rounds, progress requires approval.
- A run can spend arbitrarily many ticks in the same state. `Fair` says
  that whenever a step is possible, some step eventually happens. It does
  not pick a particular issue. This assumption covers agent service and
  external actions such as a successful merge and an authorized close.
  A permanently denied write, lost handoff or stuck check can violate it.
  `fairRunExists` constructs a fair schedule for every plan.

## How the model matches the queue

`Eligible` and `Move.dispatch` combine assignment, delivery and wakeup into
one transition after verified prerequisites. A waiting parent takes this
transition for integrated acceptance. See `parent_update`, `assignment_ready`
and `prerequisites_met` in [issues.rs](../src/session/queue/issues.rs).
`Move.start` checks the [worker cap](../src/session/queue.rs) through
`Eligible`. Independent issues can advance in any order.

`Task.verify` ends with successful direct verification and issue closure.
`Task.implement` requires a fresh review after each revision. The approved,
merged and closed phases summarize the exact-head and link checks in
[reviewed_merge](../src/forge_api/workflow.rs) and
[check_merge](../src/session/queue/issues.rs). A stale review, failed write
or premature close cannot advance those phases. The proof concerns this
protocol model. It assumes the Rust code, agents and Forgejo implement the
transitions correctly. The [webhook tests](../tests/webhook_flow.rs)
exercise the implementation separately.

## Why progress follows

If nothing can move, no job is running, so at least one slot is free and
no job can be queued. Induction over the dependency graph then rules out
an issue stuck waiting for prerequisites. For termination, `remaining`
sums a bound on the steps left for each issue. Direct work starts at three
steps, reviewed work at seven plus four for each possible round of fixes.
Every transition strictly decreases that sum (`Step.decreases`). Fairness
rules out an infinite delay with work still enabled. Together these facts
force every issue to close (`eventuallyClosed`).
