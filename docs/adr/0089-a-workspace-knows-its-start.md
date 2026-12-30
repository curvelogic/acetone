# ADR-0089: A workspace knows the commit it started from

*Status: accepted (Phase 14, `acetone-dxhx.2`) · Date: 2026-12-29 · Amends: ADR-0014, ADR-0023*

## Context

ADR-0014 gave each worktree its own workspace and writer lock, so that two
worktrees can work on two branches. Nothing kept them off the *same* branch.
Both could check out `main`, and each commit wrote its workspace's whole graph
on whatever the tip then was. The second commit silently undid the first, with
`fsck` clean. `branch -d` could delete a branch another worktree was on, and
that worktree's next commit had no parent.

Git refuses the second checkout, but `--force`, `git symbolic-ref`, a fetch or
push into the branch, and a reset all still move a branch under a workspace.
A co-tenant graph has one `HEAD` for every worktree, so there the checkout rule
cannot help at all.

## Decision

1. **The workspace records its start.** A workspace tree gains `.acetone/base`:
   the commit its content was taken from, or `unborn`. It is in the tree, not a
   ref of its own, so it changes in the same swing as the content. A worktree
   not written in yet takes both from one read of the tip. A workspace equal to
   the checked-out commit starts from that commit, whatever it recorded, unless
   a merge is unfinished there (amended by `acetone-dxhx.17`): settled for
   `theirs`, a merge can equal the merged branch, which another worktree of a
   co-tenant graph may have checked out. `ours` is always the recorded start.
2. **`commit` refuses when the branch tip is not that start**
   (`GraphError::BranchMoved`), before applying staged writes. This is the
   guard; the rest makes the error arrive early.
3. **`checkout` refuses a branch another worktree has checked out**, naming the
   worktree (`GraphError::BranchHeld`). If another worktree's `HEAD` is
   damaged, it refuses too and names that worktree, not guessing. A bare
   repository's `HEAD` counts only if acetone has a workspace there. Without
   that exception, a bare clone used as a home for worktrees would hold its
   default branch for ever.
4. **`branch -d` refuses the same**, and deletes only the value it read.
5. **Stranded changes have a way out.** `checkout` normally refuses a dirty
   workspace. It now carries the changes along when the current branch has
   moved off their start, the target branch is exactly at it, and no merge is
   in progress. There the changes mean what they meant.

## Consequences

- Moving a branch with plain git, even under a clean workspace, means
  `acetone discard` before the next commit. Before, that commit undid the move.
- `format_version` stays 1: commits are unchanged, and the workspace is local.
  Older versions ignore the entry. A workspace they wrote records nothing, so
  its commit goes ahead as before.
- Worktrees have separate writer locks, so two checkouts at the same instant
  can both succeed. Decision 2 still catches the second commit.
- The record names the start commit but does not keep it alive. If the branch
  was moved back and `git gc` has deleted that commit, decision 5 has no branch
  to go to; the manual gives the longer way, by export and import. Keeping it
  alive would take a ref per workspace, for a case git's reflog mostly covers.
- Rejected: a separate ref for the start, which could disagree with the
  workspace after a crash. Rejected: rebasing the changes onto the new tip
  automatically, which is a merge, and a merge may conflict.
