# ADR-0107: Several common ancestors are merged before they are compared with

*Status: accepted (Phase 14, `acetone-dxhx.16`) · Date: 2026-12-30 · Amends: ADR-0106*

## Context

Two branches that have merged each other have two lowest common ancestors. Say
A set a property to 20 and B set it to 30, and each branch merged the other and
kept its own value. Over A, only the second branch has changed the value; over
B, only the first. Whichever ancestor is the base, their next merge is clean
and drops one of the two values without a word. ADR-0106 made the choice
repeatable, but could not make it right.

## Decision

1. **The ancestors are merged first, over their own ancestors, and the result is
   the base**, as in git's recursive merge. More than two are merged one after
   another, in ADR-0106's order.
2. **Where the ancestors conflict, the base is in dispute.** On a key or property
   in dispute, two sides that differ are a conflict, and its `base` is null. Two
   sides that agree have settled it. If the record itself was in dispute (one
   ancestor deleted it), the sides conflict on every property they differ on, or
   on the whole record if one lacks it or their labels differ.
3. **A graph violation in the merged ancestors is a dispute too**, over the nodes,
   relationships and properties it names. If one ancestor added a relationship
   and the other deleted its end, each branch had to repair that, and may have
   done so its own way.
4. **One merge looks at 64 pairs of ancestors at most.** History is untrusted, and
   a crafted one can stack crossings without end. Past the limit, and for
   ancestors with no ancestor in common, everything they differ on is in dispute.
5. **What a merge breaks is still judged against one real ancestor**, the first in
   ADR-0106's order. Merged ancestors may themselves break the rules, and would
   hide the same fault in the result. `Repository::merge_base` still returns it.

## Consequences

- No value that the branches settled differently is dropped in silence. A
  property test checks this against a model of the rule.
- A conflict may be reported on a value that both branches settled alike and one
  then changed. Git does the same. In return, a change made after a crossing to
  a value the ancestors did *not* disagree on merges cleanly; over a single
  ancestor it could be a conflict.
- Branches that merged each other at the same time more than 64 times running,
  with no one-way merge between, may be asked about values they never disputed.
- `acetone.conflicts` works its `base` column out again from the same rule,
  through the new `Repository::conflict_base`, in memory: a read writes nothing
  to the repository. A merge does store the merged ancestors' chunks, because
  its result shares them; `gc` removes what is left over in time (ADR-0095).
- Histories with one lowest common ancestor merge exactly as before. No stored
  format changes.
- Rejected: comparing over each ancestor and calling any difference a conflict.
  It needs no recursion, but every change made after a crossing, to anything
  the crossing brought in, would be a conflict.
