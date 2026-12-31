# ADR-0140: A key lookup sees every label

*Status: accepted (Phase 14, `acetone-ujss.11`) · Date: 2026-12-31 · Amends: ADR-0120, ADR-0123, ADR-0128*

## Context

`MATCH (n:L {k: 1})` looks up the node stored under the key `(L, 1)`. A node
stored under another label can bear `L` as a secondary one and have `k = 1`:
`import --labels` and the library write such nodes, though Cypher does not. A
match found it where no node had the key of its own, because the lookup then
gave way to a scan (ADR-0120). Where one had, the match left the other out, and
so did `IN`, joins, writes and `AT`. A scan finds both.

Storage format 2 now lists the nodes that bear each secondary label (ADR-0139).

## Decision

1. **A key lookup gives every node that bears the label and has the values**,
   as its primary label or a secondary one. A lookup and a scan give the same
   rows.
2. **The nodes that bear the label only as a secondary one are read once for a
   query**, when it first looks that label up, and filed by their values of the
   label's key. Later lookups of the label use what was filed. A version's map
   says which nodes to read; where it lists none, nothing is read.
3. **In a version of storage format 1, which has no map, that first lookup
   passes over every node of the other labels**, as a match on a label does
   there. The first change to the graph gives it the map.
4. **The label is scanned instead** where more of those nodes have the values
   than are worth reading one at a time (ADR-0065), where filing them all would
   take more than 512 MiB or the query's memory limit, and where the time limit
   passes first.
5. **A miss no longer means a scan because a node somewhere bears the label.**
   The pass over the nodes that a first miss makes (ADR-0120) now looks only for
   nodes whose stored key is not what the schema says.

## Alternatives

- **Give a lookup up for a scan wherever a node bears the label as a secondary
  one.** One such node would cost every lookup of the label a scan.
- **Read those nodes again for each lookup.** A join of 10,000 rows would read
  them 10,000 times.
- **Store them by the values of the label's key**, as an index does. Every
  write would keep it up, for lookups that few graphs need. An index on the
  property already serves a match on it, whichever label is the primary one.
- **Leave format 1 as it was.** A lookup there would stay fast and wrong, and
  an old version named by `AT` could never be mended.

## Consequences

- With 200,000 nodes, half of them of the label, one lookup takes 0.1 ms where
  no node bears it as a secondary one, 0.2 ms where 3 do and 43 ms where 20,000
  do. 2,000 lookups in one query take 47, 49 and 122 ms.
- In storage format 1 the first lookup of a label in a query takes 12 ms more on
  that graph, in proportion to the nodes of other labels.
- A `MATCH`, `SET`, `DELETE` or `MERGE` by key may now reach a node it left out
  before.
- A key lookup reads the nodes that bear the label as a secondary one, so it
  fails where one of them is damaged, and in format 1 where the labels of any
  node are. A scan of the label already did.
- What is filed is not counted towards the query's memory limit, but kept within
  it, as other memos are.
- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
