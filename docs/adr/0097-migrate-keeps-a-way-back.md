# ADR-0097: `migrate` keeps a way back, and strands no worktree

*Status: accepted (Phase 14, `acetone-dxhx.4`) · Date: 2026-12-29 · Amends: ADR-0025*

## Context

`acetone migrate` replaces every branch and tag, but it moves only the
workspace of the worktree it runs in. Another worktree's workspace stayed on
the old history. Once the chunk parameters changed, it could never be
committed: the commit was refused, as its parent had other parameters.

Nothing named the old history afterwards. It could be reached only by a hash
that someone had written down, until git deleted it.

In a graph that shares a repository with code, not even the worktree's own
workspace moved: the swing named the ref used before each graph had its own.

## Decision

1. **`migrate` refuses while another worktree has a workspace** of the same
   graph, or an unfinished merge, and names each such worktree
   (`GraphError::OtherWorkspaces`). It looks before it starts and again just
   before the swing, and holds its own worktree's writer lock throughout.
   Finishing an interrupted run looks too, before it moves any ref, and keeps
   the journal if it refuses. A worktree without a workspace reads what its
   `HEAD` names and does not count: on a branch it follows by itself, and with a
   detached `HEAD` it stays on the old commit, which the backups keep. So the
   way out is to commit or discard, then delete the workspace ref.
   `git worktree remove` is not advised: after a commit by acetone it needs
   `--force`, which would also drop uncommitted code in a repository shared
   with code.
2. **Every branch and tag that moves is backed up**, in the same ref
   transaction, at `refs/acetone/migrate-backups/<n>/heads/<branch>` or
   `…/tags/<tag>`, where `n` counts migrations. For a co-tenant graph the
   prefix is `refs/acetone/<graph>/migrate-backups/`. `gc` and `git gc` keep
   what these refs name. Deleting them is left to the user, as only they know
   when the new history is trusted.
3. **The report counts only what changed.** With nothing to do it says so, and
   makes no backup.
4. **The journal names the transform.** Its header becomes
   `acetone-migrate-journal v2`, followed by a `transform` line. Version 1 is
   still read. Finishing an interrupted run says which run it was and where its
   backups are, also when the new run then fails (`GraphError::AfterRecovery`).
   A `FormatTransform` must now implement `describe`.
5. **The swing moves the graph's own workspace ref**, and in a linked worktree
   the anchor that protects it (ADR-0044).

## Consequences

- A repository that has been migrated keeps both histories until its backup refs
  are deleted, so it does not shrink until then.
- `fsck` checks branches and tags, not the backups: a migration often repairs
  a fault that the old history still has.
- A worktree that saves in the instant between the second look and the swing is
  not seen. Worktrees have separate writer locks (ADR-0014). Taking all of them
  would close the gap, but a crash would then leave a lock to remove by hand in
  every worktree.
- `format_version` does not change. The journal and the backups are local refs.
  An earlier version refuses to resume a journal of version 2.
- Rejected: moving the other worktrees' workspaces too. Their changes would
  have to be rewritten as well, and a merge half done cannot be.
