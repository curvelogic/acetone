# ADR-0124: How surrogate keys work

*Status: accepted (Phase 14, `acetone-3r0z.5`) · Date: 2026-12-30 · Amends: ADR-0021*

## Context

A label can be declared `KEY SURROGATE` (spec §2): its key is one property,
`_id`, that acetone makes up. `CREATE` has done so since 0.5.0, but no decision
record said how it works, and the glossary said that there are no such keys. And
`import` refused a row without an `_id`, so data with no natural key, the
case the feature is for, could not be imported.

## Decision

1. **A surrogate key is visible and ordinary.** `_id` is a declared string key,
   under every rule for keys: `SET` and `REMOVE` cannot change it, the node's
   record does not repeat it, an export carries it. acetone still has no hidden
   node ids.
2. **`_id` is made up where a node is described without naming it:** a `CREATE`,
   a `MERGE` that finds no match, and an imported row whose `_id` is absent or
   null (an empty CSV cell is absent, ADR-0109). It is a ULID: 48 bits of
   milliseconds and 80 random bits.
3. **An `_id` that is supplied is kept**, whatever its text, so an export reads
   back as the same nodes.
4. **In Cypher a null `_id` is refused.** There it is more likely an unset
   parameter, and `MERGE` would make another node each time it ran. In a file it
   is how some formats write a missing value.
5. **Commands that name a node by its key do not make one up:** `put-node` and
   the endpoints of an imported relationship.
6. **Two branches that each make up an `_id` have made two nodes**, and a merge
   keeps both, with no conflict: nothing in the data says that they are one.
   Two that supply the same `_id` have written one node, and it merges as one.
   Joining nodes found to be the same is ADR-0071's subject.
7. **An import says how many it made up.** Importing the same rows again makes
   their nodes again, so it is not the no-op that ADR-0021 promises for other
   sources; and a misspelt `_id` column would otherwise go unseen. The library
   has the number in `ImportOutcome::Committed`, and the daemon in its reply.

## Consequences

- The random part is in the data, not in how it is stored: the same nodes give
  the same roots, whatever the order or the batch size (Invariant 1), and a merge
  is still a function of its three inputs (Invariant 4).
- Rejected: deriving `_id` from the row's contents, so that a second import
  changes nothing. Two equal rows would be one node, and a corrected row a new
  one beside the old. A source with something to derive it from has a natural key.
- No stored format changes.
