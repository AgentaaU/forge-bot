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

## Forgejo issue workflow

Keep requests, plans, assignments, dependencies, results and blockers on
Forgejo. Use one issue per distinct task. The parent depends on every
child and each child depends on its prerequisites. Keep the parent assigned
to the coordinator. Assign ready work to its recipient before dispatching
once in a new top-level comment linking the task or plan. End the turn.

Post checks and results directly without mentions. Leave blocked issues
open and report the resolution when verified. Close only the assigned
issue after verification. Keep separate parents open for integrated
acceptance. Never close a PR through the issue API.

For a reviewed implementation use the reciprocal links described in
[the workflow](WORKFLOW.md#implementation-and-review). Request fresh
review of every updated head. Address findings on the PR. The reviewer's
account closes the implementation issue only after the approved head
actually merges. Use ordinary links for coordination parents.

Follow the protocol of the running queue for assignments already in flight
during an upgrade.
