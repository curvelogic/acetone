# ADR-0135: A weekly long run, and a query fuzzer on stable Rust

*Status: accepted (Phase 14) · Date: 2026-12-31 · Bead: acetone-953m.9*

## Context

A property runs a few dozen cases on each push, which is all a push has time for.
Most suites set that number in a way that ignored `PROPTEST_CASES`, so nobody
could ask for more. What was called fuzzing was three properties of the parser:
nothing sent odd queries to the binder or the executor.

## Decision

1. **Every property's case count follows `PROPTEST_CASES`**, through
   `acetone_testkit::cases`. `testkit/` is a crate for what the suites of several
   crates share. It is not published. A test in it fails if a
   `proptest_config` sets its count any other way.
2. **`tck/tests/fuzz.rs` fuzzes the whole query path with proptest.** It edits the
   TCK's queries at their tokens and clauses, then parses, binds and runs each on
   its scenario's graph, under tight limits. It fails on a panic, an error that
   points outside the query, two runs that differ, too many rows or a query that
   takes 20 seconds. It also fails if too few queries reach each stage. It runs
   400 cases on a push.
3. **`.github/workflows/weekly-tests.yml` runs both for longer each Saturday**, and
   on request. A failure opens one issue, or adds a comment to the one that is
   open.

## Alternatives

- *`cargo-fuzz`.* It is guided by coverage, so it finds more in the end, but it
  needs a nightly compiler and a corpus kept between runs. This starts from 3,900
  real queries, and can be run by `cargo test`.
- *A copy of `cases` where it is wanted.* Five suites had one each, and the other
  properties were written without.

## Consequences

- One job in the workflow may write issues. The job that runs the tests can only
  read.
- What a run finds is public, as the repository is.
- The seeds differ each time, so a failure may not be new. The issue has the
  smallest case that proptest found.
- Look at `cargo-fuzz` again if faults turn up that this should have found.
