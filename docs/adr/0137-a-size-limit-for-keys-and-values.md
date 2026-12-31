# ADR-0137: A size limit for keys and values

*Status: accepted (Phase 14, `acetone-5ji3.4`) · Date: 2026-12-31 · Amended by: ADR-0139 (the limit covers the map of secondary labels)*

## Context

Nothing limited the size of a map entry. A chunk is never cut before its second
entry, whatever their size (ADR-0006), and a store takes no chunk over 64 MiB.
So two nodes of 40 MiB could each be stored alone, and failed together, with an
error about an object that named neither. Whether a write worked depended on its
neighbours in the map.

## Decision

1. **A new entry has a key of at most 1 MiB and a value of at most 8 MiB**, both
   as encoded. This holds for nodes, relationships, indexes and the schema, and
   not for the list of a merge's conflicts, which no commit holds. A node's value is its secondary labels and all of its properties
   together. A relationship's key has the keys of both its nodes in it. An index
   entry's key has the indexed values and the node's key, so an indexed value
   comes under the limit for keys.
2. **Every path that makes an entry refuses a larger one**, with
   `GraphError::TooLarge`. It gives the entry, its size, the limit, and the
   property that takes the most of it. The paths are a save, which every writer
   goes through; the declaration of an index over stored nodes; and a merge.
3. **A merge refuses too**, and does not report a conflict. Two branches may each
   be within the limit and their merged record over it. The merge stops, whichever
   branch it is run on, and changes nothing. Shorten a property on either branch
   and merge again. A merged record no larger than one of the two sides' is let
   through, since only an earlier version can have stored one so large.
   `resolve` has the same rule, since taking a side puts its values beside what
   the merge took from the other. If it refuses, the conflicts stay open.
4. **What is stored already is under no limit.** It can be read, copied by
   `migrate` and `reindex`, taken by a merge or by `resolve`, and written again
   as it is. A change to such a value must bring it within the limit. A change to
   the properties of a node with a larger key is no new key, and is let through.
5. **No stored form changes**, and `format_version` stays 2. A reader must take a
   larger entry, since earlier versions could write one.

Two whole entries at 8 MiB and 1 MiB, keys included, take 18 MiB of the 64.
Ordinary text of 8 MiB also fits in one of the daemon's 16 MiB frames. 1 MiB is far
over any natural key, and leaves room for the keys of two nodes in a
relationship's.

## Alternatives

- **Cut a chunk before a second large entry.** An inner node must have two
  entries or a tree may never end in one root (ADR-0006). It would also change the
  chunks of graphs that work now, and so their hashes.
- **Store large values outside the tree.** That is a new form of value. It can
  still be added, and the limit does not stand in its way.
- **A limit for each property.** A node with many properties would still have no
  limit.
- **Report a merge that is too large as a conflict.** It would need a new kind of
  conflict on every surface, for a case that one shorter property resolves.
- **Limits that a repository can set.** Two clones could then disagree on what may
  be written.

## Consequences

- An import, query or script that wrote larger values stops working, and is told
  which property to shorten.
- A property with an index cannot hold long documents. Its value may have about
  900 KiB of text, since text takes nine bytes in a key for each eight.
- Where two branches each added to a node that was too large already, the merge is
  refused until one of them shortens it. `resolve` may refuse such a node too: take
  the other side, or write the node again within the limit.
- `rekey` and `rename-rel-type` give relationships new keys, and so refuse one
  that would still be over a limit.
- A whole-graph export of a graph with larger entries does not import until they
  are shortened.
