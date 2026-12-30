# ADR-0116: A key that no node has

*Status: accepted (Phase 14, `acetone-yljb.7`) · Date: 2026-12-30 · Amends: ADR-0100*

## Context

An index lookup that found nothing gave no rows. A key lookup that found
nothing gave no answer, and the query scanned the label instead. So a `MATCH`
on a key that is not there, and every `MERGE` of a new key, read the whole
label, once for each row. Looking up 200 absent keys among 200,000 nodes met
the scan limit.

The scan was there because a lookup could be wrong about absence. Since
ADR-0066 and ADR-0094 a declared type and a declared key are true of every
stored node, so few such cases are left, and each can be told.

## Decision

1. **A key lookup that finds nothing answers that no node has the key**,
   where a scan would find none either. `GraphSource::nodes_by_key` gives an
   empty `Some`.
2. **It still gives no answer, and the label is scanned**, where:
   - a value cannot be looked up: a whole float at or beyond 2^53, a list, or,
     in the stored graph, a null, a NaN, or a string for a key property with no
     declared type;
   - a merge is in progress, when a node may be stored under the other
     branch's idea of the key (ADR-0096);
   - some node bears the label as a secondary one. A lookup reads the keys of
     the nodes whose primary label it is, and `import --labels` can write a
     node that has another. The first lookup to find nothing makes one pass
     over the nodes' secondary labels (ADR-0115), and the query remembers
     which declared labels it met.
3. **A lookup is only made of the key it was planned for.** A query is bound
   against the current schema, and `AT` runs it on an older version, where the
   label's key may have been another property. The lookup then compared values
   of one property with keys of another, and could miss rows.
   `GraphSource::has_key` asks first.
4. **The version held in memory**, which writes and `AT` read, files each node
   under every label it bears, so its lookups see secondary labels too.

On 200,000 nodes of one label, looking up one absent key went from 0.49 s to
0.08 s, and 20 of them from 1.9 s to 0.08 s. 200 take 0.11 s.

## Alternatives

- *Keep the scan while any label is borne as a secondary one, without looking.*
  Whether one is can only be told by looking.
- *Let the lookup miss such a node.* A query that gave the right row would
  stop giving it.
- *Store which nodes bear each secondary label.* That makes the pass needless.
  It changes the stored format and waits for the next one (`acetone-5ji3.5`).

## Consequences

- The first absent key still takes time in proportion to the graph, for the
  pass over secondary labels. The query's time limit covers the pass.
- A lookup in the stored graph that finds a node with the key still does not
  see another that bears the label as a secondary one (`acetone-ujss.11`). One
  in memory now does.
- A lookup after a statement's first change still scans, so merging many new
  keys in one statement is no faster beyond the first (`acetone-yljb.10`).
- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
