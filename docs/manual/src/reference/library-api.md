# The library API

acetone is usable as an embedded Rust library, and the library is a first-class
product surface. The single dependency a consumer adds is **`acetone-core`**: a
façade crate that re-exports everything the constituent crates provide, with a
curated, *stable* API at its root. The `acetone` CLI is a thin client
over exactly the same crates, so anything the CLI does, your program can do.

## The stability contract

From 0.2, the curated headline surface — the types and functions re-exported
flat at the `acetone-core` crate root — is **frozen** (ADR-0046) and follows
semantic versioning: additive-only within a patch series (0.2.x, 0.3.x, …),
with a breaking change requiring a minor bump. The freeze is enforced
mechanically, not just promised: committed `cargo-public-api` snapshots are
checked by CI, so the surface cannot drift silently — the API analogue of the
on-disk format's golden pins.

The authoritative statement of what is and is not guaranteed is
[`STABILITY.md`](https://github.com/curvelogic/acetone/blob/main/STABILITY.md)
in the repository root. The frozen surface is:

- **Repository & history** — `Repository`, `Transaction`, `Snapshot`,
  `InitOptions`, `ChunkParams`, `LogEntry`, `Manifest`, `MapRoot`, `LabelMap`,
  `GraphRefNamespace`, `AttachOutcome`, `RenamePolicy`, `DEFAULT_BRANCH`,
  `DEFAULT_WORKSPACE`.
- **Schema** — `SchemaEntry`, `LabelDef`, `RelTypeDef`, `IndexDef`,
  `PropertyType`.
- **Values, keys & records** — `Value` (the stored domain), `Date`, `Time`,
  `DateTime`, `Duration`, `NodeKey`, `EdgeKey`, `IndexEntry`, `NodeRecord`,
  `EdgeRecord`.
- **Diff & merge** — `GraphDiff`, `NodeChange`, `EdgeChange`, `ChangeKind`;
  `MergeOutcome`, `MergeConflict`, `CellConflict`, `ConflictMap`,
  `WorkspaceConflict`, `ConflictBase`, `ResolveSide`, and `NamedProperties`
  (what `Transaction::resolve_node` and `resolve_edge` take).
- **Query** — `Session`, `Outcome`, `QueryLimits`, `QueryResult`,
  `WriteSummary`, `ResourceLimit`, and `QueryValue` (the value type of query
  result rows and `run_with` parameters, distinct from the stored-domain
  `Value`) with `NodeValue`, `RelValue`, `PathValue`, `EntityId` and `Ternary`.
- **Integrity check** — `fsck` (an open repository), `fsck_path` (a path, for a
  repository that may not open), `FsckReport`, `Finding`, `FindingKind`,
  `Severity`, `Origin`, `MapId`.
- **Migrate** — `FormatTransform`, `Rechunk`, `MigrateReport`,
  `MigrateJournal`, `RefSwing`, `rewrite_history`.
- **Store** — `Hash`, `ObjectFormat`, `Signature`, `Bytes`,
  `ConsolidateOptions` and `ConsolidateStats` (what `gc_with` and `gc` take and
  return).
- **Errors** — `GraphError` and `QueryError`, and what their variants carry:
  `StoreError`, `ProllyError`, `SchemaError`, `GraphKeyError`,
  `KeyEncodeError`, `KeyDecodeError`, `ValueEncodeError`, `ValueDecodeError`,
  `RecordEncodeError`, `RecordDecodeError`, `ManifestDecodeError`,
  `CoercionError`, `ImportError`, `ProjectionError`, `ConstraintViolation`,
  `ConstraintViolations`, `GraphViolation`, `Endpoint`, `DirectoryContents`,
  `TooLarge`, `LargeEntry`, `UntypedColumn`; `ParseError`, `BindError`,
  `ExecError`, `SaveError`, `PersistError`, `Span`, `Suggestion`.

The list is closed: whatever a method, field or variant of these uses is at the
root as well, apart from the raw storage types described under *Deep access*.

### Not on crates.io (yet)

acetone is deliberately **not published to crates.io** until the project is
judged mature enough, or an external need forces it (ADR-0047). Depend on it
as a git or path dependency:

```toml
[dependencies]
acetone-core = { git = "https://github.com/curvelogic/acetone" }
```

Because there is no crates.io release there is also no docs.rs; build the API
documentation locally with `cargo doc -p acetone-core --open`. A docs.rs link
will replace this chapter's listing once the publication decision changes.

## A minimal end-to-end example

The following program initialises a repository, declares a label's natural
key, writes through Cypher, commits, and reads the data back. It compiles and
runs exactly as shown (the commit hash embeds a
timestamp, so yours will differ; the query row reproduces exactly). It is
compiled, run and output-checked in CI as the cargo example
[`manual_library_api`](https://github.com/curvelogic/acetone/blob/main/crates/acetone-core/examples/manual_library_api.rs)
— the listing below *is* that file, included verbatim, so the manual cannot
drift from code that works (`cargo run -p acetone-core --example
manual_library_api` runs it from a checkout):

```rust
{{#include ../../../../crates/acetone-core/examples/manual_library_api.rs}}
```

Output:

```text
committed 5d8380e1be71f57b724d6dda0a59e64f4aa5408e
[String("web1"), Int(8)]
```

The pieces, in the order they appear:

- **`Repository::init` / `Repository::open`** create or open a repository;
  `InitOptions` selects the object format (SHA-1 by default) and the
  co-tenant layout. The `Repository` value is the root of everything else:
  branching (`create_branch`, `delete_branch`, `checkout_branch`), history
  (`log`, `log_all`, `diff`, `snapshot`), merging (`merge`, `resolve_all`,
  `abort_merge`) and maintenance (`reindex`, `gc`).
- **`Repository::begin_write`** starts the single-writer **`Transaction`**.
  Direct mutations (`put_node`, `put_edge`, `put_schema`, `delete_node`, …)
  accumulate in the transaction; `save()` atomically advances the workspace,
  or refuses with `GraphError::Constraints` what breaches the schema
  (`save_unchecked()` leaves required properties, unique values and missing
  discriminators to a later `fsck`), while `commit(message, trailers, author)` turns the workspace's state into
  a git commit and returns its `Hash`.
- **`Session`** is the governed query entry point (ADR-0039). `run` executes
  a read or write query against the workspace with default limits; `run_with`
  takes explicit parameters and a `QueryLimits` governor budget
  (`query_at_with` is the historical-read counterpart); `query_at`
  runs a read-only query against any historical version — time travel by
  refspec. A write query advances the workspace exactly as `save()` does; it
  still takes a separate `commit` to make history.
- **`Outcome`** distinguishes `Read` from `Write`; either way
  `outcome.result()` yields the **`QueryResult`** — `columns`, `rows`, write
  `stats` and non-error `advisories`. Row elements are **`QueryValue`**, the
  runtime value carrier of the query interface — distinct from the
  stored-domain `Value` used in records and keys.

## Deep access — the unstable escape hatch

`acetone-core` also re-exports the constituent crates whole, as modules:
`acetone_core::cypher`, `::graph`, `::model` and `::store`. Everything those
crates make public is reachable — but anything reachable *only* through these
modules is **not** covered by the stability guarantee and may change in any
release, including a patch release.

An ordinary program needs none of it: the example above imports from the crate
root alone. What is left here is the inside of acetone, such as the query
engine's parser and binder, and raw storage: `Repository::store` returns a
`store::GitStore`, and a `FormatTransform` of your own is given one. Reach into
the modules when you need to, but treat every such import as a marker of code
that may need attention on upgrade — and depend on the flat crate-root
re-exports everywhere you can.
