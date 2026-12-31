# History, branching and merging

Every acetone version is a git commit, every branch is a git ref, and a merge
is a real three-way merge computed over the graph itself. This chapter drives
the [asset registry](../getting-started/asset-registry.md) through the full
version-control workflow: reading history, working with branches and the
workspace, diffing versions, and — the centrepiece — a merge that genuinely
conflicts, and what you do about it.

It continues from where Part I left the registry: `app1` decommissioned on a
branch and merged back, postgres at 16.4. (The outputs below come from a fresh
replay of that flow, so the commit hashes differ from Part I's — as yours
will. Everything else matches.)

## Reading history

<!-- verify
registry /srv/registry
-->

`acetone log` lists commits from the current branch's head, newest first:

```console
$ acetone log
d23309799d0583dc54b709db2a507a2736426acb merge decommission-app1
3e59a55c23a9c2d8be568974106ee1d412026ffb postgres upgraded to 16.4
4e04e05af4c92472342ade7ba874e9a2994d44cb asset registry: initial inventory
```

One nuance, worth restating from Part I because you will notice it every
time you merge: plain `acetone log` follows the **first-parent** chain — the
current branch's own changelog — so the commit made on the
`decommission-app1` branch, although an ancestor of the merge commit, does
not appear in the list above. `acetone log --all` covers the whole commit
graph instead: every commit reachable from any branch, each exactly once,
newest first, with both parent hashes shown on merge commits:

```console
$ acetone log --all
d23309799d0583dc54b709db2a507a2736426acb merge decommission-app1
merge: 3e59a55c23a9c2d8be568974106ee1d412026ffb 19f7e936e8edb5ae247f04cdc026a3af9eefea7e
3e59a55c23a9c2d8be568974106ee1d412026ffb postgres upgraded to 16.4
19f7e936e8edb5ae247f04cdc026a3af9eefea7e decommission app1: move identity and billing to app3
4e04e05af4c92472342ade7ba874e9a2994d44cb asset registry: initial inventory
```

The `merge:` line reads `[ours, theirs]` — the first parent is the branch
that was checked out, the second the branch merged in. (It sits flush at
the start of the line, unlike a commit's trailers, which always render
indented — so a trailer that happens to be *named* `merge` cannot pass
itself off as merge structure.) And since the repository is plain git
underneath, git itself can draw the topology:

```console
$ git log --oneline --graph --all
*   d233097 merge decommission-app1
|\
| * 19f7e93 decommission app1: move identity and billing to app3
* | 3e59a55 postgres upgraded to 16.4
|/
* 4e04e05 asset registry: initial inventory
```

History is also queryable from inside Cypher, where it lands as ordinary rows
you can filter and join:

```console
$ acetone query 'CALL acetone.log()'
┌──────────────────────────────────────────┬───────────────────────────────────┐
│ commit                                   │ subject                           │
├──────────────────────────────────────────┼───────────────────────────────────┤
│ d23309799d0583dc54b709db2a507a2736426acb │ merge decommission-app1           │
│ 3e59a55c23a9c2d8be568974106ee1d412026ffb │ postgres upgraded to 16.4         │
│ 4e04e05af4c92472342ade7ba874e9a2994d44cb │ asset registry: initial inventory │
└──────────────────────────────────────────┴───────────────────────────────────┘
3 rows
```

## The workspace, and when you may switch branches

Writes do not go straight into commits. They accumulate in the **workspace** —
Dolt-style working state that survives process exit — until `acetone commit`
turns it into a git commit. `acetone status` tells you which state you are in:

```console
$ acetone query 'MATCH (s:Service {name: "identity"}) SET s.version = "2.4.2"'
1 property set
$ acetone status
On branch main
HEAD: d23309799d0583dc54b709db2a507a2736426acb
workspace: dirty
nodes: 13, edges: 15, schema entries: 7
```

A dirty workspace pins you to the current branch. `checkout` refuses, because
switching would abandon the uncommitted changes:

```console
$ acetone checkout decommission-app1
error: checking out branch "decommission-app1": workspace has uncommitted changes; commit them first
```

Creating a branch is fine, though — it only plants a ref at the current head
commit and touches nothing in the workspace:

```console
$ acetone branch bump-identity
created branch "bump-identity" at d23309799d0583dc54b709db2a507a2736426acb
```

