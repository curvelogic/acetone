# ADR-0141: A version names the labels that a node contradicts

*Status: accepted (Phase 14, `acetone-7qw.16`) · Date: 2026-12-31 · Amends: ADR-0066, ADR-0120, ADR-0132 (points 1 and 4), ADR-0139 (points 5 and 6) · Amended by: ADR-0142 (the list names labels that a node contradicts by its key, and every lookup by key asks it)*

## Context

A lookup of a text value, by key or by index, relies on the declared type of the
property. A byte string or a date equals the text it is shown as, and is stored
under another key, so the lookup would miss it. Every save and merge has kept to
declared types since 0.4.0 (ADR-0066). A graph from before that, or one that a
`FormatTransform` rewrote, can hold a value that contradicts its declaration.
There a lookup gave fewer rows than a scan, and said nothing. Only `fsck` told.

Checking the rows that a lookup finds is no help, since the fault is in those it
does not find. Something must be known of all the nodes. Format 2 may gain fields
(ADR-0132), so a version can now say it.

## Decision

1. **A manifest has a list, `mistyped_labels`.** It names each declared label that
   a node bears, as its primary label or another, while holding a value that is
   not of a type the label declares. What contradicts a type is what it is at a
   save: an integer is a value of a `float`, and null or nothing of any type.
2. **The field is left out when there are none**, its default, and a decoder
   refuses it empty. The names are in the canonical order of text, each once. A
   sound graph keeps the manifest it had, byte for byte.
3. **The list is derived from `nodes` and `schema`** (Invariant 5). A save lets
   nothing new contradict a type, so one that starts with no list ends with none
   and reads nothing for it. That holds of taking a side of a conflict too, since
   types are judged there. One that starts with a list passes over the nodes
   again. A merge and `reindex` make the list
   afresh. So does `migrate`, after whatever transform it runs. `fsck` compares it
   with the nodes, and a difference is an error.
4. **A lookup of a text value relies on the declared types of a label only if the
   list does not name it.** If it does, the match scans the label. Lookups of
   numbers and booleans need no declaration, and are as they were.
5. **A version-1 manifest does not say.** The first lookup of a text value in a
   query works the list out, passing over every node once, and the rest of the
   query uses it. If the query's time runs out first, or a read fails, the scan
   reports it. The first change to such a graph records the list, with the map of
   secondary labels. So does any commit of one, an empty one too, and it brings
   the workspace to version 2 with it: that is what a plain query reads.
6. **Damage stops nothing.** A record that does not decode is judged by its key
   alone, and a schema entry that does not declares nothing. `fsck` reports them.

## Alternatives

- **Refuse to write to such a graph until it is mended.** One fault would stop all
  other work, and each of several faults is mended by a write of its own.
- **A mark that the types were checked.** Every sound graph would store it, which
  ADR-0132 does not allow, and a faulty graph would have no lookups on any label.
- **A list of properties, not labels.** Longer, for a state that should be mended
  soon.
- **Scan for every text lookup in version 1.** Simpler, but a join would scan once
  for each row it could have looked up.
- **Rely on version 1 as before**, and leave it to `fsck`. The wrong answers would
  stay silent.

## Consequences

- **Lookups of text in a graph that 0.7.0 wrote are slower until its first
  change.** At 200,000 nodes each query that has one takes 0.23 s longer, where
  the lookup took under 1 ms. The first change takes 0.4 s, once. Older commits,
  read with `--at` or `AT`, keep the cost unless `migrate` rewrites them.
- A graph with a fault stays usable, and a lookup of text no longer misses rows
  for a value of another type. Each change to it passes over the nodes until the fault is mended.
- `fsck` still lists the nodes at fault, as advisories: the list is right, and the
  data is not.
- A graph made by a build of format 2 from before this decision, if it has such a
  node, lacks the list. None was released. `fsck` reports it, and `reindex` and
  `migrate` mend it.
- An acetone that does not know the field refuses a graph that has it, by name.
- A lookup can still miss a node of an earlier version whose record gives its key
  property another value than the key it is stored under (ADR-0094). That breaks
  no type, and is left to `acetone-ujss.14`. `fsck` lists such nodes.
- `reindex` of a sound version-1 graph still writes nothing, so it does not make
  lookups fast.
- While a merge is unfinished no declared type is relied on, as before (ADR-0066).
