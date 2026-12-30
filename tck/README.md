# tck — openCypher TCK conformance harness

- `features/` — the vendored TCK corpus (pinned; provenance and bump
  procedure in `features/README.md`).
- `src/` — the `acetone-tck` crate: Gherkin loading with outline
  expansion, the exact step-vocabulary matcher (unknown steps are hard
  errors), honest scenario classification, and the conformance report.
- `passing.txt` — every scenario that passes. Generated.
- `tests/` — the whole corpus must load and classify, the load-time
  normalisation is pinned to its known sites, and `passing.txt` and the
  figures in `docs/conformance.md` must be the ones this code gives.

Run it:

```bash
cargo run --release -p acetone-tck --bin tck_runner -- --report tck-report.json
```

CI runs exactly that per commit and uploads `tck-report.{json,txt}` as the
`tck-conformance-report` artefact.

When a change moves a scenario into or out of the passing ones, or moves a
figure, `cargo test -p acetone-tck` fails until both files are updated:

```bash
scripts/bless-conformance.sh
```

Say in the pull request which scenarios moved and why. What counts as passed,
failed and unsupported is in `src/classify.rs`; the reasons are in ADR-0098.
