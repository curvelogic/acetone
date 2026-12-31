# benches — `acetone-bench`

Regression benchmarks against the real crates, per
`docs/acetone-03-roadmap.md` ("the Phase 0 suite kept alive afterwards as
regression benchmarks"). The Phase 0 spike suite
(`spikes/prolly-git-spike/src/bin/bench.rs`, bead acetone-28x.4; numbers in
`docs/notes/phase0-benchmarks.md`) is ported here to run against
`acetone-store` (`GitStore`) and `acetone-prolly` (bead acetone-63m.9).

## Scenarios

The roadmap's representative asset-registry envelope, in run order:

| scenario | measures |
|---|---|
| `bulk-load` | load time, throughput, tree height, chunks written, loose repo size |
| `point-read` | point-lookup latency distribution (loose) |
| `scan` | full-scan throughput + random 1k-key window latencies |
| `update` | single-key update latency and **chunk-write amplification** |
| `diff` | `apply_batch` a 1% churn batch, then stream `prolly::diff`; verify the changed set |
| `growth` | 100 simulated import commits at 1% churn; repo-size trajectory and `git gc` |
| `repack-read` | point reads after `git gc`, through the packed ODB |

`bulk-load` always runs first (it creates the repo the others read).

## Asserted vs printed

Wall-clock throughput/latency are machine-dependent and are **printed** for
manual runs, never asserted. The **asserted**, machine-independent
regressions double as invariant guards:

- a full scan visits every key; window scans return their exact size;
- `diff` reports exactly the churned keys — and, at small scale, the same set
  a naive two-scan diff computes;
- **history independence** (Load-Bearing Invariant 1): a tree reached via
  `apply_batch` has the same root hash as a fresh `bulk_load` of the resulting
  contents;
- single-key update write amplification stays within the empirical `2 × height`
  envelope (content-defined boundary ripple means it is not a hard structural
  bound; Phase 0 saw maxima of 5/8/10 chunks at heights 3/4/5). This is
  hard-asserted only in the deterministic smoke run; full-scale runs print a
  warning if exceeded rather than aborting.

The suite chunks as a new graph does (`default_chunk_params`: 1 KiB minimum,
about 5 KiB mean, 64 KiB maximum), which is not how the spike did, so chunk
counts, heights and repo sizes are not directly comparable to the phase-0
tables. The scenario shapes, ratios and invariants are what it guards.

## Costs through the graph layer

The scenarios above drive the storage layer alone. `tests/graph_costs.rs` builds
the lab's asset registry (5,000 hosts, some 460 chunks) and counts the chunks
read and written by queries by key, index and relationship, a `SET`, a commit
with and without an index to keep up, a diff, a merge and an import. A count is
the same on every machine, so one that is more than 5 chunks (or 5%, for a merge)
from what the test expects fails it. That is less than the smallest index takes, so
reading a whole map where a path would do is caught. **When one fails**, the
table it prints shows every cost: find out why the operation costs more before
changing the figure. If it costs less, change the figure.

The same file commits a 1% change twenty times and runs `gc`. At least 80% of
the chunks written must be stored as deltas (988 of 1,100 are), and the history
must take under half of the bytes its loose objects took (0.64 MB of 2.1 MB).
This guards the mechanism that `docs/notes/pack-on-write-validation.md`
validated, not its 7.1x, which was measured against `git gc` on far larger maps.

## Running

Full-scale manual runs (budget disk and time as in the phase 0 note):

```sh
cargo run -p acetone-bench --release -- --keys 100k --dir /tmp/acetone-bench
cargo run -p acetone-bench --release -- --keys 1m   --dir /tmp/acetone-bench
cargo run -p acetone-bench --release -- --keys 5m   --dir /tmp/acetone-bench
# a single scenario against a fresh repo:
cargo run -p acetone-bench --release -- --keys 100k --dir /tmp/b --scenarios diff
```

CI runs the tests, whose smoke path exercises every scenario and every
assertion in a couple of seconds against a throwaway repo:

```sh
cargo test -p acetone-bench          # the smoke test, and the graph's costs
cargo run  -p acetone-bench -- --smoke
```

The O(n) cross-checks (naive scan diff, history-independence rebuild) default
on up to 200k keys and can be forced with `--verify` / disabled with
`--no-verify`.
