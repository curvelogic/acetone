# ADR-0086: Review rules in REVIEW.md, and GitHub merges what passes

*Status: accepted on merge by the owner · Date: 2026-12-29 ·
Bead: acetone-smvq.13*

## Context

`CLAUDE.md` lets agents squash-merge a PR once an independent reviewer signs
off and CI is green. The shared reviewer (`rig-review`) reads its rules from
a `REVIEW.md`, and treats every PR as the owner's to merge where there is
none. So each review ended with the owner pressing merge, whatever the change.
0.8.0 is dozens of PRs.

The owner was asked on 2026-12-29 whether reviewed PRs should merge
themselves from now on, except those already marked as theirs, and answered
"Yes, from now on".

## Decision

1. `REVIEW.md` holds what blocks a PR, which changes need a second review and
   which the owner merges. It carries over the gates `CLAUDE.md` already set
   and loosens none.
2. **Agents no longer merge.** On a pass the reviewer switches on auto-merge
   and posts its verdict; a workflow turns the verdict into the `rig-review`
   commit status; GitHub merges once `main`'s required checks, that status
   among them, pass. This replaces the agents' own right to merge.
3. The owner keeps merging the review gate, workflows and session
   configuration, the on-disk format, phase plans, releases, held PRs, PRs
   from outside, and any PR whose bead is labelled `owner-merge`.
4. Code that deletes stored data, the writer lock and `unsafe` get a second
   independent review.
5. After two review rounds with a blocker still open, the PR goes to the
   owner. `CLAUDE.md` set no limit before.

## Consequences

- Nothing changes until `main`'s rules require the `rig-review` status; until
  then the owner merges every PR, and `REVIEW.md` tells reviewers to check.
- That rule is a separate ruleset on `main` which repository admins may
  bypass. Without the bypass the owner could not merge a reserved PR, whose
  status stays pending.
- Every finding is still fixed or answered before a merge. One that does not
  block costs a check of the changes, not a round.
- `main` trusts the status, so no other workflow may be able to post it.
  Reviewers check that, and workflow changes are the owner's to merge.
- The workflow runs on comments, holds `statuses: write`, and checks out
  nothing from the PR. It acts only on comments from the login agents use.
