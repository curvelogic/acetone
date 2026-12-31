# ADR-0115: What reading a label reads

*Status: accepted (Phase 14, `acetone-yljb.2`, `acetone-7qw.15`) · Date: 2026-12-30 · Amends: ADR-0040 · Amended by: ADR-0129 (point 4 is now the save's), ADR-0130 (point 4's scan is of all nodes), ADR-0139 (a map replaces point 1's passing over, but in storage format 1)*

## Context

A match on a label with 4 nodes decoded every node of every other label, and
so did `list-nodes --label`. A write to a label with a `UNIQUE` property that
has no index read the whole graph once for each node it wrote.

A node's key begins with its primary label, so the nodes with that primary
label are one range of the `nodes` map. Its secondary labels are only in its
record. Nothing stored says which nodes bear a label as a secondary one.

## Decision

1. **A match on a label reads that label's range first**, and decodes every
   node in it. It then passes over the stored bytes of the other nodes, but
   reads no further into a record than its secondary labels, which come first.
   It decodes the record only if they include the label.
2. **A match that stops early**, for a `LIMIT`, may never leave the range.
3. **`list-nodes --label` lists by primary label**, as it always has, so it
   reads the range and nothing else.
4. **`UNIQUE` is a lookup where the property has an index of its own.** Where
   it has none, one scan of the label's range checks all the values a
   statement writes. Required and typed properties are checked on the node
   being written, and read no other.

On 200,000 nodes, a count of another label's 4 went from 0.59 s to 0.06 s, and
with `LIMIT 1` from 0.27 s to 3 ms. Creating 10 nodes in a label of 200,000 with
an unindexed `UNIQUE` property went from 4.6 s to 1.3 s; the rest is the load
of the graph that every write still does (`acetone-yljb.9`).

## Alternatives

- *Store which nodes bear each secondary label*, as an index does. Then a
  match would read only the nodes it returns. It changes the stored format, so
  it waits for the next one (`acetone-5ji3`).
- *Refuse a secondary label that declares a key*, so that a match on a declared
  label need not look for one. Secondary labels are to become a feature, with
  constraints of their own (`acetone-3r0z.4`).
- *Make an index for every `UNIQUE` property.* That too is stored, for every
  commit, whether or not anyone wants it.

## Consequences

- A match on a label still takes time in proportion to the graph, though about
  a ninth of what it was.
- Without an `ORDER BY`, a node that bears the label as a secondary one now
  comes after those that have it as their primary one. No order was ever
  promised.
- A damaged record of another label no longer stops a match on this one, unless
  the damage is to its secondary labels. `fsck` still reports it.
- Where one statement breaks `UNIQUE` more than once, it may name a different
  one of the breaches than before.
- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
