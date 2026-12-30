# ADR-0119: Short hashes, and deleting a branch that is not merged

*Status: accepted (Phase 14, `acetone-rrbj.7`) · Date: 2026-12-30 · Amends
[ADR-0085](0085-names-and-refspecs.md)*

## Context

A refspec took only a full commit hash, though git users type seven digits of
one. `branch --delete` removed a branch whatever was on it: its commits could
then be found only by a hash nobody had noted, and `gc` deletes them in time.
And a merge in progress whose conflicts were all settled for `ours` leaves the
workspace as the branch has it, so `checkout`, `merge` and `import` took it for
a clean one and went ahead. `checkout` then left the merge head behind, and the
next commit on the other branch recorded a merge that never happened there.

## Decision

1. **Four or more hex digits that name no tag or branch are a short hash.** It
   resolves if exactly one commit's hash begins with it, and is refused, with
   the commits listed, if several do (`AmbiguousHash`). An annotated tag's hash
   stands for its commit. Chunks do not count: there are far more of them, and
   none is a version. This is git's order: a name wins.
2. **`branch --delete` refuses a branch with a commit that no other branch or
   tag of the graph reaches**, and `--force` deletes it anyway. Git asks only
   whether the checked-out branch or the upstream has it; what matters here is
   whether the commit stays reachable. A branch at a commit that is not in the
   store has nothing to lose, so the way to clear a damaged one is unchanged.
3. **The library and the daemon keep `delete_branch` as it is.** The check is
   `delete_merged_branch`. A client of the daemon can ask what a branch holds
   before it deletes it, and one written for 0.7 goes on working.
4. **`checkout`, `merge` and `import` refuse while a merge is in progress**,
   settled or not, and say that rather than "uncommitted changes". The one merge
   head they pass over is what a `commit` leaves that stops after it has moved
   the branch: the checked-out commit then has the workspace's graph, and as
   parents the workspace's start and the merge head. A merge head that is merely
   in the history may be a live merge's, because the worktrees of a co-tenant
   graph share one `HEAD` and another can move it.

## Consequences

- ADR-0085's fourth rule is no longer the last. A name still means what it did,
  but a short hash can come to mean something else, or nothing certain: when a
  branch or tag takes the name, or a second commit begins the same way. Scripts
  should keep full hashes, so `log --oneline` still prints them.
- In a co-tenant repository the code's commits count too, as a full hash of one
  already resolved.
- Breaking: a script that deletes unmerged branches needs `--force`.
- Two branches at one commit, deleted at the same moment, can each count the
  other. The commit can still be read by its hash until `gc` deletes it.
- Library: `GraphError` gains `AmbiguousHash`, `BranchNotMerged` and
  `DirectoryNotEmpty`, and `StoreError` gains `DirectoryNotEmpty` and
  `EmptyMessage`. The daemon's kind for the first is `ambiguous-ref`.
