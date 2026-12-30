rig-review round 1: pass after fixes at 3f688238a6bf88816d7fcaf51ce6f787e17c1204

**The code is right and nothing blocks.** The new rule works, and its test fails on the old one. Four findings, mostly on the text, need a fix or an answer before this merges. One fixes check follows, not another round.

1. **The manual's note is too broad** (`docs/manual/src/working/history-branch-merge.md`). It says the next merge "does not report that conflict again: it keeps one of the two values". That holds only if a branch kept the value the base holds. With A = 20 and B = 30, settling on 20 and 35, or on 25 and 35, does report a conflict. Say "may not report".
2. **The choice depends on more than the graph** (ADR-0105 *Decision*; also "on the graphs alone" in the CHANGELOG and "only on the graphs" in the manual). A manifest also holds the chunk parameters, and its map roots depend on them. After `acetone migrate --mask-bits 8`, the same history merged to 30 instead of 20. Name the chunk parameters in the ADR beside the object format, and narrow "the same result everywhere" in the CHANGELOG and the manual.
3. **ADR number 0105 is taken twice.** Open PR #371 adds `0105-one-json-form-for-values.md`. Whichever merges second must renumber its file and every citation; settle which.
4. **`criss_cross_merge_base_is_the_smallest_manifest` can pass on the old rule.** Its contents are fixed but its commit hashes are not, so the two rules can agree by chance, as they did in my run. The other new test does gate, so either try both hash orders here too, or answer that the other test covers it.

**Worth knowing:** a repository with such a history may merge over another base than 0.7.0 did. The remaining silent loss is disclosed and tracked in acetone-dxhx.16.

<details>
<summary>What I ran: check passes, bar one test that cannot pass as root</summary>

In my own worktree and target directory, on this head:

- `cargo fmt --all --check` and clippy at `-D warnings`: clean.
- `cargo test --workspace --no-fail-fast`: 1,802 passed, 1 failed. The failure is `lock_file_io_error_prints_its_cause_exactly_once`, which the PR attributes to running as root. CI's `build and test` passed on this head and stands in for it.
- CI: every check passed on this head; the Pages deploy is skipped, as expected on a PR.

</details>

<details>
<summary>Regression test gates: the old rule fails it, 30 against 20</summary>

I put the commit-hash tie-break back in `merge_base`. `a_criss_cross_merges_the_same_whatever_the_commit_hashes` failed with 30 in one hash order and 20 in the other. `criss_cross_merge_base_is_the_smallest_manifest` still passed (finding 4). Restored, all 10 tests in `merge_wrapper` passed three times running.

</details>

<details>
<summary>CLI runs behind findings 1 and 2</summary>

One node, base value 10, branch A sets 20, branch B sets 30; each merges the other and settles as shown; then `main` merges `side`.

| main settles | side settles | Result |
|---|---|---|
| 20 | 30 | clean, 20 |
| 30 | 20 | clean, 20 |
| 25 | 30 | clean, 25 |
| 20 | 35 | conflict |
| 25 | 35 | conflict |

The first row again, with `acetone migrate` run before the last merge: `--mask-bits` 8, 9, 10 and 13, and `--max-bytes 32768`, each gave 30; `--mask-bits 11` gave 20.

</details>

<details>
<summary>Bead, scope and who merges</summary>

- acetone-dxhx.11 asks for a test showing whether the choice of base matters and, if it does, a tie-break on content. Both are here.
- Merge, `acetone.conflicts` and the check at `commit` all call `merge_base`, so they agree on the base.
- With a single base, the result and the reads are as before. A commit without a manifest gives an error, not a panic.
- No encoding, golden vector, dependency or public signature changes. The spec change has its ADR.
- No sensitive area matches, so this is agent-merged after review. No hold and no `owner-review` label.

</details>

<!-- rig-review-verdict fail 3f688238a6bf88816d7fcaf51ce6f787e17c1204 fixes -->
