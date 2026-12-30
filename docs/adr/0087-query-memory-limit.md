# ADR-0087: A limit on the memory a query holds, on its text, and on time spent writing

*Status: accepted — agent decision within Phase 14 (ADR-0084), on the
owner's answer to the 0.8.0 review · Date: 2026-12-29 · Amends ADR-0036 ·
Amended by: ADR-0108 (1 GiB in the daemon)*

## Context

ADR-0036 gave the query engine deterministic limits on work, rows, hops and
the length of one collection. All of them count things, and things differ in
size. The time limit covered working out rows, not saving them.

## Decision

**`QueryLimits` gains `max_memory_bytes`**, 4 GiB by default
(`ResourceLimit::MemoryBytes`). It bounds what the query's rows, values and
pending changes hold *at one moment*.

- **An estimate from fixed sizes, not a measurement.** A value is 96 bytes
  plus its text or contents; a map is charged by the nodes it needs. So a
  query meets the limit at the same point on every machine, which is what
  ADR-0036 asks of a limit. On the queries tried whose data was their own,
  peak memory came to at most 1.25 times the limit. A single large value can
  pass it by more, up to twice, because some copies are counted just after
  they are made.
- **What is alive, not a running total.** An expression counts its operands
  until its result replaces them, a clause counts each row until it has used
  it, and each clause starts again from the size of its rows. A total of
  everything ever built would refuse a long query that never holds much.
- **What the store returns for a scan is not counted**, since the graph
  bounds it; nor are the stored keys that a write reads back to change or
  delete what they name. The per-clause memos of scans and expansions, which do outlive
  one step, keep at most 512 MiB, or the memory limit if that is less. Past
  it they stop keeping results, as at their existing caps.

**Query text is limited to 1 MiB** (`parser::MAX_QUERY_BYTES`). Parameters are
not counted. It is a constant: longer text is generated text, and parameters
are the better way to pass it.

**The time limit covers the whole statement.** The clock starts before
parsing, is read between clauses and at each expansion as well as every 4,096
work units; each expression evaluated counts as one, and copying as more. It is
read for each assignment, each entity while a write's changes are checked and
staged, and at the end. Two steps are not interrupted: the save, which happens
whole or not at all, and one sort, which the memory limit bounds.

## Consequences

- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
- A query that holds more than 4 GiB is refused. One that filled the default
  million rows with single small nodes comes to about 2.6 GiB.
- `Mutation`, `MutableGraph::into_log` and the log behind them are gone. No
  caller read the log, and it held a second copy of every change.
- A write counts its changes, the records made from them, and each copy of a
  key, those the save makes included. So it may save about half the limit in
  one statement, and less where keys are long: a relationship's key holds the
  keys of both its ends, and is copied six times.
- A write also counts the index entries it changes, each of which holds the
  indexed values whole. An entry added is counted once, with three copies more
  while its index is written, and an entry removed twice. Indexes are written
  one at a time, so those further copies are counted for the largest only. The
  records are gone by then, and make room. One statement may so save about a
  sixth of the limit in long indexed text.
- The save reads each touched node once and keeps the entries of every index
  until they are written. Reading the nodes again for each index would hold
  only one index's entries, but cost that many times the reads; several
  indexes over the same long text are rare.
- Tried and rejected: measuring the allocator, which differs by machine and
  build and counts other threads; and a limit on the total ever built, above.