Two things to know about this model:

- **Merging also requires a clean workspace** — you will see the same
  "uncommitted changes" refusal from `acetone merge`.
- **`acetone discard` throws uncommitted changes away.** It resets the
  workspace to HEAD's committed state (every staged change, including any a
  running `acetone serve` daemon's clients made, since the workspace is
  shared), and it is refused while a merge is in progress, where
  `acetone merge --abort` is the way out. `checkout` still refuses while the
  workspace is dirty, even for the branch you are already on: `discard` is
  the explicit verb for throwing work away.

Commit the version bump to get back to a clean state:

```console
$ acetone commit -m "identity patch release 2.4.2"
committed f0f5b30d664e6dfabbaf61f9c8efa315e9681de6
```

## Manufacturing a disagreement

To see conflict handling for real, we need two branches that disagree. The
`bump-identity` branch was created above, planted at the pre-2.4.2 merge
commit. Now let the two lines of history diverge.

On `main`, operations decides `db2` is to be retired, and takes it out of the
registry along with everything attached to it:

```console
$ acetone query 'MATCH (h:Host {name: "db2"}) DETACH DELETE h'
1 node deleted, 1 relationship deleted
$ acetone commit -m "retire db2"
committed bce960e3498f2360d5e808b31288eb0ae7f245e0
```

Meanwhile on `bump-identity`, the identity team ships 2.5.0 and — not knowing
about the retirement — scales the service out onto `db2`:

```console
$ acetone checkout bump-identity
switched to branch "bump-identity"
$ acetone query 'MATCH (s:Service {name: "identity"}) SET s.version = "2.5.0"'
1 property set
$ acetone query 'MATCH (s:Service {name: "identity"}), (h:Host {name: "db2"}) CREATE (s)-[:RUNS_ON]->(h)'
1 relationship created
$ acetone commit -m "identity 2.5.0: scale out onto db2"
committed c67b3adef6b307a471a52fe4d45be43e6b75f21d
```

The two branches now disagree twice over: `main` says identity is 2.4.2 and
`db2` does not exist; `bump-identity` says identity is 2.5.0 and runs on
`db2`.

## Diffing between versions

`acetone diff` compares any two versions — branch short names, full ref names
or commit hashes, with any ancestry suffix (`main~1`). Note that it compares the two **endpoints**, not the branch
against its fork point, so changes made on `main` since the branches diverged
also show up, read from `main`'s side:

```console
$ acetone checkout main
switched to branch "main"
$ acetone diff main bump-identity
+ node "Host" ["db2"]
~ node "Service" ["identity"]
+ edge "Service" ["identity"] -"RUNS_ON"-> "Host" ["db2"]
+ edge "Service" ["postgres"] -"RUNS_ON"-> "Host" ["db2"]
```

From `main`'s point of view, `bump-identity` "adds" `db2` and its postgres
placement (because `main` deleted them), modifies identity (both sides did),
and adds the new `RUNS_ON` edge.

## A merge that conflicts

Merge the branch. acetone finds the common ancestor through the git commit
graph and three-way-merges each of the graph's maps, key by key. Where the
two sides made compatible changes they are simply combined — but identity's
`version` was edited to different values on both sides, and no automatic
answer exists:

```console
$ acetone merge bump-identity -m "merge bump-identity"
merge produced 1 conflict(s):
  node "Service" ["identity"] property "version"
resolve with `acetone resolve --all-ours|--all-theirs` (or SET or REMOVE each conflicted property), then `acetone commit` to complete — or `acetone merge --abort` to back out
error: merge conflicts remain
```

The command exits 3, but nothing has been damaged and nothing needs
un-doing. **Conflicts are data, not errors** (spec §6): the workspace has
entered a *merge-in-progress* state in which the non-conflicting 95% of the
merge is already applied, and the conflicts sit in a queryable `conflicts`
map awaiting your decision. `status` shows the state:

```console
$ acetone status
On branch main
HEAD: bce960e3498f2360d5e808b31288eb0ae7f245e0
workspace: dirty
merge: in progress, 1 conflict(s) to resolve (`acetone resolve --all-ours|--all-theirs`, or SET or REMOVE each conflicted property), or `acetone merge --abort`
nodes: 12, edges: 15, schema entries: 7
```

