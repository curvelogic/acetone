# CLI reference

The `acetone` command-line workbench, command by command. The table below, and
the usage and options of each command, are generated from the program itself, as
it stands on `main`. For the version you have installed, `acetone <command>
--help` says the same.

<!-- generated: commands -->

| Group | Commands |
|---|---|
| Everyday | [`init`](#acetone-init), [`attach`](#acetone-attach), [`graph list`](#acetone-graph-list), [`status`](#acetone-status), [`commit`](#acetone-commit), [`discard`](#acetone-discard), [`log`](#acetone-log), [`blame`](#acetone-blame), [`branch`](#acetone-branch), [`tag`](#acetone-tag), [`checkout`](#acetone-checkout), [`diff`](#acetone-diff), [`report`](#acetone-report), [`merge`](#acetone-merge), [`resolve`](#acetone-resolve) |
| Schema | [`declare-label`](#acetone-declare-label), [`declare-rel-type`](#acetone-declare-rel-type), [`declare-index`](#acetone-declare-index), [`reindex`](#acetone-reindex), [`schema`](#acetone-schema), [`schema apply`](#acetone-schema-apply) |
| Data & query | [`import`](#acetone-import), [`export`](#acetone-export), [`query`](#acetone-query), [`serve`](#acetone-serve), [`shell`](#acetone-shell) |
| Maintenance | [`fsck`](#acetone-fsck), [`gc`](#acetone-gc), [`migrate`](#acetone-migrate) |
| Plumbing | [`put-node`](#acetone-put-node), [`get-node`](#acetone-get-node), [`put-edge`](#acetone-put-edge), [`list-nodes`](#acetone-list-nodes), [`rekey`](#acetone-rekey), [`rename-rel-type`](#acetone-rename-rel-type) |

<!-- end generated -->

## Global behaviour

### `--repo` and `--graph`

Every command takes these two:

<!-- generated: global options -->

- `--repo <REPO>`: Path to the repository, or any subdirectory of it — the enclosing repository is discovered by walking up parents (like `git -C`). Ignored by `init` when it is given its own PATH argument. Default: `.`.
- `--graph <GRAPH>`: Which co-tenant graph to operate on, when the repository hosts more than one. Unnecessary for a standalone repository or one with a single graph — those are selected automatically; required only to disambiguate. `acetone graph list` shows the names.

<!-- end generated -->

### `--json`

Most commands take `--json`, which prints a single JSON document; the options
under each command say which. `query` and `export` have `--format json`
instead. Property values, labels and commit text
are escaped on the way out, so hostile graph data never reaches the terminal
raw.

For `commit`, `checkout`, `discard`, `merge`, `resolve` and `fsck` the document
is what the
[daemon](https://github.com/curvelogic/acetone/blob/main/docs/protocol.md)
answers for the verb of that name. `fsck` adds `findings`, a list of texts, and
`resolve` adds `violations`, what is still wrong with the resolved graph. The
others that write print:

| Command | Document |
|---|---|
| `declare-label`, `declare-rel-type`, `declare-index` | the declaration, as `schema --json` lists it |
| `put-node` | the node, as `get-node --json` prints it |
| `put-edge` | the relationship's `rel_type`, `src`, `dst` and `disc`, as in `diff --json` |
| `rekey`, `rename-rel-type` | `commit`, `old` and `new` |
| `reindex` | `{"reindexed": true}` |
| `migrate` | `commits_rewritten`, `refs_updated`, `tags_rewritten`, `backup` (where the old history is kept, or null) and `recovered` (the `transform` and `backup` of an interrupted migration that was finished first, or null) |
| `gc` | counts of what was packed, deleted and kept, and `expiry_skipped`, why nothing unreachable was deleted, or null |

A `--json` command that fails prints `{"error": {"kind", "message"}}` instead.
The message is the one on stderr. The kind is one of the daemon's [error
kinds](https://github.com/curvelogic/acetone/blob/main/docs/protocol.md#error-kinds),
or `other` for an error that does not come from the graph library. `branch
--delete` has one of its own, `branch-not-merged`, because the daemon does not
make that check. Three failures print their usual document and no error: a node
that `get-node` or `blame` does not find (`null`), a merge that stops on
conflicts, and an `fsck` that finds errors. After a usage error stdout is empty.

> **Stability:** the JSON *shape* is **unstable pre-1.0** and may change at any
> minor release, with the change noted in the CHANGELOG. The CLI is its own
> product surface, separate from the frozen `acetone-core` library API (see
> [`STABILITY.md`](https://github.com/curvelogic/acetone/blob/main/STABILITY.md)).
> Pin your acetone version if you script against exact field names or nesting.

### `--at`

`query` and `schema` take `--at <ref>` — a branch or tag short name, full ref
name or commit hash, optionally with git ancestry suffixes (`main~1`,
`HEAD^`, `main^2`) — to read a past version without checking it out:
whole-query time travel. A full commit hash, `HEAD` (or `@`) and a `refs/…`
path each always mean what they say. Anything else is a tag or branch short
name, and one that is both is refused, naming the two full paths. Annotated
tags are peeled to their target commit. With no `--at`, the current workspace
state is used.

### `--format`

`query`, `export` and `import` take `-f/--format`. For `query` the output
formats are `table` (default), `json` and `csv`; for `export` and `import`
the file formats are `csv`, `json` and `ndjson`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done. |
| 1 | Any failure without a code of its own, a node that `get-node` or `blame` does not find included. |
| 2 | A usage error: an unknown command or flag, or a missing argument. The usage text is on stderr. |
| 3 | Conflicts are left: `merge` stopped on them, or `commit` cannot complete the merge until they are resolved. |
| 4 | `fsck` found errors. One that could not check exits 1. |
| 5 | Another writer was at work. Run the command again. If the message names a lock that a dead process left, remove it first. |

The message goes to stderr, prefixed `error:`. `shell` with its input from a
pipe or a file runs every statement, says on stderr which failed, and exits 1
at the end if any did.

There is one exception. If the reader of stdout goes away before a result
ends, as in `acetone log | head -1`, the command stops quietly and exits 0. So
do not take the exit code of `fsck` or `merge` through a pipe that may close
early.

### Relationship to git

An acetone version *is* a git commit, so the top-level help closes with a
rule of thumb worth restating here:

- **Use acetone, not git** for every change to the graph, and to commit, merge,
  check out or discard. git cannot see the workspace, where uncommitted changes
  are, and cannot merge two graphs: to `git merge` they are two versions of a
  binary file.
- **Either works** for `log`, `branch`, `tag` and `diff`. acetone's show the
  graph's nodes and relationships, and in a co-tenant repository keep to the
  graph's own refs; git's show commits and files.
- **Git only** for transport: `clone`, `fetch`, `push`, `remote`. acetone has no
  transport commands of its own; any git remote is backup and transport. Not
  `git pull`, which merges as git does: run `git fetch`, then
  `acetone merge refs/remotes/origin/main`. A co-tenant graph has its own
  branches there: `acetone merge refs/remotes/origin/acetone/<graph>/main`.

## Everyday commands

### `acetone init`

<!-- generated: init -->

```text
acetone init [OPTIONS] [PATH]
```

- `<PATH>`: Directory to create the repository in (default: --repo, or `.`).
- `--object-format <OBJECT_FORMAT>`: Object format (hash function) for the new repository. One of `sha1`, `sha256`. Default: `sha1`.
- `--co-tenant <GRAPH>`: Create the graph as a **co-tenant** of an existing git repository, on its own ref namespace (`refs/heads/acetone/<GRAPH>/*`) alongside the code, instead of a standalone repository. GRAPH names the graph. Refused where that graph's branches are here already, as in a clone: use `attach`.

<!-- end generated -->

Create a new acetone repository.

A co-tenant graph shares an existing git repository with its code, under refs
of its own. A clone of such a repository already has the graph's branches, so
`init --co-tenant` refuses there: use [`attach`](#acetone-attach).

### `acetone attach`

<!-- generated: attach -->

```text
acetone attach [OPTIONS]
```

<!-- end generated -->

Reattach a **cloned co-tenant graph**: a `git clone` transfers the
graph's branches (as remote-tracking refs) but not its local-only state
— the graph marker, the graph's `HEAD` pointer, local branches.
`attach` recreates exactly those from `refs/remotes/…/acetone/…`,
idempotently: an existing local branch is never moved, and a graph
`HEAD` you have since pointed at another branch is never reset, so
re-running it is always safe. Where no remote-tracking ref carries a
graph, it attaches the local branches instead: that is what a `git clone
--bare` holds. A `git clone --mirror` copies the graph's `HEAD` as a
commit rather than a branch, and `attach` puts it back on a branch at
that commit, `main` if it is there. With several attachable graphs, pick
one with the global `--graph` flag; with none, it refuses cleanly.
`clone` + `attach` is the whole dance — and the blessed alternative to
running `init` in a clone. No workspace is provisioned: the graph's
committed state reads immediately, and the first write materialises the
workspace.

### `acetone graph list`

<!-- generated: graph list -->

```text
acetone graph list [OPTIONS]
```

- `--json`: Emit a JSON array of names instead of one per line.

<!-- end generated -->

List the graphs that a repository holds beside its code, sorted. The names are
what the global [`--graph`](#--repo-and---graph) takes. A repository that
`acetone init` made for one graph alone has no co-tenant graph, so the list is
empty.

### `acetone status`

<!-- generated: status -->

```text
acetone status [OPTIONS]
```

- `--json`: Print [JSON](#--json).

<!-- end generated -->

Show the current branch, head commit and workspace state (clean, dirty or
merging).

### `acetone commit`

<!-- generated: commit -->

```text
acetone commit [OPTIONS] --message <MESSAGE>
```

- `-m, --message <MESSAGE>`: Commit message.
- `--trailer <TRAILER>`: A `KEY=VALUE` commit trailer; may be repeated.
- `--allow-empty`: Record a commit even when the workspace has no changes since HEAD (a marker commit), like `git commit --allow-empty`.
- `--author <AUTHOR>`: The commit's author, as `'Name <email>'`. Defaults to `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else acetone's neutral identity. The committer is always acetone.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Turn the workspace's staged changes into a commit. Refuses when the workspace
has no changes since HEAD — including, on a brand-new repository, an empty root
commit. `--allow-empty` records one all the same, as a marker. During a merge,
`commit` re-validates and completes the merge. Refused when the branch has moved
off the commit the workspace started from, because the commit would overwrite
what others changed (see [Several
worktrees](../working/history-branch-merge.md#several-worktrees)).

A message must not be empty, and its text may not set an `Acetone-…` trailer:
acetone records where imported data came from under those names. Use
`--trailer` to set one. The rule holds for every command that takes `-m` for
a commit, and a refused message changes nothing.

Without `--author`, acetone
uses `GIT_AUTHOR_NAME` and `GIT_AUTHOR_EMAIL` when both are set (one alone is
refused), and otherwise the neutral `acetone <acetone@acetone.invalid>`. Git
config is not read. The committer is always acetone's neutral identity, as
with `git commit --author`. Surrounding spaces in the name and email (from the
flag or the variables) are trimmed, as git trims them. A name must then be
non-empty; angle brackets or control characters in either part are refused, and
so is either part over 1024 bytes. `import`, `merge` and `tag` take the same
flag under the same rule.

### `acetone discard`

<!-- generated: discard -->

```text
acetone discard [OPTIONS]
```

- `--json`: Print [JSON](#--json).

<!-- end generated -->

Throw away the workspace's uncommitted changes, resetting it to the
checked-out commit (the empty graph on a branch with no commits yet). Prints
whether anything was discarded. The workspace is shared, so this discards
every writer's staged changes, a running daemon's clients' included (the
daemon's `discard` verb does the same). Refused while a merge is in progress:
`merge --abort` backs out of a merge.

### `acetone log`

<!-- generated: log -->

```text
acetone log [OPTIONS]
```

- `--all`: Cover every branch (the whole commit graph), not just the current branch's first-parent chain; merge commits show their parent hashes.
- `--oneline`: One line per commit: the full hash and the subject, without trailers or (under `--all`) merge parents. The hash is in full because a shorter one can come to begin a second commit's too.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Show commit history, newest first. By default follows the current branch's
first-parent chain — the branch's own changelog, in which merged-in branch
commits do not appear. `--all` covers the whole commit graph instead: every
commit reachable from any branch, each exactly once, newest first in a
deterministic topological order, with a `merge: <parent> <parent>` line on
merge commits. Takes `--json` (each entry always carries its `parents`, and
its `author` and `committer` as `{name, email}`).
`--oneline` keeps the hash in full, so that each line's first
field can be passed to `--at`, `diff` or `report` and go on meaning the same
commit. It cannot be combined with `--json`.

### `acetone blame`

<!-- generated: blame -->

```text
acetone blame [OPTIONS] <LABEL> <KEY>
```

- `<LABEL>`: The node's primary label.
- `<KEY>`: The node's key, written as for `put-node`.
- `--oneline`: One line per commit: the full hash and the subject, without trailers.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Show which commits made a node what it is: one entry for each commit on the
current branch's own history (its first-parent chain) that introduced, changed or
deleted the node, newest first. Each is shown as `log` shows it, so the trailers
that an [import](#acetone-import) leaves say where a fact came from.

A change that arrived by a merge is credited to the merge commit, not to the
commit on the other branch that made it. To find that one, check out the other
branch and run `blame` there; if it is gone, `acetone branch <name> <merge>^2`
makes one where it was.

A node that is not there exits 1. The message says whether it is in the
workspace, not yet committed. `CALL acetone.blame` gives the same rows
[inside a query](../working/history-branch-merge.md#who-changed-this-acetoneblame).

### `acetone branch`

<!-- generated: branch -->

```text
acetone branch [OPTIONS] [NAME] [REFSPEC]
```

- `<NAME>`: Name of a new branch to create. Omit to list existing branches.
- `<REFSPEC>`: Where the new branch starts: a branch or tag short name, full ref name or commit hash, optionally with git ancestry suffixes (`main~1`, `HEAD^`) (default: the current head commit). The new branch is not checked out.
- `-d, --delete <NAME>`: Delete branch NAME instead. Only the ref goes at once: commits that nothing else reaches can still be read by hash until `acetone gc` deletes them, 14 days or more after a gc first finds them unreachable. Refuses a branch with such commits unless `--force` is given, and one that this or another worktree has checked out.
- `--force`: With `--delete`, delete the branch even if that leaves commits that no other branch or tag reaches.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

With no argument, list branches; with `NAME`, create one; with `--delete`,
delete one.

A new branch cannot be called `HEAD`, `@`, another git `*_HEAD` word or a full
commit hash, start with `-` or `refs/`, or be a path prefix of an existing
branch (or the reverse). The same rules apply to a new tag.

### `acetone tag`

<!-- generated: tag -->

```text
acetone tag [OPTIONS] [NAME] [REFSPEC]
```

- `<NAME>`: Name of a new tag to create. Omit to list existing tags.
- `<REFSPEC>`: The commit to tag: a branch or tag short name, full ref name or commit hash, optionally with git ancestry suffixes (`main~1`, `HEAD^`) (default: the current head commit).
- `-m, --message <MESSAGE>`: The tag message (default: the tag name).
- `--author <AUTHOR>`: The tagger, as `'Name <email>'`. Defaults to `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` (not `GIT_COMMITTER_*`) when both are set, else acetone's neutral identity.
- `-d, --delete <NAME>`: Delete tag NAME instead. Only the ref goes at once: a tagged commit that nothing else reaches can still be read by hash until `acetone gc` deletes it, 14 days or more after a gc first finds it unreachable.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

With no argument, list the graph's tags (short names); with `NAME`, create an
**annotated** tag; with `--delete`, delete one. `--author` follows the same rule
as [`commit`](#acetone-commit)'s.

Tags are written to the graph's own namespace, so their short names resolve
in `--at`/`AT` and `gc` and `migrate` manage them — in co-tenant mode a
plain `git tag` would land in the code repository's namespace instead. The
command is deliberately thin: signing, verification and the rest of git's
tag porcelain remain git's job, at the same namespaced path (ADR-0059).

### `acetone checkout`

<!-- generated: checkout -->

```text
acetone checkout [OPTIONS] <BRANCH>
```

- `<BRANCH>`: Branch to switch to.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Switch the checked-out branch. Refused while the workspace has uncommitted
changes or a merge is in progress, and for a branch another worktree has checked
out.

### `acetone diff`

<!-- generated: diff -->

```text
acetone diff [OPTIONS] <FROM> <TO>
```

- `<FROM>`: The base version.
- `<TO>`: The target version.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Show the graph-level difference between two versions (branch or tag short names,
full ref names or commit hashes, with any ancestry suffix): the nodes and
relationships added (`+`), removed (`-`) or modified (`~`) from `FROM` to `TO`.

### `acetone report`

<!-- generated: report -->

```text
acetone report [OPTIONS] <FROM> <TO>
```

- `<FROM>`: The base version.
- `<TO>`: The target version.
- `--json`: Emit the structured JSON document instead of markdown. The JSON shape is unstable pre-1.0 and may change at any minor release.

<!-- end generated -->

Say how two versions differ: where `diff` lists what changed, `report` gives each
property before and after, with the commit at either end. While a merge is in
progress it adds the workspace's conflicts, each with its base, ours and theirs
values. The Markdown is made to be pasted into a review.

### `acetone merge`

<!-- generated: merge -->

```text
acetone merge [OPTIONS] [REF]
```

- `<REF>`: The version to merge in (a branch or tag short name, full ref name or commit hash, optionally with git ancestry suffixes such as `feature~1`). Omit only with `--abort`.
- `-m, --message <MESSAGE>`: Commit message for the merge commit (default: `Merge <ref>`).
- `--author <AUTHOR>`: The merge commit's author, as `'Name <email>'`. Defaults to `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else acetone's neutral identity. A merge that stops on conflicts is completed by `commit`, which takes its own `--author`.
- `--abort`: Abandon a merge in progress, restoring the pre-merge branch tip.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Merge another version into the current branch. The workspace must be clean and a
branch checked out; fast-forwards when possible, otherwise a clean three-way
merge writes a two-parent merge commit. Conflicts — cell-level (a key edited
incompatibly) or graph-level (a dangling edge or broken schema constraint) —
enter a merge-in-progress state and exit 3: resolve cell conflicts with `acetone
resolve --all-ours|--all-theirs` or by a `SET` or `REMOVE` of each conflicted
property (a write resolves only the properties it names), repair graph
violations by editing the graph, then `acetone commit` to complete (it
re-validates first). `merge --abort` discards the merge and restores the
pre-merge branch tip. `--author` follows the same rule as
[`commit`](#acetone-commit)'s.

### `acetone resolve`

<!-- generated: resolve -->

```text
acetone resolve [OPTIONS]
```

- `--all-ours`: For every conflict, take the value on the branch the merge began on.
- `--all-theirs`: Take the merged-in version's value for every conflict.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Resolve the cell conflicts of a merge in progress by taking every conflicted
value from one side, then `commit` to complete the merge. Cell conflicts
only — graph-level violations are repaired by editing the graph, and `commit`
re-validates before completing. Taking a side can itself leave one, such as a
relationship to a node that side deleted: `resolve` then names it.

## Schema commands

### `acetone declare-label`

<!-- generated: declare-label -->

```text
acetone declare-label [OPTIONS] <--key <KEY>|--no-key> <LABEL>
```

- `<LABEL>`: The label.
- `--key <KEY>`: A key property name; repeat for a composite key, in order.
- `--no-key`: Declare a label with no key, which nodes bear beside another.
- `--type <PROPERTY:TYPE>`: Declare a property's type as `<property>:<type>`; repeat. Every property of the key needs one. Types: bool, int, float, string, bytes, date, time, datetime, duration, list. A declared type is enforced on write and checked against existing data at declare time. A query that looks a string up by equality uses an index only if the property's type is declared.
- `--require <REQUIRE>`: A property that must be present (existence constraint); repeat.
- `--unique <UNIQUE>`: A non-key property that must be unique across nodes of this label (UNIQUE constraint); repeat.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Declare a label's key, property types and constraints. A label must be declared
before a query, `import` or `put-node` can make a node of it, because a node is
identified by its primary label and key together. A key property without a
`--type` is refused, and the error suggests the type that takes what is stored
(ADR-0136). A label that an earlier version declared
without one [still works](../working/schema-and-indexes.md#a-key-has-a-type).

`--no-key` declares a label that identifies nothing: a node bears it beside the
label that has its key, as in `CREATE (:Host:Audited {name: 'db1'})`, and Cypher
can add it and take it off with `SET` and `REMOVE` (ADR-0133). It takes the other
options as any label does.

Giving `--type` twice for one property is an error. Null is no value: it does not
satisfy `--require`, and never collides under `--unique`, where `1` and `1.0`
are one value.

Declared types and constraints are enforced at write time, by every command and
by the library, for the nodes and relationships being written; a property that is
absent or null satisfies any declared type (presence is `--require`'s
concern). They hold for every node that bears the label, as its primary label or
a secondary one, though a secondary label's key asks nothing of a node
(ADR-0130). A declared type is also what lets an index seek serve an equality
pin on a string — without it the query declines to a scan, because a `bytes`
or temporal value compares equal to its own text rendering and a raw probe
would miss it (ADR-0066).

Redeclaring a label replaces its whole constraint set, and a declaration that
existing nodes of the label would violate is refused with the violating nodes
named — backfill first, declare after. A constraint that the label already had
is not raised again.

### `acetone declare-rel-type`

<!-- generated: declare-rel-type -->

```text
acetone declare-rel-type [OPTIONS] <RTYPE>
```

- `<RTYPE>`: The relationship type.
- `--type <PROPERTY:TYPE>`: Declare a property's type as `<property>:<type>`; repeat. Types: bool, int, float, string, bytes, date, time, datetime, duration, list. A declared type is enforced on write and checked against existing relationships at declare time. A property that no type is declared for is allowed.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Declare a relationship type. A query, `import` or `put-edge` needs the
declaration before it can make a relationship of the type, unless it is given
`--autodeclare`. A declared property type is enforced as a label's is: on write,
at declare time against the relationships that exist, and again at a merge. A
property with no declared type is still allowed (ADR-0070).

A relationship type cannot have a required property: nothing enforces one, so
`schema apply` refuses it (ADR-0121). Earlier versions took it; `acetone schema`
shows one that is stored as `(not enforced)`, in a note on stderr under
`--json`. To take it away, apply the definition again without `required`.

Redeclaring a relationship type **replaces its whole definition**, and this
command cannot express a discriminator — so redeclaring a
type that was given one with `schema apply` would drop it, and is
therefore **refused while relationships of that type exist**. To change it,
[delete them, change the declaration with `schema apply`, and create them
again](../working/parallel-relationships.md#changing-the-discriminator-later).

### `acetone declare-index`

<!-- generated: declare-index -->

```text
acetone declare-index [OPTIONS] --label <LABEL> --property <PROPERTY> <NAME>
```

- `<NAME>`: The index name.
- `-l, --label <LABEL>`: The label. A node that bears it as a secondary label is indexed too.
- `--property <PROPERTY>`: An indexed property; repeat, in order, for a composite index.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Declare an index over one or more properties of a label. It is built from the
current nodes, and every later write keeps it up to date; it speeds up equality
lookups. The key of a **composite** index is the values of its properties in the
order given. A node whose value is null or NaN has no entry. One whose value is
too deep for an entry to hold (a list nested about 128 deep) is refused, at
declaration and at every later write.

### `acetone reindex`

<!-- generated: reindex -->

```text
acetone reindex [OPTIONS]
```

- `--json`: Print [JSON](#--json).

<!-- end generated -->

Rebuild the workspace's derived maps from their sources: every declared index
and the map of secondary labels from the nodes map, and the reverse edge map
from the forward one. The list of labels with a node that contradicts a declared
type or its key is made afresh too. A no-op when they are already right. Repairs any of them
that `fsck` reports in the workspace; commit the result. It also anchors the
workspace's chunks afresh, for one that `fsck` reports as not anchored. For any
of these in a committed version, run [`acetone migrate`](#acetone-migrate).
Refused during a merge.

### `acetone schema`

<!-- generated: schema -->

```text
acetone schema [OPTIONS] [COMMAND]
```

- `--at <AT>`: Read the schema at a specific ref (branch, tag or commit hash, optionally with git ancestry suffixes such as `main~1` or `HEAD^`) instead of the current workspace state.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Show the declared schema, grouped into labels (with their ordered key tuple
and existence/unique constraints), relationship types, and property indexes.
Read-only; `--at` inspects any version without checking it out.

### `acetone schema apply`

<!-- generated: schema apply -->

```text
acetone schema apply [OPTIONS] <FILE>
```

- `<FILE>`: Path to the JSON document (`-` reads stdin).
- `--dry-run`: Print the plan without applying anything.

<!-- end generated -->

Apply a declarative schema document — the exact shape `acetone schema
--json` exports, closing define/import/export with acetone's own JSON as
the interchange format (no cross-vendor standard exists; GQL graph types
are the future alignment target). The document is diffed
against the current schema and each entry reported (`add` / `change` /
unchanged); only additions and changes are staged, **in one transaction**,
so a change any declare-time check refuses — key or discriminator
stability, a key property with no type, the type backfill check against existing
data — rejects the
whole document and nothing lands. Entries in the repository but absent
from the document are left untouched and counted: **`apply` never
removes** (removal stays with `migrate`, keeping schema deliberate
history). Re-applying an applied document stages nothing and leaves the
workspace clean. Unknown fields and unknown type names are refused —
typo protection for hand-edited documents (note: a *duplicated JSON
field* within one object is last-wins, per JSON parsing convention —
only duplicate entry names are detected). A label entry with
`"surrogate": true` declares a `KEY SURROGATE` label — the first CLI
surface for surrogate declaration. One with `"key": []` declares a label with no
key, as `declare-label --no-key` does; an entry with no `key` field at all is
refused. Creating a node of a surrogate label
through Cypher mints its `_id` — a ULID (spec §2): time-ordered to
millisecond granularity, 26 characters — visible to the creating
query's own `RETURN`; an explicit
`_id` in the property map is respected. `import` does the same for a row
with no `_id`. Minting is non-deterministic by
design (like a commit timestamp), so concurrent creation on two
branches merges as distinct nodes. See
[surrogate keys](../working/schema-and-indexes.md#surrogate-keys).

**Within an entry the document is desired state**: an entry named in
the document *wholly replaces* the repository's definition, so omitting
`types`, `required` or `unique` for an existing label **drops them** —
the plan names what a change drops (`change (drops unique ("serial"))`)
so a `--dry-run` shows it before anything lands. A key property must keep its
type, so omitting that is refused. The entry-level rule
is the opposite: entries absent from the document are never touched.

`schema apply` can also express what the imperative commands cannot: a
relationship type **with a discriminator**, which enables **parallel
relationships** end-to-end: `CREATE`/`MERGE` resolve the declared discriminator
property's value into the relationship's identity (two creates with different
values coexist; a declared discriminator absent from a `CREATE` map is refused),
the value is readable back under its declared name — including on `import
--disc` edges, whose records are empty — and `SET`/`REMOVE` of it are refused as
identity changes. Note one data-dependent shape: a `MERGE` naming the type but
**omitting** the discriminator matches any existing relationship of the type,
yet errors on the create side when nothing matches (the create must supply the
discriminator) — supply it in the `MERGE` map when create is a possible outcome.
Redeclaring such a type with `declare-rel-type` would drop the discriminator,
and is refused while relationships of the type exist. The [Parallel
relationships](../working/parallel-relationships.md) guide works through the
feature task by task.

`--dry-run` prints the plan and applies nothing. It refuses what the document
alone shows to be wrong, such as a key property with no type, but the
declare-time data checks (type backfill, require/unique violations, two keys
that `float` would make equal) run at apply, so a clean dry run is a plan
preview, not a promise the apply will be accepted.

## Data & query commands

### `acetone import`

<!-- generated: import -->

```text
acetone import [OPTIONS] <SOURCE>
```

- `<SOURCE>`: Path to the source file, or to the directory of a whole-graph export (`export --out <dir>`), which says itself what it holds: it takes no mapping options, and its schema is declared too.
- `-f, --format <FORMAT>`: The format of a source file. Not for a whole-graph export. One of `csv`, `json`, `ndjson`.
- `-l, --label <LABEL>`: Node mode: the primary label for every imported row. The label's declared key selects which fields form the node key.
- `--labels <FIELD>`: Node mode: the field with the list of a node's other labels (optional). A node imported without it keeps none.
- `--edge <EDGE>`: Edge mode: the relationship type for every imported row. Requires `--from` and `--to`.
- `--from <FROM>`: Edge mode: the source endpoint, as `LABEL=field[,field...]` (the fields carry the endpoint's key, in key order).
- `--to <TO>`: Edge mode: the destination endpoint, as `LABEL=field[,field...]`.
- `--disc <DISC>`: Edge mode: the field carrying the discriminator (optional).
- `--branch <BRANCH>`: Import onto this branch in isolation, leaving the current branch unchanged (created if absent, appended to if present).
- `-m, --message <MESSAGE>`: Commit message (default synthesised from the source and counts).
- `--author <AUTHOR>`: The import commit's author, as `'Name <email>'`. Defaults to `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL` when both are set, else acetone's neutral identity.
- `--batch-size <BATCH_SIZE>`: How many rows to write to the store at a time. It does not change the result. CSV and NDJSON are read in such batches too; a JSON file is read whole.
- `--autodeclare`: Declare a relationship type that the source uses and the schema lacks, in the import's own commit. Off by default: such a type fails the import.

<!-- end generated -->

Import a source file, recording provenance trailers
(`Acetone-Source`/`-Extractor`/`-Source-Hash`) and detecting a no-op when the
source is unchanged. Requires a clean workspace — declare and `commit` the
target label's schema (and any relationship type) first. Declared
constraints (`--require`, `--unique`) are enforced over the imported rows
exactly as on the Cypher write path: any violation fails the whole import
atomically, with the violations listed. Each value is read as the type its
property declares (see
[how a value gets its type](../working/importing.md#how-a-value-gets-its-type));
one that cannot be fails the import, and the error names its row, its column
and the value.

- **Node mode**: `--label <LABEL>` maps each row to a node; the label's
  declared key selects which fields form the node key. A label with a
  [surrogate key](../working/schema-and-indexes.md#surrogate-keys) gives a row
  that has no `_id` a new one, and the summary says how many. `--labels <FIELD>`
  names the field with the list of a node's secondary labels, in a CSV the text
  of a JSON list. A node imported without it has none, even if it had some.
  The types and constraints of every label of a node hold for it: a value is
  converted to the type they declare, if those that declare one agree.
  Check the spelling: a CSV whose header lacks FIELD is refused, but JSON and
  NDJSON rows may leave it out, so there a wrong name imports no labels.
- **Edge mode**: `--edge <RTYPE>` maps each row to a relationship; `--from` and
  `--to` say which fields hold the key of each end. The discriminator follows the Cypher
  write path's rule: a type that declares a discriminator needs `--disc`
  and a non-null value in every row, and its declared property may not
  also arrive as an ordinary field; a type that declares none refuses
  `--disc`. A discriminator must be a boolean, integer, float or string; an
  empty string is a value like any other, written `""` in a CSV cell. An empty
  CSV cell is no value, so where the type declares a discriminator the row is
  refused. Two rows with one pair and one discriminator are one relationship,
  the last row winning, as for node rows sharing a key. A refused row
  fails the whole import and leaves the graph as it was.
- **A whole-graph export**: if the source is a directory that `export --out`
  wrote, its `acetone-export.json` says what every table is, so `--format`,
  `--label` and `--edge` are refused. The import declares what the schema lacks
  and brings in every table, in one commit, so it needs no schema beforehand.
  A definition that differs from the repository's is refused.
- The relationship type must be declared, too. `--autodeclare` declares, in the
  import's own commit, each type that the source uses and the schema lacks, and
  the summary names them. A whole-graph export needs it only if its graph held
  [a type that nothing declared](../working/schema-and-indexes.md#a-relationship-type-that-nothing-declares).
- Rows that share a key are allowed: the last is used, and the summary counts
  the others. A repeated CSV column or JSON key is refused.
- Constraints are checked on the state that the whole source leaves, whatever
  the `--batch-size`.
- `--author` follows the same rule as [`commit`](#acetone-commit)'s.

### `acetone export`

<!-- generated: export -->

```text
acetone export [OPTIONS] --format <FORMAT>
```

- `-f, --format <FORMAT>`: Output format. One of `csv`, `json`, `ndjson`.
- `-l, --label <LABEL>`: Export only this label's nodes.
- `--edge <EDGE>`: Export only this relationship type's edges.
- `-o, --out <OUT>`: Output file (single table) or, with neither `--label` nor `--edge`, the directory to write one table per label and type into, as `nodes/<label>` and `relationships/<type>`, with the schema and a list of the tables in `acetone-export.json`: `import <dir>` reads them all back. A single table with no `--out` goes to stdout.
- `--spreadsheet`: With `--format csv`, write a file for a spreadsheet: text that would run as a formula (it starts with `=`, `+`, `-` or `@`) gets a leading apostrophe. Open it with the comma as the only separator: at another, such as `;`, text can still split into a formula. Such a file does not import back exactly.

<!-- end generated -->

Export node tables per label and edge tables per type — the inverse of `import`.
With `--label` or `--edge`, export a single table (to stdout, or to `-o
<file>`); with neither, `-o` names the directory to write one table per label
and type into, as `nodes/<label>.<ext>` and `relationships/<type>.<ext>`. A type
that connects more than one pair of labels has a table for each,
`relationships/<type>/<from>/<to>.<ext>`. Beside them goes
`acetone-export.json`, which holds the schema and says what each table's columns
are: `acetone import <dir>` rebuilds the graph from it, and from JSON or NDJSON
to identical map roots. That writes every table or none. Two labels, or two
types, whose names differ only in case, or only in how an accent is encoded,
stop it, because some filesystems would keep only one of the files; export those
one at a time. A file already at a table's place is replaced; if it is a
symbolic link, the link is replaced, not the file it points to.

An edge table has the columns `src` and `dst`, or `src.<property>` and
`dst.<property>` for each part of a composite key, and `disc` if a relationship
has a discriminator. A node table has `labels` if a node has secondary labels. A
label with no key has no table: its nodes are in the tables of the labels that
have their keys.
Where a property has one of those names, the export's own column gets `_` in
front. `--edge` refuses such a table, and a type that connects more than one pair
of labels, because nothing beside a single table says what its columns are.

The line that says what was exported goes to stderr when the table goes to
stdout.

CSV cells hold the exact text by default. An absent property is an empty
cell, and the empty string is `""`.

### `acetone query`

<!-- generated: query -->

```text
acetone query [OPTIONS] <CYPHER>
```

Also `acetone cypher`.

- `<CYPHER>`: The query text.
- `--at <AT>`: Read at a specific ref (branch, tag or commit hash, optionally with git ancestry suffixes such as `main~1` or `HEAD^`) instead of the current workspace state — whole-query time travel.
- `-f, --format <FORMAT>`: Output format. One of `table`, `json`, `csv`. Default: `table`.
- `--param <KEY=VALUE>`: Bind a query parameter (repeatable): `--param KEY=VALUE`, where VALUE is a Cypher literal — a number, quoted string, true/false, null, or a list/map of literals. Quote strings through the shell: `--param 'name="billing"'`. The query reads it as `$KEY`.
- `--timeout <SECONDS>`: Wall-clock budget in seconds (0 disables). A query that runs over it fails, and a write it cuts off changes nothing. The limits on work and memory apply either way. Default: `60`.
- `--autodeclare`: Declare a relationship type that a CREATE or MERGE uses and the schema lacks, in the same transaction as the data. Off by default; a read never declares a type.

<!-- end generated -->

Run an openCypher query. A write changes the workspace, and
[`acetone commit`](#acetone-commit) records it. With `--at` a query can only
read. The VALUE of a `--param` is parsed as a Cypher literal, so quoting and
typing match the same text written inline (a bare unquoted word is an error,
never silently a string; see the
[cookbook](../working/query-cookbook.md#parameters)). KEY may be written
with or without the `$` sigil; a `--param` the query never uses is accepted
silently, as in Neo4j. Advisories (non-error
diagnostics, e.g. a match on an undeclared label) go to stderr and never
affect rows or exit status. So does the summary of a write (`1 node created`)
with `--format json` or `csv`; the `table` format prints it on stdout.

The time budget covers the whole statement, up to the moment a write is saved; a
write it cuts off changes nothing. The deterministic resource caps (the resource
governor) apply regardless; the timeout bounds how long they may take to be
reached on a large stored graph, and a query it cuts off fails with a typed
error naming the flag. The library API sets no timeout by default (ADR-0069).

Two of those caps concern size. The query text may be at most 1 MiB: pass bulk
data as parameters. And the query's rows and values may hold at most 4 GiB at
once, by acetone's own estimate. A query that fails with `query exceeded the
memory resource limit` is usually collecting or returning whole nodes where a
few properties would do, or creating too much in one statement: return less,
or do it in batches. `acetone serve` allows each query 1 GiB, because several run
at once.

`--autodeclare` opts this invocation into **relationship-type autodeclare**
(ADR-0060, off by default): a write may use a relationship type the schema
does not declare in `CREATE`/`MERGE` position, and the type is appended to
the schema — an empty definition: no discriminator, no property types — in
the **same transaction as the data**, announced by an advisory. Reads never coin
a type: an unknown type in a match position stays an error, flag or no
flag, so a typo'd `MATCH` cannot silently mutate the schema. While a
merge is unresolved a coining write is refused outright — a conflicted
schema entry is absent from the merged schema, so coinage would silently
resolve the conflict with the empty definition; resolve the merge first.
Declaration stays deliberate by default; this is the sanctioned fast path
for experimentation and open-vocabulary ingestion.

### `acetone serve`

<!-- generated: serve -->

```text
acetone serve [OPTIONS]
```

- `--socket <SOCKET>`: Socket path to create. A dead daemon's leftover socket there is replaced; anything else is refused.
- `--stdio`: Speak the frame protocol over stdin/stdout instead of a socket (the LSP child-process pattern): the host spawns the daemon and owns the pipe; stdout carries nothing but frames; closing stdin is the graceful shutdown.
- `--max-concurrent <MAX_CONCURRENT>`: Maximum concurrently executing queries (per-query budgets still apply to each; this bounds their sum). Default: `4`.
- `--timeout <SECONDS>`: Per-query wall-clock budget in seconds (0 disables). Default: `60`.

<!-- end generated -->

Serve this repository over a **local unix domain socket** — or, with `--stdio`,
over stdin/stdout as an LSP-style child process — the per-worktree daemon for
embedding acetone from any language (ADR-0074, ADR-0076). The socket is created
mode `0600`: the kernel's ACL is the authentication; the daemon holds none and
trusts every connected peer, treating only their *data* as untrusted (per-query
budgets, frame caps). In stdio mode the pipe is private to the parent by
construction and stdout carries nothing but frames. The protocol is
length-prefixed JSON frames (4-byte big-endian length, 16 MiB cap): a versioned
hello both ways, then requests (`{"id", "verb", "params"}`) answered by streamed
`row`/`chunk`/`advisory` frames and one terminal `ok`/`error` frame. `acetone
serve --help` lists the verbs, and [the
protocol](https://github.com/curvelogic/acetone/blob/main/docs/protocol.md)
describes each. `--max-concurrent` bounds simultaneously executing queries —
each already carries the CLI's per-query budgets, with 1 GiB of memory where the
CLI allows 4; this bounds their sum. **One daemon per worktree**, enforced by a
kernel lock released on process death (ADR-0077): a second `serve` on the same
worktree is refused at startup, naming the running holder. In a repository that
holds several graphs, the global `--graph` says which one is served. A socket
daemon replaces a dead daemon's leftover socket and refuses a path that holds
anything else, prints one readiness line to stdout, unlinks its socket on clean
exit, and drains gracefully on SIGTERM (stop accepting, close idle connections,
finish requests in progress, exit 0; a second SIGTERM forces an immediate exit).
A stdio daemon's shutdown is the parent closing stdin.

**Schema over the socket.** The `schema` verb returns the same document
`acetone schema --json` prints (optionally at a past version with
`params.at`), and `schema-apply` applies one — together they close the
read-modify-apply loop, which **is** the daemon's incremental schema
path: read the current document, add your declaration, apply. Applying
a hand-maintained document instead risks dropping facets someone else
declared (apply is diff-and-apply: an omitted facet within an entry is
removed), which reading first avoids by construction. For the common
ensure-a-relationship-type case, `params.autodeclare` on a write coins
the type idempotently without touching the schema document at all
(ADR-0060). There are deliberately no `declare-label`/`declare-rel-type`
verbs — the loop above covers incremental evolution; they would be
added only on a demonstrated need it cannot meet. `schema-apply`
refusing while a merge is unresolved is by design: schema mutation
mid-merge would interact with conflict resolution and completion
re-validation; resolve or abort the merge first.

### `acetone shell`

<!-- generated: shell -->

```text
acetone shell [OPTIONS]
```

- `--timeout <SECONDS>`: Wall-clock budget per query in seconds (0 disables), as for `acetone query --timeout`. Default: `60`.

<!-- end generated -->

Start an interactive Cypher shell. Enter queries — read or
write — to run them against the current workspace state; a write changes the
workspace, and `:commit <message>` records it. A query ends with `;` or a blank
line. `:help` lists the shell's own commands, among them
`:checkout <ref>`, `:log`, `:format <table|json|csv>`,
`:param <name> <literal>` (bind `$name` for later statements; bare `:param`
lists, `:param-clear` drops), `:autodeclare on|off` (let writes coin
relationship types for the rest of the session — ADR-0060, off by default;
bare `:autodeclare` shows the state; the toggle is session-scoped and
survives `:checkout`), `:quit`. With its input from a pipe or a file, the shell
runs every statement and [exits 1](#exit-codes) at the end if any failed.

## Maintenance commands

### `acetone fsck`

<!-- generated: fsck -->

```text
acetone fsck [OPTIONS]
```

- `--json`: Print [JSON](#--json).

<!-- end generated -->

Verify repository integrity: that every pack file and its index match their
checksums; that every object read hashes to its name, manifest decode, chunk
reachability and prolly-tree structure for every version reachable from
branches, tags and the workspace and detached `HEAD` of every
[worktree](../working/history-branch-merge.md#several-worktrees), whichever one it
runs in; that every record decodes; that each workspace's [record of the commit it
started from](../recovery/runbook.md#a-lost-workspace-base) can be read;
that the reverse edge map, every index and the map of secondary labels are
exactly what the edges and nodes imply; that the list of labels with a node that
contradicts a declared type or its key is right; and that the node, edge, reverse edge
and index maps are stored in canonical form. All of those are errors.
Declared-constraint breaches, nodes that contradict their label's key, and
relationships [without the
discriminator](../working/parallel-relationships.md#a-relationship-without-its-discriminator)
their type declares are advisories, and so are [relationship types that nothing
declares](../working/schema-and-indexes.md#a-relationship-type-that-nothing-declares)
and [integers stored where the schema declares a
float](../working/schema-and-indexes.md#integers-in-a-float-property). So is a
[key property with no type](../working/schema-and-indexes.md#a-key-has-a-type),
for each workspace and branch as it is now, once where several hold the same
graph. A check that damage elsewhere keeps from running is named, as an
advisory; one that fails for another reason is an error. The first 20 findings
of a kind in a map are listed and the rest counted. Writes nothing. Exits 4 when
any error-severity finding exists, and 1 when there is no graph to check: in a
repository that holds none, or with a `--graph` it does not have. See the
[recovery runbook](../recovery/runbook.md).

### `acetone gc`

<!-- generated: gc -->

```text
acetone gc [OPTIONS]
```

- `--grace-days <DAYS>`: Days to keep an unreachable object after a run first sees it. 0 deletes unreachable objects at once: use it only while nothing else reads or writes the repository. Default: `14`.
- `--keep-unreachable`: Delete no unreachable objects.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Consolidate the object store into a self-contained packfile: delta-rewrite
chunks against their predecessors and prune the loose copies and earlier packs
it replaces. Every object still in use is preserved exactly. An object of
acetone's that nothing reaches is deleted once the grace period has passed since
a run first saw it unreachable and since it was last written. Each object of the
graph's is compared with its hash: if a reachable one is damaged, gc names it
and stops, with no pack left behind and no object deleted. Run periodically
after churn to reclaim space.

### `acetone migrate`

<!-- generated: migrate -->

```text
acetone migrate [OPTIONS]
```

- `--min-bytes <MIN_BYTES>`: Target minimum chunk size in bytes (default: the repo's current value).
- `--mask-bits <MASK_BITS>`: Target rolling-hash mask bits, mean chunk size ≈ 2^mask_bits (default: the repo's current value).
- `--max-bytes <MAX_BYTES>`: Target maximum chunk size in bytes (default: the repo's current value).
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Rewrite all history under new chunk parameters, producing new hashes (ADR-0025).
It re-encodes every version in the current storage format, version 2, rebuilding
its derived maps from the nodes and edges, and rebuilds the commit graph,
preserving each commit's message, `README.md`, author and committer. Each flag
defaults to the repository's current value, so a no-flag `migrate` re-chunks
under the same parameters (a repair: hashes come out unchanged, by
history-independence, except where a commit, or one before it, is in [an earlier
storage
format](../working/maintenance-and-migration.md#format-versions-and-acetone-migrate),
a map was [not stored in canonical
form](../recovery/runbook.md#a-map-not-in-canonical-form), [a derived map was
wrong](../recovery/runbook.md#a-wrong-index-or-reverse-edge-map), or a commit
did not anchor all its chunks). Requires a clean, non-merging workspace, which
it resets to the rewritten head, and refuses while another worktree has a
workspace. It keeps each branch and tag it moves under
`refs/acetone/migrate-backups/<n>/` ([going
back](../working/maintenance-and-migration.md#going-back-and-letting-go)), and
reports only what changed. If an object it reads does not match its hash, it
names the object and stops, and no branch or tag moves. (If an earlier `migrate`
was interrupted, it finishes moving that run's branches and tags first.)

## Plumbing commands

Low-level single-entity tools, useful for scripting and repair. They
deliberately cover less than Cypher does: `put-edge` sets no properties but a
discriminator.

Keys and `--prop` values are Cypher literals, the same as `--param`'s
([cookbook](../working/query-cookbook.md#parameters)): `7`, `1.5`, `true`,
`[1, 2]`, and text in quotes, `'"web1"'`. A bare word is an error, never text.
`blame` reads its key in the same way.

- **A key of several properties** is a list with a value for each, in the
  declared order: `acetone get-node Port '["web1", 8080]'`. For a key of one
  property the list may be left out.
- **A declared type** then reads the value as `import` does (see
  [how a value gets its type](../working/importing.md#how-a-value-gets-its-type)),
  so a date is the text of its JSON form.
- **A key names the node that has it exactly as written**, if there is one, and
  otherwise the one that the declared types make of it. Under a `float` key,
  `8` and `8.0` find the same node, unless an earlier version left both.
- **A negative number** looks like an option, so put `--` before the arguments
  or the number in a list: `acetone get-node Reading '[-7]'`.

### `acetone put-node`

<!-- generated: put-node -->

```text
acetone put-node [OPTIONS] <LABEL> <KEY>
```

- `<LABEL>`: Primary label; it must be declared.
- `<KEY>`: The key: a Cypher literal, so text is in quotes: `7`, `'"web1"'`. For a key of several properties, a list with a value for each: `'["a", 1]'`. A value is then read as the type the schema declares, if it does.
- `--prop <PROP>`: A `KEY=VALUE` non-key property, whose VALUE is a literal too (`'os="linux"'`); null leaves it out. May be repeated.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Insert or replace a node. Replacing one drops the properties that are not given.
A null property is left out, as in Cypher. The label must be declared, and
`--prop` cannot give a key property a second value. Declared constraints
(`--require`, `--unique`) are enforced as on the Cypher write path.

### `acetone get-node`

<!-- generated: get-node -->

```text
acetone get-node [OPTIONS] <LABEL> <KEY>
```

- `<LABEL>`: Primary label.
- `<KEY>`: The node's key, written as for `put-node`.
- `--json`: Emit machine-readable JSON (the node object, or `null` on a miss with a non-zero exit). The JSON shape is unstable pre-1.0 and may change at any minor release.

<!-- end generated -->

Look up a node by label and key. With `--json`, prints the node object — or
`null` on a miss, with a non-zero exit.

### `acetone put-edge`

<!-- generated: put-edge -->

```text
acetone put-edge [OPTIONS] <SRC_LABEL> <SRC_KEY> <RTYPE> <DST_LABEL> <DST_KEY>
```

- `<SRC_LABEL>`: Source node's primary label.
- `<SRC_KEY>`: Source node's key, written as for `put-node`.
- `<RTYPE>`: Relationship type; it must be declared.
- `<DST_LABEL>`: Destination node's primary label.
- `<DST_KEY>`: Destination node's key, written as for `put-node`.
- `--disc <VALUE>`: The value of the discriminator, for a relationship type that declares one, a literal as for a key. Such a type needs it, and any other type refuses it.
- `--autodeclare`: Declare the relationship type too, if the schema lacks it. Off by default.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Insert or replace an edge between two existing nodes. The relationship type must
be declared; `--autodeclare` declares it in the same save, and says so on stderr,
but not while a merge is unresolved. `--disc` gives the value of the type's
[discriminator](../working/parallel-relationships.md).

### `acetone list-nodes`

<!-- generated: list-nodes -->

```text
acetone list-nodes [OPTIONS]
```

- `-l, --label <LABEL>`: Restrict to one primary label.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

List nodes in key order, optionally those of one primary label.

### `acetone rekey`

<!-- generated: rekey -->

```text
acetone rekey [OPTIONS] --message <MESSAGE> <LABEL> <OLD_KEY> <NEW_KEY>
```

- `<LABEL>`: The node's primary label.
- `<OLD_KEY>`: The current key, written as for `put-node`.
- `<NEW_KEY>`: The new key.
- `-m, --message <MESSAGE>`: Commit message.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Change a node's key, which `SET` can never do. In one commit the node of the old
key is deleted, one with the new key and the same properties is created, and its
relationships are moved to it. The new key is read as the declared type, so
`rekey Sensor 1 1` makes the key of a node that an earlier version stored under
an integer the float `1.0`. The commit holds the rekey alone, so it is refused
while the workspace has uncommitted changes or a merge is in progress.

### `acetone rename-rel-type`

<!-- generated: rename-rel-type -->

```text
acetone rename-rel-type [OPTIONS] <OLD> <NEW>
```

- `<OLD>`: The current relationship type.
- `<NEW>`: The new relationship type.
- `--merge`: Merge colliding edges into the existing target type instead of refusing.
- `-m, --message <MESSAGE>`: Commit message. Default: `rename relationship type`.
- `--json`: Print [JSON](#--json).

<!-- end generated -->

Rename a relationship type, moving its schema declaration too, in one commit. It
mends a graph where [`--autodeclare`](#acetone-query) has let in two spellings of
one type.

Where NEW exists already, the two types are joined. Two relationships that
differ only in having one type or the other would then be one: that is refused,
unless `--merge` says to unite their properties, and even then if the two hold
different values for a property. The commit holds the rename alone, so it is
refused while the workspace has uncommitted changes or a merge is in progress.