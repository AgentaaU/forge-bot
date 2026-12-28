# Registering Forgejo webhooks

How to point Forgejo at forge-bot so `@<bot>` mentions are delivered as
webhooks. There are four hook scopes; pick the broadest one you have rights
for. A **system** (or user/org) hook covers repositories created later, so you
do not have to touch it again.

| Scope | Covers | Who can create it |
| --- | --- | --- |
| Repository | one repository | repository owner or admin |
| Organization | every repository in an organization | organization owner |
| User | every repository owned by a user | that user |
| System | every repository on the instance | instance administrator |

The hook target is always the bot's webhook route:

```text
http://<bot-host>:8080/webhooks/forgejo
```

`127.0.0.1` is fine when Forgejo and the bot run on the same host.

---

## Before you start

1. The bot is running and reachable from the Forgejo server
   (`curl http://<bot-host>:8080/healthz`).
2. You have a shared secret. Generate one and put the **same** value in the
   bot config (`[forgejo] webhook_secret`, or `FORGEJO_WEBHOOK_SECRET`) and in
   the hook:

   ```bash
   openssl rand -hex 32
   ```

3. The hook creator has the required rights (table above) and, for the API, a
   token with enough scope:
   * repository hook: `write:repository` on the repo (owner/admin),
   * organization hook: org admin,
   * user hook: the user's own token,
   * system hook: an instance-admin token (`write:admin` scope).

---

## Shared request values

All four scopes send the same payload; only the endpoint differs. Put the
target URL and secret in the environment first:

```bash
export FORGEJO_URL=http://127.0.0.1:3000
export FORGEJO_WEBHOOK_SECRET=$(openssl rand -hex 32)
export BOT_URL=http://127.0.0.1:8080/webhooks/forgejo

# Reuse this body for every scope below.
export HOOK_BODY='{
  "type": "forgejo",
  "active": true,
  "events": ["issue_comment", "pull_request_comment", "pull_request_review_comment", "pull_request_review_approved", "pull_request_review_rejected", "issues", "pull_request", "action_run_failure", "push"],
  "config": {
    "url": "'"$BOT_URL"'",
    "content_type": "json",
    "secret": "'"$FORGEJO_WEBHOOK_SECRET"'",
    "http_method": "post"
  }
}'
```

Copy `FORGEJO_WEBHOOK_SECRET` into the bot config/EnvironmentFile as well.

---

## Helper script

[`contrib/register-webhook.sh`](../contrib/register-webhook.sh) creates hooks
for any scope. It uses `fj` (Forgejo CLI 0.7 on Linux), `jq` and `curl`.
Set `FORGEJO_URL` with an explicit `https://` or `http://` scheme, including
any non-default port and the case-sensitive base path. Log in once with
`fj --host "$FORGEJO_URL" auth add-token` using the required scope
(`write:user` for the default user hook, `write:organization` for an org).

For instances at the site root, you can also use `fj --host "$FORGEJO_URL"
auth login` where OAuth is supported. For instances under a path such as
`/Team`, use `auth add-token`. The helper rejects OAuth there because fj 0.7
sends account and refresh requests to the site root.

The helper reads that login from fj's `forgejo-cli/keys.json` under
`$XDG_DATA_HOME` (default `~/.local/share`). It builds its own request
from `FORGEJO_WEBHOOK_SECRET`, `BOT_URL` and the optional JSON array
`EVENTS`. Only the manual API examples need `HOOK_BODY` and `TOKEN`.

```bash
# user-level: every repository owned by the fj user (default)
./contrib/register-webhook.sh

# a single repository (REPO defaults to the current git remote)
SCOPE=repo ./contrib/register-webhook.sh

# an organization
SCOPE=org ORG=my-org ./contrib/register-webhook.sh

# whole instance (instance-admin token)
SCOPE=system ./contrib/register-webhook.sh
```

It validates its inputs and prints the required scope/role when Forgejo
rejects the request. Set `HOOK_ID=<id>` to `PATCH` an existing hook instead of
creating a new one (useful after changing `EVENTS`):

```bash
# Use the hook ID from the webhook settings page.
HOOK_ID=3 ./contrib/register-webhook.sh
```

---

