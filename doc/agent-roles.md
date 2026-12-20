# Should forge-bot add a planner?

Research for [issue #329](https://forgejo.shylockhg.me/shylock/forge-bot/issues/329),
12 December 2026, at `d8f53a7`.

**Keep the default agent and an independent reviewer. Let the default agent
plan when scope or risk warrants it.** A separate planner would add a handoff
to every task routed through it. The clearest opportunities here are to state
acceptance criteria earlier and to check what changed between reviews.

## What the reviewer caught

The sample covers all 28 PRs opened in this repository after the
[top-level handoff fix](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/264)
through #323, the last PR merged at this snapshot. The default bot opened all
28 and asked for review on each. Of these, 26 merged and two closed unmerged.

| Fix requests per PR | PRs | Reviewer comments asking for fixes |
| --- | ---: | ---: |
| None | 14 | 0 |
| One | 8 | 8 |
| Two or more | 6 | 15 |
| **Total** | **28** | **23** |

On 13 of the 14 PRs with findings, the author pushed again after receiving
feedback. The value of a second look is clearest in the reproductions.
On [#295](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/295#issuecomment-26419)
the reviewer identified ways cleanup could delete data used by linked worktrees
or mounted caches despite a passing suite. On
[#300](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/300#issuecomment-28579)
the reviewer reproduced a single timed-out admin request sending two POSTs
over reused connections. A plan could call for testing timeouts and still
miss that failure.

Planning has a different job. In
[#282](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/282#issuecomment-25927)
the caller wanted every web page updated, while the first approved change
covered only the home page. On
[#295](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/295#issuecomment-26440)
the caller questioned the five-minute sweep after merge. Naming the affected
pages and proposed defaults up front would have made both decisions visible.

## Why use the existing account?

Forge-bot supports three [roles](../src/config.rs). The one required
`default` agent handles implementation and any enabled automatic CI
work. Approved stale PRs go back to their creators. A `reviewer` is optional. A `human` receives notifications and runs no
agent. Agents can share a [Linux account](../src/executor.rs) while keeping
separate Forgejo logins, checkouts and [conversations](../src/agent/mod.rs). An issue and a linked PR
can share context and explicit agent/model choices within one agent user.
A new planner would need to pass its conclusions to another user through the
forge. The implementer would still need to inspect the code and verify them.

There is also a routing problem. The [prompt](https://forgejo.shylockhg.me/shylock/forge-bot/src/commit/d8f53a773598ea1bd589d24c6098945c92572f97/src/agent/prompt.rs#L41-L49) directs
the implementer to reply to its caller and request that caller's review on a
new PR originating from an issue. If a planner invoked the implementer, those
requests would go back to the planner. A reply mentioning it could start
another run. The [dispatcher](../src/session/queue.rs) rejects self-mentions
and duplicate deliveries, but two peers trading fresh comments can keep going.

A dedicated planner makes more sense when it owns a distinct decision or
permission boundary. For example, [HyperAgent](https://arxiv.org/abs/2409.16299)
uses a planner to coordinate separate navigation, editing and execution agents.
Here the coding agent already handles those steps. In a
[study of SWE-agent](https://arxiv.org/abs/2604.12147), a standard repair plan
helped issue resolution, while adding some early phases hurt it. Neither study
measures the benefit of another Forgejo account.

## What to try first

1. **Plan selectively.** Proceed directly for a localized fix with a clear
   test. For ambiguous scope, migrations, destructive changes or work spanning
   PRs, have the implementer record the intended outcome, exclusions, risky
   assumptions and a test for each important invariant. Link that comment in
   the PR. Continue on reversible work and ask the caller only for decisions
   that change the result. For an explicit planning-only request, stop after
   the plan. [Issue #132](https://forgejo.shylockhg.me/shylock/forge-bot/issues/132#issuecomment-12475)
   shows how a plan can evolve in the issue before implementation. The following
   is ordinary task text for the default agent. It leaves its permissions intact.

   > Plan only. List the checkouts cleanup must preserve, propose a retention
   > period and sweep interval, and describe how to test them. Leave the
   > repository unchanged.

2. **Make each review request specific.** Use one new top-level comment for
   the selected reviewer per update. Include the head SHA, the changes since
   review, unresolved findings and test results. Avoid a fresh mention for a
   status-only update. On [#282](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/282#issuecomment-25943)
   a CI update prompted a second explanation of the same Firefox failure on
   `0ff3a9c`. If the same finding repeats without progress, stop automatic
   retries and summarize the blocker. Preserve explicit requests for another
   look and allow productive rounds on new evidence, as in
   [#292](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/292#issuecomment-26295).

3. **Separate review from branch updates.** The reviewer currently gets
   instructions to rewrite, verify, approve and schedule the merge. Reviewer
   force-pushes appear on 16 of 28 PRs. On
   [#317](https://forgejo.shylockhg.me/shylock/forge-bot/pulls/317) an approval
   was recorded 13 seconds after closure. Prefer having the author prepare
   the final branch and the reviewer verify that exact commit. Before approval
   and again before scheduling a fast-forward merge, check that the PR is open,
   the head and base still match the review, required checks passed and findings
   are resolved. If the branch moves, review again. Use forge rules to enforce
   merge conditions. These are proposed changes to the workflow.

**When to revisit a planner.** Compare similar complex issues with and without
an explicit plan by the implementer. Track scope corrections after coding
starts, distinct heads needing fixes, elapsed time, total tokens across users
and regressions after merge. If scope errors persist, pilot an opt-in planner
on multi-PR work. Give it comment access and read-only access to code, preserve
the original caller, and make the plan the end of its run. Keep it only if it
reduces rework enough to justify the additional time and cost.

## How to check the counts

Use the repository's Forgejo API. Select PRs with `264 < number <= 323` from
`pulls?state=all`. For each, read `issues/{number}/comments` and
`issues/{number}/timeline`, following pagination. Exclude `forge-bot:` status
messages, including acknowledgements that quote a caller. Read top-level
comments from `shylock-reviewer` mentioning `shylock-bot` and count each
request for fixes once, even if it lists several findings. The six repeat
cases were #271, #282, #290, #292, #295 and #300. Check later `pull_push`
events by author before closure and count distinct PRs with reviewer pushes
marked `is_force_push`.

This counts comments, so repeated findings can refer to one head. A later push
alone cannot establish that a fix worked. The sample covers one repository
and has no control group for a separate planner.
