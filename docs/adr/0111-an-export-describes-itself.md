# ADR-0111: A whole-graph export describes itself

*Status: accepted (Phase 14, `acetone-6g5.9`) · Date: 2026-12-30 · Amends: ADR-0021, ADR-0102*

## Context

`export --out <dir>` wrote tables that did not say what they were. To rebuild a
graph a person had to declare its schema again by hand, then import each table
with the right `--from`, `--to` and `--disc`. Secondary labels were left out
without a word. A type between composite keys, or between more than one pair of
labels, or with a property named `src`, `dst` or `disc`, stopped the export.

## Decision

1. **A manifest, `acetone-export.json`, lies beside the tables.** It holds a
   layout version, the format, the schema as `schema --json` prints it, and for
   each table its file, its label or type, and which columns hold the endpoint
   keys (with their labels), the discriminator and the secondary labels. A type
   without relationships has an empty table, which the manifest leaves out.
2. **`import <dir>` reads it**, and nothing else says how: `--format` and the
   mapping options are refused. It declares what the repository's schema lacks
   and brings in every table, nodes first, in one commit. A definition that
   differs from the repository's is refused, because changing one is
   `schema apply`'s work, where the change is shown.
3. **A composite key is a column for each part**, `src.<property>` and
   `dst.<property>`. **A type between several pairs of labels is a table for
   each pair**, `relationships/<type>/<from>/<to>.<ext>`. Each such table can be
   imported on its own with the options there already were, unless a key
   property's name has a comma, at which `--from` and `--to` split.
4. **A property keeps its name.** A column of the export's own that would share
   it takes `_` in front, and the manifest says so. `export --edge` has no
   manifest, so it still refuses such a table, and one of several pairs.
5. **A node table has a `labels` column where a node has secondary labels**, a
   list of their names. `import --label` reads it with `--labels <FIELD>`.
   Import stays authoritative (ADR-0021): without that option a node loses its
   secondary labels. `export --label` says which option to add.
6. **The manifest leaves first and arrives last**, so an export killed part way
   leaves none, and `import` refuses the directory. Its file names are not
   trusted: a table outside the directory, by its path or by a link, is refused.
7. **The projection is in `acetone-graph`** (`projection`), and the CLI and the
   daemon only format it. The daemon's `table` frames carry what the manifest
   says of each table.

`Acetone-Source-Hash` for such an import is the SHA-256 of a list of SHA-256
hashes in hex, one a line: the manifest's, then each table's in its order.

## Consequences

- JSON and NDJSON give back the same map roots, secondary labels, parallel
  relationships and indexes included. CSV does so only where the schema
  declares each value's type (ADR-0105, ADR-0109), and an export made with
  `--spreadsheet` does not import at all.
- An import holds its data to the rules of any import. A graph that already
  breaks one, such as a `REQUIRE`, exports but does not import; the error names
  the table and the row, or the node.
- A node whose label is not declared, or whose key does not have as many values
  as its label declares, stops an export. It used to go out with key values
  missing.
- Two names that some filesystems take for one, and names no file can have,
  still stop a whole-graph export (ADR-0102).
- `ImportRecord::Node` has `labels`, and `ImportOptions` has `schema`: a library
  caller that builds either must add the field.
