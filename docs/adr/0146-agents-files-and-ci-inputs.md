# ADR-0146: Agents start from CLAUDE.md, and CI tests the committed lockfile

*Status: accepted (Phase 14, `acetone-smvq.6` and `acetone-smvq.7`) · Date: 2027-01-01 · Relates: ADR-0009, ADR-0046, ADR-0086, ADR-0124, ADR-0133*

## Context

- `AGENTS.md`, which some agents read and others do not, held only generated
  text about the issue tracker. An agent that read nothing else missed the
  invariants and the review gate.
- `CLAUDE.md` described an iterator-model executor, a git2 fallback and a
  `cargo audit` job. None exists. It called natural keys mandatory, and the
  façade the single dependency, though two of the workspace's own crates
  depend on what is beneath it.
- CI built and tested without `--locked`, so a `Cargo.toml` change whose
  lockfile was not committed passed on versions that nobody had recorded, while
  the release build, which uses `--locked`, would have failed.
- Every workflow pins its actions to a commit, and nothing proposed newer ones.
  Dependabot did propose bumps for the two spikes, which nothing builds.

## Decision

1. **`CLAUDE.md` is the one file of instructions, and `AGENTS.md` opens by
   saying so.** Where they differ, `CLAUDE.md` wins.
2. **The statements above are corrected to match the code and the spec.** The
   `acetone-core` façade is the single dependency of library consumers and of
   the CLI, and the lab uses it alone. `tck/` and `benches/` may use the
   constituent crates, because they test and measure them.
3. **CI passes `--locked` wherever it runs `cargo build`, `test`, `run` or
   `clippy`.** The public API job does not: `cargo public-api` runs cargo
   itself.
4. **Dependabot proposes action bumps weekly**, minor and patch releases in one
   pull request, once a release is five days old. It leaves out the review
   workflow's pin of curve-rig, which names one commit in two places and is
   bumped by hand. **It leaves `spikes/` alone**, security updates included.

No rule about review, merging or what the owner reserves changes.

## Consequences

- A version bump, or any change to a dependency, must commit `Cargo.lock`.
- An advisory against a dependency of a spike still shows as an alert, and no
  pull request follows. No product code depends on a spike.
- A grouped bump that touches a workflow with secrets or write permissions is
  the owner's to merge (`REVIEW.md`); `actions/checkout` is in all of them.
