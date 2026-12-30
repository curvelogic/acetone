# ADR-0100: Where a match starts, and what a lookup can use

*Status: accepted (Phase 14, `acetone-yljb.5`, `.3`, `acetone-7qw.19`) · Date: 2026-12-29 · Amends: ADR-0065*

## Context

A pattern was always matched from its leftmost node, and a key or index
lookup was planned only for a literal or a parameter. So
`(a)-[:R]->(b:N {id: 5})` scanned every node, where the same pattern written
from `b` was one lookup; and `UNWIND $rows AS r MERGE (n:N {id: r.id})` read
the whole label for each row. On 160,000 nodes both met a limit.

An equality in the pattern's map and one in the `WHERE` were also planned
apart, so a composite key or index with one property in each was not used.

## Decision

1. **A hint says where a value is written**, not what it is. The binder
   collects the pins on each node's properties from its map and from the
   `WHERE`'s conjuncts into one table. The executor evaluates a pin for each
   incoming row, once the row binds every variable it reads. Any expression
   counts, bar those that would walk a pattern or a list for themselves.
2. **`n.p IN list` is a lookup for each item**, or for each combination where
   several properties have lists. They are used only if together they stay
   within the budget one lookup has (ADR-0065), and each counts as a scanned
   candidate, since looking is work even where nothing is found.
3. **A match starts at**, in order: the leftmost node the row already binds; a
   node whose whole key is pinned; the node with the smallest lookup, sized as
   in ADR-0065; the leftmost node with a label, by scanning it; the leftmost
   node. From there it goes to the right end, then back and to the left end.
   Paths and relationship lists are still given in written order.
4. **A pattern whose maps read its own variables**, as in
   `(a)-->(b {k: a.k})`, starts at its left end until those are bound.
5. **Patterns separated by commas run in written order.** So do clauses.
   *(ADR-0104 matches each inside the one before.)*
6. **A pin that cannot be evaluated is not used.** The scan then meets the
   same error, if any node gets as far as the comparison.

## Alternatives

- *Reorder comma patterns too.* The next step if queries need it. It wants
  sizes for scans and expansions, which nothing here estimates, and today the
  writer of a query can choose the order.
- *Prefer a small lookup to a bound node.* A bound node is one node and needs
  no reading. Expanding it can cost more where it has very many
  relationships, but nothing tells us that beforehand.
- *Copy the value's expression into the hint.* A long query with many hints
  would then take time and memory in proportion to both.

## Consequences

- Without an `ORDER BY`, rows can come in another order than before. No order
  was ever promised.
- What a query is charged changes with where it starts, so a query near a
  limit may now pass it, or in a rare case meet it.
- Values being looked up count towards the memory limit (ADR-0087), and each
  combination of an `IN` lookup is made only when its turn comes.
- A lookup by key does not see a node that bears the label as a secondary one
  (`acetone-ujss.11`). That was so for literals; it now reaches joins and `IN`
  as well. Cypher cannot write such a node, only the library can.
- A lookup by key that finds nothing still scans the label, and so does any
  lookup after the statement's first change. Merging many *new* keys is
  therefore no faster yet (`acetone-yljb.7`, `acetone-yljb.10`).
