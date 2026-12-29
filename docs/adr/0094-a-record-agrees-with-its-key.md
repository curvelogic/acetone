# ADR-0094: A record agrees with its key

*Status: accepted (Phase 14, `acetone-dxhx.5`) · Date: 2026-12-29 · Amends: ADR-0060, ADR-0066*

## Context

A node's key values live in its key, and the schema names them. Its record
holds the other properties. Nothing kept a record from also holding a key
property, with another value.

`put-node` accepted a label with no declaration, so `put-node L 1 --prop p=5`
followed by `declare-label L --key p` left a node keyed 1 whose record said 5.
Every declaration route allowed it, because a label new to the schema did not
count as a change. Reading `n.p` and matching on it then gave different answers.
The declaration also moved `p` from the record to the key without
touching an index on `p`, so the index stayed wrong for nodes nobody wrote
again. `put-node` on a declared label could write the same disagreement
directly, and could give a composite key a single value.

ADR-0082 settled the same question for relationships: an absent entry declares
nothing, so adding one over stored data is a change, and is judged.

## Decision

1. **A record may not contradict its key.** It may repeat a key property, or
   hold null for it, but not give it another value; and a key has as many
   values as its label declares.
2. **The save checks it**, where every route passes: over each node the save
   writes under a declared label (`GraphError::NodeContradictsKey`), and over
   every stored node of a label the save declares for the first time
   (`GraphError::KeyDeclarationContradicted`, naming up to 20 of the nodes and
   counting all). Changing a declared key over stored nodes stays refused
   outright (`LabelKeyChanged`).
3. **A first declaration rebuilds each index that names one of its key
   properties**, in the same save, when nodes were already stored under the
   label. That includes an index on a secondary label those nodes bear.
4. **`put-node` refuses an undeclared label**, as Cypher does. Declaration
   stays deliberate (ADR-0060). The library's `Transaction::put_node` still
   accepts one, for callers that write data and schema in separate steps.

## Consequences

- A refused declaration always has a way on: name the key something the
  records do not use. The values they hold stay ordinary properties.
- A script that used `put-node` alone must declare its labels first.
- A repository may already hold such a node. It still opens and reads as
  before. A write that keeps the disagreement is refused; `put-node` replaces
  the whole record, so it can remove it. `acetone reindex` repairs an index that an earlier
  declaration left wrong.
- Every node written under a declared label is now decoded at save. That was
  so only where a label declared property types.
- A merge can still pair one branch's declaration with another's nodes;
  `acetone-dxhx.7` covers that.
- The on-disk format does not change.
