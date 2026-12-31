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
   from the handle's memory is not counted. Nor are commits and trees. A manifest
   counts as a read where it is read as a chunk, as a workspace's is.
2. **`benches/tests/graph_costs.rs` expects a cost of each everyday operation**
   in those counts, on a graph of some 460 chunks, and of the packed size of a
   history, a share of its loose size. An operation may be 5 chunks out, or 5%
   where that is more. The smallest index takes 11, so reading or writing a whole
   one where a path would do fails the test; a small change to a record's size
   does not.

## Alternatives

- *Make `Repository` generic over its store.* A large change to a frozen surface,
  for a test.
- *Pin the exact counts.* Every change to a record's size would move them, and
  they would be changed without a look.
- *Limits in proportion to the cost.* Half as much again lets a scan of a small
  map through, where the operation is a dear one.
- *Count new object files.* That shows writes, and says nothing of reads.

## Consequences

- Two methods more on the public surface of `acetone-store`. Each costs an
  addition per chunk.
- A merge reads the whole graph, to validate it, so what is expected of it is one
  pass over everything.
- No stored format or invariant is touched.
