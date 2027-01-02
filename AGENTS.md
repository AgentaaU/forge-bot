# Repository Guidelines

## Agent model selection

By default, every adapter and spawned process uses its own model defaults.
forge-bot must not silently select, override, or inject models.

After the explicit-user refactor, `[users.*].agent_model` may select a model
for that configured agent user only. This permission does not apply to
legacy configurations without user tables.

An explicit model requirement in the user's AT—the `agent…` part of an
`@agent… do something` mention—takes precedence and is remembered for that
agent user's conversation, including PRs linked to its issue. Later calls inherit
the explicit agent/model choice until another explicit choice replaces it.
Use exactly the required model; do not infer preferences from reported models
or capacity fallbacks.

Models reported by agents may be stored and displayed in forge-bot status.

## Agent prompts

Resolve every condition forge-bot can evaluate before sending a prompt.
Keep one complete template per role, reply route and scenario. Select the
matching template so the agent sees only the instructions that apply.
For example, when forge-bot has identified the PR to review, omit the
“If no PR is identified” branch.

Add an inline counterpart for initial prompts that can receive an anchored
PR comment. For the shared human follow-up, use `follow-up-inline-human.txt`
only for an anchored PR comment from the first configured human.
Keep the existing guidance for all other follow-ups, including reviewer routes.
Each inline counterpart must differ only by the thread instruction.
Reuse ordinary templates for optional settings.

Do not assemble prompts from fragments or use conditional directives.
Use simple substitution only for data and short values. Preserve surrounding
text and whitespace and never reinterpret substituted values.

## Agent worktrees

Create each task's Git worktree directly under the home directory of the
agent's configured `host_user`. Never place an agent's worktree in `/tmp`.
Keep persistent work in the prepared worktree and use `$TMPDIR` for scratch
files. Tests may use an isolated temporary directory as a simulated agent home.

Show the prepared worktree path as the working directory in agent prompts.
Fall back to the agent's home directory only when the workspace path is empty.

## Issue and pull request workflow

Use the same issue and pull request workflow on every forge. Select prompt
templates by role, route and scenario. Keep forge-specific differences
in the CLI and API adapters.

Manage the workflow entirely through the forge's issues and native issue
dependencies. Keep no additional implicit workflow state. Record requests,
plans, results and blockers on the relevant issues. Use one issue per
distinct task. Each child depends on its direct prerequisites. The parent
depends directly only on final outcomes, reaching all other children through
those outcomes. Orchestrators and Navigator may add only issues
created for the current call as dependencies. Preserve existing dependencies
and use ordinary links for other issues. Keep the parent assigned to the
coordinator.

The caller assigns each ready issue to the callee before dispatching it
once in a new top-level comment linking the task or plan. End the turn
after dispatch. Use ordinary links to separate coordination parents.
Never close a PR through the issue API.

- For work without a PR, the assignee closes its issue after verification.
- For a PR delivering the assigned issue, put `Closes #N` in the PR
  description and preserve it on updates. Leave closure to the forge
  on merge. Use ordinary links for partial work and coordination parents.
- The coordinator closes a separate parent only after all dependencies
  close and the integrated result passes acceptance checks.

For reviewed work, request review immediately after submitting a locally
tested PR or pushing a new head, including review fixes. Do not wait for CI.
Post one new top-level PR conversation comment per head mentioning only
@shylock-reviewer. Include the head SHA, changes, local validation results
and current CI status. Identify pending checks and link the run when available.
End the turn after dispatch. CI completion alone does not warrant another
request. Address findings on the PR. Keep all required checks and approvals
for the current head as merge gates.

Post progress, test results and completion reports without mentions,
even when a human called you. If required verification or action needs
human help, post a comment mentioning only @shylock explaining what you
need and why. Continue unblocked work. Leave blocked issues open and
report the resolution when verified.

Follow the protocol of the running queue for assignments already in flight
during an upgrade.
