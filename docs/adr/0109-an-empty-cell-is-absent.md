# ADR-0109: An empty CSV cell is an absent property

*Status: accepted (Phase 14, `acetone-rrbj.4`) · Date: 2026-12-30 · Amends: ADR-0021 · Amended by: ADR-0112 (a null in JSON is absent too)*

## Context

Export writes nothing in the cell of a property that a record lacks, and used
to write nothing for the empty string too. Import read every such cell as the
empty string, so a sparse table came back with properties it never had, or
failed where the column was declared a number. A table of one column lost the
row whose key was the empty string: a CSV reader skips a blank line.

## Decision

1. **A cell with nothing in it is an absent property. A cell that holds `""`
   is the empty string.** Export writes them so, and import reads them so, in
   every column: properties, keys, endpoints and the discriminator. A missing
   key, endpoint, required property or declared discriminator is refused as
   it is in JSON.
2. **Quotes tell them apart, not the declared type.** Reading an empty cell as
   absent for a number and as text for a string would keep old files as they
   were, but a sparse string column would still not come back.
3. **The importer keeps the text of the row it is reading**, because the `csv`
   crate does not say whether a cell was quoted. It splits that text by the
   crate's rules, which a property test holds it to, and looks only at cells
   that the crate reads as empty.

## Consequences

- A source that means the empty string must write `""`. Many programs cannot,
  and for them "no value" is the likelier meaning.
- A property that holds null, as import from JSON can store, is an
  empty cell too, and comes back absent. JSON keeps the difference.
- Import copies the text of a CSV row once more, within the same bound for a
  row.
