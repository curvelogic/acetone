# ADR-0110: Import judges the state that the whole source leaves

*Status: accepted (Phase 14, `acetone-rrbj.5`) · Date: 2026-12-30 · Amends: ADR-0062 · Amended by: ADR-0129 (batches use `save_unchecked`)*

## Context

ADR-0062 checked `REQUIRE` and `UNIQUE` at the end of each batch. A source that
swaps two unique values, or repeats a key before its required property arrives,
passed in one batch and failed in two, though `--batch-size` promises the same
result. Two rows with one key, two CSV columns with one name and two JSON
members with one name each let the last one win without a word.

## Decision

1. **Constraints are judged once, when the source ends**, on the state it
   leaves. The tracker takes in every record as it comes; the report lists
   violations by key, or by label, property and value, so that it does not
   depend on the batches either.
2. **A repeated key is allowed and counted.** The last row wins, as import
   replaces records. The summary, the daemon's answer and `ImportOutcome` say
   how many rows repeated a key, and count each node and relationship once.
   Refusing them would break sources that are logs of changes.
3. **A repeated CSV column or JSON member is refused.** Which of the two holds
   the value is a guess.
4. **One column may serve as more than one part of a relationship**: both
   endpoints, or an endpoint and the discriminator.

## Consequences

- A source with a violation is read to its end before it is refused, and then
  every violation is reported, not those of one batch.
- Counting distinct keys takes 16 bytes of memory a record (two hashes with
  random seeds), so ADR-0062's bound for a source without `UNIQUE` grows by
  16 MB for each million records, and by up to twice that while the list of
  hashes grows. Imported nodes that lack a required property are held by key
  until the end.
- A process killed part way can leave uncommitted changes that break a
  constraint in the workspace, as it could already leave part of a source
  there. `acetone discard` clears them.
- The writer lock is free between batches, as before. If another process
  commits while an import runs, its commit takes the batches saved so far,
  unjudged. That commit stays if the import is then refused, and `fsck` names
  the nodes that breach a constraint.
- A relationship must still come after its nodes (ADR-0062, point 3). A library
  source that breaks this can pass in one batch and fail in two. The built-in
  formats hold only nodes or only relationships, so it cannot happen there.
