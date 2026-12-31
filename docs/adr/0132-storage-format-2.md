# ADR-0132: Storage format 2, and how later fields join it

*Status: accepted (Phase 14, `acetone-5ji3.1`) · Date: 2026-12-31 · Implements: ADR-0048 · Amends: ADR-0024, ADR-0052, ADR-0106 · Amended by: ADR-0139 (an unchanged workspace may stay in version 1; which manifests are the same graph; `fsck`, not the decoder, reports an empty map of secondary labels), ADR-0141 (the list of mistyped labels)*

## Context

Several changes planned for 0.8.0 and after need to store something new in a
schema definition: a label without a key, a type for a key, a marker that types
were enforced. Version 1 has no room. Each entry has a fixed set of fields, and
a decoder refuses any other. A new field therefore needs a new
`format_version`, and one bump for each would be one break for each.

The owner agreed to one new format in 0.8.0, by read-old-write-new: old commits
stay readable, new ones use it, and no history is rewritten.

## Decision

1. **Every new manifest has version 2.** Its body has the fields of version 1.
   Version 1 stays readable, with its fields fixed.
2. **From version 2, a field may be added without a bump**, to the manifest body
   or to a schema entry, on two conditions. The writer leaves it out where it
   would hold its default. The decoder refuses it stored with its default. So
   there is one way to write any definition, equal graphs have equal roots, and a
   definition that does not use the field keeps the bytes it had. A row of a
   version-1 schema map is then a version-2 row as it stands, and maps are shared
   between the versions. Any other change still needs a bump. An entry does not
   say which version it is in, so its decoder takes a later field under a
   version-1 manifest too. No acetone writes that, and nothing would be misread.
3. **An unknown field is refused, by name**, and never passed over. It may be a
   rule that this acetone would break, and the next write would drop it.
4. **The version is not part of the graph.** Two manifests that decode equal are
   the same graph, though their hashes differ. So whether a workspace is dirty,
   whether there is anything to commit, whether an interrupted checkout or merge
   was completed, and which common ancestor comes first (ADR-0106) are decided on
   what the manifests say. A save that changes nothing keeps the stored manifest.
   Checking out, discarding and aborting put the commit's own manifest in the
   workspace, not a copy in version 2.
5. **`migrate` writes version 2**, as ADR-0048 has it. It is the only thing that
   changes an existing commit.

## Consequences

- acetone 0.7.0 cannot read a graph once 0.8.0 has written to it. It says
  `unsupported format version 2 (this build reads 1)`. Everyone who shares a
  graph must upgrade first.
- A staged change that is taken back by writing the old values leaves a clean
  workspace in version 2. `discard` finds nothing to discard, so 0.7.0 still
  cannot open the graph until that workspace is replaced, as by a checkout of
  another version.
- A no-flag `migrate` of a sound version-1 repository used to change nothing. It
  now gives every commit a new hash. A second run changes nothing.
- An acetone that does not know a later field refuses the whole schema map, and
  so the graph, but only of the versions that use it.
- Each later field still needs its own ADR, for what it means and its default,
  and a golden of its own.

## Alternatives

- **A mandatory new field in version 2**, such as a list of features in use.
  Every schema entry would need rewriting, or two forms of it. The field's name
  already says what a reader must know.
- **Ignoring unknown fields.** An older acetone could then break a constraint
  without knowing, and lose the field when it wrote.
- **Storing the version in the decoded manifest.** Every comparison would then
  have to leave it out.
