# ADR-0133: A label may have no key

*Status: accepted (Phase 14, `acetone-5ji3.2`) · Date: 2026-12-31 · Amends: ADR-0016, ADR-0096, ADR-0130*

## Context

Every declared label had a key, and Cypher gives a node only one label that has
one, because two would leave its identity in doubt. So no query could give a
node a second label: `CREATE (:Host:Audited {name: 'db1'})` was refused whether
or not `Audited` was declared. Import could store such a node.

## Decision

1. **A label may be declared with no key.** Nodes bear it beside the label that
   identifies them, as a secondary one. `CREATE`, `MERGE`, `SET n:L` and
   `REMOVE n:L` give it and take it away.
2. **It is stored as a new field, `keyless: true`, beside an empty `key`**, by
   ADR-0132's rule: left out for a label with a key, and refused as `false`. A
   decoder refuses the field beside a key, and an empty key without it, so each
   definition has one stored form.
3. **No node is stored under it.** `put-node`, import, Cypher and a library save
   refuse one. If one branch takes a label's key away and another adds a node
   under it, the merge reports the node as a `stale-key` conflict (ADR-0096).
   `fsck` names one that got there otherwise.
4. **In all else it is a label like any other.** It can declare `REQUIRE`,
   `UNIQUE` and types, which hold for every node that bears it (ADR-0130), and
   have indexes. It can be given a key later, and a label can lose its key while
   no node is stored under it.
5. **It must be asked for**: `declare-label --no-key`, or `"key": []` in a schema
   document. Leaving the key out is still an error, since it is most often a
   slip, and the mistake would show only at the first `CREATE`.

## Alternatives

- **An empty `key` and no new field.** It says the same in fewer bytes. But it is
  a change to an old field, which ADR-0132 does not allow without a bump, and an
  acetone that does not know it could only call the entry malformed.
- **Let a query create a node with two keyed labels, naming the primary one.**
  Cypher has no way to name it, and the order of labels means nothing there.
- **Let any undeclared label be a second one.** A misspelt label would then be
  stored without a word.

## Consequences

- An acetone that has format 2 but not this field refuses a schema that uses it,
  by name. None was released.
- An export has no table for such a label. Its nodes are in the tables of the
  labels that identify them, which list it among their labels.
- `LabelDef::key` may be empty, so a library caller must not take its first
  element for granted.
- Load-Bearing Invariant 3 is as it was: a node's identity is its primary label
  and key. No other stored bytes change.
