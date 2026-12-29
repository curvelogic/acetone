# ADR-0091: How output carries text from the graph

*Status: accepted — agent decision within Phase 14 (ADR-0084), on the
owner's answer to the 0.8.0 review · Date: 2026-12-29*

## Context

Names, values and commit messages may have been written by someone else: a
clone or a merged branch brings them in. Terminal output has escaped control
characters since 0.1, and invisible ones in names since 0.3.1. Output that is
read by another program needs rules of its own: markdown pasted into a pull
request, CSV opened in a spreadsheet, and commit trailers read as the source
of a fact.

## Decision

- **Markdown: code spans.** The change report writes every name, key, value
  and subject as a code span whose fence is longer than any run of backticks
  in the text. Names have invisible characters escaped; values keep them,
  because emoji are built with them.
- **CSV: `query` is for reading, `export` is exact.** `query --format csv`
  already escaped what it shows, so it also marks text a spreadsheet would
  run, with a leading apostrophe. `export` is `import`'s inverse, and changing
  a value on the way out would break that without a word, so there it is an
  option, `--spreadsheet`.
- **JSON: `\uXXXX`** for characters that change how a line reads. A parser
  gives back the same text.
- **Trailers: `Acetone-` is reserved.** A message whose own last paragraph
  would be read as such a trailer is refused, before the operation changes
  anything. `--trailer` may still set one:
  an importer outside acetone needs to, and it says so openly.

## Consequences

- The marks in a CSV assume the comma is the separator. A spreadsheet that
  splits at `;` can still make a formula out of part of a text, and quoting
  does not stop it, as its quotes only count at the start of a cell.
- The markdown report's lines change. `report --json` does not.
- A trailer is still a claim, not a proof: whoever can write commits with git
  can write any trailer. Signatures are the answer to that.
- Rejected: marking formulas in every export, with an option for exact text.
  A script that moves data would lose fidelity until someone noticed.
