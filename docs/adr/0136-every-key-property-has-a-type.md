# ADR-0136: Every key property has a type

*Status: accepted (Phase 14, `acetone-5ji3.3`) · Date: 2026-12-31 · Amends: ADR-0066, ADR-0116*

## Context

A key is stored exactly as it is typed (ADR-0004). Where the schema gave a key
property no type, `CREATE (:Sensor {id: 1})` and `CREATE (:Sensor {id: 1.0})`
made two nodes, though a query takes the two values for one. An import that read
an id as a number, beside a query that wrote it as text, did the same. ADR-0116
settled this for a key declared `float`, and left a key with no type as it was.

## Decision

1. **A label that is declared, or whose declaration changes, gives every key
   property a type.** A save refuses one that does not, by every path that
   declares: `declare-label`, `schema apply`, the shell, the daemon and the
   library's `put_schema`. A dry run of `schema apply` refuses it too.
2. **The refusal suggests the type.** It is the one that takes every value
   stored for that property; `float`, where there are integers and floats and
   each integer has an equal float. Where no type does, it names those that are
   stored.
3. **A label that is stored already works as it did**, until its declaration
   changes. Declaring it again as it is changes nothing. A whole-graph import
   declares what the exported graph had, so an old export reads back, and a merge
   or `resolve` writes what a branch had.
4. **`fsck` lists each such label as an advisory**, with the command that types
   its key. It looks at each workspace and at the tip of each branch, and not at
   older commits or tags, which cannot be repaired. Where several hold the same
   graph it names one, and the next once that is repaired.
5. **A key property cannot be declared `float` over two nodes that this would
   make one**, such as `1` and `1.0`. The refusal names them.
6. **No stored form changes.** The rule is kept when a transaction is saved, not
   by the decoder: a definition of format 1 is one of format 2 as it stands
   (ADR-0132), and an old label must stay readable. No key is encoded another
   way, and no history is rewritten.

## Alternatives

- **Compare numbers in keys by value.** It would change the encoding of every
  numeric key, and so every hash.
- **Take the type from the first node written.** A file whose first id looks like
  a number would then settle the type for good, without a word.
- **Refuse only a mixture of types.** The refusal would come at the write that
  brings the second one, from whoever makes it, not from who declares the label.
- **Have the decoder refuse such a label in format 2.** Every old label would
  have to be typed before the first write by this version.

## Consequences

- A script or schema document that declares a key without a type stops working,
  and is told what to add.
- An import can no longer put text and numbers under one key of a new label.
- A key equality on text can now always use the key (ADR-0066): the type rules
  out the values whose text form is equal.
- A merge can still bring `1` and `1.0` under a key that one branch made `float`.
  Each branch was right by itself. `fsck` lists the integer (ADR-0116).
