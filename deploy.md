# Deploying forge-bot

forge-bot turns `@<bot>` mentions into agent runs. A mention can be discovered
two ways:

| Trigger | Needs |
| --- | --- |
| **Webhook** (preferred) | Repository owner/admin to register the hook |
| **Poller** (fallback) | Read access only |

Both feed the same pipeline (mention → policy → queue → agent → reply). The
supporting files live in [`contrib/`](contrib/):

| File | Purpose |
| --- | --- |
| `config.example.toml` (repo root) | Annotated config, per-user by default |
| [`doc/forgejo-webhook.md`](doc/forgejo-webhook.md) | Hook scopes, events and API examples |
| `contrib/forge-bot.system.service` | systemd **system** unit |
| `contrib/install-system.sh` | Install the root-owned system service and per-user executor |
| `contrib/forge-bot.env.example` | Environment/secret template |
| `contrib/detect-repo.sh` | Print `owner/repo` for the current git remote |
| `contrib/register-webhook.sh` | Create the Forgejo webhook via the API |
| `contrib/test-webhook.sh` | Send a signed test delivery |

**Secrets are never stored in this document or the config.** Supply the token
and webhook secret through the environment or the `0600` env file.

---

## 1. Build

```bash
cargo build --release
cargo test --all
```

## 2. Configure

```bash
cp config.example.toml forge-bot.toml
$EDITOR forge-bot.toml
```

The important fields:

