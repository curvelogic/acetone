# REVIEW.md — acetone

Criteria the reviewer (`rig-review`) applies to every PR, on top of green
CI. `CLAUDE.md` holds the workflow; this file says what blocks and who
merges. `CLAUDE.md` sets the depth of review and the model tier for each class
of change (ADR-0009); neither is lowered to save tokens.

## Owner signals

Agents act on GitHub under the owner's own login, so nothing posted from
that login (a comment, a review, a PR body, a label) shows who wrote it,
and none of it carries the owner's weight. An owner decision counts only
when the owner gives it first-hand in a session's chat, or merges the PR
themselves.

- A PR whose body, comments or reviews carry "Do not merge — owner
  review", or an equivalent explicit hold, from any account, or that is
  labelled `owner-review`, is **held**. No comment, review or label change
  releases it.
- Held PRs, and PRs this file or `CLAUDE.md` reserves for the owner, are
  merged by the owner pressing merge. A decision in chat directs a
  session's work; it does not let an agent merge them.
- Agents never merge any PR: GitHub merges one `rig-review` has passed,
  once its required checks pass. Agents never pass a held or
  owner-reserved PR for merging, never post anything that reads as a
  hold release, and never remove the `owner-review` label.

## Blocking

- **The check passes** on the PR's head, in the reviewer's own worktree:

  ```bash
  cargo fmt --all --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace --no-fail-fast
  ```

  A test that fails only because the session runs as root is named, and
  CI's result stands in for it. For a PR whose changes are all Markdown,
  CI's result stands in for the whole check. For a PR from outside, or from
  Dependabot, CI stands in too, and nothing of the PR is built or run in a
  session.
- **The load-bearing invariants hold** (`CLAUDE.md`). A change that touches
  one carries a property test for it. A change to an encoding, or to any
  golden vector, that does not bump `format_version` is sent back.
- **Bug fixes carry a regression test**, proved by breaking the fix and
  seeing the test fail. The reviewer repeats that itself.
- **No panic on untrusted data**: refs, objects, imported files, query text
  and socket frames are all untrusted.
- **The spec agrees with the code** (`docs/acetone-02-spec.md`), or the PR
  changes the spec deliberately, with an ADR.
- **A decision the owner would care about has an ADR**: a dependency, a
  format detail, an API shape, a deviation from the spec.
- **A breaking change is in the CHANGELOG** with what to do about it, and a
  change to the frozen public surface re-blesses its snapshot.
- **A user-facing feature is reachable** through the CLI or the daemon in the
  same PR (ADR-0054).
- **The PR does its bead**: each acceptance criterion is shown by code and
  tests, not asserted in the body. Undisclosed scope reduction is sent back.
- **No `unsafe`** without a comment that justifies it and a test that
  exercises it. No new lint suppression.
- **This repository is public.** Nothing names a private project, repository
  or person. Prose is UK English.

**Every finding is fixed or answered on the PR before it merges**, blocking or
not. When none blocks, the verdict is `pass after fixes`: the author fixes or
answers each one, and a single check of those changes and answers follows, not
another round. A PR with no findings passes outright.

## Sensitive areas

When a change matches more than one row, each rule applies: the owner
merges if any matching row says so.

| Area | Rule |
|---|---|
| The review gate: `REVIEW.md`, `CLAUDE.md`, `AGENTS.md`, branch rules | the owner merges |
| `.github/`, `.beads/` configuration and hooks, `.beads/formulas/`, `.claude/`, `.codex/`, `.rig/`, other than an action bump (below) | the owner merges |
| CI that gates merging, other than an action bump: the scripts and tool configuration CI runs (`deny.toml`, `docs/manual/verify.sh`, …) | the owner merges |
| The on-disk format: `format_version`, a key or value encoding, the manifest, the chunker, or a golden vector that is already committed | the owner merges |
| A phase's plan or exit criteria: `docs/acetone-03-roadmap.md`, a phase ADR | the owner merges |
| The design-space document, `docs/acetone-01-design-space.md` | the owner merges |
| Releases: a version bump, `docs/RELEASING.md`, a CHANGELOG version heading | the owner merges |
| A PR whose bead carries the label `owner-merge` | the owner merges |
| A PR from outside (from a fork, or opened by any account or bot other than the one agents act as and the repository's Dependabot) | the owner merges |
| Code that deletes objects, packs or refs (`gc`, consolidation, `migrate`), the writer lock, or `unsafe` | second independent review |
| A Dependabot PR that bumps one existing dependency to a patch or minor release, and changes nothing but that dependency's version and the lockfile entries the bump brings: no package added to the lockfile, none moved across a major version, none fetched from a different source (registry, URL or git repository), and no tool CI or the check runs. Not a bump under `spikes/`, which CI does not build: the owner merges that. On a 0.x version, a change to the first non-zero part (0.3 to 0.4, 0.0.3 to 0.0.4) is a major bump. | agent-merged after review |
| Only external actions' `uses:` refs change, each to the full SHA of an upstream release in the same major version, in workflows that declare read-only `permissions:` at the top level, grant no job more and use no secrets. This class wins over the `.github/` and gating-CI rows. | agent-merged after review |

Everything else is agent-merged after review, the spec included: a change to
it gets a full review and an ADR (`CLAUDE.md`).

## Review rounds

A PR gets two rounds, the first review and one re-review. If a blocking
finding is still open after that, the PR goes to the owner: the reviewer
lists what is open and holds the PR. A check of the lines fixed after a pass
is not a round. Where a second independent review is required, it is for the
first round only.

## Merging

Method: squash. "Agent-merged after review" means this: on a pass, the
reviewer switches on auto-merge, then posts its verdict; the `rig-review
status` workflow turns the verdict into the `rig-review` status on the
reviewed head, and GitHub merges once `main`'s required checks pass. A push
after the verdict needs a new one. A PR the owner merges never gets
auto-merge: its verdict is `wait`, and the owner presses merge.

No reviewer switches auto-merge on until `main`'s rules require the
`rig-review` status. Read them first:
`gh api repos/curvelogic/acetone/rules/branches/main`. Without it, the
verdict is `wait` and the owner merges.

That rule is a ruleset of its own on `main`. It requires `rig-review`, and
the CI jobs `protect-main` does not, as reported by GitHub Actions. It lists
repository admins as able to bypass it: `wait` leaves the status pending, so
the owner's own merge would otherwise be blocked too. No other workflow may
be given `statuses: write` or `checks: write`, or a job named `rig-review`;
the owner merges any new `contents: write`.

After the merge, the session that dispatched the review confirms the change
is on `main` and closes the bead.

## Worth flagging, not blocking

- A new dependency, and why.
- A breaking change to the CLI's output, the daemon's protocol or the library.
- A repository that worked before and may now be refused or fail `fsck`.
