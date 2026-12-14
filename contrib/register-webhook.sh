#! /usr/bin/env bash
#
# Register a Forgejo webhook that points at forge-bot.
#
# Log in with fj --host "$FORGEJO_URL" auth login or auth add-token.
# See doc/forgejo-webhook.md for scope requirements and examples.
#
# Environment:
#   FORGEJO_URL             Explicit http:// or https:// base URL (default
#                           http://127.0.0.1:3000)
#   FORGEJO_WEBHOOK_SECRET  Shared secret, must match the bot config (required)
#   SCOPE                   user (default), repo, org or system
#   REPO                    owner/repo, when SCOPE=repo
#                           (default: the current git remote's repository)
#   ORG                     organization name, when SCOPE=org
#   BOT_URL                 Hook target (default
#                           http://127.0.0.1:8080/webhooks/forgejo)
#   EVENTS                  JSON event list (default below)
#   HOOK_ID                 Update this existing hook (PATCH) instead of
#                           creating a new one

set -euo pipefail

readonly SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

: "${FORGEJO_WEBHOOK_SECRET:?set FORGEJO_WEBHOOK_SECRET to a shared secret}"

SCOPE="${SCOPE:-user}"
FORGEJO_URL="${FORGEJO_URL:-http://127.0.0.1:3000}"
# fj keys omit the scheme and default port. Require the scheme explicitly
# so curl cannot guess HTTP for a login saved with HTTPS.
base_url='^(https?)://([^/@?#[:space:]]+)(/[^?#[:space:]]*)?$'
if [[ ! ${FORGEJO_URL%/} =~ $base_url ]]; then
    echo "FORGEJO_URL must be an explicit http:// or https:// base URL" >&2
    exit 2
fi
scheme=${BASH_REMATCH[1]}
authority=${BASH_REMATCH[2],,}
base_path=${BASH_REMATCH[3]}
case "$scheme" in
    http)  authority=${authority%:80} ;;
    https) authority=${authority%:443} ;;
esac
host="$authority$base_path"
FORGEJO_URL="$scheme://$host"

BOT_URL="${BOT_URL:-http://127.0.0.1:8080/webhooks/forgejo}"
EVENTS="${EVENTS:-[\"issue_comment\",\"pull_request_comment\",\"issues\",\"pull_request\",\"pull_request_review_comment\",\"pull_request_review_approved\",\"pull_request_review_rejected\",\"action_run_failure\",\"push\"]}"
HOOK_ID="${HOOK_ID:-}"

case "$SCOPE" in
    repo)
        REPO="${REPO:-$("$SCRIPT_DIR/detect-repo.sh")}"
        resource="repos/$REPO"
        target="repository $REPO"
        requirements="write:repository and repository owner/admin"
        ;;
    org)
        : "${ORG:?set ORG when SCOPE=org}"
        resource="orgs/$ORG"
        target="organization $ORG"
        requirements="write:organization and organization owner"
        ;;
    user)
        resource="user"
        target="all repositories owned by the fj user"
        requirements="write:user"
        ;;
    system)
        resource="admin"
        target="every repository on the instance"
        requirements="write:admin and an instance administrator"
        ;;
    *)
        echo "unknown SCOPE '$SCOPE' (expected user, repo, org or system)" >&2
        exit 2
        ;;
esac

# fj 0.7 has no webhook or API command. Use its login for this instance
# only, letting fj refresh OAuth credentials before reading the header.
if ! fj auth list | grep -Fx -- "$host" >/dev/null; then
    echo "No fj login for $host. Run fj --host $FORGEJO_URL auth add-token" >&2
    exit 1
fi
keys="${XDG_DATA_HOME:-$HOME/.local/share}/forgejo-cli/keys.json"
if jq -e --arg host "$host" '.hosts[$host].type == "OAuth"' "$keys" >/dev/null; then
    # fj 0.7 sends both whoami and OAuth refresh to the instance root.
    if [[ -n "$base_path" ]]; then
        echo "fj OAuth cannot preserve a base path. Use fj --host $FORGEJO_URL auth add-token" >&2
        exit 1
    fi
    fj --host "$FORGEJO_URL" whoami >/dev/null
fi
header=$(jq -er --arg host "$host" '
    .hosts[$host].token | strings | select(length > 0) | "Authorization: token " + .
' "$keys")

payload=$(jq -n --arg url "$BOT_URL" --argjson events "$EVENTS" '{
    type: "forgejo", active: true, events: $events,
    config: {url: $url, content_type: "json", secret: env.FORGEJO_WEBHOOK_SECRET, http_method: "post"}
}')

endpoint="$FORGEJO_URL/api/v1/$resource/hooks"
method=POST
if [[ -n "$HOOK_ID" ]]; then
    method=PATCH
    endpoint="$endpoint/$HOOK_ID"
fi

# Keep credentials and the webhook secret out of curl's argument list.
status=$(curl -q -g -sS -o /dev/null -w '%{http_code}' -X "$method" \
    -H @- -H "Content-Type: application/json" --data-binary @/dev/fd/3 \
    "$endpoint" <<<"$header" 3<<<"$payload")
if [[ "$status" != 2* ]]; then
    echo "failed: HTTP $status (requires $requirements)" >&2
    exit 1
fi

echo "Webhook $([[ -n "$HOOK_ID" ]] && echo updated || echo created) ($target -> $BOT_URL)."
if [[ "$SCOPE" == "user" || "$SCOPE" == "system" ]]; then
    echo "This hook covers repositories created later too."
else
    echo "Set '[poller] enabled = false' once a hook covers every repository."
fi
