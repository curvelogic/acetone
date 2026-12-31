# ADR-0096: A merged key change is a conflict

*Status: accepted (Phase 14, `acetone-dxhx.7`) · Date: 2026-12-29 · Extends: ADR-0082 · Amends: ADR-0094 · Amended by: ADR-0133 (a label may have no key)*

## Context

A label's key cannot change while nodes of the label exist, but a save sees
only its own workspace. One branch can redeclare an empty label's key while
another writes nodes under the old one. The merge was clean and `fsck` agreed,
yet each of those nodes' key values was read as a different property, and the
property they stood for was gone.

ADR-0082 settled the same gap for a relationship type's discriminator.

## Decision

1. **Each such node is a conflict**, `GraphViolation::StaleKey { node,
   declared, minted }`. `CALL acetone.conflicts()` shows it with kind
   `stale-key`: the label in `label`, the declared key in `base` (expected),
   and the key the node was written under in `ours` (found), each a list of
   property names, null for no declaration. `property` is null, as a key may
   have several. The report and the daemon's `merge` reply list the same row.
   The merge cannot be committed until none is left.
2. **It is judged by where the node came from**, as in ADR-0082: a side's
   nodes were written under that side's key. A node the merge keeps is reported
   when its side's key for the label differs from the merged one. That covers a
   side that dropped the label while the other added nodes to it, though no
   operation drops a label today.
3. **Two kinds of node are judged by the rule of ADR-0094 instead**, and
   reported only if they contradict the merged key:
   - Nodes from a side that did not declare the label. Their key values had no
     names, so the merge is a first declaration over them.
   - Nodes that the base and the other side also hold, where that side has the
     merged key. The only way to change a key in use is to delete the nodes,
     redeclare, and write them back, so that side has moved them already.

## Consequences

- **Format: none.** The entry in the conflicts map uses graph tag 6. Graph
  entries are markers that no reader decodes (ADR-0058), so `format_version`
  stays 1.
- The way on is to delete the node and create it again. That can be in the same
  merge if its new key value differs from the old one. If they are equal,
  nothing tells the new node from the old, and it stays reported, so it must be
  created after the merge is committed. The message advises that order, which
  always works. Alternatively, `merge --abort` and make the branches agree
  first.
- `GraphViolation` gains a variant, which breaks an exhaustive match.
- The check costs a schema read for each side. It scans nodes only when a side
  disagrees with the merged schema, and then only that label's.
- A repository in which an earlier version already merged such nodes is not
  reported: the merged commit no longer says which key they were written under.
