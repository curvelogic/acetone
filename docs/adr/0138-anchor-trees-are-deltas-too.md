# ADR-0138: Anchor trees are packed as deltas too

*Status: accepted (Phase 14, `acetone-yljb.18`) · Date: 2026-12-31 · Amends: ADR-0011*

## Context

A commit keeps its chunks from git's collector by listing them in an anchor
tree, `.acetone/chunks/`, which has one shard for each first byte of a hash.
`gc` stored a rewritten chunk as a delta against its predecessor, but every
rewritten shard whole. A shard is a list of hashes, which do not compress. Over
20 commits that each changed 1% of a graph of 10,000 hosts, trees were 58% of
what the pack grew by, and the smaller the commits, the larger the share.

## Decision

1. **`gc` stores an anchor tree, and each of its shards, as a delta against the
   last one it wrote for the same place.** Its walk goes through commits before
   trees, so it comes to the trees of a history oldest first, and that is the
   version which was replaced. No other tree is treated so: the rest are a few
   entries long.
2. **Nothing is recorded when a tree is written.** The history says what replaced
   what. So this works for a clone, for a history that `migrate` rewrote, and for
   every commit made before now.
3. **The guards of ADR-0011 and ADR-0125 hold unchanged**: a delta is checked by
   applying it, every 32nd version is whole, and so is one that would take too
   much memory to read. A tree is a base only for a tree, whatever a damaged
   repository has where a shard should be, because a delta is read back as an
   object of its base's kind.
4. **The trees held as bases take at most 64 MiB**, the last version of each
   place and no more. That does for a graph of about a million chunks, or 650,000
   with SHA-256. A tree that finds no room is not held, so the next version of it
   is stored whole.

## Alternatives

- *Record a hint for each tree, as for each chunk.* It adds a write to every
  save, is lost on a clone, and a save that no commit kept breaks the chain.
- *Plan the trees with the chunks.* Each would be read twice, or all held at
  once.

## Consequences

- Over the 20 commits above, the pack grew by 0.91 MB, down from 1.37, and trees
  are 37% of that, down from 58%: 336 KB, from 790. Over 300 commits of 5 hosts
  each, the whole pack is 3.1 MB, down from 5.2.
- On a branch, the first version of a shard is a delta against another branch's,
  which is larger than one against its own parent's. So is a shard that went back
  to an earlier version and then changed: its base is the last one written, not
  the one it went back to.
- Reading an anchor tree back may take 31 deltas, as reading a chunk may. On the
  same 300 commits, neither `gc` nor a commit made after it takes measurably
  longer, and nor does `fsck` on 30 of them.
- Format impact: none. The objects are the same, and packs remain plain git.
