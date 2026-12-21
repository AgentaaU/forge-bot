# forge-bot: put coding agents where your team already works

A failing test has an issue. A proposed fix has a pull request. The discussion,
logs, and review comments are already there. Why move the task into another chat
window just to ask a coding agent for help?

[forge-bot](https://github.com/AgentaaU/forge-bot) lets you start that work
from the conversation itself. Mention the configured bot account in an issue or
pull-request comment, describe the task, and the bot dispatches a coding agent.
The agent can inspect the repository and forge discussion, change code, run
checks, push a branch, and reply with the result, subject to its tools and
permissions.

For example, with a bot configured as `@agent`:

```text
@agent investigate the failing test, fix it, and open a pull request
```

The comment becomes the starting point for work that your team can review in
the usual place.

## Your forge, your agent

forge-bot supports Forgejo, GitHub, and GitLab. Its agent adapters include Codex,
Antigravity CLI, Pi RPC, and Claude Code.
That makes it useful if you host your own forge or want to keep using the coding
agent you already know.

You can also select an adapter for a particular request:

```text
@agent --agent=claude review this change and explain any correctness risks
```

By default, adapters use their own model defaults. A configured agent user can
have an explicit model setting; forge-bot does not need to impose one model on
every agent to coordinate the work.

The architecture is deliberately small at the handoff: the gateway verifies
and authorizes the event, then sends the agent the comment's location and
message. The agent decides which context to read and how to carry out the task.

## A conversation that can continue

A useful coding assistant needs more than a one-off prompt. forge-bot keeps
per-thread sessions for supported adapters, so follow-up requests can resume
the conversation. All four adapters support live follow-ups. Incompatible
requests wait for the next turn.

Work in a single thread is serialized, while different threads can run in
parallel within a configured worker limit. Capacity failures can fall back to
another available adapter.

## Follow the work from your browser

The built-in web pages make it easier to see what is happening without reading
through every forge comment. `/status` shows running, queued, and idle threads,
their agents and recent results. Paste an issue or comment URL into the search
box to find its conversation. Open a thread's details to see run history,
requests, result summaries, and recent live output while a run is active.
`/status.json` exposes the same status snapshot for scripts or dashboards.

The `/admin` page shows agent availability and remaining capacity cooldowns.
An operator can reset a cooldown there to make an adapter eligible for automatic
selection again without restarting the service. For people who need to step in,
`/notifications` can turn mentions of a configured human account into system
notifications on Linux, Android, iOS, Windows, and macOS through a compatible
browser. Allow notifications for both the site and the browser in your system
settings. On iOS 16.4+, add the page to the Home Screen, open it from there, and
grant permission. With HTTPS and a configured web-push key, subscribed browsers
can receive notifications even when the page is closed; polling is available
while the page stays open. Protect these pages and APIs with reverse proxy
authentication or keep them on a trusted network: they have no built-in login.

## Let implementation and review agents hand work back and forth

You can configure separate agent accounts for implementation and review, each
with its own forge identity, Linux account, workspace, and session. After
submitting or updating a PR, the author agent is instructed to post a separate
comment mentioning the configured reviewer. The reviewer checks the current
diff and relevant tests. If changes are needed, it mentions the PR author with
specific findings; the author is asked to fix them and request another review.

For example, an implementation account can propose a fix, a reviewer account
can request a missing edge-case check, and the implementation account can
update the branch and hand the new head back for review. Each handoff stays in
the PR conversation. When the review is clear, the reviewer is instructed to
rebase and squash to one commit, verify the final diff and checks and approve
the final head. On a signed Forgejo approval webhook, forge-bot checks the
branch's approval requirement and requests fast-forward-only auto-merge
using the reviewer's account. Forgejo enforces permissions and merge checks.

When Forgejo Actions fails on the current PR head, a signed webhook
can prompt a comment linking the run and asking the PR creator to
investigate. Humans receive a notification. Agent creators resume their
own conversation through the mention. When an approved PR falls behind its target,
the reviewer mentions its creator to request a rebase. Configured agents
can mention one another wherever Forgejo permits them to post. Repository
policy still applies to human creators and all CI recovery. The creator
must be listed in `allowed_users` or be a configured agent. Ignored authors
are excluded.

Agents report initial results without mentions. When replying to a
follow-up from the first configured human, they mention that person.

## Who should try it?

I would recommend forge-bot to maintainers who want to delegate concrete tasks
without moving the discussion away from their repository: investigating a
failure, proposing a small fix, updating documentation, or reviewing a diff.
It is especially interesting for self-hosted Forgejo users and teams that want
to choose their own agent tools.

There is real operational responsibility. forge-bot runs as a root-controlled
service and executes agents as configured non-root Linux users with per-run
cgroups. Agents can execute commands, and several adapters enable automatic
permission approval by default. Account and process separation should not be
treated as a complete sandbox for untrusted code. Start with trusted users and
repositories, scoped forge tokens, and protected status and admin routes.

## Give it a concrete first task

Start with the project's [README](https://github.com/AgentaaU/forge-bot/blob/main/README.md),
[example configuration](https://github.com/AgentaaU/forge-bot/blob/main/config.example.toml),
and [deployment guide](https://github.com/AgentaaU/forge-bot/blob/main/deploy.md).
Configure an agent account and authorization policy, authenticate the agent
CLI, and connect signed webhooks. Polling is also available when you cannot
create a webhook.

Then try a small, reviewable task in a trusted repository. Read the diff, check
the validation results, and continue the discussion in the same thread.

That is the reason to try forge-bot: it makes the issue or pull request a place
where coding work can begin, continue, and come back for review.
