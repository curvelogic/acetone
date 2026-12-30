# ADR-0108: One of the daemon's queries may hold 1 GiB

*Status: accepted (agent decision within Phase 14) · Date: 2026-12-30 ·
Amends: ADR-0074 §6, ADR-0087, ADR-0104*

## Context

ADR-0087 limits what a query holds to 4 GiB. That suits one query in a process
of its own. The daemon runs up to `--max-concurrent` in one process, four by
default, so together they could hold 16 GiB, more than many machines have. The
limit on rows returned does not help: ADR-0104 made it count results only, and
one row can hold ten million items.

## Decision

**The daemon gives each query a limit of 1 GiB.** At the default concurrency
that is 4 GiB for all of them, what one query may hold from the command line,
and what the consequences below say is not counted.
It is a constant, not an option, as ADR-0090 has it for the daemon's other
bounds, until someone needs another value. The library's default and the
command line's limit stay at 4 GiB.

## Consequences

- A daemon query that holds more is refused with the kind `exec` and the
  message `query exceeded the memory resource limit`, and a write so refused
  changes nothing.
- A row that holds one small node comes to about 2.5 KB, and a `MATCH` holds
  all its rows at once. So one that names a node is refused at some 400,000
  matches, and at fewer the more a node holds: about 100,000 for 9 KB of text.
  0.7.0 refused any `MATCH` of over 100,000 rows, but had no limit on memory,
  so what is refused now and was not then is rows as large as that. A condition in its `WHERE` counts only the rows that pass, and a node with no
  name in the pattern, as in `MATCH (:N) RETURN count(*)`, holds nothing.
- A write may save about a quarter of what it can from the command line. The
  `import` verb is not a query and keeps its own bounds.
- The limit is an estimate, which real memory has been seen to pass by a
  quarter, and a single large value by up to twice (ADR-0087). What a scan
  reads from the store is not in it, nor what each query keeps of its scans
  and expansions to use again, up to 512 MiB, nor the large frames of ADR-0090.
- Queries that acetone writes itself keep the library's limit. The daemon runs
  one, which lists a merge's conflicts for the `merge` and `report` verbs, and
  is as large as those conflicts.
- A host that wants the total lower still lowers `--max-concurrent`.

## Correction to the Phase 7 record

The roadmap asked of Phase 7 that no query could exhaust memory past the caps,
and its report recorded the criterion as met. It was met for work, rows and
the length of one collection. ADR-0036's limits counted things and not their
size, so a query within every one of them could still hold far more memory
than a machine has. The memory limit of ADR-0087, with this one, is what meets
the criterion, within the estimate above.
