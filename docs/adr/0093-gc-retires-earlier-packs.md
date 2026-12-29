# ADR-0093: `gc` retires its earlier packs, and writes out what nothing reaches

*Status: accepted (Phase 14, `acetone-i0at.5`); what `gc` does with unreachable objects is amended by ADR-0095 · Date: 2026-12-29 · Amends ADR-0011 (decision 4) and ADR-0053*

## Context

ADR-0011 deletes an earlier consolidation pack only when the new pack holds
every object in it. In practice it never does. A `gc` while the workspace has
uncommitted changes packs the workspace's tree, and the next commit makes that
tree unreachable. So each run added a pack and kept every one before it. The
`.keep` marker of ADR-0053 then stopped git from reclaiming them too. The help,
the manual and the spec all say `gc` reclaims space.

Deleting such a pack outright would lose the unreachable objects in it, and
that is not safe. Git, and acetone through it, does not write an object the
store already holds. A writer in another worktree can therefore depend on an
object that is only in the old pack, before any ref names it. Reflogs also name
old commits that no ref reaches.

## Decision

After installing the new pack, `gc` looks at each earlier pack it wrote:

1. If an object that the new pack lacks is reachable from a ref outside the
   graph, the pack stays. Two graphs in one repository share the list of packs,
   and this is how one leaves the other's alone.
2. Otherwise each object that the new pack lacks is read, checked against its
   hash, written out as a loose object and fsynced. Then the pack is deleted,
   index first.
3. If one of those objects cannot be read back intact, the pack stays and
   nothing is written out. So does a pack whose index does not match its own
   checksum, since the index cannot then say what the pack holds. So does a
   pack whose index is missing, when the walk of the graph found objects
   missing: the pack may be the only copy. If nothing is missing, a pack
   without an index is deleted as the remains of an interrupted run.

A pack that stays is still tracked and is tried again next time. `gc` says how
many objects it unpacked and how many packs it kept. Packs acetone did not
write are git's business, as before.

## Consequences

- One `gc` leaves one pack for each graph, however many ran before it, unless
  graphs share objects (last point).
- `gc` still never deletes the last copy of an object, with one exception: a
  pack that lost its index some other way than an interrupted run may hold
  unreachable objects, and they go with it. Unreachable objects accumulate
  loose, as those that were never packed already did. Deleting them
  after a grace period is `acetone-i0at.6`; until then git's own `gc` does it.
- Unpacking stores whole what the pack may have held as a delta. After a
  history rewrite this can be most of the old history, so the store can grow
  until those objects are deleted. This is how `git repack -A` behaves too. A
  second pack for unreachable objects would avoid it, at the price of tracking
  their ages.
- An object that leaves this graph while a ref outside it still reaches it
  keeps the earlier pack that holds it, until that ref goes or this graph
  reaches the object again. If a graph keeps dropping objects that another one
  uses, a pack can stay for each. Releasing a pack because another pack holds
  the object too would mean trusting that other copy, and is left out.
