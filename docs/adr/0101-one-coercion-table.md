# ADR-0101: One coercion table for values from outside

*Status: accepted (Phase 14, `acetone-rrbj.1`) · Date: 2026-12-29 · Amends: ADR-0021, ADR-0066 · Amended by: ADR-0105 (text for the other types), ADR-0114 (plumbing arguments are literals), ADR-0116 (queries store the float too)*

## Context

A value reached the graph by one of three rules. A CSV cell was read as the
type its property declares. A JSON value kept the type the JSON parser gave
it, and that parser turns an integer past 64 bits into a rounded float, so two
records whose keys differed became one node, with no message. `put-node` made
an argument an integer if it could and a string if not, whatever the schema
said.

All three rounded, or could: an integer above 2^53 in a `float` column, and
`1e999`, which became infinity. An error named neither the row nor the column.

## Decision

1. **`PropertyType::coerce` is the only conversion.** CSV cells and the
   arguments of the plumbing commands are text; JSON values have the type they
   are written with. All then go through this table:

   | declared | takes |
   |---|---|
   | none | any value, as it is |
   | `string` | a string |
   | `int` | an integer; text of an integer |
   | `float` | a float; an integer a float holds exactly; text of either |
   | `bool` | a boolean; the text `true` or `false` |
   | any other | a value of that type |

   Null passes. Spaces round text are ignored for the three scalar types.
2. **An integer that does not fit is refused**: outside 64 bits anywhere, or
   not exact as a float. A key is an identity, and rounding merges identities.
   So is a number past the largest float. A number written with a fraction or
   an exponent asks for a float and gets the nearest one: that is what a float
   is, and two such keys that round alike are one key. The words `inf`, `infinity` and
   `NaN` still give what they name.
3. **A JSON number is an integer if it is written as one**, and a float if it
   has a fraction or an exponent. So `1e19` is a float and
   `10000000000000000000` an error, and `-0` is the integer 0. Import reads
   the number's own text to tell them apart.
4. **A plumbing argument whose property declares no type** is an integer if it
   is a whole number and a string if not, as before, except that a whole
   number past 64 bits is refused.
5. **An import error starts with the row**, its line where the format has
   lines, and the column under the source's own name for it.
   `SourceExtractor` gains `position` and `column` for this, both with
   defaults, so an extractor written before still compiles.

A `float` property admits a stored integer (ADR-0066), and before ADR-0116 a
query stored one as it was. A plumbing key for such a label therefore names the node with the
integer key where that is the one that exists, or for `blame` existed. That
holds too for an integer that no float holds, which a query or an earlier
version's `put-node` can have stored there; `put-node` now refuses to add a
node under one.

`acetone.blame('S', '007')` still reads its key by the old rule until
`acetone-rrbj.6`, so it differs from `acetone blame S 007` where the key is
declared a string.

## Consequences

- A file that used to import with rounded numbers is refused. Quote the value,
  or write it with an exponent, to say which was meant.
- `export --format csv` writes a float with its fraction or exponent (`8.0`,
  `1e19`), so that a large one is not mistaken for an integer on the way back.
- JSON floats are now read by the correctly rounding parser, so a float that
  acetone exports comes back as the same float.
- `serde_json`'s `raw_value` feature is on. It adds no dependency and does not
  change how other JSON is read.
