# ADR-0085: What a refspec means, and which names a ref may take

*Status: accepted — agent decision within Phase 14 (ADR-0084) ·
Date: 2026-12-29 · Amended by
[ADR-0119](0119-short-hashes-and-unmerged-branches.md): hex digits that name no
tag or branch may be a short hash*

## Context

A refspec is a string that may be a commit hash, a position (`HEAD`), a full
ref path, or the short name of a tag or branch. Until now each reading was
tried in turn, refs before hashes, and the first match won. So what a string
meant depended on which refs a repository happened to hold, and a repository
gains refs from every fetch.

Creation checked only git's syntax. `HEAD`, `-x`, and a graph called
`graphs` (a word acetone uses under `refs/acetone/`) were all accepted.
Creating `a/b` beside `a` failed with an untyped backend error.

## Decision

**The form of a refspec decides its meaning, before any ref is read.**

1. 40 or 64 hex digits is an object hash, and never a ref. If it names no
   commit here, it is unresolved. Git reads a full hash the same way.
2. `HEAD`, or `@` for short, is the current head, and never a ref.
3. `refs/…` is that exact path. It does not fall back to a tag or branch
   whose short name begins with `refs/`.
4. Anything else is a short name. A name that is both a tag and a branch is
   refused (`AmbiguousRefspec`), naming both full paths. Git warns and takes
   the tag; acetone's answers go to scripts, which do not read warnings. The
   rule holds even when both point at one commit, so an answer does not
   change to an error when a branch later moves.

**New branches and tags may not take a name of another form**: a full hash,
`HEAD`, `@`, git's other `*_HEAD` words, or anything starting with `-` or
`refs/` (`ReservedName`). Nor may one be a path prefix of an existing name in
its namespace, or the reverse (`NameConflict`).

**New graphs** follow the same rule, and may not take a word acetone uses
beside graph names under `refs/acetone/` or `refs/worktree/acetone/`:
`graphs`, `merge-head`, `migrate-journal`, `workspace`, `workspaces`,
`worktree-anchors`, `worktree-graph-anchors`. These compare without case,
since some file systems ignore it.

**The rules bind creation, not use.** Existing refs and graphs with such
names still list, open, check out and delete, and the manual gives the steps
to rename them. A clone can still attach such a graph, but only by naming it:
with no `--graph`, `attach` says what it found rather than take a reserved
name because a remote offers it. `attach` keeps every branch a remote carries, whatever it is
called, because rules 1 to 3 already settle what a refspec means.

## Consequences

- `--at <hash>` gives one answer in every clone.
- Breaking: a short name that is both a tag and a branch used to mean the
  tag. A ref named as a hash is now reached only by its full path. This
  replaces the order the CLI reference and CHANGELOG 0.3.1 describe.
- Library: `GraphError` (non-exhaustive) gains `AmbiguousRefspec`,
  `ReservedName` and `NameConflict`. The daemon reports the first as
  `ambiguous-ref`.
- Rejected: refusing to open a repository that holds such names (it would
  lock people out of their data), and a `rename` command (creating and
  deleting already do it for branches and tags; a graph takes a few git
  commands, given in the manual and tested).
