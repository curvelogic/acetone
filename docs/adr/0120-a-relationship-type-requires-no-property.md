# ADR-0120: A relationship type cannot require a property

*Status: accepted (Phase 14, `acetone-7qw.23`) · Date: 2026-12-30 · Amends: ADR-0016*

## Context

The definition of a relationship type has room for required properties, and
`schema apply`, the daemon and the library took them. No write, import, merge or
`fsck` ever read them, so a declared requirement was a promise that nothing
kept. For a label the same word is enforced.

## Decision

1. **Declaring one is refused**, by `Transaction::put_schema`, which every
   declaration goes through, and by `schema apply` before it applies anything,
   a dry run included. The message says to leave `required` out.
2. **A stored one is still read.** `acetone schema` shows it as
   `(not enforced)`; under `--json` a note on stderr says so, as the document is
   what `schema apply` reads and has no place for a mark. The daemon's `schema`
   verb gives the document alone. A document that says what is already stored
   changes nothing, so it is not refused.
3. **`rename-rel-type` carries a stored one along**, so that it does not stand in
   the way of a rename. Merge and `migrate` keep it too.
4. **Enforcing it comes later**, if at all: it needs a check at write, import,
   declaration, merge and `fsck`, as ADR-0061 has for labels.

## Consequences

- A whole-graph export of a graph that has one cannot be imported into another
  repository until `required` is taken out of its manifest, or out of the source
  graph with `schema apply`.
- `RelTypeDef::new` still takes the properties, because reading a stored
  definition needs it.
- No stored format changes, and enforcing the requirement later needs none.
