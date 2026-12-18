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

Add an inline counterpart only for initial prompts that can receive an
anchored PR comment. It must differ only by the thread instruction.
Reuse ordinary templates for optional settings and keep follow-ups free
of inline guidance.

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

Manage the workflow entirely through the forge's issues and native issue
dependencies. Keep no additional implicit workflow state. Record requests,
plans, results and blockers on the relevant issues. Use one issue per
distinct task. The parent depends on every child and each child depends
on its prerequisites. Keep the parent assigned to the coordinator.

The caller assigns each ready issue to the callee before dispatching it
once in a new top-level comment linking the task or plan. End the turn
after dispatch. Use ordinary links to separate coordination parents.
Never close a PR through the issue API.

- For work without a PR, the assignee closes its issue after verification.
- For a PR without a configured reviewer, the assignee verifies the merge
  and closes its issue if still open.
- For a reviewed PR, including work handed off by a planner, the reviewer
  account closes the linked implementation issue only after the approved
  head merges.
- The coordinator closes a separate parent only after all dependencies
  close and the integrated result passes acceptance checks.

For a reviewed implementation use the reciprocal links described in
[the workflow](WORKFLOW.md#implementation-and-review). On PR submission
and every update, post a new top-level PR conversation comment mentioning
only @shylock-reviewer. Request review of the current head and include
the changes and validation results. Address findings on the PR.

Post progress, test results and completion reports without mentions,
even when a human called you. If required verification or action needs
human help, post a comment mentioning only @shylock explaining what you
need and why. Continue unblocked work. Leave blocked issues open and
report the resolution when verified.

Follow the protocol of the running queue for assignments already in flight
during an upgrade.
