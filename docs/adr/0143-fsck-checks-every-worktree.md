# ADR-0143: `fsck` checks every worktree

*Status: accepted (Phase 14, `acetone-smvq.15`, `acetone-smvq.16`) · Date: 2026-12-31 · Amends: ADR-0012, ADR-0014*

## Context

`fsck` read the workspace of the worktree it ran in, and the anchors of the
linked ones (ADR-0044). The main worktree has no anchor. So in a linked worktree
`fsck` said `clean` over a main worktree whose uncommitted changes had lost a
chunk, and it did not say that it had not looked. Nor did it read
`.acetone/base`, the record of the commit a workspace started from (ADR-0089).
With that blob lost, `status`, `commit` and every write fail, and `fsck` said
`clean`.

## Decision

1. **`fsck` reads the workspace ref of every worktree**, the main one and each
   linked one that git still lists, from whichever it runs in. A worktree's
   ref and its anchor that hold the same tree are checked once; where they differ,
   both are.
2. **So it does each worktree's detached `HEAD`**, which may be all that leads to
   its commit. A co-tenant graph has one `HEAD` for them all.
3. **A finding elsewhere has the name git gives the ref**:
   `main-worktree/refs/worktree/…` or `worktrees/<id>/refs/worktree/…`, which
   `git rev-parse` accepts.
4. **A worktree that cannot be read is an error** that names it, and the others
   are still checked. So is any other ref of the graph's own that cannot be read,
   under `refs/acetone/` or `refs/worktree/acetone/`, in any worktree. One is the
   record of an unfinished merge, at which `status` and every write stop. Another
   co-tenant graph's are left to the check of that graph. A symbolic ref is
   reported as one that cannot be read, wherever it leads (`acetone-smvq.17`):
   acetone writes all of these as direct but a co-tenant graph's `HEAD`, so
   something else made it, and the commands that read the ref stop at it.
5. **A workspace base that is missing, damaged or not a commit hash is an error**,
   `FindingKind::WorkspaceBase`. A workspace with no record is sound, as one
   written before ADR-0089 is. So is one that names a commit no longer in the
   store: ADR-0089 does not keep it alive.

## Consequences

- A repository that passed `fsck` in a linked worktree may now fail. The damage
  was there.
- `fsck` in one worktree takes as long as the changes in all of them need. What
  two worktrees share is read once.
- Rejected: only to name the main worktree as not checked. Its refs can be read
  from a linked one, as `gc` does.
