# ADR-0139: A map of the nodes that bear each secondary label

*Status: accepted (Phase 14, `acetone-5ji3.5`) · Date: 2026-12-31 · Amends: ADR-0115 (points 1 and 2), ADR-0132 (points 1, 2 and 4), ADR-0137 (point 2) · Amended by: ADR-0141 (format 1 lacks the list of mistyped labels too; a commit brings the workspace to version 2)*

## Context

A match on a label finds the nodes with that primary label in one range of
`nodes`. Those that bear it as a secondary one can be anywhere, and only their
records say so. ADR-0115 left the match passing over the stored bytes of every
other node, and storing which nodes bear a label for the next storage format.
That is format 2, which may gain fields (ADR-0132).

## Decision

1. **A manifest has a sixth map, `secondary_labels`.** Its key is
   `[String(label), node key]` and its value is empty. The second part is the
   node's key in `nodes`, byte for byte, so the nodes of a label are in the order
   they have there. There is one entry for each secondary label in each record,
   whatever the label: one that nothing declares, the empty text, or the node's
   primary label again.
2. **The field is left out when the map is empty**, which is its default. A graph
   with no secondary labels keeps the manifest it had, byte for byte. ADR-0132
   has a decoder refuse a field that is stored with its default. This decoder
   cannot: a manifest has only the root of the map, which does not say that the
   map is empty. So `fsck` reports that.
3. **The map is derived from `nodes`** (Invariant 5). A save applies what its
   nodes change. A merge, `reindex` and `migrate` build it from `nodes`. `fsck`
   compares the stored root with the one `nodes` gives, and a difference is an
   error, as for an index. So is an empty map that is stored. A record that does
   not decode has no entries: `fsck` reports the record, and does not compare the
   map.
4. **A match reads the label's own range, then the label's entries, and then only
   the nodes they name.** An entry whose node is not there is passed over, as for
   an index.
5. **A version-1 manifest does not say what the map holds**, which is not the
   same as an empty one. A match in such a version still passes over the other
   nodes. The first change to such a graph builds the map, reading every node
   once. An empty commit of one builds it too, so every new commit has version 2.
   A workspace that has not changed may stay in version 1, and one that is only
   marked as in a merge does.
6. **Two manifests that differ only in that are the same graph.** The library has
   `Manifest::is_same_graph` for it, and every comparison of ADR-0132 uses that.
7. **An entry comes under the limit for keys**, 1 MiB for the label and the node's
   key together (ADR-0137). A save refuses a longer one, unless the node bore that
   label already. A merge needs no rule: each entry it makes is of a label that
   one of the sides has on that node.

## Alternatives

- **An index map for each secondary label.** A name for each would be needed, and
  a graph with many labels would have a long manifest.
- **Labels in the `nodes` key.** The primary label is part of a node's identity
  (Invariant 3) and its secondary labels are not: adding one would move the node
  and rewrite its relationships.
- **Entries only for declared labels.** Declaring a label would then have to scan
  the nodes, and a query for one that is not declared would still pass over them.
- **A mandatory field, or an empty map stored.** Every graph's manifest would
  change, and equal graphs from two builds of version 2 would differ.
- **Building the map when a version-1 graph is read.** Each query would pay for
  it, and a read writes nothing.

## Consequences

- A match on a label reads nothing of a node that does not bear it, but for those
  that share a chunk with one that does. Finding three of 8,000 nodes by a label
  that only they bear reads 6 chunks, and reading every node 227.
- The first write to a graph that 0.7.0 wrote reads every node, once. The memory
  that takes is not counted against a statement's limit, but the time is.
- Each secondary label costs an entry of the length of the label and the node's
  key, and a changed chunk or so in each commit that adds or removes one.
- A graph made by a build of format 2 from before this decision, if it has
  secondary labels, lacks the map. None was released. `fsck` reports it, and
  `reindex` and `migrate` mend it.
- An acetone that does not know the field refuses a graph that has it, by name.
- Constraints on a label (`UNIQUE` without an index of its own, and changes to a
  label's definition) still pass over all nodes.
- A damaged record can be replaced or deleted, and stops no write to another
  node, whatever version the graph was in. The labels it bore cannot be read, so
  entries of theirs stay until `reindex`. A map built while the record is there
  has none, so a match on a secondary label does not meet it and gives no error.
