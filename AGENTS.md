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

## Recursive agent replies

Every agent call returns to its immediate agent caller exactly once. A turn
that delegates work releases the worker and leaves the call pending. Resume
the caller on its original conversation with the result or blocker. Each
caller finishes its own work before returning upstream, including planners
and orchestrators. Report a later resolution after a blocker.

Keep each caller open until every direct child has finished, the caller
has received and processed every reply, and all required merges are
confirmed. This applies to `complete`, `approved` and `findings`, including
explicit returns. A caller may report a blocker while it stays open.

Review findings resume the worker for fixes and a new review of the updated
head. Approval resumes the worker without calling the reviewer again. When
merge is required, confirm the reviewed head actually merged before reporting
completion. At a human root, the queue must confirm one mention-free final
reply on the original thread before archiving the call. Put the result in
the JSON summary and leave that final post to the queue.
