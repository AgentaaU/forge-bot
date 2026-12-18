# Prompt templates

## Issue workflow

For Forgejo issues, `default/` uses `initial-issue-reviewed.txt` when a
reviewer is configured and `initial-issue-unreviewed.txt` otherwise.
The planner and orchestrator each use `initial-issue.txt` to start,
`resume-issue.txt` to dispatch newly ready work and `accept-issue.txt`
to verify the integrated result. On other forges, these three roles
start issue conversations with `initial.txt`.

## Reviewer PR suffixes

The reviewer posts actionable findings in a new top-level PR comment.
The filename suffix determines whom to mention in that comment.

| Suffix | Who to mention |
| --- | --- |
| `-direct` | Mention no one. |
| `-agent` | Mention only the known agent and ask for fixes and a fresh review request. |
| `-lookup` | Look up the author. If confirmed as an agent, mention only that agent for fixes and re-review. Otherwise, mention no one. |

The same suffixes apply to `initial-pr`, `inline-pr`, `first-pr-follow-up`,
and `follow-up-pr`. For example, `inline-pr-direct.txt` handles an inline
request, but the reviewer still posts findings in a new top-level comment
without mentions.

## Reviewer PR follow-ups

Use `first-pr-follow-up` when a follow-up introduces the first PR review
in an existing conversation. For example, the reviewer may have already
assessed a linked issue. This template includes the full PR review
instructions. Later reviews in the same conversation use `follow-up-pr`
and omit those instructions.

For example, `first-pr-follow-up-lookup.txt` gives the reviewer the full
review instructions and asks them to look up a missing login. For a comment,
look up the comment author's login. For an automatic event, look up the PR
submitter's login.

See [the template selection logic](../../src/agent/prompt.rs) for how
forge-bot chooses the template and suffix.