## 1. Repository webhook

**UI:** Repository → **Settings → Webhooks → Add Webhook → Forgejo**.

**API:**

```bash
export TOKEN=...        # owner/admin token
export REPO=owner/repo

curl -X POST \
  -H "Authorization: token $TOKEN" \
  -H "Content-Type: application/json" \
  "$FORGEJO_URL/api/v1/repos/$REPO/hooks" \
  -d "$HOOK_BODY"
```

## 2. Organization webhook

**UI:** Organization → **Settings → Webhooks → Add Webhook → Forgejo**.

**API:**

```bash
export TOKEN=...        # organization owner token
export ORG=my-org

curl -X POST \
  -H "Authorization: token $TOKEN" \
  -H "Content-Type: application/json" \
  "$FORGEJO_URL/api/v1/orgs/$ORG/hooks" \
  -d "$HOOK_BODY"
```

## 3. User webhook (all repositories of one user)

The cheapest instance-wide option when the repositories belong to one account.

**UI:** User **Settings → Webhooks → Add Webhook → Forgejo**.

**API:**

```bash
export TOKEN=...        # that user's own token

curl -X POST \
  -H "Authorization: token $TOKEN" \
  -H "Content-Type: application/json" \
  "$FORGEJO_URL/api/v1/user/hooks" \
  -d "$HOOK_BODY"
```

## 4. System webhook (whole instance)

**UI:** **Site Administration → System Webhooks → Add Webhook → Forgejo**.

**API:**

```bash
export TOKEN=...        # instance-admin token

curl -X POST \
  -H "Authorization: token $TOKEN" \
  -H "Content-Type: application/json" \
  "$FORGEJO_URL/api/v1/admin/hooks" \
  -d "$HOOK_BODY"
```

This fires for every repository on the instance, including ones created later.

---

## Events

Forgejo lets a hook subscribe to several events. The body above enables the
ones that can carry a mention:

| Event | Payload | forge-bot status |
| --- | --- | --- |
| `issue_comment` | issue + PR conversation comments | handled |
| `pull_request_comment` | PR conversation comments | handled |
| `pull_request_review_comment` | a submitted review with no verdict (body + inline comments) | handled |
| `pull_request_review_approved` | an approving review (body + inline comments) | handled |
| `pull_request_review_rejected` | a requesting-changes review (body + inline comments) | handled |
| `issues` | issue opened/edited (description) | handled |
| `pull_request` | PR opened/edited (description) | handled |

A submitted review is delivered under one of the three
`pull_request_review_*` subscription names, chosen by the review verdict
(plain, approved or requesting changes). Forgejo then renames the event in the
`X-Forgejo-Event` header to `pull_request_comment`, `pull_request_approved` or
`pull_request_rejected`. Subscribe to all three so a mention in any review is
delivered; forge-bot handles each name.

In repositories allowed by the issue workflow policy, a signed
`pull_request_approved` delivery triggers a merge check even for an empty
review. Forge-bot reads the live PR, the base branch's `required_approvals`
and all review pages using the configured reviewer's token. Each login's
latest formal decision counts once. Only official, current, undismissed
approvals of the exact head qualify. The configured reviewer must be among
them, even if the branch requires zero approvals. A current official request
for changes blocks merging.

When the threshold is met, forge-bot rechecks the head and base. If the
merge base matches the target commit, it requests an immediate fast-forward
to the approved SHA. The reviewer needs permission to merge. If the merge
base is missing or malformed, the bot defers both merging and creator
notification. Redeliver the approval once Forgejo reports the merge base.

If required checks block the merge, forge-bot retries after 15 seconds,
doubling the delay up to five minutes. Before each attempt it rereads the
PR, branch rules and reviews. A changed head, target branch or base commit
ends the retry. Each merge request pins the approved SHA and leaves branch
protections in force. Forge-bot never forces a merge or creates a native
Forgejo auto-merge schedule. Such a schedule can follow the PR across pushes.

