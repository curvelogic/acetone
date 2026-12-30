# ADR-0125: Chunks read are remembered

*Status: accepted (Phase 14, `acetone-yljb.11`) · Date: 2026-12-30*

> *Amended 2026-12-30 (`acetone-yljb.17`), adding to point 3:* 16 MiB is less
> than the 64 MiB an object may have, and for a delta gix counts the largest
> object on its chain twice and every delta on it. So a value over 16 MiB, or
> over about 8 MiB once packed as a delta, was saved and could not be read back.
> A read that fails is now tried again with room for 8 times the cap (512 MiB),
> but only once the object's header says it is within the cap. `gc` stores an
> object whole, as ADR-0011 has it do every 32 links, where its chain would need
> more than that. A pack from an earlier `gc` or another tool may hold a chain
> that does; its end is still refused, though git can read it. One crafted object
> can cost up to 512 MiB while it is read.

## Context

A map is read from its root down, so every lookup by key reads the same upper
chunks again, and each read was two lookups in git's object store and a
decompression. On a graph of 200,000 nodes and 300,000 relationships, following
every relationship took 54 s, where reading every node took 1.2 s. An import of
relationships looks up both ends of each and suffered the same way.

## Decision

1. **A store handle keeps the last 32 MiB of chunks it read**, by the memory
   `fsck` already used (`GitStore::remembering_reads`). A chunk's address is the
   hash of its contents, so what is kept cannot go stale. A handle that verifies
   what it reads (`fsck`, `migrate`) keeps none unless asked to, because it is
   there to notice damage. Whether an object is *stored* is always asked of the
   store, so a write still finds and marks what is there (ADR-0095).
2. **A lookup by key steps through a chunk without copying its entries out.** It
   makes the same checks as a full read, and a property test holds the two to
   the same answers and the same errors.
3. **A chunk is read with one lookup.** Its kind and size are checked afterwards.
   That is safe because gix allocates at most 16 MiB for an object of a
   repository opened with reduced trust, as every one is.
4. **A miss is repeated only if the pack directory may have changed.** The
   repeats are for a `gc` that packs an object while it is being looked up
   (`acetone-d5is.2`). Once one miss has been repeated in vain, later ones are
   believed until the directory's time changes. A time less than 3 seconds old
   does not count, as another change could bear it too, nor does any if the
   repository borrows objects from another.
5. **A merge takes a side as it stands** when the other did not change or is the
   same. No tree is read for that map.

**Not done: writing a level's chunks as one pack.** Measured on 4 KiB chunks, a
pack costs 76 to 83 µs a chunk however large the batch, and loose files 61 to
79 µs. Most of either is compression and hashing, and the packs would be more
for `gc` to track. Chunks stay loose until `gc`.

## Consequences

- Measured with release builds on the graph above, before and after: following
  every relationship 54 s and 8.2 s; importing 60,000 relationships into its
  nodes 13.0 s and 1.8 s; a merge where one side changed 60,000 nodes and the
  other added one 15.9 s and 1.2 s; `fsck` with 8,000 chunks missing 1.1 s and
  0.02 s. Reading every node (1.2 s) did not change.
- Each open handle may hold 32 MiB more, counting each chunk's own bytes and 256
  more for keeping it. The query memory limit (ADR-0087) does not count it, as it
  is bounded by itself. `serve` opens a handle for each connection and takes 256
  at once, so 8 GiB in the worst case. The daemon gets no lower limit: a
  connection holds only what it has read, gives it back on closing, and only the
  repository's owner can connect.
- A chunk damaged on disk after a handle has read it is noticed by the next
  handle, or by `fsck`, not by that one.
- A merge no longer reads the side it takes, so it no longer notices damage in
  it at that point. Checking the merged graph still reads the maps.
- ADR-0123 loads the graph once a write has read one node in 25 by itself. That
  ratio was measured without this memory, so it now errs towards loading early.
- Format impact: none.
