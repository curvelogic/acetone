# ADR-0105: One JSON form for values

*Status: accepted (Phase 14, `acetone-rrbj.3`) · Date: 2026-12-30 · Amends: ADR-0021, ADR-0038, ADR-0074, ADR-0101*

## Context

Three pieces of code turned a value into JSON, and none agreed. Export wrote a
date as Rust debugging text, bytes as bare hex and not-a-number as null.
`query --format json` wrote the first two the same way, and a whole float from
1e15 up without a fraction, so a client read an integer. The daemon parsed that
text again to build its frame; where the parser refused, at 128 levels of
nesting, it sent null. Only the change report kept every type apart, with
objects such as `{"$type": "date", "days": 20000}`, and import refused those.

So an export of a graph with a date, bytes or not-a-number did not import back,
which spec §9's export contract needs.

## Decision

1. **`acetone_model::json` is the only code that turns a stored value into JSON
   or back.** `to_json` is used by export, `query --format json`, every
   `--json` command, the report and the daemon; `from_json` by import.
2. **The form is the report's.** Plain JSON where it loses nothing; for bytes,
   the four temporal types and now non-finite floats, an object with `$type`
   and the value's own fields. No stored value is an object, so there is no
   ambiguity. ISO 8601 text was the alternative for dates. It would have
   looked like a string, and a stored date can lie outside any calendar's
   range.
3. **A finite float always has a fraction or an exponent**, in JSON and in
   the text Cypher makes of a float.
4. **Reading is strict**: exactly the known members, each once and in range.
   Lists nest as deep as a stored value may, where import used to refuse any
   list in a list although Cypher could store one.
5. **A map in a query result that has a key `$type`** is written
   `{"$type": "map", "entries": {…}}`, so it cannot pass for a stored value.
6. **The text of the form is a spelling of the value** for a declared `bytes`,
   temporal or `list` property (ADR-0101's table). CSV export writes it, so a
   typed CSV reads back.

What a query computes with is unchanged: an expression still sees a date or
bytes as the string of ADR-0038, and the `table` and `csv` formats of `query`
show that string.

## Consequences

- A breaking change to `query` rows, on the command line and the daemon, and to
  exported files, for these kinds of value alone. It ships in 0.8.0 with
  `report_version` 2, which takes the tagged non-finite floats too.
- `acetone-model` depends on `serde_json` and `serde`, which the workspace
  already had, and `serde_json::Value` is in its public API.
- An absent value and a null one are still alike in a CSV (`acetone-rrbj.4`).
- When Cypher gains temporal values of its own, their JSON is already settled.