And because conflicts are data, you inspect them with a query. Each row opens
with a `kind` column classifying the conflict — `cell` here, the graph-level
violation classes later in this chapter — and carries the property in
question and all three values: the common ancestor (`base`), the current
branch (`ours`) and the merged-in branch (`theirs`), plus the merged node
itself as a `_Conflict`-labelled virtual element. The last column,
`entity`, names the conflicted node or relationship as a map of typed
fields (`label` and `key` for a node; `rel_type`, `src`, `dst` and `disc`
for a relationship), the same fields `acetone report --json` uses, so a
script can match a conflict to its change without parsing `key`:

```console
$ acetone query 'CALL acetone.conflicts()'
┌──────┬─────────┬────────────────────────┬──────────┬───────┬───────┬────────┬───────────────────────────────────────────────────────────────────┬───────────────────────────────────┐
│ kind │ label   │ key                    │ property │ base  │ ours  │ theirs │ node                                                              │ entity                            │
├──────┼─────────┼────────────────────────┼──────────┼───────┼───────┼────────┼───────────────────────────────────────────────────────────────────┼───────────────────────────────────┤
│ cell │ Service │ "Service" ["identity"] │ version  │ 2.4.1 │ 2.4.2 │ 2.5.0  │ (:_Conflict:Service {name: identity, tier: core, version: 2.4.2}) │ {key: [identity], label: Service} │
└──────┴─────────┴────────────────────────┴──────────┴───────┴───────┴────────┴───────────────────────────────────────────────────────────────────┴───────────────────────────────────┘
1 row
```

> **Branches that have merged each other.** If two branches each merged the
> other, met a conflict and settled it differently, their next merge reports
> that conflict again. Its `base` is null, because the two never agreed on a
> value. It is reported even if only one branch has changed the value since.
> Once this merge is committed and the other branch has merged it back, the
> question is settled for both.

## Backing out: `merge --abort`

If now is not the moment, abort. The workspace is restored to the branch tip
as if the merge had never been attempted:

```console
$ acetone merge --abort
merge aborted — workspace restored to the branch tip
$ acetone status
On branch main
HEAD: bce960e3498f2360d5e808b31288eb0ae7f245e0
workspace: clean
nodes: 12, edges: 14, schema entries: 7
```

