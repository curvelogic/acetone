# ADR-0122: An integer and a float compare by their exact values

*Status: accepted (Phase 14, `acetone-7qw.18`) · Date: 2026-12-30 · Amends: ADR-0040, ADR-0120*

## Context

`=`, `<`, `IN` and `ORDER BY` turned the integer into a float before comparing
it with a float. Past 2^53 not every integer is a float, so
`9007199254740993 = 9007199254740992.0` was true, and so was the same with
`9007199254740992`: two different integers equal to one float. `DISTINCT` and
grouping compared exactly, and disagreed. A sort had no consistent order to
follow. And a seek for such a float had to give way to a scan, since one integer
was not all it could match.

## Decision

1. **One comparison, by exact value**, serves `=`, `<>`, `<` and the others,
   `IN`, a pattern's property map, `ORDER BY`, `min` and `max`. `DISTINCT` and
   grouping agree with it, as `UNIQUE` does (ADR-0116). openCypher asks for no
   less, and Neo4j does the same.
2. **A number has at most one equal of the other type**, so a key or index
   lookup looks for those two and need not scan, whatever the size.
3. **A range seek with a bound past 2^53 is still left to the scan.** It would
   be right with the bound rounded the safe way, but nobody has needed it.
4. **Arithmetic is unchanged**: `9007199254740993 + 0.0` is a float, and
   rounded.

## Consequences

- A query that relied on a rounded match past 2^53 no longer finds it: an
  integer key 9007199254740993 is not found by `9007199254740992.0`. Below 2^53
  nothing changes.
- No stored format changes.
