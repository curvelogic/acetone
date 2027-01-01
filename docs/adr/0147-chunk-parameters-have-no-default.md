# ADR-0147: `ChunkParams` has no default

*Status: accepted (Phase 14, `acetone-smvq.18`) · Date: 2027-01-01 · Amends: ADR-0045*

## Context

`ChunkParams` implemented `Default` with the profile of the Phase 0 spike: a
minimum of 1 KiB, a mask of 12 bits and a maximum of 16 KiB. A new graph gets
`default_chunk_params()`, whose maximum is 64 KiB. A comment on the type warned
against its own default.

ADR-0045 kept the default, because the prolly goldens and the benchmarks were
built with it. The benchmarks have since moved to the shipped profile, so only
tests use it. And ADR-0145 put `ChunkParams` at the root of `acetone-core`,
where a caller who writes `ChunkParams::default()` gets a graph, or a
`Rechunk`, unlike the ones acetone makes.

## Decision

1. **`ChunkParams` does not implement `Default`.** A caller takes
   `InitOptions::default().chunk_params`, or the parameters in a graph's
   manifest, or names its own with `ChunkParams::new`.
2. **The tests name the old profile** `spike_params`. ADR-0045's two sets of
   goldens both stay, with every pinned byte and hash as it was.

## Alternatives

- *Make the default the shipped profile.* `acetone-prolly` would then decide
  what `acetone-graph` decides now, and code written against the old default
  would compile and quietly chunk differently. Removing it makes that code say
  what it wants.
- *Deprecate it first.* The next release is a minor one, which may break the
  surface, and the replacement is one expression.

## Consequences

- A library caller that used the default has to change one line.
- No stored format changes. A graph records its parameters in its manifest, and
  they are read from there, so a graph made with the old default opens, and is
  written to, as before.
