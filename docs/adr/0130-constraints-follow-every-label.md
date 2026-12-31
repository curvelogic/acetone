# ADR-0130: A node answers to every label it bears

*Status: accepted (Phase 14, `acetone-3r0z.4`) · Date: 2026-12-31 · Amends: ADR-0016, ADR-0115, ADR-0116, ADR-0129 · Amended by: ADR-0133 (a label may have no key)*

## Context

A node has one primary label, which identifies it, and may have others. Import
and the library store them, indexes cover them and `MATCH` finds them. But
`REQUIRE`, `UNIQUE` and declared types held only for nodes whose *primary* label
declared them. So `UNIQUE` on a label did not mean that no two of the nodes a
match on it returns share the value. A declared type was worse: an index lookup
trusts it (ADR-0066), and the index has the nodes that bear the label as a
secondary one too, so a lookup could miss rows that a scan would find.

## Decision

1. **A label's `REQUIRE`, `UNIQUE` and types hold for every node that bears it**,
   primary or secondary: at a save, in an import, when they are declared, in a
   merge and in `fsck`. A refusal names the label if it is a secondary one.
2. **A secondary label's key is no constraint.** It identifies the nodes whose
   primary label it is. Others need not have its properties.
3. **A property has one value, whichever label asks**: the one in the node's key
   if the primary label's key names it, else the one in its record. Declaring a
   label's key for the first time names the values in the keys of nodes already
   stored, so that declaration answers for what their other labels say of them.
4. **Where labels must choose a value's form, they must agree.** Import converts
   a value to the type that the row's labels declare, and a write stores an
   integer as a float, if all that type the property say the same. `int` with
   `float` is `int`, which both take. Otherwise the value stays as given, and
   the save refuses it. A **key** value takes its form from the primary label
   alone, because a relationship names its ends by that label and key.
5. **Cypher can change a stored node that has two labels with keys.** It is
   stored under one of them, so its identity is not in doubt. It was refused as
   ambiguous, which would leave no way to mend a breach in a query. Creating
   such a node, or adding such a label, still is.
6. **A conflict in a merge does not say which label asks.** That would change
   what is stored. Two labels that ask the same make one conflict.

## Alternatives

- *Refuse a secondary label that declares constraints.* Then they could mark a
  node and never say anything about it.
- *Store which nodes bear each secondary label.* The scan below would then read
  only those. It changes the stored format, so it waits for the next one
  (`acetone-5ji3`).

## Consequences

- Breaking: a write, import, declaration or merge that breaches a secondary
  label's rule was accepted and is now refused. A graph may hold such breaches
  already; `fsck` names them, and they stop no unrelated write.
- A `UNIQUE` value with no index of its own, and a new declaration, cost one
  pass over the graph's nodes, where they read one label's. The pass reads the
  key and labels of the others, and no more of them: beside 200,000 nodes of
  another label, a `put-node` goes from 6 ms to 80 ms. An index still makes
  `UNIQUE` a lookup, at 7 ms.
- A record too damaged to give its labels now stops such a save. `fsck` reports
  it.
- Load-Bearing Invariants 1 to 5 are untouched, and no stored format changes.
