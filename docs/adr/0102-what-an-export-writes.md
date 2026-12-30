# ADR-0102: An export writes a whole set, and stdout holds data alone

*Status: accepted (Phase 14, `acetone-rrbj.2`, `acetone-d5is.15`) · Date: 2026-12-29 · Amended by: ADR-0111 (the manifest, and types between several pairs of labels)*

## Context

A whole-graph export put every table in one directory: nodes in
`<label>.<ext>`, relationships in `rel-<type>.<ext>`. The label `rel-K` and
the type `K` took one file, and the nodes were lost without a word. Where file
names ignore case, `Host` and `host` did the same. A table that could not be
exported stopped the run with earlier files already written.

`export` with no `-o`, and `query`, printed a line about the result after it
on stdout: `exported 5 T edge(s)`, `1 node created`. A redirected table then
failed to import on its last line, and piped JSON did not parse.

## Decision

1. **Nodes go to `nodes/<label>.<ext>` and relationships to
   `relationships/<type>.<ext>`.** No name can bridge the two directories, so
   no prefix has to be kept out of labels.
2. **Two names in one directory that differ only in case, or only in how an
   accent is encoded, stop the export**, on every platform, before anything is
   written. Names are compared decomposed (NFD) and with case folded, so
   `STRAẞE`, `straße` and `strasse` are one name, and so are the two ways to
   write `café`. A set that is whole on one
   machine and not on another is no backup. Each table can still be exported
   on its own. The daemon's whole-graph `export` refuses the same names, as it
   already refused the others the CLI does.
3. **An export is all or nothing.** Every table is built first. The files are
   written to a temporary directory inside the target, then moved into place;
   if a move fails, the moves made are undone. A move also fails if it would
   replace a table this export has just placed, which covers links and any
   filesystem rule that point 2 does not. If an old file cannot be put back,
   the temporary directory is kept and the error names it. A symbolic link at
   a table's place is replaced, not written through. An export replaces the files it
   writes and leaves any others alone, among them the table of a label that is
   gone, so a clean set needs an empty directory.
4. **If stdout carries data, a line about it goes to stderr.** That is so for
   an exported table in every format, and for a query's JSON or CSV. The
   `table` format of `query` is a view for a person, not data: it already ends
   with a line such as `1 row`, and nothing reads it back. A write's summary
   stays under it on stdout.

## Consequences

- A script that reads `rel-<type>` files, or the summary from stdout beside
  JSON or CSV, must change. The CHANGELOG says how.
- `tempfile` becomes a dependency of the CLI. gix and the tests already bring
  it in. So does `unicode-normalization`, which gix brings in too.
- A process killed while it moves files can leave a set part old and part new,
  and a directory named `.acetone-export-…`.