Merging is a pure function of `(base, ours, theirs)` — determinism here is
normative, per
[the specification](https://github.com/curvelogic/acetone/blob/main/docs/acetone-02-spec.md)'s
diff-and-merge section — so re-running the merge later
reproduces exactly the same result, conflict included:

```console
$ acetone merge bump-identity -m "merge bump-identity"
merge produced 1 conflict(s):
  node "Service" ["identity"] property "version"
resolve with `acetone resolve --all-ours|--all-theirs` (or SET or REMOVE each conflicted property), then `acetone commit` to complete — or `acetone merge --abort` to back out
error: merge conflicts remain
```

## Resolving

Cell conflicts are resolved either by **ordinary writes** (`SET` the value
you want on each conflicted property, or `REMOVE` it) or wholesale with
`acetone resolve`, taking every conflicted value from one side. The two mix:
`resolve` takes a side only for what is still conflicted.

A write resolves only the properties it names. Say a merge conflicts on both
`owner` and `tier` of one service, because each branch changed both:

<!-- verify
cd /srv; acetone init conflicts; cd conflicts
acetone declare-label Service --key name --type name:string --type owner:string --type tier:string
acetone query 'CREATE (:Service {name: "search", owner: "web", tier: "standard"})'
acetone commit -m "add search"
acetone branch handover
acetone checkout handover
acetone query 'MATCH (s:Service) SET s.owner = "discovery", s.tier = "core"'
acetone commit -m "hand search over"
acetone checkout main
acetone query 'MATCH (s:Service) SET s.owner = "platform", s.tier = "best-effort"'
acetone commit -m "move search to platform"
-->

```console
$ acetone merge handover -m "merge handover"
merge produced 2 conflict(s):
  node "Service" ["search"] property "owner"
  node "Service" ["search"] property "tier"
resolve with `acetone resolve --all-ours|--all-theirs` (or SET or REMOVE each conflicted property), then `acetone commit` to complete — or `acetone merge --abort` to back out
error: merge conflicts remain
```

Until it is resolved, a conflicted property has no value in the workspace.
Setting `owner` leaves `tier` in conflict, and `commit` refuses until that is
decided too:

```console
$ acetone query 'MATCH (s:Service {name: "search"}) SET s.owner = "discovery"'
1 property set
$ acetone status
…
merge: in progress, 1 conflict(s) to resolve (`acetone resolve --all-ours|--all-theirs`, or SET or REMOVE each conflicted property), or `acetone merge --abort`
…
$ acetone query 'MATCH (s:Service {name: "search"}) SET s.tier = "critical"'
1 property set
$ acetone commit -m "merge handover"
committed 9a7018f3aa1a13f360f6b6773f1be175b6dba959
```

Deleting the node or relationship resolves all its conflicts.

<!-- verify
cd /srv/registry
-->

Back in the registry, there is only `version` to settle. Identity 2.5.0
genuinely shipped, so take the incoming side:

```console
$ acetone resolve --all-theirs
resolved 1 conflict(s), but the resolved graph has 1 graph-level violation(s):
  dangling relationship "Service" ["identity"] -"RUNS_ON"-> "Host" ["db2"]: destination node "Host" ["db2"] is absent
repair the graph (delete the dangling relationship, restore the endpoint, or fix the constraint breach), then `acetone commit` to complete — or `acetone merge --abort` to back out
```

The cell conflict is settled — and resolving it has exposed the **second
kind of conflict**: a **graph-level violation**. Each side was internally
consistent — `main` deleted `db2` and every edge touching it; `bump-identity`
added an edge to a `db2` that existed — but their combination contains an
edge whose target node no longer exists. While the `version` conflict was
outstanding the merged graph was incomplete, so acetone could not judge it;
now that every cell conflict is resolved it re-validates the whole graph, and
reports the breach the same way it reports everything else — as data. The
`kind` column names the violation class, and `property` says which endpoint
of the relationship is absent:

```console
$ acetone query 'CALL acetone.conflicts()'
┌───────────────┬─────────┬────────────────────────────────────────────────────┬──────────┬──────┬──────┬────────┬──────┬─────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│ kind          │ label   │ key                                                │ property │ base │ ours │ theirs │ node │ entity                                                                                                  │
├───────────────┼─────────┼────────────────────────────────────────────────────┼──────────┼──────┼──────┼────────┼──────┼─────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ dangling-edge │ RUNS_ON │ "Service" ["identity"] -"RUNS_ON"-> "Host" ["db2"] │ dst      │ NULL │ NULL │ NULL   │ NULL │ {disc: NULL, dst: {key: [db2], label: Host}, rel_type: RUNS_ON, src: {key: [identity], label: Service}} │
└───────────────┴─────────┴────────────────────────────────────────────────────┴──────────┴──────┴──────┴────────┴──────┴─────────────────────────────────────────────────────────────────────────────────────────────────────────┘
1 row
```

There is no side to pick for a violation, so `resolve` does not apply;
completion is gated on it instead. `acetone commit` **re-validates the merged
graph** before writing the two-parent commit, and refuses while any violation
remains — naming each one:

```console
$ acetone commit -m "merge bump-identity"
error: committing workspace: cannot commit: the merge leaves 1 graph-level violation(s) — repair the graph (delete the dangling relationship, restore the endpoint, or fix the constraint breach), then commit: dangling relationship "Service" ["identity"] -"RUNS_ON"-> "Host" ["db2"]: destination node "Host" ["db2"] is absent
```

A dangling edge is invisible to `MATCH` (patterns only traverse edges with
both endpoints), so the conflict report and the commit refusal above are how
you find out about one mid-merge.
[`acetone fsck`](maintenance-and-migration.md) confirms the same breach
independently, checking the workspace along with committed history:

```console
$ acetone fsck
[error] workspace refs/worktree/acetone/workspace / edges_fwd: edge :RUNS_ON from Service[String("identity")] to Host[String("db2")] has no target node
fsck: 1 error(s), 0 advisory(ies)
error: repository has integrity errors
```

Repair means editing the graph until it is consistent again — which of the
two sides was "right" is your call, not acetone's. Here the retirement
stands, so the edge must go. Since Cypher cannot see a dangling edge, the
recipe is: resurrect the missing endpoint, delete the edge normally, then
delete the endpoint again:

```console
$ acetone query 'CREATE (:Host {name: "db2", region: "eu-central", os: "linux"})'
1 node created
$ acetone query 'MATCH (s:Service {name: "identity"})-[r:RUNS_ON]->(h:Host {name: "db2"}) DELETE r'
1 relationship deleted
$ acetone query 'MATCH (h:Host {name: "db2"}) DELETE h'
1 node deleted
```

Now the commit re-validates cleanly and writes the two-parent merge commit:

```console
$ acetone commit -m "merge bump-identity"
committed beaae79967b545ac82fc27c2f812d4702b39e958
$ acetone status
On branch main
HEAD: beaae79967b545ac82fc27c2f812d4702b39e958
workspace: clean
nodes: 12, edges: 14, schema entries: 7
$ acetone query 'MATCH (s:Service {name: "identity"}) RETURN s.version'
┌───────────┐
│ s.version │
├───────────┤
│ 2.5.0     │
└───────────┘
1 row
```

The full story — both merges, both branches — is in `acetone log --all`:

```console
$ acetone log --all
beaae79967b545ac82fc27c2f812d4702b39e958 merge bump-identity
merge: bce960e3498f2360d5e808b31288eb0ae7f245e0 c67b3adef6b307a471a52fe4d45be43e6b75f21d
c67b3adef6b307a471a52fe4d45be43e6b75f21d identity 2.5.0: scale out onto db2
bce960e3498f2360d5e808b31288eb0ae7f245e0 retire db2
f0f5b30d664e6dfabbaf61f9c8efa315e9681de6 identity patch release 2.4.2
d23309799d0583dc54b709db2a507a2736426acb merge decommission-app1
merge: 3e59a55c23a9c2d8be568974106ee1d412026ffb 19f7e936e8edb5ae247f04cdc026a3af9eefea7e
3e59a55c23a9c2d8be568974106ee1d412026ffb postgres upgraded to 16.4
19f7e936e8edb5ae247f04cdc026a3af9eefea7e decommission app1: move identity and billing to app3
4e04e05af4c92472342ade7ba874e9a2994d44cb asset registry: initial inventory
```

(Commits that landed in the same second are ordered topologically, ties
broken deterministically — so the two mid-branch commits may list in either
order on your replay.) The same story as a drawing is git's department:

```console
$ git log --oneline --graph --all
*   beaae79 merge bump-identity
|\
| * c67b3ad identity 2.5.0: scale out onto db2
* | bce960e retire db2
* | f0f5b30 identity patch release 2.4.2
|/
*   d233097 merge decommission-app1
|\
| * 19f7e93 decommission app1: move identity and billing to app3
* | 3e59a55 postgres upgraded to 16.4
|/
* 4e04e05 asset registry: initial inventory
```

## Several worktrees

`git worktree add` gives a repository a second working copy, with its own
checked-out branch and its own workspace. Two of them must not work on the same
branch: each would commit a graph that lacks the other's changes. So acetone,
like git, refuses to check out a branch that another worktree has, and names
that worktree:

<!-- verify
cp -a /srv/registry /srv/kept
-->

```console
$ git worktree add --detach ../review
HEAD is now at beaae79 merge bump-identity
Preparing worktree (detached HEAD beaae79)
$ cd ../review
$ acetone checkout main
error: checking out branch "main": branch "main" is checked out in the worktree at /srv/registry — switch that worktree to another branch first (if its directory is gone, `git worktree prune` forgets it)
```

A detached worktree is at a commit and on no branch: it reads that commit, its
history and its graph, and cannot commit. `acetone branch <name>` there starts
a branch from it, and `acetone checkout <name>` moves onto it.

`acetone branch -d` refuses such a branch too, since the other worktree's next
commit would have no parent. It also refuses a branch with commits that no other
branch or tag reaches, unless you add `--force`.

(A co-tenant graph has one checked-out branch for the whole repository, so
there every worktree is always on the same one. The next check is what protects
it.)

A branch can still move under a workspace: a forced `git worktree add`, a
`git fetch` or `git push` into the branch, or a `git reset`. The workspace
remembers the commit it started from, and `commit` refuses when the branch is
no longer there:

<!-- verify
cd /srv/registry
acetone query 'CREATE (:Host {name: "db3", region: "eu-west", os: "linux"})'
cd ../review
acetone checkout bump-identity
acetone query 'CREATE (:Team {name: "mail", oncall: "#mail"})'
acetone commit -m "add the mail team"
moved=$(git rev-parse HEAD)
cd ../registry
git update-ref refs/heads/main "$moved"
-->

```console
$ acetone commit -m "add db3"
error: committing workspace: cannot commit: branch "main" is now at bb92d3351e0e4d131de35f7e4236896d0ece19a3, but this workspace started from beaae79967b545ac82fc27c2f812d4702b39e958, so the commit would overwrite whatever differs between the two; to drop the workspace's changes, run `acetone discard`; to keep its changes, run `acetone branch <new> beaae79967b545ac82fc27c2f812d4702b39e958`, `acetone checkout <new>` and commit there, then merge
```

Until then the workspace still shows the graph as it was, so `status` calls it
dirty even if you changed nothing, and then names the commit it is at. If you have nothing to keep, `acetone
discard` brings it up to the branch's current commit. To keep your changes, put
them on a branch at the commit they started from and merge that. This is the
one case where `checkout` takes uncommitted changes with it:

```console
$ acetone branch rescue beaae79967b545ac82fc27c2f812d4702b39e958
created branch "rescue" at beaae79967b545ac82fc27c2f812d4702b39e958
$ acetone checkout rescue
switched to branch "rescue"
$ acetone commit -m "add db3"
committed 2694e132d29b58f6301802546510832a8e4e8d1f
```

Then, in the worktree that has `main`:

<!-- verify
acetone checkout main
-->

```console
$ acetone merge rescue -m "merge rescue"
merge commit 0309d830ecd12edee6928c6ea96e3d9524fc591f
```

If a merge was in progress when its branch moved, `acetone merge --abort` and
merge again. In a graph that shares its repository with other files, first see
whether another worktree has checked out another branch: these worktrees share
one `HEAD`, so that moves yours too. If so, check out there the branch that the
merge began on, and commit; aborting would lose the merge.

Do this before a `git gc`. Nothing but your workspace remembers the commit it
started from, so if the branch was moved *back* and `git gc` has since deleted
that commit, `acetone branch` cannot resolve it. (Git's reflog normally keeps
it for some weeks, but a bare repository has none by default.) The workspace
itself is safe: `acetone export` its tables, `acetone discard`, and `acetone
import` them. Import adds and updates, so make any deletions again.

<!-- verify
cd /srv; rm -rf registry review; mv kept registry; cd registry
-->

## Time travel

Any query can run against any version, without touching the workspace or the
checked-out branch. The first form is `--at` on the CLI, taking a branch
name, a full ref name or a commit hash, optionally with an ancestry suffix
(`main~1`). At the seed commit, the old placement
is all still there:

```console
$ acetone query --at 4e04e05af4c92472342ade7ba874e9a2994d44cb 'MATCH (s:Service)-[:RUNS_ON]->(h:Host) RETURN s.name, h.name ORDER BY s.name, h.name'
┌────────────┬────────┐
│ s.name     │ h.name │
├────────────┼────────┤
│ billing    │ app1   │
│ billing    │ app2   │
│ identity   │ app1   │
│ postgres   │ db1    │
│ postgres   │ db2    │
│ storefront │ edge1  │
└────────────┴────────┘
6 rows
$ acetone query --at bump-identity 'MATCH (s:Service {name: "identity"}) RETURN s.version'
┌───────────┐
│ s.version │
├───────────┤
│ 2.5.0     │
└───────────┘
1 row
```

The second form is the `AT` clause inside Cypher itself, suffixing a `MATCH`
clause group. The refspec must be a **quoted string literal** (or a `$param`):

```console
$ acetone query "MATCH (s:Service {name: \"identity\"}) AT 'bump-identity' RETURN s.version"
┌───────────┐
│ s.version │
├───────────┤
│ 2.5.0     │
└───────────┘
1 row
```

A query reads only what it needs of the version it names, and every `AT` in one
query may name another. The labels and relationship types in the query must be
declared in the schema you have now: for a label that only the older version
declares, use `--at`.

What `AT` gives you can be written to while the workspace still has it. `SET`,
`REMOVE`, or a new relationship at a node that the workspace has since lost is an
error; to bring a node back, `CREATE` it again.

Write it bare and the parser tells you exactly what it wants — the same
message appears for an unquoted commit hash:

```console
$ acetone query 'MATCH (s:Service) AT bump-identity RETURN s.name'
error: line 1, column 22: a refspec after AT must be a string literal or a parameter — try AT 'bump-identity' (or AT $ref)
```

### Tags

Tags make natural time-travel anchors — "the state we audited in July".
`acetone tag` mirrors `acetone branch`: bare it lists, with a name it
creates (an **annotated** tag, on the head commit unless you give a
refspec, with `-m` for a message), and `--delete` removes the ref without
touching any data. A tag's short name then resolves bare, exactly like a
branch name:

```console
$ acetone tag inventory-v1 4e04e05af4c92472342ade7ba874e9a2994d44cb -m "July audit"
created tag "inventory-v1" at 4e04e05af4c92472342ade7ba874e9a2994d44cb
$ acetone query --at inventory-v1 'MATCH (h:Host) RETURN count(h)'
┌──────────┐
│ count(h) │
├──────────┤
│ 5        │
└──────────┘
1 row
```

The command matters most in **co-tenant mode**, where the graph's tags live
on their own namespace (`refs/tags/acetone/<graph>/…`): `acetone tag v1`
writes there, so the short name resolves and `gc` and `migrate` manage the
tag — whereas a plain `git tag v1` would land in the *code* repository's
tag namespace, invisible to `--at v1` and foreign to the graph's
maintenance commands. In a standalone repository the two namespaces
coincide and `git tag` works just as well.

`acetone tag` is deliberately thin — creation, listing, deletion, nothing
more. For the rest of git's tag porcelain, drop to git at the graph's tag
path (in standalone mode, just the tag name): signing (`git tag -s`),
verification (`git tag -v`), forced moves. Both kinds of git-made tag
resolve fine — a **lightweight** tag points straight at the commit, an
**annotated** tag points at a tag *object* that acetone peels through to
the commit underneath, nested annotated tags included. One caveat: signed
tags cannot be rewritten by `acetone migrate` (the rewritten bytes would
invalidate the signature), so a signed tag blocks history migration until
you re-tag or delete it.

The form of a refspec decides what it means. A full commit hash is always
that commit, `HEAD` (or `@`) is always the current head, and `refs/…` is
always that exact path. Anything else is the short name of a tag or a branch.
If one name is both, acetone refuses it and prints the two full names to
choose from (`refs/tags/<name>`, `refs/heads/<name>`).

If there is no such tag or branch, four or more hex digits are a short hash:
the commit whose hash begins with them. If several do, acetone refuses it and
lists them. A short hash is for typing. In a script or a note, keep the full
one: a new branch or tag may take the short name, and a new commit may begin
the same way.

So that a name never looks like one of the other forms, a new branch or tag
cannot be called `HEAD`, `@`, another git `*_HEAD` word or a full hash, and
cannot start with `-` or `refs/`. Git stores refs as paths, so `a` and `a/b`
cannot both be branches, or both be tags.

A repository may already hold such a name, made by plain git or an earlier
acetone. To rename a branch, create the new one from the old one's full name,
then delete the old one (`--` lets a name start with `-`; delete with
`--delete=<name>`):

```sh
acetone branch better-name refs/heads/HEAD
acetone branch --delete=HEAD
```

In a co-tenant graph the full names are `refs/heads/acetone/<graph>/HEAD` and
the like. `acetone tag` works the same way, from `refs/tags/<name>`. If the old branch
is checked out, check out the new one before deleting it.

Git ancestry suffixes apply on top of any of those: `main~2` is two
first-parent steps back from `main`, `HEAD^` is the current branch's
previous commit, and `^2` picks a merge's second parent (`main^2`), as in
git.

### Who changed this? `acetone.blame`

For a single entity, `acetone.blame` walks history and lists every commit
that changed it, each with its subject — identity's trail through this
chapter reads like a changelog:

```console
$ acetone query "CALL acetone.blame('Service', 'identity')"
┌─────────┬──────────┬──────────────────────────────────────────┬───────────────────────────────────┐
│ label   │ key      │ commit                                   │ subject                           │
├─────────┼──────────┼──────────────────────────────────────────┼───────────────────────────────────┤
│ Service │ identity │ beaae79967b545ac82fc27c2f812d4702b39e958 │ merge bump-identity               │
│ Service │ identity │ f0f5b30d664e6dfabbaf61f9c8efa315e9681de6 │ identity patch release 2.4.2      │
│ Service │ identity │ 4e04e05af4c92472342ade7ba874e9a2994d44cb │ asset registry: initial inventory │
└─────────┴──────────┴──────────────────────────────────────────┴───────────────────────────────────┘
3 rows
```

The key is of the type it is written as: `'7'` and `7` name two nodes, and so
do `8` and `8.0`, unless the key is declared `float`. Then
[either number finds the node](schema-and-indexes.md#integers-in-a-float-property).
Give a key of several properties as a list, such as `['web1', 8080]`.

The CLI wraps this as `acetone blame Service '"identity"'` — the same trail
rendered as `log` renders it, hash and subject per line with any
provenance trailers indented beneath.

**A change that arrived by a merge is credited to the merge commit**, not to
the commit that made it. Above, 2.5.0 is put down to `merge bump-identity`,
though it was written on the branch, in `identity 2.5.0: scale out onto db2`:
like plain `log`, blame walks only the first-parent chain. (A fast-forward makes
no merge commit, so there the original commit is named.) To find who made the
change, run `blame` on the other side of the merge. The merge's second parent,
`^2`, is where that side stood:

```console
$ acetone branch other-side beaae79967b545ac82fc27c2f812d4702b39e958^2
created branch "other-side" at c67b3adef6b307a471a52fe4d45be43e6b75f21d
$ acetone checkout other-side
switched to branch "other-side"
$ acetone blame Service '"identity"' --oneline
c67b3adef6b307a471a52fe4d45be43e6b75f21d identity 2.5.0: scale out onto db2
4e04e05af4c92472342ade7ba874e9a2994d44cb asset registry: initial inventory
$ acetone checkout main
switched to branch "main"
$ acetone branch --delete other-side
deleted branch "other-side" (was c67b3adef6b307a471a52fe4d45be43e6b75f21d)
```


And `acetone.diff` is the in-query counterpart of the CLI's `diff`, yielding
one row per change with `_Added`/`_Removed`/`_Modified` virtual elements you
can filter like any other rows (a fifth column, `entity`, gives each changed node
or relationship as typed fields):

```console
$ acetone query "CALL acetone.diff('inventory-v1', 'main') YIELD kind, label, key, node"
┌──────────┬─────────┬─────────────────────────────────────────────────────┬───────────────────────────────────────────────────────────────────┐
│ kind     │ label   │ key                                                 │ node                                                              │
├──────────┼─────────┼─────────────────────────────────────────────────────┼───────────────────────────────────────────────────────────────────┤
│ added    │ Host    │ "Host" ["app3"]                                     │ (:_Added:Host {name: app3, os: linux, region: eu-west})           │
│ removed  │ Host    │ "Host" ["db2"]                                      │ (:_Removed:Host {name: db2, os: linux, region: eu-central})       │
│ modified │ Service │ "Service" ["identity"]                              │ (:_Modified:Service {name: identity, tier: core, version: 2.5.0}) │
│ modified │ Service │ "Service" ["postgres"]                              │ (:_Modified:Service {name: postgres, tier: data, version: 16.4})  │
│ removed  │ RUNS_ON │ "Service" ["billing"] -"RUNS_ON"-> "Host" ["app1"]  │ NULL                                                              │
│ added    │ RUNS_ON │ "Service" ["billing"] -"RUNS_ON"-> "Host" ["app3"]  │ NULL                                                              │
│ removed  │ RUNS_ON │ "Service" ["identity"] -"RUNS_ON"-> "Host" ["app1"] │ NULL                                                              │
│ added    │ RUNS_ON │ "Service" ["identity"] -"RUNS_ON"-> "Host" ["app3"] │ NULL                                                              │
│ removed  │ RUNS_ON │ "Service" ["postgres"] -"RUNS_ON"-> "Host" ["db2"]  │ NULL                                                              │
└──────────┴─────────┴─────────────────────────────────────────────────────┴───────────────────────────────────────────────────────────────────┘
9 rows
```

## Where the registry stands

After this chapter the registry has `db2` retired, identity at 2.5.0, and two
merge commits in its history. The [schema chapter](schema-and-indexes.md)
builds on this state; if you want to reset instead, re-run
`asset-registry.sh` in a fresh directory. For merges gone *badly* wrong —
not conflicted, broken — see the [recovery runbook](../recovery/runbook.md).
