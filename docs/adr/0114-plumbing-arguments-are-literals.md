# ADR-0114: Plumbing arguments are literals

*Status: accepted (Phase 14, `acetone-rrbj.6`) · Date: 2026-12-30 · Amends: ADR-0101*

## Context

`put-node`, `get-node`, `put-edge`, `rekey` and `blame` took plain text and
guessed: a whole number was an integer and anything else a string, unless the
schema declared a type. `--prop b=true`, `f=1.5` and `n=null` stored three
strings. A node with a key of several properties could not be named at all.
`acetone.blame` guessed too, though a query gives it a typed value, so the node
`'7'` could not be reached.

`query --param` already had the answer: a Cypher literal, and an error for a
bare word.

## Decision

1. **Keys, `--prop` values and `--disc` are Cypher literals**, read by the
   parser that `--param` uses. A bare word is refused, with a message that shows the
   quotes. This replaces ADR-0101 §4. A map is refused, as a property cannot
   hold one, and so is a number past the largest float.
2. **A declared type then applies**, by ADR-0101's table: `8` under `float` is
   8.0, and the text of a date's JSON form is the date.
3. **A key is one literal, or a list with one for each key property.** The list
   is how every command already shows a key. A wrong number of values is an
   error that names the key's properties.
4. **A key names the node that has it exactly as written**, if the workspace
   has one, and otherwise the node its declared types make of it. `blame`, if
   the workspace has neither, asks history in the same order. So where a query
   stored the integer 8 under a `float` key beside 8.0, each can be named;
   before, `8` reached only 8.0.
5. **A null `--prop` is left out**, as in Cypher and as an empty CSV cell is
   (ADR-0109).
6. **`acetone.blame` uses the type of the value it is given**, and takes a list
   for a key of several properties. It does not look at declared types, because
   a query's value has one: `acetone.blame('P', 8)` is the node whose key is
   the integer.

## Consequences

- Scripts that pass bare text must quote it, twice in a shell: `'"web1"'`. They
  fail with the message of point 1 rather than store something else. The quiet
  changes are an undeclared `true`, `false`, `null` or decimal number, which
  was text and now has its own type.
- `acetone.blame` with the text of a number finds nothing where it used to find
  the number's node.
- A key property that holds a date, a time, a duration or bytes can be named
  here only if its type is declared, as there is no literal for one.
