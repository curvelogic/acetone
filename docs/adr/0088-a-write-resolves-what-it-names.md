# ADR-0088: A write resolves only the conflicted properties it names

*Status: accepted (Phase 14, `acetone-dxhx.1`) · Date: 2026-12-29*

## Context

ADR-0035 made merge conflicts per-property and required that resolving one
preserve the rest of the entity. `acetone resolve` did that. Ordinary writes
did not: a save cleared every conflict on any key it wrote. With two
conflicted properties on one node, `SET p.a = …` cleared the conflict on `b`
as well, the commit was accepted, and both sides' value of `b` was lost.

A conflicted property is left out of the merged record. So the record a write
stages cannot show the difference between `b` removed on purpose and `b`
still undecided: `b` is absent either way.

## Decision

1. **The writer says what it decided.** `Transaction::resolve_node` and
   `resolve_edge` take the properties a write named, as `NamedProperties`.
   Saving clears the conflicts on those. The Cypher write path collects them:
   `SET x.p`, `REMOVE x.p` and each key of `SET x += {…}`, nulls included,
   name one property. `SET r = {…}` names all of a relationship's. (On a node
   that statement is refused, because it would drop the key.)
2. **A value is also a decision.** `put_node` and `put_edge` resolve each
   property the staged record carries a value for, because a conflicted
   property has none until somebody gives it one. A conflicted property the
   record leaves out stays conflicted. `put-node`, import and library callers
   therefore need no change to resolve by value, and cannot drop a property by
   not mentioning it.
3. **Deleting the entity resolves everything on it**, also when the same save
   re-creates it.
4. **Whole-record conflicts are unchanged**: where existence is disputed, or
   for a schema entry, any write to the key resolves it.

## Consequences

- A merge can be resolved property by property, by hand or with
  `acetone resolve` for what is left. `status` counts what is outstanding.
- A library caller that resolved a conflict by writing a record *without* the
  property now has to name it. The failure is a refused commit, not lost data.
- The `conflicts` map's encoding is unchanged, so `format_version` stays 1.
- Rejected: comparing the staged record with the merged one. Removing a
  conflicted property changes nothing in the record, so `REMOVE` could never
  resolve.
