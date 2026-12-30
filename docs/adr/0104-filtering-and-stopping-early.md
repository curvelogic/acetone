# ADR-0104: A match filters and stops early, and the row limit counts results

*Status: accepted (Phase 14, `acetone-yljb.4`, `.6`) · Date: 2026-12-30 · Amends: ADR-0036, ADR-0074 §6, ADR-0100 §5 · Amended by: ADR-0108 (a daemon query's memory)*

## Context

A `MATCH` built every combination of its patterns, then applied the `WHERE`,
then handed all the rows on. So `MATCH (a:N), (b:N) WHERE a.x = b.y` over
1,000 nodes made a million rows to keep a few, and `LIMIT 1` after a match
cost as much as counting everything. The row limit counted every one of those
intermediate sets, so both failed on it. So did `MATCH (n:N) RETURN count(n)`
through the daemon, whose limit is 100,000 rows, though it returns one.

## Decision

1. **Each condition joined by `AND` applies once the match has bound what it
   reads.** One that walks a pattern or a list, or makes a `range()`, waits
   for the end of the pattern that binds it, and for every condition written
   before it to hold: it can cost more than the steps it saves, and those
   before it may be there to guard it. Past
   the first 64 conditions, or for one that reads more than 8 of the clause's
   variables, it waits for the end of the clause.
2. **An early condition never raises an error.** `WHERE b.ok AND 10 / a.x > 1`
   does not divide by zero while `b.ok` is false, whichever is known first. If
   an early condition fails, the `WHERE` as written decides at the end. It can
   spare a query an error, as a lookup already can (ADR-0100).
3. **Patterns separated by commas are matched one inside another**, not one
   set after another, so no cross product is held. Rows come in the same order
   as before. A long list of patterns is matched in groups of 32 nodes, to
   bound the stack.
4. **`MATCH` and `UNWIND` stop once the clauses after them have enough rows**:
   where only plain projections lie between them and a `LIMIT`. `DISTINCT`,
   `ORDER BY`, an aggregate, a `WHERE` before the `LIMIT`, or any other clause
   needs every row. A label scan under a `LIMIT` reads nodes from the store as
   it needs them, and is charged for those it examined.
5. **`max_result_rows` counts the rows a query returns.** The daemon answers
   `result-too-large` past it, as its protocol says.

**How memory stays bounded.** Rows passed between clauses count towards
`max_memory_bytes` (ADR-0087), 4 GiB by default for each query, and each costs
work units. The row limit was never the bound on memory: one row can hold a
list of ten million items. So the most that a query can hold is unchanged, and
the most the daemon's queries can hold is still that times `--max-concurrent`.
What does change is that a query with many small rows now runs on to the
memory limit, where it used to be refused at 100,000 rows. A host that wants a
lower ceiling lowers `--max-concurrent`.

## Alternatives

- *Stream every clause into the next.* Then a `LIMIT` would also stop the
  clauses before the last `MATCH`. It is the whole executor rewritten, and
  writes must see all their rows first in any case.
- *Reorder the patterns or the conditions.* ADR-0100 gives the reason not to.
- *Keep a row limit on intermediate sets, only higher.* It would refuse by
  number what the memory limit judges by size.

## Consequences

- An error that only a row past a `LIMIT` would raise is not seen, as was so
  already for `UNWIND` before a `LIMIT`.
- What a query is charged changes, mostly down. A condition can be evaluated
  for a match that a condition written before it, or a later step, would have
  dropped. So a query near a limit on work may in a rare case now meet it.
- `Governor::row` takes no argument, and `GraphSource` has a new method,
  `visit_nodes`, with a default.
- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
