# ADR-0099: A save changes the anchors it starts from

*Status: accepted · Date: 2026-12-29 · Bead: acetone-taf · Amends: ADR-0015, ADR-0023*

## Context

Every workspace and commit anchors its manifest's complete chunk set (ADR-0015),
and each save and commit rebuilt that set by walking all the maps. A commit also
counted every node and edge for the `README.md` in its tree (ADR-0023). So the
cost of recording one change grew with the graph: at 400,000 nodes a commit took
78 ms, against 5 ms on an empty graph.

## Decision

**Anchors are changed, not rebuilt.** A save starts from the workspace tree it
replaces, and a commit, checkout or merge from the commit it follows. If that
version has the same manifest, its anchor tree is used as it is. Otherwise the
two manifests' maps are compared (`acetone_prolly::chunk_set_change`): a chunk
both hold roots the same subtree, so only what differs is read. A chunk that
leaves one map is looked up in the others before it is dropped, since maps can
share chunks. Only the shards that change are written. The result is the same
tree, byte for byte, that a rebuild gives, so nothing about the format changes.

**The set is built afresh** when there is no version to start from, when it has
no anchors or cannot be read, when a chunk that has to go is not in them, and by
`acetone reindex` and `acetone migrate`.

**The commit's `README.md` no longer gives counts.** It says what the commit is
and how to read it. Keeping the counts up to date would have meant reading them
back out of text written for people. `MATCH (n) RETURN count(n)` gives them.
`migrate` carries each commit's own text over, so old commits keep theirs, and
their hashes.

## Consequences

- One change costs the same at any size, near enough: put-node and commit take
  about 5 ms each at 0, 40,000 and 400,000 nodes. A shard holds 1/256 of the
  chunks and is rewritten whole, so a little growth remains.
- **A gap in the anchors can last.** Every save used to close one. Now a save
  only closes a gap it meets. `fsck` reports any gap as an error, as before, and
  `reindex` closes one in the workspace, `migrate` those in commits.
- **A save no longer notices a chunk that is missing or not a chunk** in a part
  of the graph it does not touch. `fsck` does.
- `NewCommit` takes a ready-made anchor tree beside the list of chunks.
