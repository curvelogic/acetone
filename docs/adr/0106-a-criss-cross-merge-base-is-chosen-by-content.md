# ADR-0106: A criss-cross merge base is chosen by content

*Status: amended by ADR-0107, which merges the ancestors and keeps this order, and by ADR-0132, which takes the address a manifest has in the current format (Phase 14, `acetone-dxhx.11`) · Date: 2026-12-30 · Deviates from: nothing in the spec, which did not say*

## Context

When two branches have each merged the other, their next merge has two lowest
common ancestors. acetone took the one with the smaller commit hash. A commit
hash includes the time, so two repositories with the same content could take
different bases.

It matters. Say A set a property to 20 and B set it to 30, and each branch
merged the other and kept its own value. Over base A, "ours" has not changed
the value and "theirs" has, so the merge is clean and gives 30. Over base B it
is clean and gives 20. The clock decided which value survived.

## Decision

Among several lowest common ancestors, take the one whose manifest has the
smallest address, then the smallest commit hash. A manifest's address depends on
the graph's content, its chunk parameters and the repository's object format,
and on nothing else. Two bases with the same manifest give the same merge, so
the second step never changes a result.

## Consequences

- The same history merges to the same graph, whenever and wherever its commits
  were made, given the same chunk parameters and object format. After
  `acetone migrate` changes the parameters, the other base may be taken. A test builds the case above with commit hashes in
  both orders and compares the results.
- A criss-cross merge may take another base than 0.7.0 did. One already in
  progress when acetone is upgraded has its base worked out again, so `base` in
  its remaining conflicts may show the other ancestor's value.
- **The merge above is still clean, and still keeps one side's value without
  saying so.** Git reports a conflict there, because its recursive merge first
  merges the two ancestors. Doing the same, or reporting a conflict where the
  bases disagree, changes what a merge records and is a separate piece of work.
