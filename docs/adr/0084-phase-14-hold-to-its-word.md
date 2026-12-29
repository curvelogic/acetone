# ADR-0084: Phase 14 — hold acetone to its word

*Status: accepted on merge by the owner, who opened the phase on 2026-12-29 ·
Date: 2026-12-29 · Bead: acetone-smvq.10 (gate acetone-smvq.11)*

## Context

A review of the whole codebase in December 2026, after Phase 13 was built,
found the storage design sound and several promises unkept:

- some ordinary commands lose or strand work;
- `fsck` passes some damage, and `gc` keeps every earlier pack, so repeated
  runs grow the store;
- "the same value" means one thing to a query and another to a key;
- the engine slows or fails on graphs of ordinary size;
- the conformance figure and several documents say more than is true.

`main` also carries Phase 13's breaking changes, unreleased since 0.7.0.
Fixing the faults breaks more: export layout, JSON values, CSV cells, daemon
parameters, `fsck` exit codes. One minor version should carry it all.

## Decision

Phase 14 fixes what the review found and ships with Phase 13 as **0.8.0**. It
adds no feature beyond what a fix needs. Its beads carry the label
`release-0.8.0`.

### Epics

| Epic | Scope |
|---|---|
| `acetone-dxhx` | Keep work safe: merges, worktrees, schema changes |
| `acetone-i0at` | `fsck`, `reindex` and `gc` do what they say |
| `acetone-3r0z` | One rule for values, keys and constraints |
| `acetone-5ji3` | Storage format 2 |
| `acetone-rrbj` | Import, export and command-line output |
| `acetone-ujss` | Right answers from Cypher |
| `acetone-yljb` | Queries, writes and saves at real graph sizes |
| `acetone-6dzw` | A strict, dependable daemon |
| `acetone-953m` | Tests that can fail; an honest conformance figure |
| `acetone-smvq` | Documents that match the product; the release |

### Order

Work runs in lanes, one PR after another inside a lane. Lanes 1 and 4 both
reach the Cypher write path (`acetone-cypher`'s `persist.rs`), so they take
turns there:

1. **Graph crate**: `dxhx`, then `3r0z`, then `5ji3`.
2. **Storage and `fsck`**: `i0at`. It starts at once, because every other fix
   is checked with `fsck`.
3. **Import, export and output**: `rrbj`.
4. **Cypher**: `ujss`, then `yljb`.
5. **Daemon** (`6dzw`) and **conformance** (`953m`) fill in beside these.
6. **Documents and release**: `smvq`, last.

### Records this amends

Each amendment is decided here. It takes effect when its implementing PR
merges; that PR's own ADR gives the detail, and it marks the amended record.

| Record | Said | Now | Bead |
|---|---|---|---|
| ADR-0011 | An earlier acetone pack is deleted only when the new pack holds every one of its objects | It is retired once every object *still reachable* is in the new pack | `i0at.5` |
| ADR-0053 | A kept pack holds only reachable objects, so there is nothing to prune | Superseded workspace trees make that untrue: `gc` also deletes the graph's unreachable objects after a grace period | `i0at.5`, `i0at.6` |
| ADR-0016 | Constraints attach to the primary label only | They follow every label a node bears, at write, import, declaration and merge | `3r0z.4` |
| ADR-0051 | `gc` packs and prunes only objects reachable from the graph's refs | Deleting unreachable objects goes further. In a co-tenant repository `gc` must know an object is the graph's before deleting it; the implementing ADR defines how, and leaves alone what it cannot tell | `i0at.6` |
| ADR-0012 | The store checks an object's hash when it reads it | It does not. `fsck` re-hashes what it visits, and `gc` verifies before it packs or prunes | `i0at.1` |
| ADR-0036, ADR-0074 | The row cap counts every intermediate row set | It counts rows returned; intermediate sets are charged to the work budget | `yljb.6` |
| ADR-0010, ADR-0074 §8, ADR-0077 | Only the daemon recovers a dead writer's lock; the CLI never does | CLI writers recover it too, on the condition below | `dxhx.9` |
| ADR-0040 | Writes load the whole version; they are not the scale target | Loading tens of thousands of rows through Cypher is a target. Writes move to the lazy store with an overlay that can seek | `yljb.8` to `.10` |
| ADR-0066 | A float declaration admits an integer as it stands | The integer is stored as the float, on every path | `3r0z.1` |

ADR-0061 is clarified, not changed (`acetone-h7j3`): a new write of null
removes the property, and a null already stored reads as absent and is never
rewritten. Its enforcement, due in Phase 9, lands here.

**Lock recovery in the CLI needs its own design first.** The daemon's recovery
is sound because ADR-0077 guarantees one recoverer. CLI processes give no such
guarantee: two that recover at once could both come to hold the lock. The ADR
for `acetone-dxhx.9` must show how recovery excludes a second recoverer, with
a test of the race, before any code merges. If it cannot, the CLI keeps manual
removal and those three records stand.

### Storage format 2

The owner decided on 2026-12-29 that 0.8.0 carries the next format boundary
(`acetone-qjzy`). The batch is `acetone-5ji3`: schema entries that can gain
fields, a label with no key, declared types on key columns, a maximum entry
size, and `acetone-7qw.16`. The key encoding does not change. Under ADR-0048
old commits keep their hashes and stay readable, and no history is rewritten.
Once 0.8.0 writes to a graph, 0.7.0 cannot read the new commits.

### Left out

- `acetone-xc49`: candidate features and standing questions, reviewed when
  the next phase is planned.
- Splitting the largest source files, the whole-graph cost of `merge` and
  `migrate`, and a new in-memory value representation. Nothing here depends
  on them.
- A streaming executor. The write design works inside the present one.
- Replacing the writer lock file with a kernel lock, which ADR-0077 declined.
- Following merges in `blame`. ADR-0019's first-parent rule stands and is
  documented.

### Exit criteria

Merging this ADR ratifies them. The gate is `acetone-smvq.11`.

1. No documented command silently loses work, each case tested through the
   CLI.
2. `fsck` exits non-zero on every injected fault, `reindex` rebuilds every
   derived map, and a second `gc` does not grow the store.
3. Every write path accepts and refuses the same data, and export then import
   gives back the same roots for every kind of value.
4. A bulk upsert of 10,000 rows into a 100,000-node label finishes in
   under 10 seconds on the CI runner class, and the cost of a point write does not grow with the graph. Both measured.
5. The conformance figure counts wrongly accepted queries as failures, says
   what it runs against, and CI fails when a passing scenario is lost.
6. The documents describe 0.8.0.

## Consequences

- **Two earlier criteria are corrected.** Phase 5's "fsck
  verifying index and reverse-edge consistency" reports a difference as an
  advisory and exits 0, so it was not met (`i0at.3`). Phase 6's "the three documents
  revised to match reality" no longer holds: the spec has since fallen behind
  the product (`smvq.4`). The
  roadmap now says so; the phase reports stay as written.
- **Upgrading.** Some repositories will start to fail `fsck`. The CHANGELOG
  names the faults and the repair for each.
- **Scripts.** Several output changes break readers. They are listed together
  in the CHANGELOG, under `STABILITY.md`'s pre-1.0 posture.
- **Owner merges**: this plan, format 2 (`5ji3.1`), the governing documents
  (`smvq.6`) and the CI changes (`smvq.7`, `953m.7`, `953m.9`). The owner also
  closes the gate and publishes the release.
