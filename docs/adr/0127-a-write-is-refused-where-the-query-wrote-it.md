# ADR-0127: A write is refused where the query wrote it

*Status: accepted (Phase 14, `acetone-ujss.7`, `.8`, `.9`, `.12`) · Date: 2026-12-30 · Amends: ADR-0112*

## Context

Four faults let a wrong write go too far, or said too little about it.

- A write that the save refused named the node or relationship, but not where
  the query wrote it. Every other error gives a line and column.
- `MATCH … AT` and `acetone.diff` give a query elements of another version. `SET`
  on a node that the workspace no longer has did nothing and said so only as
  `(no changes)`; on a relationship it brought it back; `DELETE` counted it.
- `MERGE (:P {id: 3, num: null})` made a node that the same `MERGE` could not
  find, so running it again failed.
- A map given to a property was refused only by the save.

## Decision

1. **An error of the save points at what the query wrote**: the pattern that
   created the element, or the `SET` or `REMOVE` item that last changed the
   property, or the labels, that the error is about. `QueryError::Persist` now
   holds a `SaveError`, which has the `PersistError` and its span. An error with
   no one place in the query, such as a graph that cannot be read, has none.
2. **`SET`, `REMOVE` and `CREATE` of a relationship are refused for an element
   that the graph being written to does not have.** `DELETE` of one does nothing
   and is not counted, as for an element deleted twice. Nothing is brought back.
   An element that is still there is written to as it is now.
3. **`MERGE` refuses a null in the pattern it is about to create**, as openCypher
   does (TCK Merge1 [17], Merge5 [29]). ADR-0112 left the property out instead.
   `ON CREATE SET` and `ON MATCH SET` still take a null.
4. **The query refuses a value that no property holds** (a map, a node, a
   relationship, a path, or a list with one in it) when it gives it to a
   property. `SET` on a null entity still does nothing, whatever the value. The
   save keeps its own check.

## Alternatives

- `MERGE` could look for the property being absent. It would then find a node
  that says nothing of `num`, which is not what the pattern asks for, and
  openCypher refuses it.
- `SET` on an element that is gone could do nothing, as `SET` on null does. The
  user named something that exists, in the version they read, and would not learn
  that nothing was written.

## Consequences

- A statement that ran before can now be refused: a `MERGE` with a null; a
  write to an element that only another version has; and a map given to a
  property that the same statement then removed, or whose node it deleted, which
  the save never saw. The CHANGELOG says what to
  do for each.
- What was written where is kept until the save ends, and counts towards the
  memory limit (ADR-0087): about 160 bytes for each changed element and 40 and
  the name for each changed property.
- An integer that a declared `float` cannot hold exactly (ADR-0116) was refused
  by the graph library. The query's own check finds it first now, with a
  position, so the daemon answers with the kind `persist`, not `graph`.
- Invariants 1 to 5 are untouched: what is saved is the same.
