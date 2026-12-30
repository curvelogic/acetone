# ADR-0103: An interrupted move is recognised, and never committed

*Status: accepted (Phase 14, `acetone-dxhx.8`) · Date: 2026-12-30 · Builds on: ADR-0089*

## Context

A checkout, a fast-forward and a clean merge each move two refs: first the
workspace, then `HEAD` or the branch. A crash between the two left a workspace
that `status` called dirty and nothing more.

After a clean merge it was worse. The workspace held the merged graph and said
it had started from our side, so the next `commit` recorded the merge as
ordinary work with one parent. The other side was then not in the history, and
a later merge of it would have found the wrong base.

## Decision

1. **A clean merge writes its commit first, then fast-forwards to it.** The
   workspace starts (ADR-0089) from the merge commit, not from our side. All
   three moves can now leave only one state: *the workspace is exactly some
   commit that is not the checked-out one*. `commit` refuses it already, since
   the branch is not where the workspace started.
2. **`Repository::workspace_commit` names that commit**, and `status` says so,
   with the way out: run the checkout or merge again, or `discard`. The JSON
   form has `workspace_commit`. A branch moved by plain git under an unchanged
   workspace looks the same, and there too `discard` loses nothing.
3. **Merging the same version again finishes the merge.** The merge accepts
   that state, which holds no uncommitted work, when the workspace is at the
   version being merged or at a merge commit of the two sides. Any other
   version is refused as before.

## Consequences

- No format changes: only the value recorded in the workspace's `base` does.
- A merge that is run again writes a new commit. The first one is reachable
  from nothing but the workspace's record, and `gc` removes it in time.
- Work written on top of an interrupted move is uncommitted work. `commit`
  refuses it, and its error gives the way to keep it (ADR-0089).
- Rejected: writing `MERGE_HEAD` before the workspace moves, as a merge with
  conflicts might. A crash after that step leaves a merge in progress over our
  side's graph. That is also what a merge resolved entirely to our side looks
  like, so `commit` would complete it and silently drop the other side.
- Rejected: marking the workspace with an empty conflicts map, as
  `merge --abort` does. It works, but the mark must come off in a third step,
  with a crash window of its own.
