# ADR-0112: Writing null removes a property, on every path

*Status: accepted (Phase 14, `acetone-h7j3`) · Date: 2026-12-30 · Implements and amends: ADR-0061 · Amends: ADR-0109 · Amended by: ADR-0127 (`MERGE` refuses a null in its pattern)*

## Context

ADR-0061 ruled that only a non-null value satisfies `REQUIRE`, but nothing
enforced it. `SET` removed a property given null, while `CREATE`, `MERGE`,
import and the library stored the null. A stored null satisfied `REQUIRE`, two
of them collided under `UNIQUE`, and a graph that held one had another root
than the same graph without the property.

## Decision

1. **A new write of null leaves the property out**, on nodes and
   relationships, whichever path writes it. `Transaction::put_node` and
   `put_edge` see to it for every caller. In a merge, a null given to them
   decides on the property, as removing it does, so it resolves the conflict.
   In Cypher the rest of the statement sees the property as absent too.
   *(ADR-0127: a `MERGE` whose pattern holds a null is refused.)*
2. **A null for a key property or a declared discriminator is refused**, as
   leaving it out is.
3. **A stored null reads as absent**: in queries, exports, `REQUIRE`,
   `UNIQUE`, indexes, merges, `rekey` and `rename-rel-type`. Where both sides
   of a merge have the record, a side that only stored a null where there was
   nothing has not changed that property. If the other side deleted the record,
   it is still a conflict: records are compared as they are stored.
4. **Stored nulls are not swept up.** `migrate` keeps them, and so does import
   for what its source does not carry. A record loses its nulls when something
   writes that record again; taking a side of a conflict over a whole record
   stores that side's as it is, nulls included. `get-node`, `list-nodes --json`, `diff` and
   `report` go by the stored record, so a null can still be seen there.
5. A null inside a list is a value of the list, and stays.

`fsck`'s finding for a null beside a key (ADR-0094) stays, though such a null
no longer hides the key.

## Consequences

- A graph whose required properties hold null is now in breach. `fsck` and
  `declare-label --require` name the nodes, a merge that touches them reports
  a conflict, and a write that leaves the property null is refused. An
  ordinary write of a value repairs them.
- Importing the same source again over a graph that stored its nulls makes one
  commit, which drops them.
- An export of a graph with stored nulls, imported again, has another root.
  JSON no longer keeps null apart from absent, which ADR-0109 said it did.
