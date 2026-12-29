# ADR-0095: `gc` deletes acetone's unreachable objects after a grace period

*Status: accepted (Phase 14, `acetone-i0at.6`) · Date: 2026-12-29 · Amends ADR-0051, ADR-0053 and ADR-0093*

## Context

Every save of a workspace leaves the tree of the save before it unreachable.
`gc` never deleted these, so a store grew with the number of writes until
someone ran git's own `gc`. In a repository shared with code, git logs every
move of the workspace ref, and the log kept the old trees even then, for as
long as git keeps log entries. A run that was killed could also leave temporary
files, and a pack that nothing tracked and git would not touch.

Deleting is only safe if nobody is about to use the object. Git, and acetone
through it, does not write an object the store already holds. So a writer can
depend on an old, unreachable object and say nothing. A reader can hold a
version that is replaced while it reads.

## Decision

After packing, `gc` deletes a loose object when all of these hold.

1. **It is acetone's.** In a standalone repository every object is. Beside code
   it must come from a pack acetone wrote, or hang from a root tree of exactly
   the shape acetone writes: `.acetone/` and at most the summary, with a
   manifest, and every anchor filed under its own hash. A commit or tag
   qualifies through the tree it names. Anything else is left to git,
   including chunks of a write that died before it wrote a tree.
2. **Nothing names it.** Refs count, and so does any hash in a reflog, an
   index, `ORIG_HEAD` and its like, or the state of a rebase or bisect, in
   every worktree. So do the start of a workspace and the journal of an
   interrupted `migrate`. The reflogs of acetone's private refs do not count.
   They lose the lines that name a deleted object, because `git fsck` calls
   such a line an error.
3. **Nothing that stays refers to it**, the user's own unreachable objects
   included, loose or in a pack: git's own `gc` moves unreachable objects into
   a cruft pack. Nor does git's commit-graph list it, since `git fsck` fails on
   a commit-graph that lists a missing commit.
4. **The grace period is over**, by two clocks: since a run first saw the object
   unreachable, and since its file was last written or touched. The first
   protects a reader, the second a writer. The first is kept in
   `acetone-unreachable` in the common git directory. That file also records
   that an object is acetone's, so an interrupted deletion can be finished.

The grace period is 14 days, git's own default. `gc --grace-days` changes it
and `gc --keep-unreachable` turns deletion off.

**Writers touch what they find stored.** A write that finds its object loose
sets the file's time to now. `gc` renames a file aside, looks at its time again,
and puts it back if a writer got there first. A writer that comes later finds
the file gone and writes it. A writer that finds its object in a pack makes
sure that the pack directory has not changed since it loaded the pack's index.

**`gc` deletes nothing** if an object that a ref needs is missing, since what
that object referred to looks unreachable, if the index of a pack cannot be
read, or if the repository sets `extensions.preciousObjects`. It says which.

**Leftovers.** `gc` tracks a pack before installing it, so one that is killed
leaves nothing untracked. Packs that carry acetone's `.keep` and are not tracked
are retired. It deletes its own temporary pack files, and temporary object files
older than the grace period (a day at least). Its side files are replaced
through a temporary file.

## Consequences

- A store no longer grows with the number of writes, provided `gc` runs. One run
  notes what is unreachable and a run after the grace period deletes it, so
  nothing goes on the first run.
- A commit that no ref reaches can be read by its hash for at least 14 days
  after the next `gc`, not for ever. The manual says to put a branch on it.
- The first-seen time does not start again for an object that became reachable
  and unreachable once more between two runs. A reader of that second spell has
  less than the grace period.
- A branch made on an unreachable commit while a `gc` is deleting that commit
  can end up naming nothing: making a ref writes no object, so nothing is
  touched. `gc` reads the refs again just before it deletes, so this takes a
  commit past its grace period and a moment's bad luck. git has the same gap.
- What a cruft pack or a commit-graph keeps goes only after git has dropped the
  pack or rewritten the graph, which its own `gc` does.
- `--grace-days 0` gives up both protections. It is for a repository that
  nothing else is using.
- In a shallow clone every branch lacks a parent, so nothing is deleted.
- A repository that borrows objects from this one through `alternates` can lose
  them, as it can with git's `gc`.
- An older acetone does not touch what it finds stored. Beside a newer `gc` it
  has the protection git gives it: the first-seen time and the grace period.
- A write of an object already stored costs one more system call or two.
- A pack that another graph shares can still stay longer than it need
  (ADR-0093, last point).
- No format impact.
