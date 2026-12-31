# ADR-0120: A key that no node has

*Status: accepted (Phase 14, `acetone-yljb.7`) · Date: 2026-12-30 · Amends: ADR-0100 · Amended by: ADR-0122 (a whole float past 2^53 is looked up), ADR-0123 (what a write reads), ADR-0128 (what `AT` reads), ADR-0140 (point 2: a secondary label is no reason to scan, and during a merge the pass comes first), ADR-0141 (a label that a node contradicts is scanned), ADR-0142 (a label with a node that contradicts its key is scanned)*

## Context

An index lookup that found nothing gave no rows. A key lookup that found
nothing gave no answer, and the query scanned the label instead. So a `MATCH`
on a key that is not there, and every `MERGE` of a new key, read the whole
label, once for each row. Looking up 200 absent keys among 200,000 nodes met
the scan limit.

The scan was there because a lookup could be wrong about absence. Since
ADR-0066 and ADR-0094 a save refuses data that contradicts a declared type or
key, so the nodes a lookup cannot see are few. They are not none: an earlier
version may have written some, and ADR-0094 has such a graph read as before.

## Decision

1. **A key lookup that finds nothing answers that no node has the key**,
   where a scan would find none either. `GraphSource::nodes_by_key` gives an
   empty `Some`.
2. **It still gives no answer, and the label is scanned**, where:
   - a value cannot be looked up: a whole float at or beyond 2^53, a null, a
     NaN, a date, time or byte string read from an earlier row, or a string
     for a key property not declared a string, integer, float or boolean. (In
     memory, a null or a NaN gives an empty answer, a list gives none, and any
     string can be looked up.)
   - some node bears the label as a secondary one. A lookup reads the keys of
     the nodes whose primary label it is, and `import --labels` can write a
     node that has another;
   - some node of the label is not stored under the key it reads as: its key
     has another length or type than declared, or its record holds another
     value for a key property. A merge in progress can hold one (ADR-0096), and
     so can a graph from an earlier version.

   The first lookup to find nothing makes one pass over the nodes to learn
   which labels those are, and the query remembers them. The pass reads each
   node's key and secondary labels (ADR-0115), and decodes a record only if the
   name of a key property is somewhere in its bytes.
3. **A lookup is only made of the key it was planned for.** A query is bound
   against the current schema, and `AT` runs it on an older version, where the
   label's key may have been another property. The lookup then compared values
   of one property with keys of another, and could miss rows.
   `GraphSource::has_key` asks first.
4. **The version held in memory**, which writes and `AT` read, files each node
   under every label it bears, so its lookups see secondary labels too.

On 200,000 nodes of one label, looking up one absent key went from 0.52 s to
0.15 s, and 20 of them from 2.1 s to 0.15 s. 200 take 0.18 s.

## Alternatives

- *Let the lookup miss such a node.* A query that gave the right row would
  stop giving it.
- *Store which nodes bear each secondary label.* That makes the pass needless.
  It changes the stored format and waits for the next one (`acetone-5ji3.5`).

## Consequences

- The first absent key still takes time in proportion to the graph, for the
  pass over the nodes. The query's time limit covers the pass.
- A lookup in the stored graph that finds a node with the key still does not
  see another that bears the label as a secondary one (`acetone-ujss.11`) or
  contradicts its declared type (`acetone-7qw.16`). One in memory now sees the
  first, and always saw the second.
- A lookup after a statement's first change still scans, so merging many new
  keys in one statement is no faster beyond the first (`acetone-yljb.10`).
- Load-Bearing Invariants 1 to 5 are untouched: nothing stored changes.
