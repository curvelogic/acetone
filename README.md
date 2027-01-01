# acetone

An embedded, single-node, **version-controlled labelled property graph
database**: Dolt-style [prolly trees][prolly] stored in a git-compatible object
store, queried with [openCypher][opencypher], operated as a workbench (a CLI and
a Rust library, with no server to run). Written entirely in Rust.

Branch, diff, merge and time-travel a property graph the way you branch, diff,
merge and time-travel code — history is a git commit graph, push/pull/clone are
git push/pull/clone, and a remote need not know acetone exists.

> Status: in use, and not yet 1.0. The
> [releases page](https://github.com/curvelogic/acetone/releases) has the
> current version, and the [changelog](CHANGELOG.md) what is new in each. From
> 0.8.0, new commits have storage format 2
> ([ADR-0132](docs/adr/0132-storage-format-2.md)), which 0.7.0 and earlier
> cannot read. Commits in format 1 stay readable, and no history is rewritten.

**[Read the manual](https://curvelogic.github.io/acetone/)**: how to install
acetone, work with a graph, and recover when something goes wrong.

## Use it

As a command-line workbench (`brew install curvelogic/tap/acetone`, or
[another way](docs/manual/src/getting-started/installing.md)):

```sh
mkdir hosts && cd hosts
acetone init
acetone declare-label Host --key name --type name:string --type os:string
acetone query 'CREATE (:Host {name: "web1", os: "linux"})'
acetone commit -m "seed"
acetone query 'MATCH (h:Host) WHERE h.os = "linux" RETURN h.name'
acetone log
```

As a library: depend on the [`acetone-core`](crates/acetone-core) crate, the
product surface, from git, as it is not on crates.io
([the library API](docs/manual/src/reference/library-api.md)):

```rust
use acetone_core::{InitOptions, Repository};

let repo = Repository::init("graph.git".as_ref(), InitOptions::default())?;
```

## Documentation

- [The manual](https://curvelogic.github.io/acetone/) — everything a user needs:
  a first graph, a Cypher cookbook, importing, history and merging, recovery, and
  the command and library references. Its source is in
  [`docs/manual/src`](docs/manual/src/SUMMARY.md).
- [`docs/protocol.md`](docs/protocol.md) — the protocol of `acetone serve`, for
  programs in other languages.
- [`docs/conformance.md`](docs/conformance.md) — the openCypher conformance
  statement (pass rate and known gaps).
- [`STABILITY.md`](STABILITY.md) — what the library promises not to break.
- [`docs/RELEASING.md`](docs/RELEASING.md) — release and crate-publish process.

## Design record

The `docs/` directory is authoritative — read the spec before relying on
behaviour:

- [`docs/acetone-01-design-space.md`](docs/acetone-01-design-space.md) — vision,
  prior art, and the shaping decisions.
- [`docs/acetone-02-spec.md`](docs/acetone-02-spec.md) — the specification
  (data model, storage, encodings, query language, diff/merge, CLI).
- [`docs/acetone-03-roadmap.md`](docs/acetone-03-roadmap.md) — the phased
  implementation plan.
- [`docs/adr/`](docs/adr) — architecture decision records.

## Architecture

A Cargo workspace of crates with strictly downward dependencies. The library
chain is `acetone-core` (façade) → `acetone-cypher` → `acetone-graph` →
`acetone-model` → `acetone-prolly` → `acetone-store`. `acetone-cli` is a thin
client of `acetone-core`.

## Building and releasing

```sh
cargo build --workspace
cargo test --workspace
```

Release artefacts and the crate-publish order are documented in
[`docs/RELEASING.md`](docs/RELEASING.md).

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.

[prolly]: https://docs.dolthub.com/architecture/storage-engine/prolly-tree
[opencypher]: https://opencypher.org/
