# ADR-0129: Constraints are checked once, at save

*Status: accepted (Phase 14, `acetone-7qw.25`) · Date: 2026-12-30 · Amends: ADR-0061, ADR-0066, ADR-0110, ADR-0115 · Amended by: ADR-0130 (point 3: every label a node bears)*

## Context

Declared types were enforced by the save. `REQUIRE`, `UNIQUE` and a
relationship's discriminator were not: each writer had its own check, and there
were four copies of the rules, with two sets of errors for one breach. So a
library caller could store what Cypher refuses. The commands that declare a
label or put a node read a snapshot before they took the writer lock, so a
second writer could slip in between.

## Decision

1. **`Transaction::save` enforces every constraint, for every caller**, under
   the writer lock, on the state it is about to leave. One checker serves the
   save, a merge and `fsck`, and one type, `ConstraintViolation`, describes
   what it finds. Import counts its own claims as before, in the same type.
2. **A breach is charged to the change that makes it.** A save is refused for a
   breach if it wrote the node or relationship (for `UNIQUE`, any node that
   shares the value), or if it newly declares what is breached. A breach that
   was there before stops no unrelated write, and declaring a label again does
   not raise the constraints it had already.
3. **`UNIQUE` is about the nodes whose primary label declares it.** It is a
   lookup where the property has an index of its own, unless the value is a
   list. Otherwise the label is scanned once.
4. **`Transaction::save_unchecked` leaves `REQUIRE`, `UNIQUE` and missing
   discriminators unjudged.** Import's batches use it, since import judges the
   whole source at its end, and so may a caller that builds or mends a graph
   with breaches. It still enforces what reads rely on: declared types, declared
   keys and that a relationship has both its nodes.
5. **Taking a side of a merge conflict is judged by declared types alone**, as
   the merge may not be complete without it and finishing it judges the rest.
   Any other write during a merge is judged like any write.
6. **A relationship must hold its type's discriminator when it is added.** One
   stored without it can still be changed, and `rekey` and `rename-rel-type`
   can still move it.
7. **A save can be given a deadline**, `Transaction::set_deadline`, so that a
   query's time limit still covers the scan.

## Alternatives

- *Judge the whole graph at each save.* One old breach would then stop all
  work, its repair included, and each save would cost as much as `fsck`.
- *Keep Cypher's own check as well*, for its place in the query. The save names
  the node or relationship, and that is enough to find the place (ADR-0127).

## Consequences

- A library caller that stored a breach is now refused, with
  `GraphError::Constraints`.
- A library save that writes a `UNIQUE` value with no index on it costs a scan
  of the label, as it did in Cypher and `put-node`.
- A node that breaches a constraint already must be mended in the save that
  next writes it, `rekey` included.
- `UNIQUE` in Cypher no longer finds a clash, through an index, with a node that
  bears the label only as a secondary one. `put-node`, a merge and `fsck` never
  did. What secondary labels should mean is `acetone-3r0z.4`.
- Load-Bearing Invariants 1 to 5 are untouched: a save that is accepted stores
  what it stored before.
