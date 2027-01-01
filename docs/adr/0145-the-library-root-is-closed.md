# ADR-0145: The library root names every type it uses

*Status: accepted (Phase 14, `acetone-smvq.8`) · Date: 2027-01-01 · Amends: ADR-0046*

## Context

ADR-0046 froze the items at the `acetone-core` crate root and left the rest,
reached through the `graph`, `model`, `cypher` and `store` modules, free to
change. But the frozen items use types that were only in those modules:
`Transaction::put_schema` takes a `SchemaEntry`, `commit` a `Signature`,
`Repository::merge` returns a `MergeOutcome`, `diff` a `GraphDiff`. A program
has to declare a schema before it can write, so none that starts a new graph
could be written from the frozen surface, and the shipped example imported from
`acetone_core::model::schema`.

Those types were already part of the promise in effect: a method cannot keep its
signature while the type in it changes.

## Decision

1. **The root is closed.** Every acetone type that a root item uses, in a method
   signature, a public field or a variant, is at the root, and so on through the
   types that adds. This includes what error variants carry, so that an error can
   be matched and its detail passed on.
2. **Two types stay out**, because each opens the whole storage layer: `GitStore`
   (from `Repository::store`, and given to a `FormatTransform`) and the
   prolly-tree `Root` (from `MapRoot::to_root`). Code that needs them is storage
   code and accepts the churn of deep access.
3. **`fsck` is at the root**, with its report, as `fsck` and `fsck_path`. No
   method returns it, but `Transaction::save_unchecked` leaves faults for it to
   find, and a program that embeds acetone needs to be able to check its data.
4. **A test keeps the root closed**: `crates/acetone-core/tests/surface.rs` works
   out the closure from the committed public-API snapshots. A new method that
   uses a type not at the root fails it.
5. Names are those of the home crates, apart from `QueryValue`, which ADR-0046
   named, and the two `fsck` functions.

The semver policy is unchanged: a patch release only adds, and a minor release
may break.

## Alternatives

- *Re-export only the schema, signature, merge, conflict and diff types.* It is
  enough to write the example, but matching on a `GraphError` or setting
  `InitOptions::chunk_params` would still need an unstable path, and nothing
  would say which types were left out.
- *A `prelude` or `schema` module.* A second place to look, for a list that an
  import names one by one anyway.
- *Mark the newly named enums `#[non_exhaustive]`.* That would let a patch
  release add a variant, at the cost of the compiler no longer listing every
  place in acetone's own crates that must handle it. New variants come in minor
  releases.

## Consequences

- A change to one of these types is now a change to the frozen surface, named in
  the changelog. The signature snapshots already showed it.
- `acetone-core` depends on `acetone-prolly` directly, for `ChunkParams` and
  `ProllyError`. It was in the tree already.
- The lab, the in-tree consumer, depends on `acetone-core` alone.
- No stored format and no behaviour changes.
