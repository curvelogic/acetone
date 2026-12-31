# ADR-0134: A store counts the chunks it reads and writes

*Status: accepted (Phase 14, `acetone-1qw`) · Date: 2026-12-31*

## Context

A commit, a merge, an import or a query that began to read a whole map where it
needs one path would pass every test: it gives the right answer, later. A time
cannot fail a test, because it differs between machines. The number of chunks an
operation reads and writes does not. But `Repository` opens its own `GitStore`,
so a test cannot put a counting store in its place, as the tests of
`acetone-prolly` do.

## Decision

1. **`GitStore::chunks_read` and `GitStore::chunks_written`** give the chunks a
   handle has fetched from the repository and been given to store. A chunk served
   from the handle's memory is not counted. Nor are commits, trees and manifests.
2. **`benches/tests/graph_costs.rs` holds everyday operations to budgets** in
   those counts, on a graph of some 430 chunks, and the packed size of a history
   to a share of its loose size. A budget is about half as much again as was
   measured, so a change to an encoding does not fail it and reading a whole map
   does. A budget of over three times the cost fails too.

## Alternatives

- *Make `Repository` generic over its store.* A large change to a frozen surface,
  for a test.
- *Pin the exact counts.* Every change to a record's size would move them, and
  they would be raised without a look.
- *Count new object files.* That shows writes, and says nothing of reads.

## Consequences

- Two methods more on the public surface of `acetone-store`. Each costs an
  addition per chunk.
- A merge reads the whole graph, to validate it. Its budget holds it to about one
  pass, and falls when that changes.
- No stored format or invariant is touched.
