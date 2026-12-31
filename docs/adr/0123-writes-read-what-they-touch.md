# ADR-0123: Writes read what they touch

*Status: accepted (Phase 14, `acetone-yljb.8`, `.9`, `.10`) · Date: 2026-12-30 · Amends: ADR-0040, ADR-0120 · Amended by: ADR-0128 (`AT` loads no version), ADR-0140 (a write by key finds nodes of a secondary label), ADR-0142 (a write by key finds a node that contradicts its key)*

## Context

Every write statement loaded the whole graph into memory first. Changing one
node took 0.3 s at 50,000 nodes and as many relationships, and 1.3 s at
200,000. ADR-0040 let that stand, because writes were not the scale target;
loading tens of thousands of rows through Cypher now is one. And once a
statement had changed a node, every lookup in it scanned, as no index knew of
the change: merging 10,000 new keys met the scan limit after 23 s.

## Decision

1. **A write reads the store as it goes**, through the same lookups as a read
   (ADR-0040), and keeps its changes in memory beside it, as before.
2. **A lookup answers from both.** Its result is what the store finds, less
   every node the statement has changed or deleted, and then each changed or
   created node whose present state matches. A changed node is thus judged
   only by its present state, whatever the store's indexes say of it. The
   changed nodes are filed by the values of a property list when a lookup first
   asks for it, and kept filed from then on. If either half cannot answer, the
   label is scanned, as it now is for a range between lists, which the in-memory
   indexes put in the wrong order. A scan too takes changed nodes from memory alone.
   One lookup gives its nodes in key order, then the created ones, as a scan
   does; several, as `IN` makes, give theirs one after another.
3. **The graph is loaded after all once that is cheaper.** Reading a node by
   itself takes about 25 times as long as loading it with the rest, so a
   statement that touches most of a graph would have become five times slower.
   So when a statement has read one node by itself for each 25 nodes and
   relationships stored (and at least 1,000), or is about to scan a second
   time, it loads the graph and goes on from memory. It then costs at most
   about twice what loading first did.
4. **Each new relationship is checked by one lookup** for one that is already
   stored (ADR-0030), and a second where the discriminator is declared a float
   (ADR-0116). `UNIQUE` is checked as before: by index, or by one scan of the
   label.
5. **A failed read saves nothing.** The store answers a failed read as if
   nothing were there and records the error (ADR-0040). A write checks for one
   when the statement has run, before anything is staged.

At 200,000 nodes and relationships, whole commands, release builds:

| statement | before | after |
|---|---|---|
| set a property, by key | 1.67 s | 0.01 s |
| create a node | 1.35 s | 0.01 s |
| merge a new key | 1.44 s | 0.09 s |
| set a property on every node | 5.0 s | 7.0 s |
| set a property across every relationship | 7.7 s | 8.4 s |

Merging 10,000 new keys into 50,000 nodes takes 0.6 s.

## Alternatives

- *Always load, but answer lookups from both.* A small write would still cost
  in proportion to the graph.
- *Never load.* Following every relationship of 200,000 one at a time takes a
  read 33 s, and a write 8 s from memory.
- *Decide before the statement runs.* That needs a guess at how many rows each
  clause gives. Counting needs none, and is wrong by a factor of two at most.
- *Save after each clause, and read the saved graph.* A statement would leave
  part of itself behind if it failed.

## Consequences

- A statement over most of a graph takes longer: setting a property on all
  200,000 nodes about three fifths, over repeated runs. A merge of a key that no node has still makes ADR-0120's one
  light pass over the nodes.
- **A write now finds by key what a read does.** Where a node has the key, one
  that bears the label only as a secondary one is no longer found beside it
  (`acetone-ujss.11`), nor one whose record contradicts the key it is stored
  under (`acetone-ujss.14`), unless the statement has loaded the graph. The
  write saw both before. Cypher can create neither; `import --labels` can
  write the first, and earlier versions could write the second.
- The whole graph, once loaded, does not count towards the memory limit, as it
  did not before. The filed values do.
- `AT` in a write still loads the version it names, and a read never loads.
- Load-Bearing Invariants 1 to 5 are untouched: what is saved is the same.

## Tests

- A property test runs random statements of several clauses, and compares what
  they change with lookups declined, served from memory, served from the store,
  and with the graph loaded after a random number of reads.
- A write by key succeeds where the nodes it has no need of cannot be read, and
  one whose read failed changes nothing.
