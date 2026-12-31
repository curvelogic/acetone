# acetone user guide

acetone is a version-controlled property-graph workbench: you `init` a
repository, evolve a graph with openCypher and plumbing commands, `commit`
snapshots, and `branch`/`merge`/time-travel the history exactly as you would
with code. This guide walks the everyday workflow. The authoritative reference
is [the spec](acetone-02-spec.md); the query subset is described in
[the conformance statement](conformance.md).

## Install

Build from source:

```sh
cargo build --release        # target/release/acetone
```

or download a release binary (a self-contained static binary on Linux — see
[RELEASING.md](RELEASING.md)). All commands take `--repo <path>` (default: the
current directory).

## Create a repository

```sh
acetone init                 # a bare repo in the current directory
acetone init --object-format sha256   # SHA-256 object format (default: SHA-1)
```

An acetone repository *is* a git repository: its history is a git commit graph,
and `git log`, `git push`, `git clone` all work on it.

## Declare a schema

Node identity is `(primary label, key tuple)`, so the label that identifies a
node has a key, declared before Cypher can persist its nodes (Invariant #3), and
its key properties each have a type. A
label that nodes only bear beside another needs no key:

```sh
acetone declare-label Host --key name --type name:string
acetone declare-label Service --key name --type name:string --require owner   # existence constraint
acetone declare-label Audited --no-key
acetone declare-rel-type DEPENDS_ON
acetone declare-index host_by_os --label Host --property os   # equality index
```

To keep more than one relationship of a type between the same pair of nodes
(the same dependency reported by two sources, say), declare a
**discriminator** on the type with `schema apply`. The manual's
[Parallel relationships](manual/src/working/parallel-relationships.md) guide
walks through declaring, creating, querying, editing, importing and merging
them.

## Query and mutate with Cypher

```sh
acetone query 'CREATE (:Host {name: "web1", os: "linux"})'
acetone query 'MATCH (h:Host {os: "linux"}) RETURN h.name ORDER BY h.name'
acetone query 'MATCH (h:Host {name:"web1"}), (s:Service {name:"db"})
               MERGE (h)-[:DEPENDS_ON]->(s)'
acetone query 'MATCH (h:Host) WHERE h.os = "bsd" SET h.os = "freebsd"'
```

`--at <refspec>` runs a read against any point in history (time travel);
`--format table|json|csv` picks the output shape. `acetone shell` is a readline
Cypher REPL with `:checkout`, `:log`, `:diff` conveniences.

Plumbing commands (`put-node`, `put-edge`, `get-node`, `list-nodes`, `rekey`)
manipulate single entities without Cypher — handy in scripts. Their keys and
values are Cypher literals, as `--param`'s are, so text is in quotes:
`acetone put-node Host '"web1"' --prop 'os="linux"' --prop cores=8`.

## Machine-readable output

Nearly every command takes a `--json` flag for scripting, those that write
included. Each prints a single JSON document (property values, labels and commit
text are escaped, so hostile data never reaches the terminal raw), or, if it
fails, `{"error": {"kind", "message"}}`. `get-node` prints `null` and exits 1 on
a miss. `acetone query --format json` remains the way to shape arbitrary Cypher
results.

The exit code says what kind of failure it was: 1 in general, 2 for a usage
error, 3 for conflicts left by a merge, 4 for damage that `fsck` found, and 5
when another writer was at work and the command can be run again. The manual's
[CLI reference](manual/src/reference/cli.md#exit-codes) has the details.

```sh
acetone status --json
acetone get-node Host '"web1"' --json
acetone schema --json | jq '.labels[].name'
```

> **Stability:** the JSON *shape* emitted by `--json` is **not** a stability
> commitment pre-1.0: it may change at any minor release. What **is**
> promised (ADR-0073): every breaking change to the shape is CHANGELOG'd in
> the release that makes it — a commitment, not a courtesy. (The CLI is its
> own product surface and is not covered by the frozen `acetone-core` library
> API — see `STABILITY.md`.) Pin your acetone version if you script against
> exact field names or nesting; the planned stable machine interface is the
> Phase 11 daemon (`acetone serve`).

## Commit, branch, merge, time-travel

```sh
acetone commit -m "seed infrastructure"
acetone log
acetone branch feature           # create a branch at HEAD
acetone checkout feature
# … make changes, commit …
acetone checkout main
acetone merge feature -m "merge feature"   # three-way merge (spec §6)
acetone diff main feature         # structural diff between two versions
```

A clean three-way merge commits directly. A conflict puts the workspace into a
merging state with a queryable `conflicts` map; resolve with ordinary writes or
`acetone resolve --all-ours|--all-theirs`, then `acetone commit`.

## Import and export

```sh
acetone import --format csv hosts.csv --label Host          # a row per node
acetone import --format csv links.csv --edge DEPENDS_ON --from src --to dst
acetone export --format csv --label Host --out hosts.csv    # round-trips to identical roots
acetone export --format json --out export/  # no --label/--edge: a directory, one file per label/type
```

Import records provenance trailers (`Acetone-Source`, `-Extractor`,
`-Source-Hash`) and detects a no-op when the source is unchanged — scheduled
re-imports become clean diffs.

## Maintain

```sh
acetone reindex     # rebuild the indexes and the reverse edge map from the nodes
                    # and edges (a no-op when consistent)
acetone fsck        # verify chunk reachability, manifest integrity, edge symmetry,
                    # index consistency and history-independence spot-checks
acetone gc          # consolidate the object store into a packfile, reclaim space
```

## Concurrent use

Several `acetone` processes (and `acetone serve` connections) may work on
one worktree at once. They share its single workspace: a change one
process writes, or a commit, checkout, `discard` or `merge --abort` it makes, is what
every other process sees next.

- **Writers take turns.** Writes, `commit`, `checkout`, `discard`, `merge`, `resolve`,
  `import`, `schema apply`, `reindex` and `gc` take the single-writer lock;
  a second writer fails fast with a "locked" error to retry.
- **Readers never wait.** `query`, `query --at`, `schema`, `export`, `log`,
  `diff` and `status` take no lock, and run while a writer, a merge or `gc`
  holds it.
- **A query sees one version.** Its graph data, schema and indexes come from
  the one workspace (or `--at`) version it read when it started, so it sees
  a concurrent write wholly or not at all. A clause-group `AT <ref>` and the
  `CALL acetone.*` procedures resolve refs when they run instead.
- **`status` and `report` are not snapshots.** Each is assembled from several
  reads; taken while another process changes the repository, it can mix
  before and after (or, for `status` as a merge ends, fail). Re-run it. Give
  `report` commit hashes for a stable answer.

A merge, `merge --abort` and a merge's completing commit each move two refs
in turn; for an instant between them, `status` and queries can disagree
about whether the merge has begun or ended. The protocol reference's
[Concurrency and isolation](protocol.md#concurrency-and-isolation) section
lists each intermediate state.

## Migrate across a format change

New commits have `format_version = 2`
([ADR-0132](adr/0132-storage-format-2.md)). Older ones have 1 and stay readable
as they are, so an upgrade needs no migration. acetone 0.7.0 and earlier cannot
read version 2: upgrade everyone who shares a graph first. If you want the whole
history in one version, `acetone migrate` rewrites it (new hashes, preserving
messages, authorship and timestamps). It can also re-chunk a repository under new
chunk parameters:

```sh
acetone migrate --min-bytes 1024 --mask-bits 12 --max-bytes 65536
```

Migration requires a clean, non-merging workspace and resets it to the rewritten
head. See [ADR-0025](adr/0025-history-rewrite-migrate-engine.md).

## Use it as a library

Depend on the [`acetone-core`](../crates/acetone-core) crate — the product
surface — and drive a [`Repository`](../crates/acetone-graph/src/repo.rs)
directly:

```rust
use acetone_core::{InitOptions, Repository};

let repo = Repository::init("graph.git".as_ref(), InitOptions::default())?;
# Ok::<(), acetone_core::GraphError>(())
```
