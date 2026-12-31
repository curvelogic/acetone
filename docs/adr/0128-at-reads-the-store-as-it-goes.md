# ADR-0128: `AT` reads the store as it goes

*Status: accepted (Phase 14, `acetone-75o`) · Date: 2026-12-30 · Amends: ADR-0040, ADR-0120, ADR-0123 · Amended by: ADR-0140 (a lookup finds nodes of a secondary label)*

## Context

`MATCH … AT <ref>` loaded the whole of the version it named into memory, for
each clause that named it, even to look one node up by its key. A query on the
workspace has read only what it needs since ADR-0040.

A query is bound against the schema of the version it runs on. The version `AT`
names may have been committed with another, and the specification did not say
which one counts.

## Decision

1. **`AT` reads a version as a write reads the workspace** (ADR-0123): from the
   store as the query goes, until that has cost about what loading the version
   would, and from memory after that. A read that fails is an error of the whole
   query, and a write saves nothing.
2. **A version is opened once for a query**, however many clauses name it. What
   was read of the version named last is kept for a clause that names it again.
   Only one is kept, because it may be a whole graph in memory: a query holds one
   older version at most, as before.
3. **A query is bound against the current schema only.** Where that declares
   anything, a label or relationship type must be declared in it. It is what the
   query's author can see, and it gives one query one meaning.
4. **The older version's keys and indexes are used only where they are the ones
   the query was planned with.** A key lookup asks first (ADR-0120). An index of
   the same name over another label or other properties is not used. What cannot
   be looked up is scanned for, so the rows are the same either way.

## Alternatives

- Load each version once and keep them all. A lookup would still pay for the
  whole graph, and a query that names ten versions would hold ten graphs.
- Read only from the store, as a read of the workspace does. Following all
  100,000 relationships below then took 10 s, four times what loading took.
- Bind each clause against its own version's schema. A variable shared by two
  clauses would then have two schemas, and a query could stop parsing because of
  a change to a branch it only reads.

## Consequences

- Measured with release builds on a version of 100,000 nodes and 100,000
  relationships, before and after: one node by its key 0.8 s and 0.007 s; every
  node 1.3 s and 0.65 s; every relationship followed 2.4 s and 2.8 s, which is
  the cost of finding out that loading is cheaper.
- `AT` now finds a node by its key as ADR-0123 has a write do: one that bears the
  label only as a secondary one is not found beside it (`acetone-ujss.11`),
  where the loaded graph had both.
- A loaded version does not count towards the memory limit, as it did not before.
- To query a version by a label that the current schema does not declare, use
  `acetone query --at <ref>`, which binds against that version's schema.
- Rows without an `ORDER BY` may come in another order (ADR-0040).
- Library: `VersionResolver::at` returns an `Rc`, so that a resolver can keep the
  version it gave.
- Format impact: none.
