# forge-bot

A forge-agnostic bot that turns `@agent` mentions into coding-agent runs.

Mention the bot in a comment on an issue or pull request:

```text
@agent investigate this test failure and fix it
```

and it will route the request to a coding agent (Codex, Antigravity CLI, Pi RPC, or Claude Code), which reads the surrounding context, changes code,
runs tests, pushes, and replies.

See the [agent workflow](WORKFLOW.md) for a tree of the roles, when to
involve each one, and how work moves between issues and PRs.

The design keeps a hard boundary:

```text
Forge → webhook → gateway → (location URL, message) → agent → does everything
```

The gateway never builds context for the agent. It hands it a location and a
message; the agent decides what to look at.

## Project page

The standalone project landing page lives in [`site/`](site/README.md), with
a GitHub Pages deployment workflow for the GitHub mirror. See the site guide
for local preview and publishing setup.

## How it works

```text
Forgejo / GitHub / GitLab
        │ webhook (signed)
        ▼
┌──────────────────────────────┐
│ Gateway                      │
│  verify signature            │
│  detect @agent mention       │
│  authorize author/repo       │
│  extract location + message  │
│  select agent                │
└──────────────┬───────────────┘
               │ AgentRequest { location, message }
               ▼
┌──────────────────────────────┐
│ Dispatcher                   │
│  per-conversation scheduler  │
│  session persistence         │
│  workspace checkout          │
└──────────────┬───────────────┘
               ▼
   Codex · Pi RPC · Claude Code · AGY
               │
               ├─ inspect forge
               ├─ inspect/modify code
               ├─ run commands / tests
               ├─ commit / push
               └─ reply
```

### Core contracts

The gateway only sends this:

```rust
pub struct AgentRequest {
    pub location: Url,
    pub message: String,
}
```

Forge and agent implementations are independent:

```rust
#[async_trait]
pub trait ForgeAdapter: Send + Sync {
    fn verify(&self, headers: &HeaderMap, body: &[u8]) -> Result<()>;
    fn parse(&self, headers: &HeaderMap, body: &[u8]) -> Result<Vec<ForgeMessage>>;
    // ...
}

#[async_trait]
pub trait Agent: Send + Sync {
    fn name(&self) -> &str;
    async fn run(&self, request: &AgentRequest, context: &AgentContext) -> Result<AgentOutcome>;
}
```

## Status

Implemented:

- [x] Forgejo webhook receiver
- [x] Webhook signature verification (HMAC-SHA256)
- [x] `@agent` mention detection (case-insensitive, optional `@agent --agent=<name>`)
- [x] Authorization (allow-list users/repos, ignore self)
- [x] Location URL + message extraction
- [x] Codex adapter
- [x] Antigravity CLI (`agy`) / Pi RPC / Claude Code adapters
- [x] Auto-approve: codex always bypasses its sandbox; agy and claude skip permission
  checks and Pi trusts project files by default. To opt out set
  `dangerously_skip_permissions = false` for AGY or Claude and `approve = false` for Pi RPC.
- [x] Long-lived Pi RPC agent pool (`pi-rpc`). An idle client can serve another
  turn with the same thread directory, workspace, user and model. The pool
  uses the global `[session] workers` limit. Persisted session IDs let an
  evicted process resume its conversation.
- [x] Per-thread agent sessions: one conversation per `owner/repo` issue or PR,
  resumed by `pi-rpc`, Codex app-server, and Claude Code so the model context is
  reused across comments. Codex starts a new backend thread for a new forge
  conversation, even in the same workspace, and resumes that conversation's
  saved thread on later comments. A PR linked to an issue shares the issue's
  conversation and session, with one per-user queue and status row. Linked PRs
  in the same repository also reuse the issue checkout; cross-repository PRs
  keep a checkout of their own repository. Saved PR run history from older
  versions is merged when a linked PR event (or recovered pending job) supplies
  the issue link; idle historical rows without a new event remain until then
  or until retention evicts them.
- [x] Same-thread follow-ups: each agent user gets the initial prompt on the
  first request dispatched in a thread. Later comments and automatic events
  share a [short follow-up prompt](templates/prompt/follow-up.txt), even
  when they start a new run or arrive on a linked PR. Reviewers get full
  review instructions on the first PR and fresh reply instructions for
  each PR review or subsequent issue assessment. Navigator steps and
  dependency actions keep their own [templates](templates/prompt/README.md).
  A mention can join a run in progress when the agent and requested settings
  are compatible.
  Pi RPC uses `steer` and Codex app-server uses `turn/steer`. Antigravity CLI
  1.5+ accepts a second `session/prompt` through `agy acp`. Claude Code
  uses bidirectional `stream-json` and confirms each input by UUID with
  `--replay-user-messages`. Claude can consume the input between tool calls
  or handle a late message in another turn in the same process. The receipt
  distinguishes a merge from a new Claude turn. Once AGY or Claude confirms
  the original task completed, a failed or interrupted follow-up is reported
  separately and the bot skips fallback for the completed task.
  If AGY hits quota on the original prompt, the bot retains the reset time
  and can send that prompt to the configured fallback. It reports any failed
  or unconfirmed follow-up separately.
  If an acknowledgment takes longer than five seconds, the bot reports
  uncertain delivery and keeps listening until the run ends. Follow-ups
  received during startup are reconsidered every 100 ms, in queue order.
  If AGY rejects a follow-up before that deadline, it waits for the next run.
  An implicit follow-up can join the fallback selected for its original adapter;
  explicit adapter/model/effort requirements still require compatible launch
  settings. A follow-up with no available live channel waits for the next turn.
- [x] Codex response-stream recovery: the default app-server adapter retries
  transport disconnects at most twice on the same thread, with short backoff
  within the original timeout. Turns that started tool work are never replayed.
- [x] Agent forge access (credentials via environment, optional checkout)
- [x] Per-conversation job scheduling: at most one run per issue/PR at a time,
  while different conversations run in parallel. Since a conversation runs at
  most one agent at a time, `[session] workers` is also the single global cap
  on concurrent agent processes across every adapter,
  plus on-disk session/job persistence
- [x] GitHub and GitLab adapters
- [x] Per-user systemd service (no root)
- [x] Polling ingester for deployments where the bot cannot create a webhook: discovers every repository visible to the token and refreshes the list, so new repositories are picked up automatically
- [x] Signed Forgejo webhooks mention the PR creator when Actions fails or an approved PR falls behind its target branch
- [x] Agent capacity / quota handling: a failed run that looks like a usage limit, rate limit or provider overload marks the agent unavailable for a cooldown and the job is retried on another available agent (adapters that cannot even start are skipped too). The requested (or default) agent is always tried first, even while it is cooling down, so a recovered quota is picked up without a restart; a successful run clears the mark. The cooldown only removes an agent from the *automatic* fallback list, and the fallback notice names each skipped agent with the reason it was taken out of rotation (for example `capacity limit` or `start failed`); when none is left the bot replies `No available agent` listing those reasons
- [x] Web status page: `/status` renders every known thread with its state
  (running / queued / zombie / idle), the agent involved, the queued follow-ups and the
  last result, and searches by comment/issue URL;
  `/status.json` serves the same snapshot (and filter) for scripts
