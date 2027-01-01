# Recovery runbook

This is the chapter you reach for when something is broken. It is organised
by **symptom**: find the section whose symptom matches what you are seeing,
and each walks the same path — symptom, diagnosis, recovery, prevention.

The commands and their output are real. For each section a scratch copy of the
[asset registry](../getting-started/asset-registry.md) is broken the way the
section describes, and the commands shown are run on it. That is repeated for
every change to acetone, and fails if the output differs. The few that are not
repeated are those that need a graph written by an older version or another
program, or that depend on the machine. The repository is shown as
`/srv/registry`, commit hashes differ between sections, and `…` stands for lines
left out.

A quick index:

| Symptom | Section |
|---|---|
| Writes fail with a lock error; reads work | [Stale writer lock](#a-stale-writer-lock) |
| A query fails with an object-store error | [Corrupt object](#a-corrupt-object) |
| `fsck` names a file under `objects/pack` | [Damaged pack file](#a-damaged-pack-file) |
| `fsck` says a chunk is absent from the store | [Missing object](#a-missing-object) |
| `fsck` says a map is not the canonical tree | [Map not in canonical form](#a-map-not-in-canonical-form) |
| `fsck` says an index, `edges_rev`, `secondary_labels` or the list of mistyped labels disagrees | [Wrong index or reverse edge map](#a-wrong-index-or-reverse-edge-map) |
| `fsck` reports a ref/commit error or advisory | [Damaged refs](#damaged-refs) |
| `status` suddenly says `(no commits yet)` | [HEAD names a missing branch](#head-names-a-branch-that-does-not-exist) |
| `status` says the workspace is at another commit | [Interrupted checkout or merge](#an-interrupted-checkout-or-merge) |
| You wrote something you regret, and have not committed it | [`acetone discard`](#discarding-uncommitted-workspace-changes) |
| You committed something you regret | [Undoing changes](#undoing-changes-the-happy-side-of-the-runbook) |
| Preparing for all of the above | [Backup and restore](#backup-and-restore) |

## First aid

Three rules before touching a repository you suspect is damaged:

1. **Stop the writers**, in every worktree; most of the
   states below are made worse only by more writes. Reads are almost never
   dangerous — diagnose freely.
2. **Copy the repository first.** An acetone repository is one directory.
   Before any surgery, `cp -R` it somewhere safe. Every recovery below is
   then reversible.
3. **Run `acetone fsck` before and after.** It is read-only, it works even
   when the workspace manifest itself is damaged, and "`fsck: clean`" after
   a repair says that what is there is whole again. See
   [what a clean `fsck` proves](#what-a-clean-fsck-proves), and what it does not.

## Reading fsck output

`acetone fsck` walks every branch and tag, every commit reachable from them, and
the workspace of every worktree, verifying that every manifest decodes, every chunk is present and
valid, and the repository's consistency properties hold. Findings come in two
severities:

- **`[error]`** — the version is damaged: some data cannot be read back
  faithfully. `fsck` exits 4.
- **`[advisory]`** — a consistency property is violated but the data is
  structurally intact (for example, a node breaching a declared constraint
  or [contradicting its label's key](../working/schema-and-indexes.md#a-node-that-contradicts-its-key),
  or a symbolic branch that resolves to nothing). `fsck` prints the advisory and exits **zero**.

A check that needs a damaged map does not run, and an advisory names it. Once
the damage is repaired, run `fsck` again: there may be more to find. A check
that fails to run for any other reason is an error.

In a repository with [several
worktrees](../working/history-branch-merge.md#several-worktrees), `fsck` checks
them all, whichever one it runs in. A finding whose ref starts with
`main-worktree/` or `worktrees/<id>/` is about another worktree, and so is one in
`refs/acetone/worktree-anchors/<id>` or `refs/acetone/worktree-graph-anchors/<id>`,
which hold what the worktree `<id>` last saved. `git worktree list` says where
they are. Run a remedy for a workspace in the worktree it belongs to. A worktree
that `fsck` cannot read is an error too: repair its `HEAD` or its workspace ref,
or if you do not need a linked one, delete its directory and run `git worktree
prune`.

A ref of acetone's own that cannot be read, under `refs/acetone/` or
`refs/worktree/acetone/`, is an error as well. It is a small file of that name in
the git directory (for a linked worktree, in the one that `git rev-parse
--git-dir` names there). Put it back from a backup. A `merge-head`, the record of
an unfinished merge, you can do without: delete the file, run `acetone merge
--abort`, and merge again. If it says that no merge is in progress, you had
resolved every conflict: run `acetone discard` instead, then merge again. Do not
commit before that, or the merge is recorded as an ordinary change.

`fsck` lists the first 20 findings of a kind in a map and counts the rest in one
line, which names the first version it leaves out. The totals at the end include
those it counted.

Error findings you may meet, and where this chapter handles them: a manifest
that is missing or does not decode, a ref whose target is not a readable
acetone commit ([damaged refs](#damaged-refs)), a
[damaged pack file](#a-damaged-pack-file), a chunk that is absent
([missing object](#a-missing-object)) or unreadable
([corrupt object](#a-corrupt-object)), a map whose stored tree is not the
canonical tree for its contents
([a map not in canonical form](#a-map-not-in-canonical-form)), a record that
[does not decode](#a-record-that-does-not-decode), a
[lost workspace base](#a-lost-workspace-base), and an edge
referencing an absent endpoint.
A derived map (an index, the reverse edge map, the map of secondary labels)
or the list of mistyped labels disagreeing with its source is an error too ([a wrong index or reverse edge map](#a-wrong-index-or-reverse-edge-map)).
So is a chunk that its version does not anchor (*incomplete anchor tree*): it is
still there, but a `git gc` could delete it. Run `acetone reindex` for one in the
workspace, `acetone migrate` for one in a commit.
The advisory kinds are constraint breaches, nodes that contradict their label's
key, relationships
[without the discriminator](../working/parallel-relationships.md#a-relationship-without-its-discriminator)
their type declares,
[relationship types that nothing declares](../working/schema-and-indexes.md#a-relationship-type-that-nothing-declares),
and "nothing to verify" refs.

### What a clean `fsck` proves

**It proves that what your branches, your tags and every worktree's workspace hold
is whole and consistent**, in every commit they reach: nothing they need is missing, every
object is the one its name says, every record can be read, and every index and
derived map agrees with the data. Each workspace can also say which commit its
changes started from, without which they cannot be committed. With advisories the last line counts them instead of saying
`clean`, and the exit status is still zero.

It does not prove:

- **that the commit a workspace started from is still there.** The workspace
  records which it was, but does not keep it. If its branch has since moved, see
  [Several worktrees](../working/history-branch-merge.md#several-worktrees).
- **that the data is right.** A wrong value that was stored properly is a sound
  record. `acetone diff` and `acetone blame` are for that.
- **that nothing is gone.** A branch that was deleted, or wound back to an older
  commit, leaves a smaller graph that is just as sound. After a restore, compare
  `acetone log` with what you expect to be there.
- **who wrote it.** It does not check signatures, and anyone who can write to the
  repository can write a commit that passes.
- **anything about what no branch, tag or workspace reaches**: commits you wound
  back past, or the old history that a migration keeps. In a repository shared
  with code it does not check the code: use `git fsck` for that.
- **that the disk is sound**, or that the next read will go as well.

## A stale writer lock

<!-- verify
seed /srv/pristine
fresh /srv/registry
printf 'pid=15145 unix-time=1798600556 start=31071' > acetone-writer.lock
-->

**Symptom.** Commands that write fail at once, and go on failing; reads work
normally:

```console
$ acetone query 'MATCH (s:Service {name: "billing"}) SET s.version = "7.0.3"'
error: repository is locked by another writer (pid=15145 unix-time=1798600556 start=31071); if that process is dead, remove /srv/registry/./acetone-writer.lock manually
```

**What happened.** A command that writes holds a lock file,
`acetone-writer.lock`, in its worktree's git directory until it finishes
([The writer lock](../working/maintenance-and-migration.md#the-writer-lock)).
If it is stopped first (Ctrl-C, a kill, power loss, a container evicted
mid-write), the file stays. Here an `import` was killed.

**Diagnosis.** The error names the holder. `pid` is its process id, and
`unix-time` is when it took the lock, in seconds since 1970. See when the lock
was taken, and whether that process exists and when it started:

<!-- verify: skip: whether a process has that id depends on the machine -->

```console
$ date -u -d @1798600556
Wed Dec 30 03:15:56 UTC 2026
$ TZ=UTC ps -o pid,lstart,args -p 15145
  PID                  STARTED COMMAND
```

(On macOS, the first is `date -u -r 1798600556`.)

- **No such process**, as here: the lock is stale, if you looked in the right
  place. A process id means something only on the machine, and inside the
  container, that gave it out. If the repository is shared with another
  container or another machine, look there too: a writer that is alive in one
  container is invisible from the next.
- **A process that started after the lock was taken**: the writer died and its
  id was given out again, whatever the new process is. The lock is stale.
- **A process that started before**, and is acetone or a program that uses it:
  it is a live writer. Wait for it and try again. A large `import`, a `gc` or a
  `migrate` can take minutes.
- **A process that started before, and is something else**: the id was given out
  somewhere else, by another container or another machine. Look for the writer
  there.

`status`, `fsck` and queries take no lock, so you can look at the graph
meanwhile.

**Recovery.** When you are sure that the writer is dead, delete the file the
error names:

```console
$ rm /srv/registry/acetone-writer.lock
```

Never do this while the writer may be alive: the next command would write
beside it, and the workspace would keep the changes of only one of them.

The file protects the graph but holds none of it, and every step a writer takes
is a single update that either happened or did not, so nothing is left half
written. What the stopped command had finished is still there. Look at
`status`, then:

- **`import`** stores its rows in batches and commits at the end, so `status`
  may say `workspace: dirty`, with part of the rows. `acetone discard` removes
  them. After `import --branch X`, look at the branch too, even if the workspace
  is clean: the import works with X checked out, so you may still be on it. Once
  the workspace is clean, `acetone checkout` the branch you were on. Then run the
  import again.
- **`rekey` and `rename-rel-type`** also change the workspace before they commit.
  If it is dirty, `acetone discard`, and run the command again.
- **`checkout` and `merge`** may have stopped halfway: see
  [an interrupted checkout or merge](#an-interrupted-checkout-or-merge). A merge
  that met conflicts can stop between storing them and recording the merge. Then
  `status` says only `workspace: dirty`, and `acetone discard` refuses because a
  merge is in progress. `acetone merge --abort` goes back to where the merge
  started, and you can merge again.
- **`migrate`** is finished by running it again, in the same worktree.
- **Anything else**: run the command again if its change is not there.

`import`, `rekey`, `rename-rel-type` and `merge` start only from a clean
workspace, so what `discard` or `merge --abort` throws away is their own work,
unless somebody has written since.

**In a linked worktree** the file is in that worktree's own git directory, and
stops writers there only. The error gives the full path; so does
`git rev-parse --git-path acetone-writer.lock`, run in the worktree.

**If you run `acetone serve`**, its own writes recover by themselves: a daemon
that meets the lock of a dead process removes it. It judges by the process id
it can see, so do not let a daemon and a command in different containers write
to one worktree.

**The other lock.** A process killed during a ref update, which takes
milliseconds, can leave `acetone-refs.lock` as well or instead. Commands then
fail after a five second wait, in every worktree, with an error that ends:

```text
The lockfile at "/srv/registry/acetone-refs.lock" might need manual deletion.: I/O error (AlreadyExists): File exists (os error 17) at path "/srv/registry/acetone-refs.lock"
```

That file is empty, so it cannot say who made it. Check that **no** acetone
process is running against the repository, in any worktree or container, and
delete it.

**Prevention.** Let a write finish: a command stops at once on Ctrl-C or
SIGTERM, and leaves its lock. So does `acetone serve --stdio`: stop it by closing
its standard input. `acetone serve --socket` finishes the requests it is serving
when it gets SIGTERM, for up to 30 seconds by default
(`ACETONE_SERVE_DRAIN_GRACE_SECS`), so its supervisor should wait at least as
long before it kills it.

## A corrupt object

<!-- verify
fresh /srv/registry
git clone --mirror --no-hardlinks /srv/registry /srv/registry-backup.git
for id in $(git ls-tree -r HEAD | awk '$2 == "blob" {print $3}'); do
    if git cat-file blob "$id" | grep -aq '#platform-oncall'; then chunk=$id; fi
done
file=objects/$(echo "$chunk" | sed 's|^..|&/|')
chmod u+w "$file"
printf '\377\377\377\377\377\377\377\377' |
    dd of="$file" bs=1 seek=$(($(wc -c < "$file") / 2)) conv=notrunc
-->

**Symptom.** A query that was fine yesterday fails with an object-store
error:

```console
$ acetone query 'MATCH (s:Service) RETURN s.name, s.version ORDER BY s.name'
error: git backend error while reading object: Could not read loose object, path="/srv/registry/./objects/58/18042db18265933ce2a15c0aff7c69a69c27c6": Could not decode zip stream: I/O error (InvalidInput): corrupt deflate stream: incorrect data check: Invalid input data
```

This is what disk-level damage looks like: a graph chunk is stored as a git
object, and one of them no longer inflates. (We produced it by flipping
eight bytes in the middle of a loose object file.)

**Diagnosis.** `fsck` names the damaged chunk and every version that
depends on it:

```console
$ acetone fsck
[error] workspace refs/worktree/acetone/workspace / nodes / chunk 5818042db18265933ce2a15c0aff7c69a69c27c6: store could not return the chunk: git backend error while reading object: Could not read loose object, path="/srv/registry/./objects/58/18042db18265933ce2a15c0aff7c69a69c27c6": Could not decode zip stream: I/O error (InvalidInput): corrupt deflate stream: incorrect data check: Invalid input data
[advisory] workspace refs/worktree/acetone/workspace: not checked, because of damage to a map they need: relationship end nodes, indexes, secondary labels, node constraints and keys, mistyped labels, canonical form of nodes
[error] commit 180c40236b4ad75d83c92982a42b3fce35beb38d (via refs/heads/main) / nodes / chunk 5818042db18265933ce2a15c0aff7c69a69c27c6: store could not return the chunk: git backend error while reading object: Could not read loose object, path="/srv/registry/./objects/58/18042db18265933ce2a15c0aff7c69a69c27c6": Could not decode zip stream: I/O error (InvalidInput): corrupt deflate stream: incorrect data check: Invalid input data
[advisory] commit 180c40236b4ad75d83c92982a42b3fce35beb38d (via refs/heads/main): not checked, because of damage to a map they need: relationship end nodes, indexes, secondary labels, node constraints and keys, mistyped labels, canonical form of nodes
fsck: 2 error(s), 2 advisory(ies)
error: repository has integrity errors
```

Because the repository is a git repository, `git fsck` confirms the same
damage from git's side. (Most of the lines left out are `dangling tree` ones:
superseded workspaces, which are harmless.)

```console
$ git fsck
…
missing blob 5818042db18265933ce2a15c0aff7c69a69c27c6
…
error: 5818042db18265933ce2a15c0aff7c69a69c27c6: object corrupt or missing: ./objects/58/18042db18265933ce2a15c0aff7c69a69c27c6
```

An object can also be well formed but wrong: it inflates, but its contents
are not the ones its name is the hash of. Queries do not check for this, so
they answer from it without an error. `fsck` hashes every object it reads and
reports `object <id> is damaged: its stored contents hash to <other id>`.
`acetone gc` checks every object of the graph's too, and stops with the same
message, leaving no pack behind and deleting no object. `acetone migrate` stops with it before it moves any
branch or tag.

**Recovery.** Corruption cannot be repaired in place — the bytes are gone.
But every object is content-addressed, so an intact copy of the same object
from **any** clone or backup is, provably, the right bytes. If you have a
backup (see [Backup and restore](#backup-and-restore)) and `fsck` calls the
damaged object a chunk with a file of its own under `objects/`, restore the
one object:

```console
$ git -C /srv/registry-backup.git cat-file blob 5818042db18265933ce2a15c0aff7c69a69c27c6 > /tmp/chunk.bin
$ rm /srv/registry/objects/58/18042db18265933ce2a15c0aff7c69a69c27c6
$ git hash-object -w -t blob /tmp/chunk.bin
5818042db18265933ce2a15c0aff7c69a69c27c6
$ acetone fsck
fsck: clean
```

Note `hash-object -w` printed the id we needed — content addressing means
writing the right bytes *is* writing the right object; there is nothing
else to fix up.

This does not work for an object inside a pack, which is where `acetone gc`
puts them: there is no file to remove, and `hash-object -w` prints the id but
writes nothing, because git finds the id in the pack. For a packed object, or
a damaged commit, tree or tag, re-clone from the backup as in the
[next section](#a-missing-object). If many objects are damaged (a failing
disk), do not repair object by object: re-clone in the same way, and retire
the disk.

**Prevention.** Backups (below), and `acetone fsck` on a schedule — it is
cheap on repositories of this scale and turns silent damage into a named,
dated finding.

## A damaged pack file

**Symptom.** `fsck` starts with an error about a file:

```text
[error] file /srv/registry/objects/pack/pack-….idx: the file does not match its checksum: it was cut short or changed; objects in this pack may be reported missing or corrupt below
```

`acetone gc` and git keep many objects in one pack, and find them through the
`.idx` file beside it. When either is damaged, objects that may be sound look
missing or corrupt one by one. Deal with the file first.

**Recovery.** Copy the repository, then:

- **The `.idx` is damaged, and nothing is said about its `.pack`:** delete the
  `.idx` and make it again from the pack with
  `git index-pack objects/pack/pack-….pack`.
- **`multi-pack-index` is damaged:** delete it. It only speeds git up.
- **The `.pack` is damaged or absent:** what it held is lost here. Re-clone from
  the backup as in the [next section](#a-missing-object).

An advisory that a pack has no index is usually the remains of a `gc` or fetch
that was killed, and harmless. If chunks are missing too, `git index-pack` on it
may bring them back.

## A missing object

<!-- verify
rm -rf /srv/registry-backup.git
fresh /srv/registry
git clone --mirror --no-hardlinks /srv/registry /srv/registry-backup.git
for id in $(git ls-tree -r HEAD | awk '$2 == "blob" {print $3}'); do
    if git cat-file blob "$id" | grep -aq '#platform-oncall'; then chunk=$id; fi
done
file=objects/$(echo "$chunk" | sed 's|^..|&/|')
rm -f "$file"
-->

**Symptom / diagnosis.** As above, but the object file is gone entirely
rather than unreadable — `fsck` distinguishes the two:

```console
$ acetone fsck
[error] workspace refs/worktree/acetone/workspace / nodes / chunk 5818042db18265933ce2a15c0aff7c69a69c27c6: referenced by the tree but absent from the store
[advisory] workspace refs/worktree/acetone/workspace: not checked, because of damage to a map they need: relationship end nodes, indexes, secondary labels, node constraints and keys, mistyped labels, canonical form of nodes
[error] commit 180c40236b4ad75d83c92982a42b3fce35beb38d (via refs/heads/main) / nodes / chunk 5818042db18265933ce2a15c0aff7c69a69c27c6: referenced by the tree but absent from the store
[advisory] commit 180c40236b4ad75d83c92982a42b3fce35beb38d (via refs/heads/main): not checked, because of damage to a map they need: relationship end nodes, indexes, secondary labels, node constraints and keys, mistyped labels, canonical form of nodes
fsck: 2 error(s), 2 advisory(ies)
error: repository has integrity errors
```

**Recovery.** The same two options as for corruption: restore the single
object from a healthy clone (exactly as above), or — the robust path when
you do not know how much is missing — make a fresh clone of the backup and
verify it:

```console
$ git clone --mirror /srv/registry-backup.git /srv/registry-recovered
Cloning into bare repository '/srv/registry-recovered'...
done.
$ cd /srv/registry-recovered
$ acetone fsck
fsck: clean
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: clean
nodes: 12, edges: 15, schema entries: 7
```

Then point your tooling at the recovered repository and retire the damaged
one. Anything committed before the last backup refresh is recovered
exactly. Changes that were not committed may be lost (see
[Backup and restore](#backup-and-restore)).

## A map not in canonical form

**Symptom.** `acetone fsck` reports an error containing "map root is not the
canonical prolly tree for its contents". Every node and edge reads back
correctly.

**Cause.** Up to 0.7.0, one batch that deleted nearly everything at the
start of a large map could store its tree one level taller than a fresh
build of the same contents. A tool other than acetone can write such a tree
too. The harm is that two versions with equal contents have different
hashes, so commit, merge and diff can see a change where there is none.

**Fix.** If the tree is only too tall, the next write to that map puts the
workspace right: commit it as usual. To repair versions already committed,
or a tree another tool chunked differently, commit any pending change
(`migrate` refuses a dirty workspace) and rebuild every map under the
current chunk parameters:

<!-- verify: skip: needs a graph that another program or an older version wrote; acetone's own tests cover it -->

```console
$ acetone migrate
…
$ acetone fsck
fsck: clean
```

`migrate` gives new hashes to the commits that held such a tree and to
every commit after them, so treat it like any other history rewrite if you
have pushed the branch. So it does to commits that acetone 0.7.0 or earlier
made, which it brings to
[storage format 2](../working/maintenance-and-migration.md#format-versions-and-acetone-migrate).
The rest of history keeps its hashes.

## A record that does not decode

**Symptom.** `acetone fsck` reports an error saying that a node, a
relationship, or a schema, index, reverse edge, secondary label or conflict
entry "does not decode". Queries that reach the record fail.

**Cause.** The object holding the record is intact, so this is not disk
damage: whatever wrote the record wrote it wrongly. That is another tool, or a
fault in acetone.

**Fix.** For an index, reverse edge or secondary label entry the message says to
run `acetone reindex`: see
[the next section](#a-wrong-index-or-reverse-edge-map). In any other map the
record cannot be rebuilt, and a version without it is the way back. `fsck`
reports a map once, for the first version it finds holding it, and checks the
workspace first, so an error that names the workspace may be in commits too.
If you can do without the uncommitted changes, run `acetone discard` and then
`fsck` again: if it is clean, only the workspace was damaged. During a merge,
which is when there are conflict entries, use `acetone merge --abort` instead:
`discard` refuses. If `fsck` still reports the error, branch
from the last commit whose data `acetone query --at <commit>` can still read,
or restore from a [backup](#backup-and-restore).

## A lost workspace base

<!-- verify
fresh /srv/registry
acetone query 'MATCH (s:Service {name: "billing"}) SET s.version = "7.0.3"'
base=$(git rev-parse refs/worktree/acetone/workspace:.acetone/base)
rm -f "objects/$(echo "$base" | sed 's|^..|&/|')"
-->

**Symptom.** Queries still show your uncommitted changes, but `status`, `commit`
and every write stop:

```console
$ acetone status
error: corrupt workspace base: the blob 50238f856438ae02f35ee3cca2f00203031e8020 is missing
$ acetone fsck
[error] workspace refs/worktree/acetone/workspace: the record of the commit it started from cannot be read: corrupt workspace base: the blob 50238f856438ae02f35ee3cca2f00203031e8020 is missing
fsck: 1 error(s), 0 advisory(ies)
error: repository has integrity errors
```

**Cause.** A workspace records the commit that its changes started from, in a
small object of its own. That object is lost or damaged. Your changes are not.

**Recovery.** The record holds only that commit's hash, so the right hash makes
the same object again. Find it by trying every commit (`unborn` is what a
workspace records before the first one):

```console
$ for c in unborn $(git rev-list --all); do printf '%s %s\n' "$(printf %s "$c" | git hash-object --stdin)" "$c"; done | grep ^50238f856438ae02f35ee3cca2f00203031e8020
50238f856438ae02f35ee3cca2f00203031e8020 180c40236b4ad75d83c92982a42b3fce35beb38d
$ printf %s 180c40236b4ad75d83c92982a42b3fce35beb38d | git hash-object -w --stdin
50238f856438ae02f35ee3cca2f00203031e8020
$ acetone fsck
fsck: clean
```

If the object is damaged and not missing, the message gives its file or its
name; delete the file under `objects/` before the `hash-object -w`, which does
not replace one that is there. For one in a pack, `fsck` names the pack as well:
see [A damaged pack file](#a-damaged-pack-file).

If no commit matches, or the message says that the object `does not hold a commit
hash`, the record cannot be made again. `acetone export` the tables,
[`acetone discard`](#discarding-uncommitted-workspace-changes), and `acetone
import` them. Import adds and updates, so make any deletions again.

## A wrong index or reverse edge map

**Symptom.** `acetone fsck` reports an error saying an index "disagrees with
nodes", that "edges_rev disagrees with edges_fwd", that "secondary_labels
disagrees with nodes", or that "the list of mistyped labels disagrees with nodes
and schema". Queries that use the index, that follow relationships
backwards, that match a label nodes bear beside their primary one, or that look up
a text value or a key, may return wrong rows.

**Cause.** acetone writes these maps in the same transaction as the data they
are derived from, so a mismatch comes from another tool, from damage, or from
a fault in acetone. Up to 0.7.0 `fsck` reported it as an advisory and exited
zero, so a repository that used to pass may now fail.

If the message says the entries are right but the tree is not canonical, no
query is wrong. The cause is the fault described in
[A map not in canonical form](#a-map-not-in-canonical-form), and the fix below
still applies.

If the message says an index "is incomplete" and names a node that "cannot be
indexed", the node holds a value too deeply nested for an index, and 0.7.0 or
earlier left it out. A query that uses the index misses the node, and `reindex`
stops at it. Store a shallower value and commit; that also puts the node in the
index.

A commit made before that keeps the value, so `fsck` goes on reporting it and
`acetone migrate` refuses to rewrite the history that contains it. Everything
else in that commit reads as before, and later commits are sound, so you can
leave it. For a repository that passes `fsck` or that `migrate` accepts,
declare the same schema in a new repository, then `acetone export` the corrected
version and `acetone import` it there. The old history stays in the old
repository.

**Fix.** No data is lost: these maps are rebuilt from the nodes and forward
edges. For the workspace:

<!-- verify: skip: needs a graph that another program or an older version wrote; acetone's own tests cover it -->

```console
$ acetone reindex
reindexed
$ acetone commit -m "Rebuild the derived maps"
…
```

`fsck` still reports any commit that holds the wrong map. To repair those,
rebuild history from a clean workspace. This gives new hashes to those
commits, to any that acetone 0.7.0 or earlier made, and to every commit after
them:

<!-- verify: skip: needs a graph that another program or an older version wrote; acetone's own tests cover it -->

```console
$ acetone migrate
…
$ acetone fsck
fsck: clean
```

## Damaged refs

Refs are the one part of the repository that is *not* content-addressed —
they are small files naming hashes — so they are where hand edits, sync
tools and interrupted operations leave marks. Four real cases:

### A branch pointing at a commit that does not exist

<!-- verify
fresh /srv/registry
echo deadbeefdeadbeefdeadbeefdeadbeefdeadbeef > refs/heads/ghost
-->

We planted `refs/heads/ghost` containing a hash that names nothing:

```console
$ acetone checkout ghost
error: checking out branch "ghost": ref "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef" does not point at an acetone commit
$ acetone fsck
[error] commit deadbeefdeadbeefdeadbeefdeadbeefdeadbeef (via refs/heads/ghost): commit deadbeefdeadbeefdeadbeefdeadbeefdeadbeef is referenced by history but absent from the store
fsck: 1 error(s), 0 advisory(ies)
error: repository has integrity errors
```

**Recovery.** Delete the branch, or repoint it at a commit that exists.
Deletion is `acetone branch --delete` — it removes only the ref, never
graph data, and it works on a damaged ref too:

```console
$ acetone branch --delete ghost
deleted branch "ghost" (was deadbeefdeadbeefdeadbeefdeadbeefdeadbeef)
$ acetone fsck
fsck: clean
```

If the branch *should* exist, find the commit it ought to name (`acetone
log` on a healthy clone, or `git reflog` if you have one) and plant the
branch there instead: delete the damaged ref as above, then
`acetone branch <name> <commit>`.

### A symbolic branch that resolves to nothing

<!-- verify
git symbolic-ref refs/heads/spare refs/heads/decommissioned
-->

A branch that is a symbolic ref to an absent branch is intact-but-empty,
so `fsck` reports it as an advisory, not an error — there is nothing to
verify behind it, and the sin fsck avoids is silence:

```console
$ acetone fsck
[advisory] ref refs/heads/spare: symbolic ref (-> "refs/heads/decommissioned") resolves to no object (dangling or unborn), so there is nothing to verify
fsck: 0 error(s), 1 advisory(ies)
```

<!-- verify
git symbolic-ref --delete refs/heads/spare
echo 'ref: refs/heads/loop-b' > refs/heads/loop-a
echo 'ref: refs/heads/loop-a' > refs/heads/loop-b
-->

A symbolic-ref **cycle**, on the other hand, is damage:

```console
$ acetone fsck
[error] ref refs/heads/loop-a: symbolic ref could not be resolved: corrupt symbolic ref: chain from "refs/heads/loop-a" exceeds 10 levels (a cycle, or hostile nesting)
[error] ref refs/heads/loop-b: symbolic ref could not be resolved: corrupt symbolic ref: chain from "refs/heads/loop-b" exceeds 10 levels (a cycle, or hostile nesting)
fsck: 2 error(s), 0 advisory(ies)
error: repository has integrity errors
```

**Recovery.** Delete the offending symrefs:

```console
$ git symbolic-ref --delete refs/heads/loop-a
$ git symbolic-ref --delete refs/heads/loop-b
$ acetone fsck
fsck: clean
```

**Prevention.** Do not hand-write files under `refs/`; when you must do ref
surgery, use `git update-ref` / `git symbolic-ref`, which validate what they
can and update atomically.

### A ref of acetone's own that is symbolic

<!-- verify
git symbolic-ref refs/worktree/acetone/merge-head refs/heads/main
-->

A branch or a tag may be a symbolic ref. The refs under `refs/acetone/` and
`refs/worktree/acetone/` may not, but for the `HEAD` of a graph beside code:
acetone writes them as direct, so something else made a symbolic one, and a
command that reads the ref stops at it, wherever it leads. Here the record of an
unfinished merge was made one:

```console
$ acetone status
error: ref "refs/worktree/acetone/merge-head" is symbolic, expected a direct ref
$ acetone fsck
[error] ref refs/worktree/acetone/merge-head: the ref cannot be read: ref "refs/worktree/acetone/merge-head" is symbolic, expected a direct ref
fsck: 1 error(s), 0 advisory(ies)
error: repository has integrity errors
```

**Recovery.** If there is no merge to finish, delete the ref:

```console
$ git symbolic-ref --delete refs/worktree/acetone/merge-head
$ acetone fsck
fsck: clean
```

If there is, or if the ref is your workspace, keep what it leads to. This makes
the ref direct again:

```sh
git update-ref --no-deref <ref> "$(git rev-parse <ref>)"
```

If git's last line is `fatal: <ref>: not a valid SHA1`, the ref leads nowhere.
For the workspace of a linked worktree, acetone keeps a second ref to the same
uncommitted changes. List those refs, and put back the one with the worktree's
name, before anything is written in that worktree:

```sh
git for-each-ref refs/acetone/worktree-anchors refs/acetone/worktree-graph-anchors
git update-ref --no-deref <ref> <the hash listed>
```

For any other ref there is nothing to put back: delete it as above. A workspace
then starts again from the commit that is checked out, without its uncommitted
changes.

### HEAD names a branch that does not exist

<!-- verify
git symbolic-ref HEAD refs/heads/mian
-->

**Symptom.** After a typo'd bit of ref surgery (`git symbolic-ref HEAD
refs/heads/mian`), the repository suddenly looks unborn — and dirty:

```console
$ acetone status
On branch mian
HEAD: (no commits yet)
workspace: dirty
  the workspace is at commit 180c40236b4ad75d83c92982a42b3fce35beb38d, with no changes of its own. HEAD names a branch with no commits. If a merge into it was interrupted, run it again to finish it; if not, check out the branch you meant
nodes: 12, edges: 15, schema entries: 7
```

Nothing is lost: `main` and all its history are intact; HEAD just points at
a branch name with no commits. The workspace (still holding your real data)
now differs from that unborn branch's nothing, hence `dirty`. `commit` refuses
here, because the workspace started from a commit this branch does not have.
Do not run `discard`: it would reset the workspace to the unborn branch's empty
graph. Diagnose with git if in doubt — `git symbolic-ref HEAD` prints where
HEAD really points (`refs/heads/mian`).

**Recovery.** Check out the branch you meant. The dirty guard measures
*content*, not the dirty flag — and the workspace content here *is* `main`'s
committed state, so nothing can be discarded and checkout proceeds:

```console
$ acetone checkout main
switched to branch "main"
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: clean
nodes: 12, edges: 15, schema entries: 7
```

If the workspace also holds real uncommitted changes, the same `checkout main`
keeps them, because `main` is still at the commit they started from. If `main`
has moved since, see
[Several worktrees](../working/history-branch-merge.md#several-worktrees).

## An interrupted checkout or merge

<!-- verify
registry /srv/registry
acetone branch audit main~1
git symbolic-ref HEAD refs/heads/audit
-->

**Symptom.** A `checkout` or a `merge` was interrupted (crash, kill, power
loss). `status` reports a dirty workspace, and says which commit it is really
at:

```console
$ acetone status
On branch audit
HEAD: a921f3aba1eeadd537aaacf9c265cb99efbb1f39
workspace: dirty
  the workspace is at commit 6064e63f927f2c0e701a6a496eafd601574628c2, with no changes of its own. If a checkout or a merge was interrupted, run it again to finish it. `acetone discard` goes back to HEAD
nodes: 13, edges: 15, schema entries: 7
```

**What happened.** Both commands move the workspace first, and then HEAD (a
checkout) or the branch (a merge). An interruption between the two leaves the
workspace at the commit it was going to, while HEAD still says where it was.
Here a `checkout main` stopped halfway. Nothing is lost, and there is no
uncommitted work: if `status` does not have that extra line, you are not in
this scenario, and the changes are real ones.

**Recovery.** Run the same command again. It sees that the workspace holds
nothing that could be lost, and finishes:

```console
$ acetone checkout main
switched to branch "main"
$ acetone status
On branch main
HEAD: 6064e63f927f2c0e701a6a496eafd601574628c2
workspace: clean
nodes: 13, edges: 15, schema entries: 7
$ acetone fsck
fsck: clean
```

For a merge, `acetone merge` of the same branch, with the message you want. To
give the checkout or merge up instead, `acetone discard`.

Any other `checkout` or `merge` is refused until you do one of these, and so is
`commit`: the workspace did not start from the commit HEAD is at.

If nothing was interrupted, something other than acetone moved the branch; see
[Several worktrees](../working/history-branch-merge.md#several-worktrees). (A
merge that stopped on conflicts was not interrupted: `status` shows a `merge:`
line, and [A merge gone wrong](#a-merge-gone-wrong) applies.)

## Undoing changes: the happy side of the runbook

Nothing here is damage — this is what a version-controlled graph is *for*.
Two situations, one mechanism.

### Discarding uncommitted workspace changes

<!-- verify
fresh /srv/registry
acetone query 'MATCH (s:Service {name: "billing"}) SET s.version = "7.0.3"'
-->

The workspace holds an unwanted change (here, a `billing` version bump that
should not have happened):

```console
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: dirty
nodes: 12, edges: 15, schema entries: 7
```

`acetone discard` drops every uncommitted change, for good, and leaves the
workspace at the branch's commit:

```console
$ acetone discard
discarded uncommitted changes — workspace restored to HEAD
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: clean
nodes: 12, edges: 15, schema entries: 7
```

It keeps no copy, so look first at what you are about to lose. `status` says
only that there is something, and `acetone diff` compares commits, so query the
workspace beside the commit:

<!-- verify
acetone query 'MATCH (s:Service {name: "billing"}) SET s.version = "7.0.3"'
-->

```console
$ acetone query 'MATCH (s:Service {name: "billing"}) RETURN s.version'
┌───────────┐
│ s.version │
├───────────┤
│ 7.0.3     │
└───────────┘
1 row
$ acetone query --at main 'MATCH (s:Service {name: "billing"}) RETURN s.version'
┌───────────┐
│ s.version │
├───────────┤
│ 7.0.2     │
└───────────┘
1 row
```

During a merge `discard` refuses: use [`acetone merge
--abort`](#a-merge-gone-wrong). And if `status` says `(no commits yet)` for a
graph that has commits, do not use it: see
[HEAD names a branch that does not exist](#head-names-a-branch-that-does-not-exist).

If you might want the changes back, take the longer way below. `checkout` is not
a way to drop them: it deliberately refuses to throw work away:

```console
$ acetone branch parked
created branch "parked" at 180c40236b4ad75d83c92982a42b3fce35beb38d
$ acetone checkout parked
error: checking out branch "parked": workspace has uncommitted changes; commit them first
```

The longer way is: **commit the unwanted state, then wind the branch
back**. The unwanted work becomes an ordinary (unreferenced) commit — which
also means the "discard" is itself undoable until it is garbage-collected.

```console
$ acetone commit -m "WIP: unwanted billing bump, to be discarded"
committed e04f9ee4e2ae6b044fa6e40aecbe83a69b727bfc
$ acetone diff parked main
~ node "Service" ["billing"]
$ acetone checkout parked
switched to branch "parked"
$ git update-ref refs/heads/main 180c40236b4ad75d83c92982a42b3fce35beb38d e04f9ee4e2ae6b044fa6e40aecbe83a69b727bfc
$ acetone checkout main
switched to branch "main"
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: clean
nodes: 12, edges: 15, schema entries: 7
$ acetone branch --delete parked
deleted branch "parked" (was 180c40236b4ad75d83c92982a42b3fce35beb38d)
```

Two details worth reading twice:

- **Winding an existing branch back** is the one step here that still
  needs plain git: `acetone branch` creates and deletes branches but never
  moves one. The `git update-ref` carries **three** arguments: new value
  *and expected old value*. That makes it a compare-and-swap — it fails
  rather than clobber if anything else moved `main` meanwhile.
- Winding a branch back is also the one recovery in this chapter that
  rewrites (local) history. If `main` has been pushed or pulled elsewhere,
  prefer a *forward* fix: commit the correcting change instead.

### Undoing a bad commit

Identical mechanism: find the last good commit with `acetone log` and
`acetone diff`, inspect it with time travel, then wind the branch back to
it with the same three-argument `git update-ref`. The version-control core
loop — `log`, `diff`, `query --at` — is your investigation kit:

```console
$ acetone query --at e04f9ee4e2ae6b044fa6e40aecbe83a69b727bfc 'MATCH (s:Service {name: "billing"}) RETURN s.version'
┌───────────┐
│ s.version │
├───────────┤
│ 7.0.3     │
└───────────┘
1 row
```

That is the *discarded* commit, still perfectly readable by hash. How long
does it stay recoverable? Until its grace period is over. The first `acetone
gc` that finds it unreachable notes the date, and a run 14 days or more after
that deletes it (unless a reflog names it). Stock **git** gc deletes
unreachable objects too, at once if you ask it to:

<!-- verify
acetone query 'MATCH (h:Host {name: "db2"}) SET h.os = "linux-6.9"'
-->

```console
$ git gc --prune=now
$ acetone query --at e04f9ee4e2ae6b044fa6e40aecbe83a69b727bfc 'MATCH (s:Service) RETURN s.name'
error: cannot resolve "e04f9ee4e2ae6b044fa6e40aecbe83a69b727bfc" to a tag, branch, ref or commit
```

So: if you might want a wound-back commit again, put a branch on it before
winding back — `acetone branch keep-this <commit>` plants a branch at any
commit you name.

Reassuringly, even `git gc --prune=now` did not touch uncommitted work: the
workspace we had dirtied beforehand survived it intact —

```console
$ acetone status
On branch main
HEAD: 180c40236b4ad75d83c92982a42b3fce35beb38d
workspace: dirty
nodes: 12, edges: 15, schema entries: 7
$ acetone query 'MATCH (h:Host {name: "db2"}) RETURN h.os'
┌───────────┐
│ h.os      │
├───────────┤
│ linux-6.9 │
└───────────┘
1 row
```

— because the workspace is anchored by a real ref that git's gc respects.
(Stock `git gc` does cost you acetone's hand-chosen pack deltas — space,
never data; the next `acetone gc` restores the ratio.)

### A merge gone wrong

Merges have their own escape hatch, covered with the merge machinery in the
[history chapter](../working/history-branch-merge.md): `acetone merge
--abort` discards a merge in progress and restores the branch tip, and it
is deliberately idempotent — if an abort is itself interrupted, running it
again finishes the job.

## Backup and restore

An acetone repository **is** a git repository, as the
[first chapter](../getting-started/first-graph.md) showed. Backup is `git clone`;
refreshing the backup is a fetch; restoring is cloning back. The remote end
never needs to know acetone exists. **Commit before you back up**: a backup is
as fresh as the last commit in it.

<!-- verify
acetone discard
rm -rf /srv/registry-backup.git
-->

**Taking a backup.**

```console
$ git clone --mirror /srv/registry /srv/registry-backup.git
Cloning into bare repository '/srv/registry-backup.git'...
done.
```

On the same filesystem `git clone` hardlinks loose objects, so a same-disk
mirror shares bytes with the original — bit rot corrupts both copies at
once. Use `--no-hardlinks`, or better, keep backups on separate storage
(the `git push --mirror` remote form is independent by construction).

**Refreshing it** (run on a schedule). Here one commit has been made since, and
one change that is not committed:

<!-- verify
acetone query 'MATCH (h:Host {name: "db2"}) SET h.os = "linux-6.9"'
acetone commit -m "db2: new kernel"
acetone query 'MATCH (h:Host {name: "db1"}) SET h.os = "linux-7.0-rc1"'
-->

```console
$ cd /srv/registry-backup.git
$ git remote update
From /srv/registry
   180c402..657e7ac  main       -> main
 * [new ref]         refs/worktree/acetone/workspace -> refs/worktree/acetone/workspace
```

The last line is the workspace, uncommitted change and all: see rule 1 below.

**Restoring** is the clone in the [missing object](#a-missing-object)
section: `git clone --mirror` back, then `acetone fsck` to check the
result, then `acetone status` and carry on. `git push --mirror <url>` makes the
same kind of backup on another machine.

Three rules that make backups trustworthy:

1. **A mirror takes your uncommitted changes too, but do not rely on it.** A
   mirror copies every ref, and one of them, `refs/worktree/acetone/workspace`,
   holds the workspace. So the backup above has the `db1` change that nobody
   committed, and queries on it answer from that:

   ```console
   $ acetone status
   On branch main
   HEAD: 657e7ac94374617ee5e6413be07d3d8e3d126527
   workspace: dirty
   nodes: 12, edges: 15, schema entries: 7
   $ acetone query 'MATCH (h:Host {name: "db1"}) RETURN h.os'
   ┌───────────────┐
   │ h.os          │
   ├───────────────┤
   │ linux-7.0-rc1 │
   └───────────────┘
   1 row
   ```

   Whether the change shows depends on how the ref arrived: a new clone of a
   mirror can say `workspace: clean` where the mirror says `dirty`. Only what is
   committed is sure to come back. In a copy that says `dirty`, `acetone discard`
   goes to the last commit:

   ```console
   $ acetone discard
   discarded uncommitted changes — workspace restored to HEAD
   $ acetone query 'MATCH (h:Host {name: "db1"}) RETURN h.os'
   ┌───────┐
   │ h.os  │
   ├───────┤
   │ linux │
   └───────┘
   1 row
   ```

   It also means that whoever can read the mirror can read work you have not
   committed. A plain `git clone` does not copy the workspace, and neither does
   the push in rule 2.

2. **Rely only on `refs/heads/*` and `refs/tags/*` crossing the wire.** Every
   commit, with its schema and data, is reachable from branches and tags, so a
   backup needs nothing else. Some git hosts refuse any other ref (HTTP 403),
   and then `git push --mirror` fails. Push those two alone:

   ```sh
   git push --prune <url> 'refs/heads/*' 'refs/tags/*'
   ```

3. **Local caches do not need backing up.** Files like
   `acetone-pack-bases` and `acetone-consolidation-packs` in the git
   directory are consolidation hints: losing them only makes the next
   `acetone gc` store more objects whole — never wrong, never lossy. The
   same goes for the deltas themselves: a backup taken after a plain
   `git gc` is bigger, not less correct.

`acetone fsck` runs on the backup as it does on the original, so check your
backups the way you check a repair:

```console
$ acetone fsck
fsck: clean
```

The only backup that counts is one you have checked. `acetone log` on it should
also show the commits you expect, because `fsck` cannot miss what was never
copied.