Retries run in memory and need no CI webhook or comment poller. After a
restart during pending CI, redeliver the approval to resume checks. A failed
lookup or merge request during the webhook returns HTTP 502. Background
errors appear in the log. After fixing the cause, redeliver the approval
to recheck live state. On merge, Forgejo applies the
[closing reference](../WORKFLOW.md#implementation-and-review)
in the PR description. Subscribe to `issues` for dependency wakeups.

Forgejo's review payload does not inline individual review comments. If it also
omits the review ID, the bot looks up the submitted review by author, verdict,
body and PR update time before fetching that review's comments. This requires
API read access. If the lookup cannot identify the review, the webhook returns
`502` rather than treating identical text as proof of redelivery. Review IDs
and comment IDs are tracked separately: submitting
the same text in two different reviews is not a redelivery.

A mention in an inline review comment is answered **in the same thread**: the
bot posts the acknowledgement and the agent's summary back as review comments
on the same review, file and line, instead of appending a top-level comment to
the pull request. The review-comment endpoint has no edit route, but Forgejo
updates a review comment through the generic issue-comment endpoint, so the
acknowledgement and any fallback notices are edited into the same review
comment in place. This needs write access to the repository, which is the same
permission required to comment at all.

Description events are deduplicated by a hash of the body, so an edit that
changes the text triggers once while re-deliveries of the same text are
ignored. Events without a mention or supported automatic trigger are accepted
(`202` with `accepted: 0`) and ignored.

## Automatic CI work and stale PR mentions

Automatic work starts on eligible signed deliveries once the webhook secret,
API access and ordinary `[policy]` settings are in place. On upgrade, check
[existing subscriptions and permissions](../deploy.md#upgrading-automatic-pr-work)
before restarting.

- Configured agents can mention peers across roles wherever Forgejo
  permits them to post, including outside `allowed_repos`. A reviewer can
  ask an agent creator to rebase an approved stale PR there. A denied
  comment queues no job. After restoring access, redeliver the event.
- Forge-bot reads the PR creator from the live PR. A human creator must
  appear in `allowed_users` and the repository must be in scope. A `human`
  role alone grants no access. The default agent uses `[forgejo].bot_username`.
- CI recovery always requires a repository in scope, including for PRs
  by agents. A nonempty `allowed_repos` restricts CI to listed repositories.
  With only `allowed_users` set, all repositories are in scope. With both
  lists empty, CI recovery is off even with `allow_all = true`.
- `ignored_users` always wins. Neither `allow_all` nor a repository entry
  makes an unknown creator trusted. Include only users whose PR code you
  trust to run with bot credentials, including code from forks.

Subscribe to `action_run_failure` and `issue_comment` for CI recovery.
When a Forgejo Actions run fails on the current head of an open PR,
forge-bot posts a top-level comment linking the run and asking only the
live PR creator to investigate. A human receives a notification. For a
configured agent, the comment goes through normal mention routing in
that agent’s conversation, including its linked issue and saved choices.
The failure event itself queues no job.

The default account reads the PR and posts the comment unless it created
the PR. Self-mentions are ignored, so a default agent’s own PRs need
another agent to comment. Forge-bot prefers a reviewer, then the first
other agent with its own token. Ignored accounts cannot send the request.
The sender needs permission to read and post PR comments.

A branch run can match multiple open PRs. If a PR lookup or notification
fails, forge-bot checks the remaining PRs before returning HTTP 502.
Restore access or configure a missing peer, then redeliver the event.
Forge-bot records each confirmed notification by repository, PR and run
so a change of sender does not repeat the request. If the local record is
unavailable, forge-bot also checks the PR for the run marker in comments
from configured, non-ignored agent peers. A copied marker from a human
cannot suppress a notification.

For stale PR notifications, configure a reviewer with permission to comment
and keep `pull_request_review_approved`, `pull_request`, `push` and
`issue_comment` enabled. The registration script includes them
by default. A push to a target branch or a merged PR prompts a check of
open PRs targeting that branch. An approval or PR update checks that PR
even when a description mention also queues a job. Forge-bot compares the
live merge base with the target commit. A PR can be behind even when
Forgejo reports a clean merge.

When an open, non-draft PR is behind and meets the live approval rules
above, the reviewer posts a top-level comment mentioning only the PR
creator. The creator rebases, resolves any conflicts and reruns local checks.
Immediately after pushing the updated head, the creator requests review
without waiting for CI. Forge-bot leaves the branch untouched.
The comment records the head and target commits so redelivery and restart
do not repeat the request. Normal mention routing handles agent creators.
Polling alone does not detect stale PRs.

---

## Loopback / local addresses

By default Forgejo may refuse to deliver to `127.0.0.1` or private addresses.
If Test Delivery fails with a host error, the instance administrator must
allow the target in `app.ini`:

```ini
[webhook]
ALLOWED_HOST_LIST = 127.0.0.1, localhost
# during bring-up only:
# ALLOWED_HOST_LIST = *
```

then restart Forgejo. If that is not an option, keep the bot's poller enabled
instead.

---

## Verify

1. **UI:** use **Test Delivery** on the hook — expect HTTP `202` and
   `{"accepted":0}` (a test payload has no mention).
2. **Locally sign a delivery:**

   ```bash
   FORGEJO_WEBHOOK_SECRET=... ./contrib/test-webhook.sh
   ```

3. **Post a real mention** from an allowed user and watch the bot log:

   ```bash
   journalctl -u forge-bot -f          # or ~/.local/state/forge-bot/forge-bot.log
   ```

   You should see `job queued`, `spawned pi agent`, and a reply comment on the
   issue/PR.

At info level, each delivery logs its event and delivery ID, the extracted
message count, author/repository/PR coordinates, routing skips, and the final
accepted count. Match `delivery_id` to Forgejo's delivery history when a review
returns `202` with `accepted: 0`. Look for `ignored_author`,
`no_configured_recipient`, `duplicate`, or an authorization/routing reason.
Review extraction also reports missing reviews, unsupported review types, and
empty bodies or missing coordinates. Payload bodies, signatures, tokens and
models are not included in these diagnostics.

Requests with a missing or wrong `X-Forgejo-Signature` get `401 Unauthorized`.

---

## Manage hooks

```bash
# repository / organization / user / system
curl -H "Authorization: token $TOKEN" "$FORGEJO_URL/api/v1/repos/$REPO/hooks"
curl -H "Authorization: token $TOKEN" "$FORGEJO_URL/api/v1/orgs/$ORG/hooks"
curl -H "Authorization: token $TOKEN" "$FORGEJO_URL/api/v1/user/hooks"
curl -H "Authorization: token $TOKEN" "$FORGEJO_URL/api/v1/admin/hooks"

# delete (use the id from the list)
curl -X DELETE -H "Authorization: token $TOKEN" \
  "$FORGEJO_URL/api/v1/repos/$REPO/hooks/<id>"
```

---

## Webhook vs poller

Choose a delivery path based on coverage and latency:

* Webhooks are push-based (near real-time, no polling load) but need a hook
  with the right scope.
* The poller needs only read access and no hook, at the cost of a polling
  interval and per-repo requests.

Once a webhook covers a repository, set `[poller] enabled = false` in the bot
config (or restrict `[poller] repositories` to the ones still not covered).
This avoids unnecessary API requests. When both paths are enabled in the same
bot instance, they share a delivery cache for reviews and comments.

## Agent handoffs from inline review threads

On Forgejo 16.0.6, `POST /repos/{owner}/{repo}/pulls/{index}/reviews/{id}/comments`
creates an inline reply without emitting a comment webhook. A successful API
response therefore does not mean that a mentioned agent will be invoked in a
webhook-only deployment. This differs from replying through the web UI, whose
service path emits a comment notification.

Keep responses about an inline finding in its review thread, but post review
requests and requests for another agent to fix findings as new **top-level PR
conversation comments**, using `POST /repos/{owner}/{repo}/issues/{index}/comments`.
The agent prompt makes this exception explicit so inline reply guidance does not
silence a handoff. No poller is required for these conversation comments.

Upstream implementation: the [review-comment API handler](https://codeberg.org/forgejo/forgejo/src/tag/v16.0.6/routers/api/v1/repo/pull_review.go)
calls `CreateCodeCommentKnownReviewID` directly; the [review service](https://codeberg.org/forgejo/forgejo/src/tag/v16.0.6/services/pull/review.go)
emits `CreateIssueComment` notifications in the higher-level `CreateCodeComment`
reply path instead.