* `mention`, `agent_sequence` (codex is the first choice by default; the
  `pi-rpc` pool is the default Pi fallback and persists its sessions. Set
  `agent_sequence = ["pi-rpc", "codex", "agy", "claude"]` to change the order.
  See the [migration notes](README.md#upgrading-from-one-shot-adapters) for old configurations.)
* `[forgejo]` `base_url`, `bot_username`;
* `[policy]` `allowed_users` and `allowed_repos`. With both lists empty and
  `allow_all = false`, human requests, CI recovery and automatic merges
  stay disabled. Forgejo controls where configured agents can mention peers.
* `[pi_rpc]` TTL, timeout, model/provider, and
  `no_session = false` to persist conversations. The pool has no size limit of
  its own. `[session] workers` sets the total agent count. Reuse requires the
  same thread directory, workspace, user and model. Even with
  `session_per_conversation = false`, a process cannot switch mounts.
* `[poller]` `enabled = true` for the webhook-less fallback. With an empty
  `repositories` list the bot polls **every repository visible to its token**
  and refreshes that list every `discover_interval_secs`, so repositories
  created later are picked up automatically. Set `repositories = ["owner/repo"]`
  to restrict polling.

When a mention is found in a repository the bot cannot act on, it replies
`Permission Deny of <forge>` if it is still allowed to comment; if Forgejo also
denies commenting, the rejection is logged (nothing else can be delivered to
that thread).

Secrets come from the environment (or an `EnvironmentFile`):

```bash
export FORGEJO_TOKEN=...            # scopes: write:issue, write:repository
export FORGEJO_WEBHOOK_SECRET=...   # openssl rand -hex 32
```

Validate:

```bash
./target/release/forge-bot --config forge-bot.toml check
```

## 3. Register the webhook

The helper uses the login saved by `fj` (Forgejo CLI 0.7 on Linux), plus
`jq` and `curl`. The default **user-level** hook covers every repository
owned by that account. The bot's runtime credentials are separate.

```bash
export FORGEJO_URL=http://127.0.0.1:3000
fj --host "$FORGEJO_URL" auth add-token  # once, with write:user
export FORGEJO_WEBHOOK_SECRET=...
./contrib/register-webhook.sh
```

Use `SCOPE=repo` (with `REPO`, defaulting to the current git remote) for a
single repository, `SCOPE=org ORG=...` for an organization, or `SCOPE=system`
for the whole instance. See [`doc/forgejo-webhook.md`](doc/forgejo-webhook.md).
Then set `[poller] enabled = false`. If Forgejo refuses to deliver to loopback,
add `127.0.0.1` to `[webhook] ALLOWED_HOST_LIST` in `app.ini`, or keep the
poller enabled instead. A collaborator token cannot create hooks — use the
poller in that case.

For automatic fast-forward merges, keep the helper's
`pull_request_review_approved` subscription and the `pull_request` event
for merge reconciliation. Polling alone does not start merges. The
configured reviewer's token needs read access to PRs, reviews and branches,
permission to merge into the base branch and permission to close linked
issues. Enable fast-forward-only merges in the repository settings.
When upgrading, check for existing native auto-merge schedules and cancel
any that could follow a push. Redeliver the approval for each affected PR
to start [SHA-pinned retries](doc/forgejo-webhook.md#events).

For [stale PR mentions](doc/forgejo-webhook.md#automatic-ci-work-and-stale-pr-mentions),
keep `push` and `issue_comment` enabled and give the reviewer permission to
post PR comments. The default agent needs API access to read PRs for branch
updates and CI recovery.

For CI recovery, keep `action_run_failure` and `issue_comment` enabled.
Give the default agent permission to read and post PR comments. For PRs
it creates, a separate agent must post the request because self-mentions
are ignored. Give that account its own token and comment access. Forge-bot
prefers a reviewer when available.

### Upgrading automatic PR work

Before restarting, remove `auto_allowed_repos` and `auto_allowed_pr_authors`
from `[policy]`. Forge-bot ignores these keys, including old restrictions.
Review `allowed_repos`, `allowed_users`, `ignored_users` and the configured
agent logins. Adding a person to `allowed_users` also permits their mentions.
With only `allowed_users` set, CI recovery covers every repository that
sends events. With both lists empty, CI recovery stays off.

**Review webhook scope, polling targets and agent account permissions.**
Configured agents can hand off work even outside `allowed_repos`. This
includes a reviewer asking an agent creator to rebase an approved stale PR.
Forgejo controls access to the repository and permission to post.

**Existing signed hooks can start automatic work on the next delivery**,
even if both old lists were empty. The registration helper subscribes to
`action_run_failure` and `push` by default. Remove `action_run_failure` from
the hook to disable CI recovery. With a reviewer configured, approvals and
PR updates can also trigger stale checks independently of pushes. See the
[webhook guide](doc/forgejo-webhook.md#automatic-ci-work-and-stale-pr-mentions)
for the full eligibility rules.

## 4. Start

forge-bot runs as a root-controlled system service and executes every agent as
the `[users.*].host_user` it is addressed as. The gateway forks natively, moves
the child into a per-run cgroup v2 and drops to that account before `exec`;
there is no external `systemd-run` or `systemctl` process.

```bash
sudo cargo build --release
sudo ./contrib/install-system.sh
$EDITOR /etc/forge-bot/forge-bot.toml    # configure the [users.*] accounts
sudo systemctl restart forge-bot
```

The installer creates `/etc/forge-bot`, `/var/lib/forge-bot/state`
(mode `0700`, root-only), and `/var/log/forge-bot`, installs the unit as
`/etc/systemd/system/forge-bot.service`, and leaves the config/env files for the
operator to edit. The unit points `FORGE_BOT_SESSION_DIR` at the state path so
state survives a restart. Checkouts are not kept under `/var/lib`: each explicit
`[users.*]` run checks out directly in its `host_user`'s home. Before starting,
create the non-root accounts named in
`host_user` and add at least one `[users.*]` table. The executor rejects unknown
accounts, root and different account names with the same UID at startup.
Multiple agents can use the same `host_user` if they can share files and
permissions. Each gets its own checkout. The executor passes secrets in the
child's environment rather than on a command line. The host must mount cgroup v2 at
`/sys/fs/cgroup` (`forge-bot check` verifies the cgroup root; whole-cgroup
cancellation needs `cgroup.kill`, Linux 5.14+). Agents are normal processes for
their account and can run external commands with that user's permissions; run
`loginctl enable-linger <host_user>` if an agent also needs a user D-Bus or
`systemctl --user` session.

Authenticate each agent CLI as its configured `host_user`. Signing in as root
or as the gateway operator does not authenticate another Linux account, and
the gateway does not inherit provider credentials from the operator's shell.
For Claude, an administrator can run these commands outside the service
sandbox (replace `reviewer` and the binary path with the installed account/CLI):

```bash
sudo -u reviewer -H /usr/bin/claude auth login
sudo -u reviewer -H /usr/bin/claude auth status
```

Repeat provider setup for every CLI that may run as a fallback. A Forgejo
token only grants forge access; it does not authenticate a model provider.

Each run is isolated by identity: the addressed user's `token` is used for the
agent environment and gateway replies, the checkout is rooted in the addressed
user's `host_user` home (for example, `<home>/forgejo__<repository-hash>-<number>`), and
job/session/backend-session keys are
namespaced by `user_id`. Set a `token` on every non-default user; the default
user falls back to the global `[forgejo] token`. `agent_model` applies only to
the user's configured adapter (or the registry default when omitted); other
adapters keep their own model defaults. Cancelling a run writes `cgroup.kill` to stop the whole run
cgroup.

### Scratch storage

The gateway creates `/tmp/forge-bot-scratch` as root with mode `0711`.
If the startup write probe or a process's scratch allocation fails with
`ENOSPC` or `EDQUOT`, the gateway retries once under `/var/tmp/forge-bot-scratch`.
This helps when `/tmp` is a full tmpfs and `/var/tmp` has separate capacity.
It does not move running processes or retry failed commands.

Keep both parents root-owned with the sticky bit when shared. Both locations
must pass the same ownership, mode and path checks before use. A permission
or safety failure does not trigger a retry. Inspect conflicts without
following symlinks:

```bash
stat -c '%F uid=%u mode=%a %n' -- /tmp/forge-bot-scratch /var/tmp/forge-bot-scratch
```

The fallback may not exist yet. Expect UID `0` and mode `711` for each
existing scratch root. A private directory with UID `945` and mode `700`,
for example, belongs to another account. Leave it intact until its owner
has identified its contents and arranged to relocate it safely.
Do not change permissions or ownership to make an unknown entry pass the check.
Once the path is free, restart the gateway to create its own root.

Each agent user's conversation gets a `0700` directory under the selected
root. A linked PR uses the issue's directory. A thread stays on its original
filesystem even when space becomes available on the primary. Space is
charged to that filesystem, including memory when it is a tmpfs.

Thread directories are scoped to the configured forge endpoints. For
Forgejo and Gitea, both the API base and public web base count, including
installation subpaths. Changing either base starts a separate set of
directories. The gateway leaves other instances and older records with
no instance identity untouched. Inspect those separately after migration.

Each turn invalidates earlier closure checks. A fresh lease can recover an
empty marker or a missing directory under an exclusive lock. Unexpected
contents, ownership changes and replaced directories require inspection.

The gateway needs Linux mount namespaces, `CAP_SYS_ADMIN`, `open_tree` and
`move_mount`. Before dropping privileges, it mounts the pinned directory at
`/tmp` in each agent and workspace helper's private namespace. A setup failure
stops the launch. `TMPDIR`, `TMP` and `TEMP` point to `/tmp`. This isolates
temporary paths. Processes sharing a UID still share account permissions
and can access other paths. Keep persistent work in the checkout.

The gateway checks the forge after turns, on Forgejo issue closure, at
startup and every 15 minutes. Cleanup requires a verified closed issue
or standalone PR, no queued or active turns, an idle account cgroup and
an unlocked, matching gateway record. Unavailable state or nested mounts
defer cleanup. A pooled Pi client holds its directory until exit or eviction
after `[pi_rpc] idle_ttl_secs` of inactivity. Commands outside conversations
retain per-process scratch and recovery after the cgroup empties.

### Shared temporary files

At startup and daily thereafter, the gateway separately checks direct
children of a root-owned sticky `/tmp`. The default `[executor]` setting
`tmp_retention_secs = 604800` requires seven days since the last access,
modification and inode status change of **every** entry. Set it to `0` to
disable only this sweep. Scratch, workspace and session cleanup remain
independent. The sweep excludes their storage and containing directories
and does not scan `/var/tmp`, account homes or home caches.

Use dedicated agent accounts. Ownership also covers files that other
software writes under the same UID. Only regular files and directories
owned throughout by one configured non-root agent UID qualify. Human
accounts, ambiguous mappings, links, special files and mounted trees are
excluded. To bound resource use, the gateway skips trees extending more
than 128 levels below a direct child. For bind mounts at or below managed
storage, the sweep protects both the visible path and the backing directory,
including their top-level containers in `/tmp`. If a mount exposes all of
`/tmp` under managed storage, the gateway skips the entire sweep.
The gateway rechecks process UIDs in `/proc` and the account's
`cgroup.events` before committing each top-level removal. Live agents,
Git commands, idle pooled Pi clients and unreadable activity information
defer cleanup.

If a sweep stops partway through, the next sweep checks unlocked private
`/tmp/.forge-bot-tmp-*` directories. Each move keeps the original filename
in a directory named with its verification state, parent inode, owner UID,
device and inode. The gateway retries `verified-*` entries after checking
identity, remaining contents and account activity again. It retains and
logs unverified moves (`pending-*`), unknown entries and identity mismatches
for manual inspection. Check the gateway log for these paths and removal
counts.

## 5. Verify

```bash
curl -s http://127.0.0.1:8080/healthz                  # ok
FORGEJO_WEBHOOK_SECRET=... ./contrib/test-webhook.sh   # signed delivery
```

Then post `@<bot> reply with pong` from an allowed user and check that a reply
comment appears. The first mention spawns a `pi --mode rpc` agent; later
mentions reuse it while it is idle.

## 6. Operations

* **Logs**: `journalctl -u forge-bot -f`, or the mirrored file
  `/var/log/forge-bot/forge-bot.log`.
* **State** is in `/var/lib/forge-bot/state/forge-bot.db` by default.
* **Upgrade** using the steps below.
* **Uninstall**: stop and remove the unit/binary/config/state.

### State, upgrades and recovery

The gateway stores sessions, individual run attempts, pending jobs, Navigator
checkpoints, conversation preferences, adapter session IDs, operator settings,
polling cursors, event receipts and push subscriptions in `forge-bot.db`.
`FORGE_BOT_SESSION_DIR` overrides `[session].dir`. The packaged unit uses
`/var/lib/forge-bot/state`. Use persistent local storage with SQLite locking
and enough free space for the database, its write-ahead log (WAL) and any
legacy files. SQLite is embedded. Run one gateway per state directory.

Keep the directory private and writable by the service account. The database
is created with mode `0600` and can contain prompts and push credentials.
Treat backups as secrets. Live output and running agent processes are
transient. Back up the configuration, VAPID key and any required agent-native
data separately.

**Upgrade from JSON**

1. Pause incoming deliveries and let active jobs finish if possible. Stop the
   old gateway, including any standalone poller. Save the old binary, configuration
   and a private copy of the entire state directory, including recovery markers.
   If Web Push was enabled with a `~/` path, also back up the literal
   `~/…/push-subscriptions.json` under the old gateway's working directory.
   The old push service treated `~` as a directory name. Use the same working
   directory for migration. If the literal and expanded files differ, the
   import stops until you reconcile them.
2. Install the new binary with the same state directory. Start the service.
   The first `serve` or `poll` creates the schema and imports the legacy state
   in one transaction. A fresh directory starts empty. Existing JSON files
   are left untouched. The committed schema version prevents a second import.
3. Check the service log, pending work, `/status`, `/statistics` and the admin
   settings before resuming deliveries. With recovery enabled, unfinished jobs
   can start immediately. If import fails, the log identifies the failing
   input. Stop the service, repair or restore the input and restart. An
   interrupted migration can be retried without removing the database.

**Failed run updates**

After three failed attempts to record a run start, the gateway queues the
job at the front of its conversation and retries automatically. Other
conversations can use the worker while it waits. Repair the database or
cancel the queued work. Do not resend the request.

After a run finishes or an agent accepts a follow-up, the gateway retries a
failed database transaction twice. If all attempts fail, it logs the job ID
and warns the thread. For an ordinary job it tries to archive the queue row
as `done` while retaining its receipt. A separate retirement timestamp keeps
that attempt out of active work even when its result could not be saved.
If both Navigator halt checkpoints fail, a terminal run record limits
recovery to cleanup. Check the agent's actual work before
resending anything. If archival also failed, pause deliveries and reconcile
the pending job with the gateway stopped before restarting with recovery
enabled. A pending row can run again.

**Backup and restore**

For an offline backup stop the gateway and copy the whole directory, including
any `forge-bot.db-wal` and `forge-bot.db-shm` files. For a live database backup,
use the SQLite backup API. For example, run these commands as the service
account with a recent SQLite CLI and a new path in a private backup directory.

```sh
umask 077
sqlite3 /var/lib/forge-bot/state/forge-bot.db ".backup '/secure/backup/forge-bot.db'"
sqlite3 /secure/backup/forge-bot.db 'PRAGMA integrity_check;'
```

Expect `ok`. Copying just the main database during operation can omit committed
transactions. To restore, stop the gateway, set the current directory aside
and restore the complete offline copy or the standalone backup into a clean
state directory. Restore ownership and permissions. Never mix a restored
database with another snapshot's WAL or shared memory files. Check queued
jobs and forge activity since the snapshot before restarting. Older snapshots
can replay work completed after the backup.

**Rollback**

Stop the new gateway and save its current state separately. Restore the old
binary, configuration and pre-upgrade directory together. The preserved JSON
represents the upgrade point. Changes since migration exist only in SQLite.
Reconcile completed work, event receipts and outstanding jobs with the forge
before allowing the old queue to run. For a later upgrade, start from the
current legacy directory without the previous SQLite snapshot. Removing the
database from a running installation risks importing stale JSON again.

## 7. Troubleshooting

| Symptom | Fix |
| --- | --- |
| Hook creation says *"owner or admin write"* | Token is only a collaborator. Use an owner token or the poller. |
| Webhook `401` | Secret mismatch or missing `X-Forgejo-Signature`. |
| Forgejo cannot deliver to `127.0.0.1` | Allow loopback in `[webhook] ALLOWED_HOST_LIST`, or use the poller. |
| Poller never triggers | `poller.enabled = false`, or the token cannot see the repository. Check the repository in `poller_cursors` if a cursor ran ahead. |
| `failed to spawn pi` (or `agy`) | The agent's `~/.local/bin` is not on the unit `PATH`. The executor prepends it; otherwise set `[pi_rpc] command` to an absolute path. |
| `No available agent` | The agent binary is missing or the account cannot execute it; check `journalctl -u forge-bot`. |
| No reply comment | `[reply] result = false`, or the token lacks `write:issue`. |
| Jobs pile up | Raise `[session] workers`, the single cap on concurrent agent runs. |

## 8. This environment

* Bot runs as a root-controlled system service; each agent runs as its
  configured `[users.*].host_user`.
* Binary: `/usr/local/bin/forge-bot`; config: `/etc/forge-bot/forge-bot.toml`
  (mode `0600`); state: `/var/lib/forge-bot/state/`.
* `shylock-bot` is only a collaborator, so it cannot administer repository
  webhooks. The deployed configuration uses `[poller] enabled = false`;
  submitted review mentions require an owner-managed hook subscribed to
  `pull_request_review_comment`, `pull_request_review_approved` and
  `pull_request_review_rejected`.
* If polling is enabled as a fallback, it reads conversation comments and
  submitted review bodies across its configured repositories. Review bodies
  are absent from Forgejo’s issue-comments API and require a separate reviews
  query. The review cursor uses `updated_at`: `submitted_at` is the creation
  time and stays unchanged when a pending review is submitted. Pending reviews
  and review requests are skipped. Inline review comments require webhooks.
* A mention can only be answered on repositories where the bot can read the
  comments and post a reply; inaccessible repositories are skipped.
* Keep the token in the process environment only.
