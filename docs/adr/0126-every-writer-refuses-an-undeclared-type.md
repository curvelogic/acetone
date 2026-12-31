# ADR-0126: `import` and `put-edge` refuse an undeclared relationship type

*Status: accepted (Phase 14, `acetone-3r0z.3`) · Date: 2026-12-30 · Amends: ADR-0060 · Amended by: ADR-0131*

## Context

A relationship type must be declared before use, and Cypher refuses one that is
not (ADR-0060). `import` and `put-edge` took any type. The relationships were
stored, and an untyped match found them, but no query could name their type,
`acetone schema` did not list it, and `fsck` was clean. A misspelt `--edge` was
enough.

## Decision

1. **`put-edge`, `import` and the daemon's `import` refuse an undeclared type**,
   and the message gives the command that declares it.
2. **`--autodeclare` declares it instead**, with no discriminator and no property
   types, in the same save or commit as the data, as `query --autodeclare` does.
   It is off by default, and the command says which types it declared. The daemon
   has `autodeclare` and lists the types in its reply; the library has
   `ImportOptions::autodeclare` and `ImportOutcome::Committed::autodeclared`.
3. **`put-edge` declares nothing while a merge is unfinished**, for ADR-0060's
   reason: the type may be missing because its declarations are in conflict.
   Its message says to finish the merge first, and offers no command.
   `import` does not run then at all.
4. **`fsck` names the undeclared types that a version has relationships of**, one
   advisory for each type, with the number of relationships. A graph that
   declares nothing at all is schema-free, and queries there can name any type,
   so nothing is reported.
5. **The library's `put_edge` still takes any type.** A check at save would
   refuse `rekey` and `rename-rel-type` on relationships that are already stored,
   and the raw graphs that the library allows.

## Consequences

- Breaking for a script that relied on it: declare the type first, or pass
  `--autodeclare`.
- An export of a graph that holds an undeclared type does not say what the type
  is, so importing it needs `--autodeclare`.
- A merge can still leave an undeclared type: one branch renames the type, and the
  other adds a relationship of the old one. `fsck` now names it.
- No stored format changes.
