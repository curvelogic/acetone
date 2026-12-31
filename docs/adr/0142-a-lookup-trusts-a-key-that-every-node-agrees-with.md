# ADR-0142: A lookup trusts a key that every node agrees with

*Status: accepted (Phase 14, `acetone-ujss.13`, `acetone-ujss.14`) · Date: 2026-12-31 · Amends: ADR-0120, ADR-0123, ADR-0140 (points 1 and 6), ADR-0141 (points 1, 4 and 5)*

## Context

A node's key values are in the key it is stored under. An earlier version could
store a node whose record gives a key property another value, or whose key has
more or fewer values than its label declares (ADR-0094). Such a node reads as what
its record holds. A lookup by key went by the stored key, so where another node had
the key looked up, it left this one out. A scan found both.

An index takes a key property from the key as well, so a lookup by an index on
such a property left the node out always. An unfinished merge made the same fault
in sound graphs: it may hold nodes stored under the key that one branch declared,
beside the other branch's declaration (ADR-0096).

As with ADR-0141, the rows that a lookup finds say nothing of the ones it misses.

## Decision

1. **`mistyped_labels` also names the primary label of each node that contradicts
   its key**, as ADR-0094 has it: a record that holds another value for a key
   property, null included, or a key of another length than declared. This holds
   whether or not the label declares a type. A label that a node bears only as a
   secondary one is not named for it, since its key binds nothing there.
2. **A lookup by key, of any value, relies on stored keys only if the list does not
   name the label.** Otherwise the match scans.
3. **A lookup by an index, equality or range, on a property that is in some label's
   key relies on the index only if the list names no such label.** Other properties
   come from the record, for a query and an index alike.
4. **This holds during a merge too.** The merged workspace has its own list, made
   from the nodes and declarations it holds.
5. **In a version of storage format 1, which has no list, the first such lookup in a
   query passes over the nodes to find out**, as a lookup that finds nothing does
   (ADR-0120).

A save keeps the list as before. It refuses a node that contradicts its key, taking
a side of a conflict included, and a first declaration over one, so a graph with no
list gets none. `fsck` checks the list, and `reindex` and `migrate` mend it.

## Alternatives

- **A second list.** A label with a wrong type, and no wrong key, would keep its
  lookups of numbers. That is for a state that should be mended soon, and it costs
  another field for ever.
- **File a node in an index by what it reads as.** That mends index lookups alone.
  It also changes what a sound index holds, so `fsck` would call indexes in old
  commits wrong.
- **Say that a lookup may leave such a node out.** The spec did. A query then gives
  fewer rows when an index is declared, and says nothing.

## Consequences

- In a graph that `fsck` finds no error in, the rows of a match do not depend on
  whether it used a lookup.
- A graph that this version has written, and that has no fault, is as fast as it was.
- In a format-1 graph of 200,000 nodes, the first lookup by key in a query takes
  78 ms where it took 13 ms, and the first by an index on a key property 51 ms where
  it took less than 1 ms. The first change to the graph ends that, but for its older
  versions.
- There a lookup by key gives way to a scan, which reports it, if any node's record
  is damaged.
- A label on the list has no lookups by key at all, of numbers either, until the
  fault is mended; nor has an index on a property of its key. As the list does not say
  which fault a label has, text is not looked up by any index on the label either
  (ADR-0141).
- A lookup by key that finds nothing still passes over the nodes, in format 2 too: the
  list judges a node with a damaged record by its key alone, and the pass meets one
  whose labels cannot be read, so that the scan reports it.
- During a merge a lookup by key no longer passes over the nodes first, in format 2.
- The manifest's encoding does not change, and a sound graph keeps its manifest byte
  for byte. A graph made by a build of format 2 from before this decision, if it has
  such a node, lacks the entry. None was released. `fsck` reports it, and `reindex`
  and `migrate` mend it.
