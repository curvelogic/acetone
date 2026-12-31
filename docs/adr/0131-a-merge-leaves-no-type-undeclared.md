# ADR-0131: A merge leaves no relationship type undeclared

*Status: accepted (Phase 14, `acetone-3r0z.7`) · Date: 2026-12-31 · Amends: ADR-0126 · Extends: ADR-0082*

## Context

`rename-rel-type` moves the relationships of a type and removes its declaration.
If another branch has meanwhile added a relationship of the old type, the two
merged without a conflict, and that relationship was left with a type that
nothing declares. No pattern could name its type. ADR-0126 made `fsck` report it,
after the merge was committed.

Three answers were possible: move the relationship to the new type, mention it in
the merge's result, or make it a conflict.

## Decision

1. **Each such relationship is a conflict**, `GraphViolation::UndeclaredType {
   edge }`, of kind `rel-undeclared-type` in `CALL acetone.conflicts()`, the
   report and the daemon's `merge` reply. The type is in `label`; `property`,
   `base`, `ours` and `theirs` are null. The merge cannot be committed until none
   is left.
2. **It is judged by where the relationship came from**, as in ADR-0082: it is
   reported when only one side holds it, that side declares its type, and the
   merged schema does not. If its side did not declare the type, or both sides
   hold it, so that the one without the declaration already held it undeclared,
   the merge did not cause it, and `fsck` reports it as before.
3. **One written under a discriminator stays a `rel-stale-discriminator`
   conflict**, which already covers it.
4. **`fsck` says to resolve the merge's conflicts first**, not to finish the merge,
   for a type that is undeclared while a merge is unfinished: the merge may not
   finish until it is declared.

## Why not move it

The schema records that the old type is gone, not what it was renamed to. A merge
sees one declaration removed and another added, which is also what two unrelated
changes look like. Moving the relationship would be a guess, and could collide
with one that already joins the same nodes. A note in the result is lost once the
merge is committed, and cannot be undone from there.

## Consequences

- The way on is to declare the old type again, commit the merge and rename the type
  a second time, or to delete the relationship: `MATCH ()-[r]->() WHERE type(r) =
  'OLD' DELETE r`, as a pattern cannot name the type.
- `GraphViolation` gains a variant, which breaks an exhaustive match.
- **Format: none.** The entry in the conflicts map uses graph tag 7, a marker that
  no reader decodes (ADR-0058).
- The check reads each side's relationship types. It scans a side's relationships
  only when the merge dropped a type which that side declares.
