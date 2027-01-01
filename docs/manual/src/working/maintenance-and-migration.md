# Maintenance and migration

A version-controlled graph accumulates: commits, chunks, superseded workspace
states, old formats. This chapter covers the three commands that keep a
repository healthy — `fsck` (verify), `gc` (consolidate) and `migrate`
(rewrite) — plus the writer lock that guards it all, what several processes see
of each other's work, and how acetone crosses a format-version boundary. It runs against the
[asset registry](../getting-started/asset-registry.md) as the previous
chapters left it.

## `acetone fsck`: verify everything

`fsck` is the integrity auditor. For **every version reachable from
workspaces, branches and tags** — annotated tags are peeled and symbolic refs
followed, and the workspace and detached `HEAD` of every
[worktree](history-branch-merge.md#several-worktrees) are included, whichever one
you run it in — it verifies:

- **object hashes** — the contents of every object it reads hash to the name
  the object is stored under;
- **manifest decode** — each commit's manifest parses at its recorded format
  version;
- **pack files** — each pack, pack index and multi-pack index matches its
  checksum, before anything is read through it. This includes the packs of code
  that shares the repository;
- **chunk reachability** — every chunk each prolly tree references is present
  in the object store;
- **records** — every node, relationship, schema, index and conflict entry
  decodes;
- **prolly-tree structure** — trees are well-formed, and a
  history-independence check confirms the node, edge, reverse edge and index
  maps are in canonical form (a non-canonical map is an error: it would break
  the identical-content ⇒ identical-hash invariant);
- **graph consistency** — no dangling edges (you saw this catch a real one
  mid-merge in the [history chapter](history-branch-merge.md), where it
  named the exact edge the commit error would not);
- **derived data** — the reverse edge map is exactly the one `edges_fwd`
  implies, and each index and the map of secondary labels exactly the one the
  nodes map implies; and the version names exactly the labels that have a
  [value of another type](schema-and-indexes.md#two-places-that-trust-is-qualified);
- **workspace base** — each workspace's record of the commit it started from
  [can be read](../recovery/runbook.md#a-lost-workspace-base);
- **schema constraints** — nodes breaching a declared `--require` or
  `--unique` constraint are named, per version, and so are relationships
  [without the discriminator](parallel-relationships.md#a-relationship-without-its-discriminator)
  their type declares,
  [relationship types that nothing declares](schema-and-indexes.md#a-relationship-type-that-nothing-declares)
  and [integers stored where a float is declared](schema-and-indexes.md#integers-in-a-float-property);
- **declared keys** — nodes that
  [contradict their label's key](schema-and-indexes.md#a-node-that-contradicts-its-key)
  are named, per version, and labels whose key has
  [no type](schema-and-indexes.md#a-key-has-a-type), for each workspace and
  branch as it is now, once where several hold the same graph.

Findings come in two severities. **Errors** mean integrity is broken and the
exit status is 4. That includes a wrong index, reverse edge map or map of secondary
labels, because queries answer from them;
[`acetone reindex`](schema-and-indexes.md) rebuilds them all. **Advisories** leave the exit status alone. A breach of a
constraint or key (possible in repositories written before writes, imports and
declarations all enforced them) is a data problem to fix with ordinary writes,
not a corruption of record. Beside damage, an advisory names the checks that the
damage kept from running. A check that could not run for any other reason is an
error. So is a ref of acetone's own that is
[damaged or symbolic](../recovery/runbook.md#a-ref-of-acetones-own-that-is-symbolic).
A pack with no index and a symbolic branch or tag that leads nowhere are advisories
too. The first 20 findings of a kind in a map are listed and the rest counted.

A healthy repository is one word:

```console
$ acetone fsck
fsck: clean
```

The ref sweep really does mean every ref. Add an **annotated** tag — a ref
pointing at a tag object, not a commit — and fsck peels it and audits the
version underneath without complaint:

```console
$ acetone tag audit-2026-07 -m "quarterly audit point"
created tag "audit-2026-07" at 9a85a178c76bf71268ece2e6e327ed470f5af9e2
$ acetone fsck
fsck: clean
```

(`query --at` peels annotated tags the same way, and `migrate` rewrites
them — the whole tag lifecycle understands them.)

A clean result says that the graph is whole, not that it is right: see
[what a clean `fsck` proves](../recovery/runbook.md#what-a-clean-fsck-proves).

Run fsck whenever you would run `git fsck`: after an interrupted operation,
after moving or copying a repository, before relying on a backup, or simply
on suspicion. It only reads; it is always safe.

## `acetone gc`: consolidate the object store

Every commit writes its chunks as loose git objects — cheap and clean, but
git's own packing heuristics do not understand content-defined chunks, so
left to git the store never deltas well. `acetone gc` is acetone's **own**
consolidation: it rewrites the reachable object set into one self-contained
packfile, delta-compressing each chunk against the predecessor acetone
recorded at write time, and each tree that lists a version's chunks against the
version before it, then prunes the loose copies it has verified are in the pack:

```console
$ git count-objects -v | head -4
count: 408
size: 1632
in-pack: 0
packs: 0
$ acetone gc
gc: packed 117 object(s) (22 delta, 95 whole) into 14514 bytes; pruned 117 loose object(s), 0 superseded pack(s)
deleted 0 unreachable object(s); 291 kept for now
$ git count-objects -v | head -4
count: 291
size: 1164
in-pack: 117
packs: 1
```

What to know about its behaviour:

- **Representation-only, guaranteed.** Consolidation never changes any
  object's bytes, so every object ID — and every prolly root above it — is
  preserved exactly. A stored copy is deleted only after the object is
  confirmed present in the freshly written pack, or written out as a loose
  object. Every object that goes into the pack is checked against its hash
  first: if one is damaged, gc names it, stops, and deletes no object
  ([recovery](../recovery/runbook.md#a-corrupt-object)).
- **Unreachable objects go after a grace period.** The objects kept above
  are mostly superseded workspace states no longer reachable from any
  ref. gc notes when it first saw each one, and a later run deletes it once 14
  days have passed since then and since it was last written. `--grace-days`
  sets another period, and `--keep-unreachable` deletes nothing. Do not use
  `--grace-days 0` while anything else reads or writes the repository. Whatever
  a reflog, a git index, an unfinished rebase or git's commit-graph still names
  is kept too, and so is whatever an object that stays refers to. The output
  counts as "kept for now" the objects still in the grace period and those that
  only an unreachable object that stays refers to. If an object that a ref needs
  is missing, a pack's index is damaged, or the repository sets
  `extensions.preciousObjects`, gc deletes nothing and says so.
- **One pack.** Each run replaces the pack before it. Objects in the old pack
  that nothing reaches any more are written out as loose objects first, and the
  output counts them. An earlier pack stays if another graph or a code branch
  needs an object in it, if one cannot be read back intact, or if its index is
  damaged, or is missing along with objects the graph needs. The output says how
  many stayed.
- **Idempotent.** A second run repacks to the same result and prunes nothing:

  ```console
  $ acetone gc
  gc: packed 117 object(s) (22 delta, 95 whole) into 14514 bytes; pruned 0 loose object(s), 0 superseded pack(s)
  deleted 0 unreachable object(s); 291 kept for now
  ```

- **Safe beside other worktrees.** gc finds what every
  [worktree](history-branch-merge.md#several-worktrees) of the repository needs,
  uncommitted changes included, so you can run it from any of them.
- **Co-tenant safe.** In a repository shared with code (an acetone graph
  living alongside a codebase), objects reachable from non-graph refs form a
  prune guard — gc never disturbs them. Of the unreachable objects, gc deletes
  only those it can tell are acetone's; your own are left to git.
- **Stock `git gc` is safe but lossy.** Running git's own gc or repack on an
  acetone repository corrupts nothing, but discards the hand-chosen deltas
  (git's heuristics never pair a content-addressed chunk with its
  predecessor). Re-running `acetone gc` restores them. Prefer acetone's.
  In a repository shared with code it may also print `error: Object … not a
  commit` and `error: object … is a commit, not a tree`, and still succeed.
  Nothing is wrong: the workspace is a tree held by a ref, which git allows,
  but git's pass over the reflogs expects every ref to lead to a commit.

When to run it: after churn — a large import, a long editing session, a
history rewrite — or periodically. Between times, loose objects cost disk,
never correctness.

## Renaming a co-tenant graph

There is no rename command, but a few git commands do it. You may want this
for a graph whose name `init --co-tenant` no longer accepts, such as `graphs`
or `workspace`: it still opens, but its name is also one acetone uses for its
own refs.

Commit your work first, because uncommitted changes do not move. Then, to
rename `old` to `new`, copy its branches and tags to the new name and attach
the copy:

```sh
git fetch --no-tags . 'refs/heads/acetone/old/*:refs/remotes/rename/acetone/new/*'
git fetch --no-tags . 'refs/tags/acetone/old/*:refs/tags/acetone/new/*'
acetone --graph new attach
```

The copy has `main` checked out, whichever branch was before. Check it with
`acetone --graph new log`, then remove the old name:

```sh
git symbolic-ref --delete refs/acetone/old/HEAD
git for-each-ref --format='delete %(refname)' refs/heads/acetone/old/ \
    refs/tags/acetone/old/ refs/worktree/acetone/old/ refs/remotes/rename/ \
    | git update-ref --stdin
git update-ref -d refs/acetone/graphs/old
```

If the graph is shared, push the new branches and tags, delete the old ones
on the remote, and have each clone run `acetone --graph new attach`.

## The writer lock

acetone allows one writer at a time in each worktree. A command that changes
the workspace takes a lock file, `acetone-writer.lock`, in that worktree's git
directory, holds it until its write is finished, and removes it. `import` takes
it once for each batch of rows, so another command can write between two
batches.

A second writer does not wait. It fails at once, names the process that holds
the lock, and changes nothing:

<!-- verify
printf 'pid=15145 unix-time=1798600556 start=31071' > acetone-writer.lock
-->

```console
$ acetone query 'MATCH (s:Service {name: "billing"}) SET s.version = "7.0.3"'
error: repository is locked by another writer (pid=15145 unix-time=1798600556 start=31071); if that process is dead, remove /srv/registry/./acetone-writer.lock manually
```

<!-- verify
rm acetone-writer.lock
-->

If that process is still running, let it finish and run your command again. If
it was stopped before it finished, by Ctrl-C or a kill, the file stays behind
and the commands below go on failing until you remove it:
[the runbook](../recovery/runbook.md#a-stale-writer-lock) says how to be sure.
acetone does not remove it for you on the command line. A running
[`acetone serve`](../reference/cli.md) does: when one of its own writes meets
the lock of a dead process, it removes the lock and carries on.

What takes the lock and what does not:

- **Take it**: every write (`query` with a writing clause, `put-node`,
  `import`, the `declare-` commands, `schema apply`), `commit`, `discard`,
  `checkout`, `merge`, `resolve`, `rekey`, `rename-rel-type`, `reindex`, `gc`
  and `migrate`.
- **Do not**: every read, `status`, `fsck`, and `branch` and `tag`, which only
  move or list refs. A reader keeps the version it started with, so a query
  runs while a write happens.

Linked git worktrees each have a workspace and a lock of their own, so writers
in two worktrees do not block each other here.

### The lock on a ref update

Branches and tags are shared by every worktree, so there is a second, much
shorter lock: `acetone-refs.lock`, in the repository's common git directory,
held for the few milliseconds of one ref update. A command that finds it waits
for up to five seconds, so you meet it only if a process was killed inside
those milliseconds. The error then is a different one:

<!-- verify
touch acetone-refs.lock
-->

```console
$ acetone branch audit-fixes
error: creating branch "audit-fixes": git backend error while locking refs for compare-and-swap: The lock for resource "/srv/registry/./acetone-refs" could not be obtained after 5.00s after 26 attempt(s). The lockfile at "/srv/registry/./acetone-refs.lock" might need manual deletion.: I/O error (AlreadyExists): File exists (os error 17) at path "/srv/registry/acetone-refs.lock"
```

<!-- verify
rm acetone-refs.lock
-->

An operation that changes nothing updates no ref, so a `SET` that gives a
property the value it already has still succeeds while this file is there.
Nothing removes this file for you, `acetone serve` included; the runbook covers
[it too](../recovery/runbook.md#a-stale-writer-lock).

## Several processes at once

Several `acetone` commands, and the connections of an
[`acetone serve`](../reference/cli.md#acetone-serve), may work on one worktree
at the same time. A graph has one workspace there, and they share it: what one
process writes, commits, checks out or discards is what the next command of
every other process sees. To keep two pieces of uncommitted work apart, give
each [a worktree of its own](history-branch-merge.md#several-worktrees).

- **Writers take turns**, by [the writer lock](#the-writer-lock). A command that
  finds it held exits with [code 5](../reference/cli.md#exit-codes), so a script
  can tell when to try again.
- **Readers never wait.** They take no lock, and run while a write, a merge or
  `gc` is at work.
- **A query sees one version.** Its data, schema and indexes come from the
  version it read when it started, so it sees another process's write wholly or
  not at all. `AT <ref>` inside a query and the `CALL acetone.*` procedures are
  the exception: they look up refs when they run.
- **`status` and `report` put several reads together.** One that runs while
  another process changes the repository can mix before and after, or fail. Run
  it again. Give `report` commit hashes, not branch names, for an answer that
  stays the same.

A merge that stops on conflicts, `merge --abort`, and the commit that completes
a merge each move two refs, one after the other. For an instant between them,
`status` and a query can disagree about whether a merge is in progress. The
protocol reference lists
[each such state](https://github.com/curvelogic/acetone/blob/main/docs/protocol.md#concurrency-and-isolation).

## Format versions and `acetone migrate`

Every manifest records a `format_version` — the version of acetone's key and
value encodings, chunker format and manifest schema. It is read first on
every decode. The current format is **version 2**, which acetone 0.8.0
introduced. Releases up to 0.7.0 wrote version 1. There are two ways across
that boundary (ADR-0048), and the default changes no commit you have.

### The default: read old, write new

An acetone build retains a decoder for every format version it has ever
shipped and dispatches on each manifest's recorded version. Old commits stay
readable through their era's decoder; new writes always use the current
format; **no existing commit is ever rewritten**. A repository holding v1
and v2 commits side by side is a normal, valid, permanent state — not a
defect awaiting cleanup. This matters most for a graph sharing its
repository with code and collaborators: adopting a new acetone build never
rewrites hashes anyone has fetched, so there is nothing to force-push.

So nothing needs doing when you upgrade: the next commit is in version 2, and
those before it keep their hashes. `diff`, `merge`, time travel and the rest work
across the two, with the same results as if all were in one.

The one hard edge is the other way round. A repository written by a *newer* build
than yours is refused, not misread:

```text
unsupported format version 2 (this build reads 1)
```

That is 0.7.0 on a commit that 0.8.0 wrote. **Upgrade everyone who shares a graph
before anyone commits or writes to it with 0.8.0.** From version 2, a newer
acetone may also add to a schema definition something that an older one does not
know. It says so by name: `the label definition has a field that this acetone does
not know`. The fix for each is to upgrade acetone, never the repository.

### The opt-in: rewriting history

`acetone migrate` is the deliberate alternative: a generic history-rewrite
engine that decodes every reachable commit, re-encodes it, and rebuilds the
commit graph — preserving each commit's message, author and committer
(identity and timestamp) verbatim, but giving **a new hash to every commit it
changes, and to all that follow**. Sharing the result means a force-push. It exists for the
standalone repository that *is* the graph — no code co-tenant, no fetched
clones to diverge — and wants a single-format history, or wants to retune
storage. A plain `acetone migrate` brings every commit to version 2. It refuses a dirty or mid-merge workspace, and it refuses while
[another worktree](history-branch-merge.md#several-worktrees) has a workspace,
which it could not move to the new history. The refusal names the worktree and
the ref that holds the workspace. Commit or discard the changes there, then
delete that ref, in that worktree:

<!-- verify
cp -a /srv/registry /srv/kept
git worktree add ../review bump-identity
cd ../review
acetone query 'CREATE (:Team {name: "mail", oncall: "#mail"})'
cd ../registry
-->

```console
$ cd ../review
$ acetone commit -m "finish the review"
committed f7c5a05219462d9bdfd3ba47854ca3c72155c665
$ git update-ref -d refs/worktree/acetone/workspace
```

<!-- verify
cd /srv; rm -rf registry review; mv kept registry; cd registry
-->

This drops any change not committed, and nothing else. Until its next write the
worktree reads the commit it has checked out, so one on a branch follows the
branch to the new history. One with a detached `HEAD` stays on the old commit:
check out a branch there after the migration.

`migrate` compares every object it reads with its hash, and if one does not
match it names it and stops before it moves any branch or tag
([recovery](../recovery/runbook.md#a-corrupt-object)). It does not read the old
derived maps, which it rebuilds, so to check the old history
itself, run `fsck` first. Annotated tags come
along faithfully — each tag object is rewritten preserving its name, tagger
and message, pointing at the rewritten commit. The one tag migrate cannot
carry is a **signed** one (made with `git tag -s`; `acetone tag` never
signs): the rewritten bytes could never hold the original signature, and
dropping it silently is forbidden, so a signed tag refuses the whole
migration up front. Delete or re-tag it unsigned first:

<!-- verify
cat > /tmp/sign <<'END'
#!/bin/sh
cat > /dev/null
echo '[GNUPG:] SIG_CREATED ' >&2
printf -- '-----BEGIN PGP SIGNATURE-----\n\nnone\n-----END PGP SIGNATURE-----\n'
END
chmod +x /tmp/sign
git config --global gpg.program /tmp/sign
-->

```console
$ git tag -s attested-2026-07 -m "signed audit point"
$ acetone migrate
error: rewriting history: migrate: ref "refs/tags/attested-2026-07" is (or wraps) the signed tag "attested-2026-07": rewriting it would invalidate the signature. Delete or replace the tag, then re-run migrate
$ git tag -d attested-2026-07
Deleted tag 'attested-2026-07' (was 09b17f3)
$ acetone tag attested-2026-07 -m "audit point, unsigned"
created tag "attested-2026-07" at 9a85a178c76bf71268ece2e6e327ed470f5af9e2
```

The transform it applies today is **re-chunking**: rebuilding every map under
new chunk-size parameters. Each commit it writes is in the current storage
format, so **a commit made by acetone 0.7.0 or earlier gets a new hash, and so
does every commit after it**, whatever the flags. Run with no flags it re-chunks
under the repository's *current* parameters — and here the history-independence
invariant makes a quietly spectacular guarantee: rebuilding every tree from
scratch reproduces byte-identical roots, so in a history that is all in format 2
every commit hash comes out **unchanged**. (The
exceptions are what the repair is for, and `fsck` reports each as an error: a map
[not stored in canonical form](../recovery/runbook.md#a-map-not-in-canonical-form),
[a wrong derived map](../recovery/runbook.md#a-wrong-index-or-reverse-edge-map),
and a commit that does not anchor all its chunks.)
On such a history a no-flag migrate is therefore a safe
repair pass:

```console
$ acetone migrate
migrate: nothing to change
$ acetone log | head -1
9a85a178c76bf71268ece2e6e327ed470f5af9e2 interface inventory: schema and first entries
```

Same head hash as before. Now a real parameter change — on a **copy**, which
is the sensible way to run any history rewrite (`cp -a` of the repository
directory is a complete backup):

<!-- verify
cd /srv
-->

```console
$ cp -a registry registry-rechunk
$ cd registry-rechunk
$ acetone migrate --mask-bits 13
migrate: rewrote 11 commit(s), updated 6 ref(s), rewrote 3 annotated tag(s)
the old history is kept under refs/acetone/migrate-backups/1/
$ acetone log
330a9966b2cf93815da22cd816848e5ab89605e9 interface inventory: schema and first entries
b09e2d14f1ee52f6583d88a287619508f8b28b56 revert: keep the team name web
7a392d60a6caf06073b93ccceb00129203959f64 team web renamed to webshop
7c15214a295698d8788484845d3661eb17edc97b merge bump-identity
49bb789222d097f8c88979abbda1c36c7eaa21f3 retire db2
6a46e4b47bf507dfcd5b8e60d8c78935c9a85c13 identity patch release 2.4.2
ff95cd17b174444d217ca25c8da5402ab954fd45 merge decommission-app1
e88f41729f2dd46991ac9b53bad312d4680d608c postgres upgraded to 16.4
64fd4bb52a6500630ded737578fc7e28e108b298 asset registry: initial inventory
$ acetone fsck
fsck: clean
```

Every commit re-encoded, every hash new, messages and topology intact, and
fsck vouches for the result. The rewrite is deterministic — re-running the
same migrate produces the same hashes, so an interrupted run is completed by
running it again, in the same worktree. Do not write in another worktree until
then. If you did, the run refuses and says so: discard those changes rather than
commit them, as a commit would move a branch the migration may still have to
move, and delete the workspace ref as above.

#### Going back, and letting go

The old history is still there. Each branch and tag that moved has a backup ref
at its old value, named under the prefix the command printed. Query one by its
full name:

```console
$ acetone query --at refs/acetone/migrate-backups/1/heads/main \
    "MATCH (n) RETURN count(n)"
┌──────────┐
│ count(n) │
├──────────┤
│ 16       │
└──────────┘
1 row
```

To go back, commit or discard your changes. If another worktree has a workspace,
do the same there and delete its workspace ref, as for the migration itself, or
its next commit is refused. Then put every branch and tag back, and let the
workspace follow:

```console
$ git for-each-ref --format='update refs/%(refname:lstrip=4) %(objectname)' \
    refs/acetone/migrate-backups/1 | git update-ref --stdin
$ acetone discard
discarded uncommitted changes — workspace restored to HEAD
```

This also drops anything committed since the migration. Once you trust the new
history, delete the backups:

```console
$ git for-each-ref --format='delete %(refname)' \
    refs/acetone/migrate-backups/1 | git update-ref --stdin
```

Until then neither `acetone gc` nor `git gc` deletes the old history, so the
repository holds both. Afterwards `acetone gc` deletes it, like anything else
unreachable, once its grace period is over. In a graph that shares its repository with code, the refs
are under `refs/acetone/<graph>/migrate-backups/1`. The second command above is
the same there, and to go back, set each branch and tag from its backup with
`git update-ref refs/heads/acetone/<graph>/<branch> <backup ref>`, or
`refs/tags/acetone/<graph>/<tag>` for a tag.

### Which do you need?

Almost always the default, which asks nothing of you: commits in format 1 stay
readable, and new ones are in format 2.
Reach for `migrate` only when you positively want a rewritten history:
retuned chunking, or a standalone repository you prefer format-uniform, and
you accept new hashes as the price.

---

That is the working life of a repository: `fsck` when in doubt, `gc` after
churn, `migrate` almost never. When something is actually *broken* — refs
gone, chunks missing, a workspace that will not load — proceed to
[Part III: the recovery runbook](../recovery/runbook.md).
