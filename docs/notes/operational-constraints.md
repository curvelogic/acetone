# Operational constraints

Environment facts that shape design and workflow decisions. Add entries as
they are discovered; each states its consequence, not just the observation.

## Git proxies may refuse non-standard ref namespaces (2026-07-04)

Observed by the owner in Claude Code web environments: the git proxy passes
`refs/heads/*` and `refs/tags/*` but returns 403 for `refs/dolt/*`.
Infrastructure (proxies, hosting ACLs, CI mirrors) can *actively refuse*
custom namespaces — a stronger constraint than "default refspecs don't
fetch them".

**Consequences:**

- Acetone design rule (recorded on bead acetone-63m.5, to be reflected in
  the spec §3.5 revision): anything that must survive transfer lives in
  `refs/heads/*` or `refs/tags/*` only. Custom namespaces
  (`refs/acetone/workspaces/*`) may hold only state that is correct to lose
  on clone and never needs to cross a proxy. Workspace/WORKING state
  qualifies; conflict state and import bookmarks must not rely on
  custom-namespace sync.
- Beads sync to `refs/dolt/data` fails in such environments, so the
  store now lives on the ordinary branch `beads-data`, which cloud
  sessions push directly with `bd sync` (ADR-0083, superseding the CI
  relay of ADR-0078).

## Stock `git gc`/`git repack` on an acetone repo is safe-but-lossy (2026-07-04)

Acetone's retention win depends on packs whose deltas it chose itself
(`GitStore::consolidate`, ADR-0011, bead acetone-63m.13). Content-addressed
chunks defeat git's own delta heuristics, so **running stock `git gc` or
`git repack` on an acetone repository discards the hand-chosen deltas** and
lands back near the un-deltified baseline (roughly 7× more retained history).

**Consequences:**

- It corrupts nothing **in the main worktree** — every object still reads back
  and `git fsck` stays clean — so operators and tooling may run `git gc` safely
  there; it only costs space. Re-running `acetone`'s own consolidation restores
  the ratio.
- **A *linked* worktree with uncommitted work is durable too (FIXED by
  ADR-0044, acetone-7tf).** git does not treat another worktree's
  `refs/worktree/*` refs as gc roots (confirmed, git 2.48.1), so on its own a
  stock `git gc --prune=now` from the main worktree could once *delete* a linked
  worktree's saved-but-uncommitted chunks. Acetone now mirrors each linked
  worktree's workspace tree into a common-store anchor
  `refs/acetone/worktree-anchors/<id>` — an ordinary ref git enumerates
  globally as a gc root — so the huo durability guarantee (ADR-0015) now holds
  for **every** worktree, not just the main one. `acetone gc` prunes stale
  anchors, and may run while linked worktrees exist. Like all
  `refs/acetone/*`, the anchor is local-only: a plain clone, fetch or push does
  not transfer it, though a mirror copies every ref.
- **It may print two errors and succeed.** In a repository with a work tree,
  so one shared with code, `git gc` prints `error: Object <id> not a commit`
  and `error: object <id> is a commit, not a tree` (seen with git 2.43). They
  come from its `git reflog expire --all`, which looks up every ref as a
  commit, and the workspace ref names a tree. The exit status is 0 and nothing
  is lost. Silencing them would mean a workspace stored as a commit, a change
  of format for a cosmetic fault.
- The base-hint cache (`<git-dir>/acetone-pack-bases`) and the consolidation
  pack list (`<git-dir>/acetone-consolidation-packs`) are **local**: they are
  not refs and do not travel with clone/push/fetch. A clone therefore starts
  with no hints and relies on the deltas already baked into the transferred
  pack; losing either file only makes the next consolidation store more
  objects whole, never wrong.