- [x] Human notifications: a `role = "human"` account is a person, not an
  agent. Agents omit mentions on initial completion and mention the first
  configured human when replying to that person's follow-up. `/notifications` turns the
  mention into a browser system notification (service-worker based, so it also
  works on Android and iOS over HTTPS). Set `[pet] url` to also show the alert
  as a bubble on the [desktop pet](https://forgejo.shylockhg.me/shylock/pet).
- [x] Desktop pet alerts: optional outbound `POST /v1/alerts` notifications for
  human requests and finished or failed agent runs. Each alert carries the
  source forge comment URL, so clicking the bubble opens the AT that triggered
  it. Delivery is asynchronous and best effort, so a stopped pet never blocks a
  run or a reply.

Still open (see the issue's roadmap):

- [ ] Stronger agent sandboxing / isolation
- [ ] Per-repository agent selection

## Releases

Push a `v*` tag to build a Linux release on the self-hosted runner. The release
contains a `forge-bot-<tag>-linux-<architecture>.tar.gz` archive and a
`SHA256SUMS` file.

The same tag publishes the crate to [crates.io](https://crates.io/crates/forge-bot)
after the binary release succeeds. The tag must match the `version` in
`Cargo.toml` (for example, tag `v0.1.0` with version `0.1.0`), so bump the
version before tagging. The publish job needs a repository Actions secret named
`CRATES_IO_TOKEN` (or `CARGO_REGISTRY_TOKEN`) containing a crates.io API token
with publish access. Until that secret is configured, the job logs a notice and
skips publication without failing the release.

Install a published release with:

```bash
cargo install forge-bot --locked
```

Run `forge-bot --version` (or `-V`) to show the package version and the full
Git commit ID embedded at build time, for example `forge-bot 0.1.0 (<commit>)`.
Builds without Git or repository metadata show `unknown` for the commit ID.

## Quick start

```bash
cargo build --release

cp config.example.toml forge-bot.toml
$EDITOR forge-bot.toml

# Validate the configuration and see what was loaded.
cargo run -- check

# Run the server (default command).
cargo run -- serve

# Or run only the polling ingester, without binding a port.
cargo run -- poll
```

For a full deployment walkthrough — registering the Forgejo webhook, running
as a service, secrets, verification and troubleshooting — see
[`deploy.md`](deploy.md). forge-bot always runs as the root-controlled system
service and executes every agent as a configured `[users.*].host_user`:

```bash
cargo build --release
sudo ./contrib/install-system.sh   # systemctl status forge-bot
```

Secrets can be supplied through the environment instead of the file:

```bash
export FORGEJO_WEBHOOK_SECRET=...
export FORGEJO_TOKEN=...
cargo run -- serve
```

## Configuration

See [`config.example.toml`](config.example.toml) for the full reference. The
most important options:

| Key | Meaning |
| --- | --- |
| `bind` | Address the webhook server listens on. |
| `mention` | Trigger string, default `@agent`. |
| `agent_sequence` | Ordered agent names for unqualified mentions and capacity fallback. The first registered name becomes the default; only listed agents are fallback candidates. When omitted, the built-in order starts with `codex`. Explicit `@agent --agent=<name>` still takes priority. |
| `[forgejo]` | `base_url`, `webhook_secret`, `token`, `bot_username`. |
| `[policy]` | `allow_all`, `allowed_users`, `allowed_repos`. |
| `[workspace]` | Whether to prepare a checkout, where to keep it, and how long to keep idle checkouts (`retention_secs`, default seven days). |
| `[reply]` | `ack` defaults to true. The acknowledgement and fallback notices share a status comment. Forgejo agents post their own results. On other forges, `result = true` adds a completion summary (default false). Failures always post a brief notice with the final attempt’s cause when recognized. Raw diagnostics stay in server logs and run history. |
| `[session]` | Queue/state directory, worker count (the global cap on concurrent agent runs), recovery, [idle reminders](#idle-reminders), and how long an idle thread keeps its status (`retention_secs`, `0` disables eviction). |
| `[capacity]` | Set `fallback = false` to disable automatic fallback (enabled by default). Configure `cooldown_secs` (default 5 h) and extra `markers` here too. `[quota]` is an alias. |
| `[pet]` | Optional desktop pet alerts: `url` (empty disables), `token`, `timeout_secs`, `ttl_seconds`, `notify_runs` (default false), `notify_humans` (default true). See [Desktop pet alerts](#desktop-pet-alerts). |
| `[agents.<name>]` | Protocol executable (`command`), `enabled`, `timeout_secs`, `env` for Codex, AGY and Claude. Use `[pi_rpc]` for Pi. |
| `[users.<id>]` | Required agent users: `role` (`default`, `planner`, `orchestrator`, `navigator` or `reviewer`), `host_user`, `token`, `agent`, `agent_model`. A `role = "human"` table is a notification recipient and needs no `host_user`. At least one table is required. |
| `[executor]` | Linux account and cgroup settings (`passwd_file`, `cgroup_root`), plus shared `/tmp` retention (`tmp_retention_secs`, default seven days). |

Configuration is loaded from `FORGE_BOT_CONFIG` (or `--config`), falling back to
`forge-bot.toml`, falling back to defaults. Environment variables override file
values.

### Git workspaces

New checkouts use linked Git worktrees. Each agent user gets one bare
repository per forge and repository URL in `.forge-bot-repo-<hash>.git`
under the checkout root or host account's home. This keeps Git objects
separate across users even on a shared account. Existing standalone clones
stay in place. Managed worktrees use absolute Git links even when the
account prefers relative links. Before reuse, forge-bot checks that the
registration points back to that checkout.

Each worktree has its own files, index and HEAD. New worktrees start detached
at the remote default commit, so concurrent issues can commit independently.
Forge-bot fetches that commit into `refs/forge-bot/checkout` under the
repository setup lock. It refreshes remote-tracking refs separately, so a
concurrent update to one of those refs cannot prevent checkout.
Create a branch with `git switch -c <name>` before pushing by branch name.
Empty repositories start on a unique unborn branch. Branch names, remotes
and repository configuration are shared within a backing repository. Build
outputs such as `target/` still occupy space in each worktree. With
`reuse = true`, follow-ups fetch updates and keep local edits and HEAD.

At startup and once a day, forge-bot checks each configured agent's
`host_user` home for idle worktrees. It removes a checkout and its Git
registration only when the registration points back to the checkout and
carries forge-bot's management marker. Standalone clones, user-created
worktrees and bare repositories in those homes stay in place. The same
sweep still cleans up older checkouts, including standalone clones, under
`[workspace].root`. That directory need not exist for home cleanup to run.

Queued and running jobs protect their checkouts. Cleanup also skips locked
worktrees and checkouts with nested mounts, nested Git checkouts or registered
child worktrees. The idle period starts at the most recent job completion or
modification of the checkout or its Git directory. Expiration deletes local
changes, including unpushed work. Set `[workspace] retention_secs = 0` to
disable cleanup everywhere.

Each home and the configured root use their own gateway-private
`.forge-bot-trash` directory. If a checkout is replaced during the move to
trash or cleanup stops before verification, the checkout stays there with
an `unverified-` prefix for recovery. If cleanup
stops between moving a verified checkout and its registration, the checkout
stays under `pending-worktree-`. The next sweep or preparation of that
workspace retries the move after checking the pair and its locks.

### Agent users

Every run belongs to a configured `[users.<id>]` account. At least one table is
required; there is no single implicit account. Exactly one user must have
`role = "default"`:

```toml
[forgejo]
bot_username = "forge-bot"

[users.forge-bot]
role = "default"      # exactly one user must be the default
host_user = "agent"   # real, non-root Linux account
token = "..."         # falls back to [forgejo].token when omitted

[users.forge-reviewer]
role = "reviewer"
host_user = "forge-reviewer"
token = "..."         # required for a non-default user to act as itself
agent = "codex"        # optional adapter override
agent_model = "gpt-fast"   # optional model passed to the agent

[users.forge-planner]
role = "planner"
host_user = "forge-reviewer"  # share the reviewer’s Linux account
token = "..."

[users.forge-orchestrator]
role = "orchestrator"
host_user = "forge-orchestrator"
token = "..."

[users.forge-navigator]
role = "navigator"
host_user = "forge-navigator"
token = "..."

[users.alice]
role = "human"        # a person to notify, not an agent; no host_user needed
```

The planner and reviewer above share one non-root Linux account. Each still
has its own Forgejo login, token setting, working tree and conversation.
Use separate Linux accounts when roles need different permissions or private
files. Roles sharing an account can read each other's files and use the same
CLI credentials stored in their home directory.

Mention `@forge-planner` for a change that needs design or validation
planning. The planner posts the plan, assigns ready implementation work
to the default agent and links the plan in a single handoff per issue.

For dependent tasks, mention `@forge-orchestrator` on a separate parent.
The coordinator keeps that issue assigned to itself and makes it depend
on the child issues. Each child describes a complete outcome and its
acceptance checks. The orchestrator adds only children it creates during
the current call as dependencies, including prerequisites between those
children. It uses ordinary links for other issues. The coordinator
assigns each ready outcome to one agent, dispatches once and ends the turn.
The assignee decides how to complete it.

Agents post initial results and checks directly, without mentions. The assignee
closes verified tasks without a PR. For tasks delivered by a PR, put
`Closes #N` in the PR description so the forge closes the issue on merge.
Leave blockers visible and issues open until resolved. The Forgejo queue
checks native links and assignments on child closure, recovery and poll
passes. The orchestrator dispatches the initially ready tasks. The queue
uses the orchestrator account to assign and dispatch later tasks directly
to the default agent. It resumes the orchestrator once for integrated
acceptance after every child closes and required merges are verified.
Only close a parent after acceptance.

Enable [Forgejo issue dependencies](#forgejo-issue-dependencies) and
grant the participating accounts issue access. See the [workflow and
upgrade steps](WORKFLOW.md#issue-and-pr-workflow) for permissions,
recovery scope and how to migrate pending work.

Use a Forgejo issue or PR as the goal record and mention
`@forge-navigator --min_round=2 assess onboarding for first-time users`.
Once Navigator has run on the goal itself, for example to verify a delivery,
a comment like `@forge-navigator What's blocked?` continues that conversation.
Use `--follow-up` to ask a question even when Navigator has only run on
research issues. Use a round option such as `--min_round=1` to start new research.

Give this account read access to the repository, checks and public research
sources. It needs permission to list, read and create issues, close research
issues and the original goal issue, and read and post comments on issues and PRs.
Each round uses three fresh issues. Navigator first assesses project status
against the goal and uses primary sources to compare how competing products
meet that goal. It then researches relevant expert work and finally searches
for public comments about the product and comparable products. It summarizes
the comments by user goal or problem. Each fresh subagent receives one
scenario and its summary to try a safe task as a user. When delegation is
unavailable, Navigator acts as the user. The third report distinguishes
public evidence from simulated observations.

Each step starts with the original goal in a fresh conversation and
checkout. Earlier findings, actions and verification evidence stay on the
forge. Pi RPC keeps research steps separate from the goal conversation
even with `session_per_conversation = false`. Forge-bot publishes the full
report on the step issue and previews the findings and next actions on
the goal.
Navigator accepts long reports and embedded `@` characters. Only previews
use a 500-character budget per field. The forge's own posting limits apply.

Navigator researches the parent goal and delegates required changes by
returning the implementer’s login in `scope`. It skips the handoff only
for an explicit research-only request or a goal already met.
As soon as a step identifies required changes, Navigator creates a work issue
with that step’s report and prioritized actions. Long or multi-task work goes
to the orchestrator, a change needing design or validation planning goes to
the planner, and a straightforward change goes to the default agent. Missing
roles fall back from orchestrator to planner to default, with the first
user ID in the selected role receiving the request.

Forge-bot adds only the work issue created for the current Navigator step
as a new dependency of the goal issue and assigns the work before
posting a single dispatch. It waits for closure and [verifies the
delivery](WORKFLOW.md#reassessing-a-delivery) before starting the next step
on the updated project. Blocked or unverified work stops progress.
Without a maximum, step three can confirm that earlier verified changes
satisfy the goal and stop with `enough` once the minimum is met. Changes
delivered after that assessment starts, including work delegated by step
three, require another round.
If a report says the goal is unmet but names no implementer, Navigator
posts a notice and leaves the goal open, even at the round limit.
A PR can host research and receive a work link. Use an issue for automatic
resumption after a handoff.

Only leading options count. Combine round bounds with `--agent`, `--model`,
`--ascension` and `--effort` in any order. Each bound is a positive 32-bit unsigned integer
and may occur once. The minimum defaults to one and cannot exceed the maximum.
With `--max_round=2` the scheduler runs exactly two full rounds
(six research runs, plus any delivery checks)
even if the Navigator recommends stopping early. Navigator reports when the
maximum prevents reassessment and leaves the goal open. Without a maximum, the
third step must return `enough` after the minimum or explicitly choose `continue`.
An early `enough` starts another round until the minimum is met. Cancellation,
failed runs, malformed results and uncertain issue creation halt the sequence.
With session recovery enabled, forge-bot checks the saved marker before
resuming an interrupted creation or handoff. If a handoff cannot be
confirmed, recovery checks Navigator’s own comments before retrying.

Navigator closes each research issue after publishing its report. This happens
before opening any work issue for that step. A failed, invalid or cancelled run
gets a halt note on its verified child. Unfinished issues stay open, including
after restart. If closure cannot be confirmed, check the child linked in the
parent diagnostic and restore issue access. With session recovery enabled,
restart forge-bot to retry the pending close or resume from an already
closed child. Check the parent and existing children before starting a new
sequence with a new comment.

The default agent requests review immediately after submitting a locally
tested PR or pushing a new head, including review fixes. It does not wait
for remote CI. It posts one new top-level PR comment per head, mentioning
only the selected reviewer, then ends its turn. The comment includes the
head SHA, changes, local validation results and current CI status, noting
pending checks and linking the run when available. CI completion alone does
not call for another review. Forge-bot picks the first `role = "reviewer"`
account in user ID order, excluding the running account. With no reviewer
configured, it skips this instruction.

The reviewer can inspect the diff while CI runs. It checks automatic CI
build and test results for the current head and runs local builds or tests,
including the full suite, only to diagnose a CI failure on that head. It
sends findings to the implementing agent for fixes and fresh review. Once
clean, it rebases and squashes, then formally approves only after the final
diff and CI checks pass.

On a signed Forgejo approval webhook, forge-bot uses the reviewer's token
to request a fast-forward to the approved head once the
configured reviewer and enough distinct reviewers have approved it to meet
the base branch requirement. If required checks are pending, forge-bot
[rechecks the PR and reviews](doc/forgejo-webhook.md#events) and retries
the fast-forward for the same SHA.
Keep the [closing reference](WORKFLOW.md#implementation-and-review) in
the PR description on every update. Use ordinary links for coordination
parents and partial work.

Configured Forgejo agents can mention each other across roles wherever
Forgejo lets them post. Neither `allowed_repos` nor `allowed_users` limits
these handoffs. Use Forgejo account permissions, webhook subscriptions
and polling targets to control where agents can interact.
Forge-bot ignores comments addressed to multiple agents and explicitly
ignored authors. It ignores self-mentions except when an orchestrator
[delegates to a separate assigned child issue](WORKFLOW.md#orchestrator--coordinate-dependent-tasks).
Use a separate comment mentioning only the intended agent for each handoff.

A `role = "human"` user is a person, not an agent. It is never routed a run,
its `host_user` may be omitted, and it is not added to the policy's ignored
logins, so a human can still trigger an agent. Agents report initial results without mentions.
They mention the first configured human when replying to that person's
follow-up. When an agent
comment mentions a human, the bot records a notification for that human; see
[Human notifications](#human-notifications).

Each user is addressed by its own login (`@forge-reviewer`). The default user
logs in as `forgejo.bot_username`, or its table key when that is unset; a
non-default user logs in as its table key. An explicit `--agent=` takes
precedence over the addressed user's remembered conversation choice and
defaults. See [Trigger syntax](#trigger-syntax) for how choices carry over.

Every operation for a run uses the addressed user's identity:

* **Token**: the gateway's replies, the credentials exported to the agent, and
  polling use that user's `token`. A non-default user never falls back to the
  legacy `[forgejo].token`, so `@forge-reviewer` replies as the reviewer.
* **Workspace**: the checkout lives directly in the `host_user`'s home
  (for example, `<home>/forgejo__<repository-hash>-<number>`). When agents
  share a host account, the hash includes the user ID. Switching between
  dedicated and shared accounts changes the checkout path and leaves the
  previous checkout in place. The agent creates and owns its directories. The
  gateway never creates or changes ownership of workspace paths as root.
* **Session**: job, thread and backend-session keys are prefixed with the
  `user_id`, and the `pi-rpc` pool only reuses a process for the same user and
  model. Two users in the same thread get independent conversations.
* **Model**: `agent_model` is passed as `--model <id>` unless the adapter's
  configured `args` already set one. It applies to the user's configured
  `agent` (or the registry default when `agent` is omitted). Alternate
  adapters and automatic fallbacks keep their own model defaults. A model set
  on the [admin page](#admin-page) replaces `agent_model` for that user.
* **Effort**: set only from the admin page, never by default. It is passed to
  the same adapters and under the same rule as the model, and an operator's own
  effort flag in `args` always wins.
* **Recovery**: `user_id` is persisted with the job, so a restarted bot resumes
  the job under the same account and refuses an id that no longer exists.

### Host load before dispatch

Run `forge-bot load --json` to inspect the scheduler’s load signals. The command needs
no configuration or forge credentials. For example, a busy CPU produces

```json
{
  "readings": {"cpu_busy": 93.0, "memory_available": 35.0, "io_some_avg10": 1.2},
  "limits": {"cpu_busy_max": 90.0, "memory_available_min": 10.0, "io_some_avg10_max": 20.0},
  "decision": "hold",
  "reasons": ["cpu_busy"],
  "warnings": [],
  "retry_seconds": 15
}
```

All values in `readings` and `limits` are percentages. Any of these Linux
signals triggers a hold, including equality.

- CPU busy reaches 90% over a one-second `/proc/stat` delta, excluding idle and I/O wait.
- `MemAvailable` falls to 10% of `MemTotal` in `/proc/meminfo`.
- I/O stall time reaches 20% on the `some avg10` line of `/proc/pressure/io`.

Missing or invalid signals appear as `null` and are listed in `warnings`.
With no valid signals the decision is `dispatch` and the worker cap still applies.

Forge-bot checks host load before starting jobs for every role and repository,
including automatic triggers and recovered jobs. It also checks before sending
follow-ups to running agents and before trying a fallback adapter. Existing
agents can finish their work. During a hold, new jobs remain on disk and in
the queue without starting a checkout or occupying a worker. Forge-bot samples
again every 15 seconds and resumes automatically when the pressure clears.
Independent conversations can start together up to the worker limit.

### Process isolation (the cgroup executor)

forge-bot runs as the root-controlled system service. Every run is forked
natively, moved into a per-run cgroup v2 and dropped to its `host_user` before
`exec`; there is no single-account fallback and no external
`systemd-run`/`systemctl` process.

```toml
[executor]
# Root of the cgroup v2 hierarchy (optional).
cgroup_root = "/sys/fs/cgroup/forge-bot"
```

The host must mount cgroup v2 at `/sys/fs/cgroup`; whole-cgroup cancellation
needs `cgroup.kill` (Linux 5.14+), otherwise only the direct child is killed.
`forge-bot check` verifies that the cgroup root is a real cgroup v2 directory.
Every spawn also requires successful attachment to its run cgroup; an open,
write, or incomplete PID-write failure aborts execution.

* The target account, UID and GID are resolved from `passwd_file` at startup;
  the bot rejects unknown accounts, UID 0 and different account names with
  the same UID. To share an account, repeat the same `host_user` name.
* Children start from a controlled environment (`HOME`, `USER`, `LOGNAME`,
  `PATH`, and `XDG_RUNTIME_DIR` when `/run/user/<uid>` exists) plus the
  adapter's `env` and that run's forge credentials. The caller's environment is
  not inherited. The agent is a normal process for the account and can exec
  external commands (`git`, build tools, tests, ...) with that user's
  permissions. Session-scoped tools (`systemctl --user`, D-Bus) need
  `loginctl enable-linger <host_user>`, which creates `/run/user/<uid>`.
* Secrets are passed in the child's environment (`execve`'s envp), never on a
  command line, so they do not appear in `ps`.
* CLI reply files must be regular files owned by the target account, with a
  single link and at most 1 MiB of UTF-8 text. The gateway rejects symlinks,
  hard links, FIFOs, devices, and files belonging to another account.
* A checked-out `pi-rpc` process is only reused for the same user and model,
  so one identity never inherits another's live session.
* Each run gets `<cgroup_root>/<user>/run-<uuid>/`, so all of one account's
  work shares a parent cgroup that an operator can inspect or stop.
* Cancelling a run (timeout, shutdown, dropped future) writes `cgroup.kill`,
  which stops the run's whole cgroup, not just the direct child.

Still follow-ups from the [#135](https://forgejo.shylockhg.me/shylock/forge-bot/issues/135)
plan: per-target polling cursors (the poller currently polls as the default
user), ownership/cleanup of the workspace tree, and a D-Bus helper so secrets
are never materialised as a file at all.

### Temporary files

Each agent user gets a private `/tmp` per conversation. Workspace Git
commands, agents and their children see that directory at `/tmp`, including
when tools hard-code the path. `TMPDIR`, `TMP` and `TEMP` all point there.
A linked PR shares its issue's directory. Other threads get separate
directories even when they run under the same Linux account.

The gateway checks that the issue or standalone PR has closed before
removing its directory. It checks after turns, on Forgejo issue closure,
at startup and every 15 minutes. Queued work, active processes, idle Pi
clients and uncertain state defer removal. Keep resumable work in the
checkout and commit changes you want to retain.

For older files and other programs, the gateway checks shared `/tmp` at startup
and once a day. A file or directory tree qualifies only when every entry
belongs to the same idle agent account and its access, modification and
status-change times are all at least seven days old by default. Links,
special files, mounts and managed storage are excluded.

**Other software using the same Linux account can lose old files in
`/tmp`.** Set `tmp_retention_secs = 0` under `[executor]` to disable this
sweep or specify another age in seconds. Private scratch, workspace and
session cleanup keep their own policies. The sweep does not scan
`/var/tmp`, home directories or their caches.

## Wiring a Forgejo webhook

See [`doc/forgejo-webhook.md`](doc/forgejo-webhook.md) for the full guide
(repository / organization / user / system scopes, events, API examples, the
loopback caveat, and verification).

Quick repository hook: **Settings → Webhooks → Add webhook → Forgejo**, target
`http://<host>:8080/webhooks/forgejo`, secret = `FORGEJO_WEBHOOK_SECRET`, event
**Issue comments**. For reviewed merges, also subscribe to
`pull_request_review_approved` and `pull_request` and grant the reviewer
account permission to merge into the target branches. Include `push` to
detect target branch advances. For eligible PRs, the reviewer mentions
the creator once per approved head and target commit pair. The creator
handles the rebase, validation and fresh review request. Forge-bot leaves
the PR branch untouched.

The endpoint also accepts GitHub (`/webhooks/github`) and GitLab
(`/webhooks/gitlab`) webhooks, selected by URL path.

When polling and webhooks run together, the dispatcher remembers the last
1,024 accepted mention deliveries in memory. It acknowledges a mention only
after saving the job. A queue storage error leaves the webhook retryable and
the poller retries from its previous position. This is not a permanent
exactly-once guarantee: completed deliveries can be replayed after a restart
or after they leave the cache.

On upgrade, saved thread histories are renamed using their stored keys;
histories already overwritten by an older version cannot be reconstructed.
GitLab issues and merge requests start with distinct backend sessions and
checkouts because their numbers can overlap. Old ambiguous checkouts are
left untouched. A linked merge request still shares its issue's conversation.

## Index page

`GET /` opens an index page in browsers (requests with `Accept: text/html`)
that links to every browser page: status, admin, notifications, diagnostics,
and the JSON snapshots and health check. Other clients still receive the JSON
summary from `/`.

## Admin page

`GET /admin` shows the remaining capacity at the top: how many `[session] workers`
slots are busy, how many are free, and how many jobs are queued for one. It then
lists registered agents and their remaining cooldowns. Click
**Reset cooldown** to make that agent eligible for automatic selection again
immediately, without restarting the bot. Other agents and running jobs are
unaffected. The page uses `POST /admin/reset-cooldown` with a JSON body such as
`{"agent":"codex"}`; unknown agents return 404. Cooldowns are held in memory.
Use **Move up** and **Move down** in the capacity table to rank automatic
selection candidates, highest first. The ranking controls the default adapter
and fallback order; explicitly chosen and user-configured adapters still lead
their invocations. Agents excluded by `agent_sequence` stay outside automatic
selection. Rankings are held only in memory and reset to configuration on
restart. `POST /admin/agent-ranking` accepts `{"agents":["codex","pi-rpc"]}`
with every current automatic-selection candidate exactly once; invalid lists
return 400 without changing the ranking.

Set top-level `auth = true` to require an operator credential on all `/admin`
routes. When `auth` is false or omitted, all admin routes accept requests
without credentials. Restrict access to trusted operators.
With authentication enabled, set top-level `admin_token` or `FORGE_BOT_ADMIN_TOKEN` to a dedicated secret;
missing or empty credentials deny admin access (401). Browsers prompt for username
`operator` and the token as the password. API clients can send
`Authorization: Bearer <token>`.
Serve the admin page through HTTPS so credentials are encrypted in transit.
Do not share this token with agent users or reuse a forge/webhook token.

**Pi login** on the web Admin page saves one OpenAI API key for all
configured agent users, including those currently using another adapter.
It skips humans and updates each Linux account once. The action applies
across repositories and leaves agent and model choices unchanged.
**Every target account can read and use the shared key.** Restrict Admin
access to trusted operators before using this feature. With `auth = false`,
anyone who can reach Admin can replace the key.

The gateway runs an embedded helper with `/usr/bin/python3` as each
`host_user`. It replaces only the `openai` entry in `~/.pi/agent/auth.json`
and writes the file with mode `0600`. Use Pi’s default agent directory.
Overrides of `HOME`, `PI_CODING_AGENT_DIR` or `--agent-dir` in `[pi_rpc]`
disable this action. A successful save confirms local storage. It does
not contact OpenAI to verify the key.

`POST /admin/pi-login` accepts JSON with a single `api_key` field.
The response lists user IDs in `updated` and `failed`. If any write fails,
the endpoint returns HTTP 500 and keeps successful updates. Check the
affected accounts for a busy, malformed or symlinked credential file
before retrying. Refresh Admin to reload Pi’s model list.

**Install or update a Pi extension** uses the same authentication setting as
the rest of Admin. With `auth` false or omitted, anyone who can reach Admin
can install or update packages for all agents. **Packages can run code with
every agent account’s permissions.** Review the source first.
Enter the source as you would after `pi install`. For npm packages, include
the `npm:` prefix, as in `npm:pi-shylock-distro` or `npm:@example/pi-tools@1.0.0`.
For HTTPS Git repositories, use
`git:github.com/example/pi-tools@v1` or `https://github.com/example/pi-tools`.
Pin a version or commit to install the same code for each account.

After confirmation, forge-bot checks each Linux account’s Pi settings.
For a registered source, it runs `pi update <source>` for that package
only. Pi skips exact npm versions during updates, so forge-bot uses
`pi install <source>` for those pins to restore missing or mismatched
versions. New sources and changed pins also use `pi install <source>`.
If `PI_OFFLINE` in `[pi_rpc.env]` is `1`, `true` or `yes` (case-insensitive),
forge-bot reports registered sources as failed because Pi skips updates.
Both commands run in the account’s home with the
configured `[pi_rpc]` command and environment. The same account selection
and default agent directory requirements as Pi login apply.

Before and after the command, forge-bot runs a copy of itself as the
same Linux user to check the source in `~/.pi/agent/settings.json`.
Only the check’s exit status returns to the gateway.
An unreadable, malformed or oversized settings file (over 1 MiB) blocks
the operation for that account. A failed command or missing registration
afterwards counts as a failure for every agent sharing the account.
Existing Pi processes keep running. New Pi processes load the package.
Use `pi list` as the affected Linux user to check an install.

`POST /admin/pi-install` accepts JSON such as `{"source":"npm:pi-shylock-distro"}`.
Local paths, npm archive filenames, SSH sources, embedded credentials and
CLI flags are rejected. Allow up to two minutes per Linux account.
Overlapping Pi logins, installs and updates return HTTP 409. The response
lists user IDs in `updated` for both installs and updates, and in `failed`
for accounts where the operation could not be confirmed. A failure
returns HTTP 500 and leaves successful changes in place. Retrying checks
all accounts again, including those that succeeded.

Both web and Emacs Admin show **Create agent user**. If setup is incomplete,
select it to see which configuration is required before entering account
details. Admin displays the new reviewer’s TOML block, including a private
Forgejo token, once. The gateway leaves the configuration file unchanged.

User creation follows the same `auth` setting as the rest of Admin. With
`auth = false` or omitted, there is no operator login. **Anyone who can
reach Admin can create Forgejo and Linux accounts and obtain the new
user’s token once provisioning is enabled.** Restrict access to trusted
operators before enabling provisioning,
for example with an authenticated reverse proxy or the built-in `auth = true`.

To enable provisioning on a Linux gateway:

1. Set `FORGE_BOT_FORGEJO_ADMIN_TOKEN` in the root-only service environment
   to a separate Forgejo site administrator token with `write:admin`. Use
   HTTPS for the Forgejo base URL or connect over loopback.
2. For Linux account creation only, run as root with the normal `/etc/passwd`, `/usr/bin/getent`,
   `/usr/sbin/useradd` and writable `/home`. The configuration directory
   can remain read-only. The packaged unit keeps `ProtectSystem=full`.
   It sets `FORGE_BOT_SYSTEMD_USERADD=1` so the gateway
   uses `/usr/bin/systemd-run` to run only `useradd` in a transient service
   with access to the host's writable account databases. Other installations
   run `useradd` directly and need writable `/etc` in the gateway.

   When upgrading a standard installation, update **both** the binary and
   unit. After installing the new binary, run these commands from the
   repository root. Preserve any local unit customizations and remove the
   old temporary provisioning override if present.

   ```sh
   sudo install -Dm644 contrib/forge-bot.system.service /etc/systemd/system/forge-bot.service
   sudo rm -f /run/systemd/system/forge-bot.service.d/forge-bot-provision.conf
   sudo systemctl daemon-reload
   sudo systemctl restart forge-bot
   ```

3. Choose **Create agent user** and enter an unused Forgejo login
   and optionally a new Linux username. Leave the Linux username blank
   (or omit `host_user` in the API request) to create only the Forgejo
   account and token. In this case, fill in the empty `host_user` in the
   returned reviewer block with an existing non-root Linux username before
   restarting. Reviewers can share a Linux account.
   Email is optional. If you leave it blank or omit it,
   the gateway supplies Forgejo with the non-deliverable address
   `<login>@example.invalid`. For example, this `POST /admin/users` request
   with body `{"login":"review-bot","host_user":"reviewer"}` uses
   `review-bot@example.invalid`.
   The gateway creates a Forgejo account with a random password and, if requested,
   a Linux account with a verified private home in `/home`. It then uses
   the password to request a personal access token with `write:repository`,
   `write:issue`, `read:user` and `read:organization`, then discards the password.
4. Copy the displayed block into the private TOML file alongside the default
   user. API clients receive it in the `config` field of the HTTP 201 JSON
   response. Keep the token secret and clear the display after copying.
   The example below uses a placeholder for the issued token.

   ```toml
   [users.review-bot]
   role = "reviewer"
   host_user = "reviewer"
   token = "replace-with-the-review-bot-token"
   ```

5. Grant access to the intended repositories and configure adapter credentials
   under the selected Linux account. Remove
   `FORGE_BOT_FORGEJO_ADMIN_TOKEN` from the service environment when finished
   and restart forge-bot to activate the reviewer.

On a partial failure or lost response, check the requested accounts before retrying.
The gateway leaves created accounts in place. If `useradd` fails, the Forgejo
account may already exist. If both accounts exist but the token is missing,
reset the new user’s password in Forgejo, revoke any unused `forge-bot` token
and create a replacement with the scopes above.

In **Running and queued threads**, check the agent account and activity before
choosing **Terminate thread**.

- **Running** stops the agent process and its cgroup, records a failed run with
  the summary `terminated by an administrator`, and notifies the thread.
  Waiting mentions can still start when the worker frees up.
- **Queued** cancels all waiting mentions for that conversation and agent
  account, including requests waiting on `--after`. This leaves run history
  intact. New mentions can still start work.

The page sends `POST /admin/terminate-thread` with JSON such as
`{"key":"user:default:forgejo:owner/repo:issue:12","state":"queued"}`.
Use the key and state from `/admin/snapshot`. The server returns 404 for
idle or zombie threads and for a state that has changed. A request with
only a key stops the active run if present or cancels the queue for a waiting
thread.

Repository scopes are checked against the configured forges when opening the admin
page and saving overrides. A missing or inaccessible repository reports an error;
a forge lookup failure leaves settings unchanged. Check spelling and bot access
before retrying. The shared page accepts access from any configured agent user; saves validate
the selected user. If validation fails for a scope with existing overrides, a
reset-only recovery page lets operators remove them without allowing new saves.

Choose a repository (`owner/repo`) in **Agent models and effort** to edit settings
for each bot in that repository. Leave the repository blank for bot-wide settings.
Repository overrides take precedence over bot-wide settings. Saved conversation
choices for agent, model, and effort take precedence over those defaults. Explicit
mention options update the conversation choice. Each repository save captures
the selected adapter, model and effort as a complete override.
Choose **Save settings** on the edited user row to apply a selection. Each row
shows unsaved changes, save errors, or confirmation of the saved scope. Saving
one row preserves edits in other rows; leaving with unsaved changes prompts
a warning. Saved repository choices survive reloads and restarts. Empty
model/effort choices use the configured model for that adapter and the adapter's own
effort default. **Use bot defaults** removes the repository override. If you choose to stay
on the page at an unsaved-changes warning after resetting, the reset row shows
that bot defaults are active and stays disabled until reload; other rows keep
their edits.
Repository overrides (including adapter-only choices) persist in
the SQLite database in the session directory. They apply to future
runs, without changing a running process. A follow-up with different agent, model,
effort or fast mode settings waits for a new run instead of steering the existing process.
The JSON settings endpoint also accepts
`"repository":"owner/repo"`; send `"reset":true` to remove that bot's override.

The **Agent models and effort** table lists every configured agent user (human
recipients are omitted). For each user an operator can set:

* **Agent**: selects an adapter for mentions without an explicit `--agent=`.
  For bot-wide settings, **Save settings** switches the adapter until restart.
  **Save persistently** also sets the adapter to use after restart. To clear
  the saved choice, select the configured default and click **Save persistently**.
  Both buttons save model, effort and fast mode. Running jobs keep their
  original adapter.
  Automatic follow-ups continue with the conversation’s remembered adapter.
* **Model**: replaces that user's `agent_model` for its next runs. An empty
  value restores the configured model (or the agent's own default). The menu
  loads Codex's `model/list` and Pi's `get_available_models` catalogs under
  this user's Linux account, including its configured providers. Results are
  cached for five minutes per user and adapter; discovery never starts a turn
  or selects a model. Codex provider/catalog `-c` and `--config` overrides
  are preserved; arguments that cannot safely be translated (such as profiles
  or workspace changes) make discovery unsupported. Saved/configured/reported
  choices and **Custom model** remain usable if discovery fails or an adapter has no catalog protocol.
* **Effort** uses the selected Pi model’s `thinkingLevelMap` and Pi’s
  `get_available_thinking_levels` for the active model. For example, `max` and
  `persistent` appear only when supported. Pi 1.11.0 also supports
  `persistent` through `pi-extension-persistent` (included in
  `npm:pi-shylock-distro` 0.2.0). When Pi registers the extension’s
  `/thinking` command, Admin offers `persistent` for `openai-codex/gpt-6.3-astra`
  and `openai/gpt-6.3-astra` on their respective Responses APIs. The extension
  setting is session-only: forge-bot runs `/thinking persistent` locally and
  checks Pi’s confirmation before each task, including after a resume.
  Without capability data, Admin offers `low`, `medium`, `high` and `xhigh`
  and preserves saved choices.
  If Pi cannot apply the requested level, the Pi attempt stops before sending
  the task prompt. Automatic fallback may still try another adapter.
  Codex also supports `max`, `ultra` and `persistent`. When a selected Codex
  model supplies effort options, the menu shows the supported choices.
  For agent defaults, custom models, or unavailable catalog data, Codex checks
  compatibility at run time. The default leaves the effort choice to the agent.
  The control is available for `codex` (`turn/start`), `claude` (`--effort`), and
  `pi-rpc` (`--thinking`). A request for an effort level outside the adapter's
  list returns 400.
* **Fast mode** requests priority processing for new turns, including on
  resumed threads, without changing the model or effort. This can increase
  usage and requires an eligible model and account.
  * `codex` requires an app-server that supports `serviceTierForTurn`.
    Uncheck it to use the thread’s own tier.
  * `pi-rpc` requires [pi-extension-fast](https://forgejo.shylockhg.me/shylock/pi-extension-fast)
    and an `openai-codex` model using `openai-codex-responses`. Pi remembers
    the preference per session branch, so forge-bot sends `/fast on` when
    checked and `/fast off` when unchecked on supported sessions. It checks
    the registered command and Pi’s local confirmation before sending the task.
    If Pi can’t enable fast mode, the Pi attempt stops before the task prompt.

Each save is `POST /admin/agent-settings` with a JSON body such as
`{"user":"forge-reviewer","agent":"codex","model":"gpt-fast","effort":"high","fast_mode":true}`.
An empty `model` or `effort` clears that override. A false or omitted
`fast_mode` clears the priority request. Setting it to true for another
adapter returns 400. An omitted `agent` preserves the current runtime
choice. An empty `agent` restores configuration. Include `"persist":true`
to save or clear the bot-wide adapter choice across restarts. Ordinary saves
leave the previously saved adapter choice intact. Unknown adapters
return 400. Unknown or human users return 404, and an invalid model or effort
returns 400. Model, effort and fast mode overrides are stored in SQLite
in the session directory together with their owning adapter, so they survive
restarts. Settings owned by another adapter are ignored, including after the
runtime agent choice resets on restart. Older settings without an owner are
ignored until saved again from the admin page. They apply only to the user's selected agent, not to
other explicit adapters or automatic fallbacks. The configured `agent_model`
stays bound to the configured adapter when the runtime agent changes.
Changing them does not affect a run already in progress. As with the other
controls, protect the page with reverse proxy authentication.

### Sequential jobs

On Forgejo, post these three requests up front on separate issues in the same
repository. Substitute your configured account names.

| Issue | Comment |
| --- | --- |
| #1 | `@forge-bot do it` |
| #2 | `@forge-bot --after=1 --ascension=+1 do it` |
| #3 | `@forge-navigator --effort=xhigh --after=2 do it` |

Forge-bot stores the wait on the queued job. `--after` does not create or
change Forgejo issue dependencies or assignments. The job can start once
Forgejo confirms the named issue is closed, any required merge checks pass
and the requesting issue’s existing prerequisites are met. A successful run
on an open issue does not release the next job. Waiting jobs show their
prerequisite on the status page and leave workers free.

Use one positive issue number with `--after=` among the leading options.
It applies only to that request. Later prose and code stay in the task text.
Forge-bot checks for cycles among queued waits separately from native
issue dependencies. If a request is rejected, check the issue for the
reason and see the [troubleshooting steps](WORKFLOW.md#sequential-jobs).

### Forgejo issue dependencies

**Create agent user** already requests the `write:issue` token scope.
Forgejo also checks the account’s permissions on the repository. For an
existing orchestrator, keep the account and token and have a repository
administrator check the following in Forgejo:

1. In the repository settings, enable issue dependencies for the built-in
   issue tracker.
2. For a personal repository, open **Settings → Collaborators**, find or
   add the orchestrator’s Forgejo login, and select **Write**. This also
   grants code write access. For an organization repository, a
   [team](https://forgejo.org/docs/v17.0/user/collaboration/repo-permissions/)
   can grant **Issues → Write** on the target repository while keeping
   code access read-only.
3. Ask the orchestrator to create two child issues where the second depends
   on the first. Verify that the first appears under the second’s dependencies.

Repository permission changes take effect without restarting forge-bot.

## Status page

While the server is running, `GET /status` renders a self-refreshing HTML page
listing threads in order of state (*running*, *queued*, *zombie*, *idle*).
Each row names the agent and shows its most recent result. The counts reflect
the current filter. `GET /status.json` returns the same snapshot for dashboards
or scripts. The HTML and JSON detail views use the same states. `GET /`
reports the enabled forges and agents.

A **zombie** is an open issue where an agent received a mention and no agent
is running or queued on the issue or a linked PR. Only the latest issue
recipient gets the badge. A direct human mention counts even without a native
assignee. A handoff requires the recipient to remain assigned. A successful
run can still leave the issue open.

Status checks the forge on refresh, independently of idle reminders. Closed
issues, reassigned work, standalone PRs and unverified issues appear idle
when inactive. Each page checks up to 64 matching issues, newest activity
first, with eight concurrent reads and a three-second deadline. Filter by
issue or open its details to check an older thread directly. Status reads
never send reminders or change assignments.

**Duration** shows elapsed time from thread creation to the end of the latest
run, including time between runs. Running and queued threads show **—**, as
do threads without a recorded finish.

**Context** shows the percentage of the model’s context window occupied at
the latest reported call in the active run, or in the last finished run when
idle, zombie or queued. Codex app-server and Pi RPC report token counts and window
sizes. Until both values are known and the window size is positive, the page
shows **—** and `/status.json` returns `null` for `context_percent`.

The same cell shows how often the agent compressed its context during that
run, for example **25.1% (2 comp)**. Codex app-server, Pi RPC and
Claude Code report completed compressions independently of the percentage.
The count resets when a new run or fallback agent starts. Older runs and
agents without compression reporting omit the count. In `/status.json`,
`context_compressions` is an integer for reporting agents and `null` when
unknown.

**Preset** estimates the percentage of the same window used by forge-bot’s
fixed text in the latest prompt. A live follow-up replaces the previous
estimate. The [estimate](templates/prompt/README.md#estimating-preset-context)
excludes substituted values and assumes four characters per token. For
example, a shared follow-up uses about 0.0039% of a 128,000-token window.
When the window size or saved estimate is unavailable, the page shows **—**
and `/status.json` returns `null` for `preset_context_percent`.

Paste an issue, pull request or comment URL into the **Status** search box.
For example, `https://forgejo.example.com/owner/repo/pulls/460#issuecomment-10561`
filters the rows and the counts above them to that thread. Scripts can use
`GET /status.json?q=<url>`.

The **View** link opens `/status/details?key=...` to show each run's request,
agent, timestamps, prompts and result summary. The page counts and numbers
follow-up prompts across the session in delivery order, whether they start
a new run or join a running agent. Runs appear newest first. The first
dispatched job and its replays keep the **Final prompt** heading.
The same text is available in
`/status/details.json?key=...` as `prompt` and, when present, `follow_up_prompts`
on each run. Missing requests or prompts in older runs show “Unavailable for
this run.” The adapter’s result summary may be shorter than the full transcript.
While a run is active, the details page refreshes every two seconds and shows
recent command output or Pi RPC assistant text as it arrives. For Codex
app-server runs, it shows assistant messages, plans, and timestamped tool
activity. The page shows activity times in your browser’s time zone. Without
JavaScript, it shows the bot host’s local time and UTC offset. The JSON endpoint
keeps UTC timestamps. Command lines, raw tool output, and reasoning stay
private. Live output is kept in memory (up to 1 MiB per run) and disappears
when the run finishes. The final result summary remains in the run history.

On the details page, **Dependency graph** opens
`/status/dependencies?key=...` for the thread’s issue. A linked pull request
uses its issue’s graph. **A → B** means A depends on B. Each issue links to
Forgejo and lists its prerequisites in text. The selected issue is highlighted.
Each card shows the agents running on that issue when you open the graph,
including their Forgejo accounts when known. Reload to see changes.
Use **Back to details** to return to the same run history.

Opening the graph reads native dependencies and dependents in the permitted
repository, including closed issues and issues without a bot session. The graph
keeps verified relationships if a later page fails or a row belongs to another
repository. It marks partial results as incomplete. Each request is limited to
32 issues, 64 pages of relationships and eight seconds. Other forges and
unlinked pull requests show an explanation. Status and live details refreshes
never fetch the graph.

The Effort column shows the effective reasoning effort known for the current or
most recent run, also exposed as `effort` in `/status.json`. Codex app-server
reports the effort used for its turn, Pi RPC reports its thinking level, and CLI
adapters report explicit effort options. Unknown effort and older run records
show `—`; the bot does not guess an agent default.

The Model column shows the model known for the current or most recent run.
Codex app-server leaves the model unknown in live status and completed history,
even when a thread start/resume reply includes it or the invocation explicitly
selects a model. Pi RPC reads the live model through `get_state`. Claude reads
its session record after a run. Antigravity reports the requested model or
the current model from its ACP session. A dash means
no model was available.
The JSON snapshot includes `model` as a nullable field.

`GET /role` shows the initial and follow-up prompt templates for the default,
planner, orchestrator, navigator and reviewer roles using example comments and placeholder values. The human
role receives notifications and has no agent prompt. The same templates and
role descriptions are available at `GET /role.json` and in `M-x forge-bot-role`.

`GET /statistics` counts prompt tokens billed by agent runs and the part served
from the provider's prompt cache. The overview divides total cached tokens
by total prompt tokens to show the overall cache hit rate. The tables break
down usage by model, agent user, repository and thread. Agent user totals
combine all models and repositories. Sessions without a recorded agent user
appear under `—`. In `GET /statistics.json`, the `agent_users` array contains
`[user_id, usage]` pairs with `null` for a missing user ID.

Like the status page, the tables cover only threads retained under
`[session] retention_secs`. Runs without usage reports count as runs but add
no tokens. Runs without a recorded model appear as `unknown`. Output tokens
are not recorded.

The [Emacs package](forge-bot.el/README.md) provides thread status and run
history, token statistics, role templates, a notification inbox, and operator
controls in Emacs.

### Runtime state

The gateway stores runtime state in `forge-bot.db` under `[session].dir`
(overridden by `FORGE_BOT_SESSION_DIR`). It upgrades existing SQLite databases
automatically. If the database is missing, the gateway starts empty and
ignores any old JSON files. See [upgrade, backup, restore and rollback](deploy.md#state-upgrades-and-recovery)
before replacing an older installation.

Idle and zombie threads are kept for `[session] retention_secs` (default seven days).
Eviction removes its history and token statistics. A thread with a run in
flight or a mention waiting is never evicted. Set `retention_secs = 0` to keep
every thread forever.

### Idle reminders

If an assigned Forgejo issue or an open PR still needs work after 60 seconds
without a queued or running agent, forge-bot asks the last agent to continue.
The check runs even with polling off. Enable comment webhooks or polling so
the reminder reaches the queue. Give the recipient read access and configure
a different agent with a token that can post comments. A missing credential,
uncertain read or unresolved dependency defers the reminder.

Set `[session] idle_timeout_secs` to change the interval or use `0` to disable
the check. The default `idle_mention_limit = 3` allows three reminders, each
after a full quiet interval. A new authorized request resets the count.
Reminders, their runs, status replies and restarts preserve it. After another
interval, forge-bot stops and queues one warning if [desktop pet alerts](#desktop-pet-alerts)
are configured. A limit of zero goes straight to the warning. See the
[workflow rules](WORKFLOW.md#idle-reminders) for eligible work.

## Human notifications

Post routine progress, checks and initial results without mentions.
When replying to a follow-up from the first configured `role = "human"`
account, mention that account in the reply.
The gateway records the mention as a notification without routing another agent run.

`GET /notifications` is a small web page that turns those notifications into
browser system notifications. Pick the human account, grant notification
permission, and click **Enable notifications**. Web push is the default
transport. Configure a stable VAPID key and contact URI to enable it:

```sh
umask 077
openssl ecparam -name prime256v1 -genkey -noout -out vapid.pem
```

```toml
[notifications]
transport = "web_push" # default; use "polling" for page-only delivery
vapid_private_key_path = "/etc/forge-bot/vapid.pem"
vapid_subject = "mailto:operator@example.com"
```

Keep the key private, readable by the bot, and stable across restarts. The public
key is derived automatically; no push-service account registration is needed.
A subscribed browser receives encrypted notifications through its push service
even when the page is closed. The worker opens the forge comment on click.
Subscriptions are stored with mode `0600` in
`[session].dir/forge-bot.db`; persist that directory across deployments.
Changing the selected human rebinds that browser subscription. **Disable web
push** removes it from the server and browser; **Enable notifications** subscribes
again. After replacing the VAPID key, disable and re-enable existing subscriptions.

The configured transport is authoritative. With `transport = "polling"`, keep
this page open to deliver system notifications from the notification log every
five seconds. With `transport = "web_push"`, only push events deliver real
system notifications; page polling refreshes the log without displaying them.
Missing VAPID configuration, failed subscriptions, expired subscriptions, and
provider failures do not switch to polling delivery. The page reports missing
configuration and subscription errors; configure the key and contact URI and
click **Enable notifications** to repair the subscription. **Disable web push**
unsubscribes without enabling polling delivery.

Web Push receipts persist in browser Cache Storage (bounded to 2048 entries),
so repeated push events and worker restarts do not cause duplicate displays.
Push delivery uses a bounded queue and a one-day TTL; failed sends remain in
the page log, and expired (404/410) subscriptions are removed. Pending push sends
are not durable across server restarts. Test notifications explicitly request a
fresh browser display in either mode.

Only the exact hosts `fcm.googleapis.com`, `updates.push.services.mozilla.com`,
and `web.push.apple.com` are accepted by default; `[notifications] push_hosts`
can replace that allowlist for another trusted service. Redirects are disabled.
The notification APIs, including subscription registration, follow the existing
unauthenticated notification-page access model: restrict them to trusted users
with your reverse proxy before exposing the page publicly.

Desktop browsers use the page directly. Android and iOS browsers reject the
`Notification` constructor and require
`ServiceWorkerRegistration.showNotification`, so the page registers a small
service worker (`/notifications/sw.js`, scope `/`) and prefers
`showNotification` when it is available. Each notification carries a large
`icon` (`/notifications/icon.png`) and a monochrome `badge`
(`/notifications/badge.png`), because Android shows the badge in the status
bar and some OEM builds will not surface a notification without them. The page
also links a web app manifest
(`/notifications.webmanifest`, `display: "standalone"`) and the
`apple-mobile-web-app-capable` metadata, so "Add to Home Screen" installs a
notification-capable app rather than a bookmark that reopens in the default
browser. Service workers only run in a secure context, and notification
permission is per-origin:

- serve forge-bot over **HTTPS** (or `localhost` during development), and
- on **iOS 16.4+**, add the page to the **Home Screen** first, then open it from
there and grant notification permission. Safari tabs cannot receive these
notifications.

If the page is served behind a **private CA**, mobile browsers refuse to
register the service worker with an SSL certificate error until the device
trusts that CA. Set `[notifications] ca_cert_path` to the CA certificate file
and the page shows a **Download CA certificate** link
(`/notifications/ca.crt`) so the device can install it; the link is only
rendered when the file exists.

On Android 13+ the site permission is separate from Chrome's own OS-level
notification permission. If the page reports "Test notification accepted by the browser" but no
notification appears, enable Android **Settings → Apps → Chrome →
Notifications** and check Do Not Disturb / battery restrictions; `showNotification()` can
resolve even when the platform drops the notification.

The page's **Run diagnostics** button re-checks the same state
(`isSecureContext`, `Notification.permission`, the Permissions API, the service
worker registrations/controller and a live `showNotification` result) and
uploads the report with `POST /notifications/diagnostics`; operators can read it
with `GET /notifications/diagnostics`. These checks cover browser state, not
Android notification permissions or channels. The page keeps delivery feedback
separate from polling status and provides Android settings instructions below
the controls. Polling-only mode calls `registration.showNotification` directly;
Web Push events use worker receipts to avoid duplicate delivery. Diagnostics
report which path is selected, and test notifications always make a fresh direct display request.

The cursors are kept per human account, so switching accounts does not hide a
recipient's pending notifications, and a server restart is detected through a
per-process generation that resets stale cursors instead of skipping the new
entries. In polling mode, a cursor only advances once an entry has actually been handed to the
browser (`showNotification` resolved) — a missing permission or a rejected
display keeps it pending and retried, instead of consuming it silently. The
page shows the current permission/error state and a **Send test notification**
button for troubleshooting. The notification log is in memory and bounded (the
newest 1024 entries); the forge comment that mentioned the human remains the
durable record.

### Desktop pet alerts

The optional [pet](https://forgejo.shylockhg.me/shylock/pet) integration posts
a speech bubble through its local alert API in addition to the browser
notifications. With a pet URL configured, it alerts when an agent mentions
a configured human and when open work exhausts its idle reminders. The idle
warning includes the agent, count and item link. Alerts for finished or
failed agent runs are opt-in.

```toml
[pet]
url = "http://127.0.0.1:47831" # pet API base; .../v1/alerts is also accepted
# token = "..."                # if the pet runs with PET_API_TOKEN
timeout_secs = 5
ttl_seconds = 30
notify_runs = false # set true to also alert on every run result
notify_humans = true
```

Leave `url` empty (the default) to disable the integration. The token is sent
as `Authorization: Bearer <token>` and is never logged. `FORGE_BOT_PET_URL` and
`FORGE_BOT_PET_TOKEN` override the file. Alerts are queued and delivered in the
background with redirects disabled; a stopped or unreachable pet is logged and
does not affect the webhook, agent run, reply, or `/notifications` log. The pet
opens the source comment when you click the bubble. Forge-bot sends the link
in the alert's `url` field and reserves the body for the message or run summary.
If `base_url` points to an internal service, set `web_url` to the browser-facing
base URL alongside `base_url` in the top-level `[forgejo]` table. The link keeps
the comment fragment.
Missing or invalid HTTP(S) links leave the bubble dismissible without a link.

## Trigger syntax

```text
@agent fix the failing test          # default agent
@agent --agent=codex --model=gpt-6.1-sol --effort=high refactor this module   # pick an agent explicitly
@agent --agent=agy fix the build            # Antigravity CLI
@agent --agent=pi-rpc review the diff       # any configured adapter
```

#### Upgrading from one-shot adapters

- Replace `pi` with `pi-rpc` in user settings and `agent_sequence`. Move Pi settings
  to `[pi_rpc]` and remove `[agents.pi]`. Rename `dangerously_skip_permissions`
  to `approve`. Set `approve = false` to omit `--approve`. The old key is
  accepted as an alias, so use only one of the two names.
- Remove Kimi (including Wire) and custom command tables. Choose a supported
  adapter for any users or fallback sequences that referenced them.
- Remove `prompt`, `output_format` and one-shot `args`. Codex accepts only
  `-c` or `--config` overrides for `model_provider`, `model_providers.*` and
  `model_catalog_json`. These also apply during catalog discovery.
- Executable overrides must implement the selected protocol. Upgrade older
  CLIs before switching. Protocol startup failures no longer retry in print
  or exec mode. Obsolete backend configuration fails at startup.

#### Capacity fallback

Automatic fallback is enabled by default. To keep each job on its selected
agent even after a startup failure, quota limit or other error, edit the
existing `[capacity]` table in `forge-bot.toml`.

```toml
[capacity]
fallback = false
```

Run `forge-bot --config forge-bot.toml check` and look for
`automatic fallback: disabled`. Restart the service to apply the change.
This setting applies to all users. Explicit agent selection, retries within
the selected adapter and cooldown tracking still work.

When a provider reaches capacity, the default fallback order is `codex` →
`agy` → `pi-rpc` → `claude`. Authenticate `agy` interactively once before using it
through the bot.

An agent that hits a capacity limit is skipped for a cooldown as an automatic
fallback, but the requested (or default) agent is always tried
first, even while it is cooling down: the quota may have reset, and a
successful run clears the mark. This is why a thread can still be answered by
`codex` immediately after an earlier capacity notice. When a failed response
includes an explicit retry interval or reset time, that sets the cooldown;
times without a timezone use the bot host's local timezone. Otherwise,
`[capacity] cooldown_secs` is used for quota/rate limits (default five hours).
Explicit model/server overload uses `overload_cooldown_secs` (default 60 seconds),
so temporary model contention does not disable the adapter for five hours.
When a capacity-limited run ends without a fallback, the failure reply says
whether it hit a capacity limit or the model/provider was overloaded.

For other failed runs, the bot reports recognized causes such as a disconnected
response stream, a timeout, an unsupported effort level, or a turn stopped by
Codex’s cybersecurity policy. Navigator includes the policy reason and job ID
in both the parent and child halt notices. If retrying could duplicate work,
the reply asks you to check what the agent already did.
For an unfamiliar error, use the job ID in the reply to find the full error
in the server logs. Raw provider errors stay in the logs and run history.

The example config sets `agent_sequence = ["codex", "agy", "pi-rpc", "claude"]`
at the top level. Use registered adapter names; `agy` is Antigravity
and `claude` is Claude Code. An explicit `@agent --agent=<name>` runs first even if it
is absent from the sequence. Agents not listed are not tried as fallbacks.
Keep the space before `--agent` so Forgejo renders `@agent` as a clickable
mention. Colon selector forms are no longer accepted.

Leading `--agent=`, `--model=`, `--effort=` and `--ascension=` options may appear in any
order. The last repeated option wins. Model IDs are passed through exactly;
effort can be `low`, `medium`, `high`, or `xhigh`. Codex and Pi RPC also accept
`max`, `ultra`, and `persistent` when supported by the selected model. Pi checks
its active model’s native levels and can also enable `persistent` through the
Astra extension. If Pi cannot confirm the requested effort, the task is not sent
and the previous effort preference is preserved.
Explicit agent, model, and effort choices override configured and admin defaults
and are remembered for later calls to the same bot in that conversation,
including a PR whose description closes/fixes/resolves or addresses the issue.
These choices survive restarts and are isolated by bot user and forge. Unrelated
issues and PRs keep their own defaults. A new explicit choice updates the
conversation. Switching adapters clears the previous adapter's model and effort.
Capacity fallbacks and agent-reported settings never replace the saved choice.
A conversation saved before effort inheritance existed recovers the effort of
its most recent run from the same adapter once. That recovered value is a
lower-priority fallback: admin settings override it, a known explicit choice
still wins, and it never borrows an effort from a different adapter.
An explicit or remembered model pins execution to the selected
adapter: failures and capacity limits do not try other adapters, which could
interpret that model ID differently. Model IDs are not expanded from aliases;
use the exact ID supported by the selected adapter and account.
Options end at the first instruction word or unknown, empty, or invalid option;
that text remains part of the instruction. Options on subsequent lines are
instruction text. Model and effort are passed through the agent's CLI or RPC
interface, without adding settings instructions to the task prompt.
A follow-up with inline settings queues a new turn rather
than steering a turn with different launch settings. An adapter without effort
support fails an explicit effort request instead of silently ignoring it.

To run another task on the same issue, post a comment such as
`@agent --repeat check the latest build` to the default agent. Use `--repeat`
once, without a value, among the leading options. It starts a fresh agent
conversation and asks the agent to leave the issue open, using an ordinary
issue link in any PR. The run does not trigger idle reminders. Later comments
continue the new conversation. Saved launch choices and run history remain
available. If an agent is already running on that issue, forge-bot reports
the conflict and skips the request. Post a new comment once the run finishes.

Use **Ascension** to shift reasoning effort by a signed number of levels.
For example, `@agent --ascension=+1 --effort=medium investigate` runs at
`high` and remembers `medium` as this agent's baseline. A reviewer starting at
`low` on the linked PR runs at `medium`. A later `--ascension=-2` replaces
the offset. Use `@agent --ascension=+0 retry` or `--ascension=-0` to clear it.
The sign and at least one decimal digit are required. The parser also accepts
`--ascention` as an alias for `--ascension`.

The default agent, reviewer and planner each shift their own baseline once
per run. The baseline comes from inline or remembered effort, then applicable
admin settings, then recovered effort, then a known adapter default. The
ordered levels are `low`, `medium`, `high` and `xhigh`, followed by `max` and
`ultra` on Codex. Shifts stop at either end. Pi RPC uses only the levels from
`low` through `xhigh` that the active model supports. It starts with the
unshifted effort and restores it after the prompt so retries use the same
baseline. Other Pi levels, Codex's `persistent` mode, unknown defaults and
adapters without effort support stay unchanged.
Ascension leaves model selection alone.

The issue and its linked PRs share the offset across roles and restarts.
Queued jobs keep the value they received. Changing it starts a new turn.
Orchestrator and Navigator carry the offset to child issues without
changing their own effort. Each child then has its own setting. For a
separate PR without a known issue link, include the signed option in the
handoff. A comment that simply references another issue inherits nothing.

Start a comment or description with the agent's full login, followed by
any forge-bot options and then the task. Matching is case-insensitive.
A handle in prose, code or a later paragraph cannot start a run. For
example, `@agent --effort=high check setup` selects high effort, while
`@agent check --effort=high` passes the option as task text. Comments
addressing multiple agents are still rejected. Self-mentions are ignored
except for authorized orchestrator handoffs.

## Security

- Webhook serving requires a nonempty secret for every configured forge. Missing
  or empty secrets reject deliveries. Use `forge-bot poll` for polling without a
  webhook listener.
- In repositories covered by `[policy]`, a signed Forgejo Actions failure
  on the current PR head can [notify the PR creator](doc/forgejo-webhook.md#automatic-ci-work-and-stale-pr-mentions).
  Human creators must be listed in `allowed_users` and receive a notification
  only. Configured agent creators receive a mention in their own conversation.
  Ignored users are excluded.
  Only list authors whose code you trust to run with bot credentials,
  including on fork PRs. Review the
  [upgrade instructions](deploy.md#upgrading-automatic-pr-work) before restarting.
- Description edits authorize the event sender, and missing edit actors are rejected.
- With both allowlists empty and `allow_all = false`, only configured agents
  can mention peers. A reviewer can request a rebase from an agent creator.
  Human requests, automatic CI recovery and automatic merges stay disabled.
- Unconfigured forge bot logins are ignored automatically; configured accounts
  may invoke peers. Only orchestrators can address themselves on a linked child issue.
- Agents receive a scoped forge token plus `FORGEJO_URL`/`FORGE_TOKEN` in their
  environment. They are *not* given an administrator token; grant only the
  scopes needed to comment and push.
- Workspace Git commands use an environment-backed credential helper. Tokens
  never enter Git arguments or remote URLs; configured credential-store
  helpers are disabled for these commands, and errors redact token values.
- `workspace.enabled = false` runs agents in an empty directory and lets them
  access the forge themselves.
- Status pages, details/live output, and notification APIs have no authentication.
  Protect all non-webhook routes with reverse proxy authentication or keep the
  listener internal. Requests, rendered prompts and agent output can contain
  sensitive data. Webhook signatures do not protect these routes.

## Project layout

```text
src/
├── agent/          # Agent trait + Codex/Antigravity/Pi RPC/Claude adapters
├── forge/          # ForgeAdapter trait + Forgejo/GitHub/GitLab
├── session/        # scheduler, workers, session/job persistence
├── webhook.rs      # axum HTTP routes
├── config.rs       # configuration
├── location.rs     # URL → normalized ForgeLocation
├── mention.rs      # @agent parsing
├── policy.rs       # authorization
├── pet.rs          # optional desktop pet alerts
├── workspace.rs    # checkout management
├── forge_api.rs    # posting comments back
└── main.rs         # CLI entry point
```

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
./contrib/coverage.sh --fail-under-lines 95
```

The test suite covers URL parsing, mention extraction, HMAC verification,
payload normalization for all three forges, policy decisions, session
persistence, the dispatcher, and an end-to-end signed webhook flow.

Prompt tests compare rendered text with [Insta](https://insta.rs/) snapshots
in `src/agent/snapshots/`, `src/session/snapshots/` and `tests/snapshots/`.
Run `cargo test --locked --lib agent::prompt` for the renderer. After an
intentional prompt change, run `cargo insta test --review` with
[`cargo-insta`](https://insta.rs/docs/cli/) to review changes across the
full suite. Commit the accepted `.snap` files with the change.

CI runs a single `test` job: it checks `cargo fmt` and `cargo clippy` first,
then runs the whole suite once through `cargo-llvm-cov` (so the tests are
validated and covered in a single pass) and posts the result as a comment on the
pull request, updating the same comment on every push via
[`contrib/coverage-comment.sh`](contrib/coverage-comment.sh).

## Dependency updates

[Renovate](https://docs.renovatebot.com/) keeps the Cargo crates, the pinned
Rust toolchain and the GitHub Actions used by CI current. The policy lives in
[`renovate.json`](renovate.json): non-major Cargo updates are grouped into one
pull request, while major updates and toolchain/action bumps stay separate, and
lock-file maintenance is enabled.

Forgejo has no hosted Renovate app, so
[`.github/workflows/renovate.yml`](.github/workflows/renovate.yml) runs the
Renovate CLI on the self-hosted runner every Monday and on manual dispatch. It
needs a repository Actions secret named `RENOVATE_TOKEN`: a Forgejo token owned
by a dedicated account. Renovate authenticates with the token through
`/api/v1/user` and creates both pull requests and the Dependency Dashboard via
the API, so the token needs the `write:repository`, `read:user`, `write:issue`,
and `read:organization` scopes. The account must have push access to this
repository and a configured full name and email. See Renovate's
[Forgejo authentication requirements](https://docs.renovatebot.com/modules/platform/forgejo/#authentication).
Until that secret is set the job logs a notice and exits without doing anything.

## Research notes

Measurements that informed the design live under [`doc/`](doc/):

- [Planning and independent review](doc/agent-roles.md) — review handoffs in
  28 Forgejo PRs and when to ask the default agent for a plan.
- [`doc/kvcache-hit-rate.md`](doc/kvcache-hit-rate.md) — prompt/KV cache hit
  rate of the Codex and Pi sessions forge-bot invokes, with the reproducer
  [`contrib/analyze-kvcache.py`](contrib/analyze-kvcache.py).

## Introducing forge-bot

Recommendation posts for sharing the project:

- [English](doc/posts/recommend-forge-bot.en.md)
- [简体中文](doc/posts/recommend-forge-bot.zh-CN.md)
