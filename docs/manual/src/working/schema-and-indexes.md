# Schema and indexes

acetone's schema is **mandatory for identity, optional for shape**. Every
primary label must declare a key — the ordered tuple of properties that gives
its nodes their identity — before a single node of that label can exist.
Everything else (existence constraints, uniqueness, indexes) is opt-in. This
chapter works through what those declarations mean in practice, what they
protect you from, and how they behave on a graph that already has data and
history.

It continues from the end of the
[history chapter](history-branch-merge.md); the registry's schema at this
point is unchanged since Part I:

```console
$ acetone schema
Labels
  "Host"     key ("name")  types ("name": string, "os": string, "region": string)
  "Service"  key ("name")  types ("name": string, "tier": string, "version": string)  required ("tier")
  "Team"     key ("name")  types ("name": string, "oncall": string)
Relationship types
  "DEPENDS_ON"
  "OWNS"
  "RUNS_ON"
Indexes
  "host_by_region"  on "Host" ("region")
```

## Natural keys are identity

The pair `(primary label, key values)` — `("Host", ["db1"])` — is not merely
a lookup convenience. It is the node's **identity** for storage, for `diff`,
and for `merge`. When the history chapter's merge combined two branches'
edits to identity, it knew they were edits to *the same node* because both
sides addressed `("Service", ["identity"])`. There are no internal node IDs
to drift apart between branches; the key is the whole story. This is
load-bearing (Invariant #3 in the project's terms), and the write surface
defends it from every angle.

`CREATE` always means "a new node", so creating a key that exists is an
error, not an update:

```console
$ acetone query 'CREATE (:Host {name: "db1", region: "eu-west", os: "linux"})'
error: line 1, column 8: CREATE of "Host" ["db1"] conflicts with an existing node; CREATE always makes a new node, so identity collides (a MERGE on a multi-element pattern also CREATEs its nodes when the whole pattern doesn't match). To match-or-create, MERGE each node on its own before MERGEing a relationship between them: `MERGE (a:Label {…}) MERGE (b:…) MERGE (a)-[:…]->(b)`
```

`SET` and `REMOVE` must never touch key properties — a node cannot quietly
become a different node:

```console
$ acetone query 'MATCH (h:Host {name: "db1"}) SET h.name = "db01"'
error: line 1, column 34: cannot modify key property 'name' of label 'Host' (node identity is immutable; SET/REMOVE must not touch key properties)
$ acetone query 'MATCH (s:Service {name: "billing"}) REMOVE s.name'
error: line 1, column 44: cannot modify key property 'name' of label 'Service' (node identity is immutable; SET/REMOVE must not touch key properties)
```

### When a thing really is renamed: `rekey`

Real things do get renamed, and for that there is `acetone rekey`. A key
change is modelled honestly as **delete-plus-create** — a new identity —
recorded in one commit, with every incident edge rewritten onto the new key:

```console
$ acetone rekey Team '"web"' '"webshop"' -m "team web renamed to webshop"
rekeyed "Team" ["web"] -> "Team" ["webshop"] in 19a5454a9271aec1c51f50535a6119b321881b96
$ acetone query 'MATCH (t:Team {name: "webshop"})-[:OWNS]->(s:Service) RETURN s.name'
┌────────────┐
│ s.name     │
├────────────┤
│ storefront │
└────────────┘
1 row
```

Being just a commit, undoing it is the same operation the other way:

```console
$ acetone rekey Team '"webshop"' '"web"' -m "revert: keep the team name web"
rekeyed "Team" ["webshop"] -> "Team" ["web"] in 1487065ec7ecaa45297ca5cb0cc333fc6e1ef672
```

(One consequence worth understanding: to `diff`, `blame` and `merge`, the
rekeyed node's history starts afresh — the old key's trail ends, the new
key's begins. That is the honest reading of "identity changed". `rekey`
makes a commit of its own, so commit or discard other changes, or finish a
merge, first. How to write a key, and one of several properties, is under
[plumbing commands](../reference/cli.md#plumbing-commands).)

### Match-or-create: `MERGE`

The canonical upsert is `MERGE` on a full key pattern: match the node if the
key exists, create it if not, with `ON CREATE SET`/`ON MATCH SET` for the
two outcomes. Run twice, it takes each path in turn:

```console
$ acetone query 'MERGE (h:Host {name: "edge2"}) ON CREATE SET h.region = "us-east", h.os = "linux" ON MATCH SET h.os = "linux-6.9"'
1 node created, 2 properties set
$ acetone query 'MERGE (h:Host {name: "edge2"}) ON CREATE SET h.region = "us-east", h.os = "linux" ON MATCH SET h.os = "linux-6.9"'
1 property set
$ acetone query 'MATCH (h:Host {name: "edge2"}) RETURN h.region, h.os'
┌──────────┬───────────┐
│ h.region │ h.os      │
├──────────┼───────────┤
│ us-east  │ linux-6.9 │
└──────────┴───────────┘
1 row
```

This idempotence is what makes re-imports clean diffs — the
[import chapter](importing.md) leans on it heavily.

### Surrogate keys

Some things have no natural key: a note, a sighting, a comment. For those, a
label can be declared with a **surrogate key**, through
[`schema apply`](../reference/cli.md#acetone-schema-apply):

```json
{"labels": [{"name": "Note", "surrogate": true}]}
```

The key is then one property, `_id`, and acetone makes up its value, a
[ULID](https://github.com/ulid/spec) such as `01KDQ4Y8V3Q5T0JZ6W2M9XN7RB`, when
a node is created without one:

- `CREATE (n:Note {text: "hi"}) RETURN n._id` makes a new `_id` and returns it.
  `MERGE` makes one only when nothing matches.
- `import --label Note` makes one for each row whose `_id` is absent, an empty
  CSV cell or `null`, and says how many. A cell that holds `""` is
  [the empty string](importing.md#an-empty-csv-cell), an `_id` like any other,
  so a file that writes `""` for "nothing" makes all those rows one node.
- An `_id` that you give is kept, whatever its text. In Cypher one that is null
  is refused, since it is more likely an unset parameter.

From then on it is an ordinary key: `SET` cannot change it, `export` writes it,
and an import that has it finds the same node again. `put-node` and the
endpoints of `import --edge` name a node by its key, so they need it too.

What a made-up key cannot do is tell that two things are one. The same note
created on two branches is two nodes after the merge, not a conflict, and a file
without `_id`s that is imported twice makes its nodes twice. If your source
has an identifier of its own, use that as the label's key instead.

## Composite keys and constraints

Part I's labels all have single-property keys. `--key` repeats for a
**composite** key, in order. Let's extend the registry downwards, to network
interfaces — a thing whose natural identity is *which host* plus *which
interface*, and which carries two shape constraints besides: every interface
must record an MTU, and MAC addresses must be unique:

```console
$ acetone declare-label Interface --key host --key name \
    --type host:string --type name:string --require mtu --unique mac
declared label "Interface" key ["host", "name"] types ("host": string, "name": string)
```

A node satisfying all of that goes in without comment:

```console
$ acetone query 'CREATE (:Interface {host: "db1", name: "eth0", mtu: 9000, mac: "02:42:0a:00:00:01"})'
1 node created
```

The constraints are enforced **at write time**. A missing required property:

```console
$ acetone query 'CREATE (:Interface {host: "db1", name: "eth1", mac: "02:42:0a:00:00:02"})'
error: line 1, column 8: node "Interface" ["db1", "eth1"] is missing required property "mtu"
```

Null is no value, so `mtu: null` is refused with the same words. Setting a
property to null leaves it out, in `CREATE` and `SET` and in an import (a
`MERGE` refuses to look for one), and nodes without a unique property never
collide on it. Versions up to 0.7.0 could store a null, and counted it as a
value here. Such a null reads as absent; `declare-label --require` names the
nodes that have one, and `fsck` those that lack what their label requires.
Write a value to repair them.

A duplicated unique property:

```console
$ acetone query 'CREATE (:Interface {host: "db1", name: "eth1", mtu: 1500, mac: "02:42:0a:00:00:01"})'
error: line 1, column 8: UNIQUE "Interface"."mac" value "02:42:0a:00:00:01" shared by 2 nodes: "Interface" ["db1", "eth0"], "Interface" ["db1", "eth1"]
```

And done properly, both pass. Note the composite key working: a second
`eth0` is fine on a *different* host, because the identity is the pair:

```console
$ acetone query 'CREATE (:Interface {host: "db1", name: "eth1", mtu: 1500, mac: "02:42:0a:00:00:02"})'
1 node created
$ acetone query 'CREATE (:Interface {host: "db2", name: "eth0", mtu: 1500, mac: "02:42:0a:00:00:03"})'
1 node created
```

That last command also demonstrates something by *not* failing: the registry
retired host `db2` in the previous chapter, and nothing objected to an
interface claiming `host: "db2"`. A key property is a plain value — **not a
foreign key**. If you want the graph to guarantee the host exists, say it
with an edge, which brings us to relationship types. They must be declared
too (no options — just the name):

```console
$ acetone query 'MATCH (i:Interface {host: "db1", name: "eth0"}), (h:Host {name: "db1"}) CREATE (i)-[:ON_HOST]->(h)'
error: line 1, column 83: unknown relationship type "ON_HOST" — declare it first with `acetone declare-rel-type ON_HOST`
$ acetone declare-rel-type ON_HOST
declared relationship type "ON_HOST"
$ acetone query 'MATCH (i:Interface {host: "db1", name: "eth0"}), (h:Host {name: "db1"}) CREATE (i)-[:ON_HOST]->(h)'
1 relationship created
```

For experimentation and open-vocabulary ingestion there is a sanctioned
fast path: `acetone query --autodeclare` (or the shell's
`:autodeclare on`) lets a **write** coin the relationship type on first
use, appending it to the schema in the same transaction as the data
(ADR-0060). `import` and `put-edge` take `--autodeclare` too. It is off by default, never coins on a read, and refuses
while a merge is unresolved — see the
[CLI reference](../reference/cli.md).

An `ON_HOST` edge *is* referentially guarded: delete the host and the merge
and commit machinery will flag the dangling edge, exactly as in the
[history chapter](history-branch-merge.md).

A node can bear other labels besides its primary one. Declare such a label with
`--no-key`, since the primary label's key already identifies the node, and give
it in a query or with `import --labels`:

<!-- verify
cd /srv; acetone init audited; cd audited
acetone declare-label Host --key name --type name:string
-->

```console
$ acetone declare-label Audited --no-key --require owner
declared label "Audited" with no key
$ acetone query "CREATE (:Host:Audited {name: 'db1', owner: 'ann'})"
1 node created
$ acetone query "MATCH (h:Host {name: 'db1'}) REMOVE h:Audited"
1 label removed
$ acetone query "MATCH (h:Host {name: 'db1'}) SET h:Audited"
1 label added
```

<!-- verify
cd /srv/registry
-->

No node can have such a label alone. Import also takes one with a key of its own
as a further label; `CREATE` and `SET` do not, because it would be unclear which
key identifies the node.

The constraints and [types](#property-types) of each label hold for the node too,
and a refusal names the label:

```text
node "Host" ["db1"] is missing required property "owner", required by its label "Audited"
```

Only the *key* of a secondary label asks nothing of the node. To change a
property that is part of that key, match the node by its primary label. A match
by that key finds every node with the values, whichever of its labels has the
key. `UNIQUE` compares all the nodes that bear the label, so on a large graph
give the property an [index](#indexes): without one, each save that writes such a
value reads through all the nodes.

## Property types

`--require` says a property must be *there*; `--type` says what it must *be*.
It takes `<property>:<type>`, repeats, and accepts `bool`, `int`, `float`,
`string`, `bytes`, `date`, `time`, `datetime`, `duration` and `list`:

```console
$ acetone declare-label Interface --key host --key name \
    --type host:string --type name:string --type mtu:int --type mac:string \
    --require mtu --unique mac
declared label "Interface" key ["host", "name"] types ("host": string, "mac": string, "mtu": int, "name": string)
```

`acetone schema` shows what a label declares:

```console
$ acetone schema
Labels
…
  "Interface"  key ("host", "name")  types ("host": string, "mac": string, "mtu": int, "name": string)  required ("mtu")  unique ("mac")
…
```

Types are enforced at write time, like the other constraints. An MTU that
arrives as a string — the classic shape of a bad CSV column or a JSON field
that lost its quoting rules — is refused rather than stored:

```console
$ acetone query 'CREATE (:Interface {host: "db1", name: "eth2", mtu: "9000", mac: "02:42:0a:00:00:04"})'
error: line 1, column 8: node "Interface" ["db1", "eth2"] property "mtu" is declared int but holds a string value
```

Index seeks rely on this: a value that contradicts the declared type would make
a seek return too few rows. Write a value of the declared type, or declare the
property again with another.

A property that is absent, which null means too, satisfies any declared type —
presence is `--require`'s business, not the type's. And as with the other
constraints, declaring a type over data that already contradicts it is
refused with the offending nodes named, so backfill comes first.

Declaring types does **not** close the label's shape (ADR-0070):
properties outside the declaration remain legal everywhere — `CREATE`,
`MATCH` and `MERGE` map literals, `SET`, and the plumbing commands all
behave identically. `CREATE (:Interface {host: "db1", name: "eth2",
mtu: 1500, speed: 10})` succeeds with `speed` undeclared; the declared types
constrain only the properties they name. What you get instead of a
refusal is a typo advisory on stderr: on a label that *has* declared
types, an off-catalogue name is likelier a mistake than a deliberate
extension, so the query is accepted and a note follows — misspell the
declared `mtu` as `mtuu` and it reads `note: property is not among the
label's declared types: "Interface"."mtuu" (did you mean "mtu"?)`. The
did-you-mean draws on the declared set (key, typed, `--require` and
`--unique` properties alike); a wholly novel name like `speed` is noted
without a suggestion. Advisories never change rows or exit status.

### Why this is not just tidiness

A declared type is the reason an index can serve an equality match on a
string at all.

Some values — `bytes` and the temporal types — are stored in one form but
*compare* equal to their text rendering when a query looks at them. So when
you write `MATCH (i:Interface {mac: "02:42:0a:00:00:01"})`, acetone cannot
know from the pin alone whether a matching node holds that string or a
`bytes` value that merely renders as it. Probing the index for the string
would miss the second kind — and a seek that returns *fewer* rows than the
equivalent scan is the one failure a query engine must never have.

Without a declared type, acetone resolves that safely and pessimistically: it
declines the index and scans. Correct, and as slow as having no index.
Declare `mac` a `string` and the ambiguity is gone, so the seek is taken.

**This applies to key properties too, and there it matters most.** Looking a
node up by its own identity — `MATCH (h:Host {hostname: "db1"})` — faces the
same ambiguity, and resolves it the same pessimistic way: without a declared
type on `hostname`, the most valuable lookup in the database reads every node
of that label. So type your key properties:

<!-- verify
cd /srv; acetone init typed; cd typed
-->

```console
$ acetone declare-label Host --key hostname --type hostname:string
declared label "Host" key ["hostname"] types ("hostname": string)
```

<!-- verify
cd /srv/registry
-->

On a 110,200-node registry graph that turns a point lookup from 240.9 ms — a
full scan — into 0.25 ms.

That is also why the type is enforced rather than advisory. The planner
trusts the declaration; enforcement is what makes the trust sound.

### Two places that trust is qualified

**While a merge is unfinished, declarations are not trusted.** A merge can
combine one branch's declaration with the other branch's data, and the
merged workspace is queryable before you commit it. In that state a
declaration may be false of the data beside it, so seeks that would depend on
one fall back to scanning until the merge completes or you abort it. Queries
stay correct and get slower; that is the right way round, because a merge in
progress is exactly when you are querying to decide how to resolve.

**A label with a value that contradicts it is not trusted.** Until 0.4.0 a type
could be declared over data that contradicted it, by the library, and nothing
objected. Such a value is still there in a graph from that time. acetone knows
which labels have one, and scans for a text value in those rather than miss it.
Queries on them are right, and slower. `fsck` names the values:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone fsck
[advisory] workspace refs/worktree/acetone/workspace / nodes: node "Host" ["db1"] property "os" is declared int but holds a string value
fsck: 0 error(s), 1 advisory(ies)
```

Correct the values, or declare the type that they have. Both are ordinary writes,
and lookups on the label are back when the last one is mended.

The same goes for a label with [a node that contradicts its
key](#a-node-that-contradicts-its-key). It is scanned for any value of its key, and so is
a label with an index on one of those key properties.

The words are those of the write-time refusal quoted earlier, but this value is
already stored.

A graph written by 0.7.0 or earlier does not record which labels these are, so a
query that looks up a text value there first reads every node: about a quarter of
a second at 200,000. One that looks up a number by a key property takes less than a
tenth. The first change you make with this version records it, and
lookups cost nothing extra from then on. If you have nothing to change, an empty
commit does it (`acetone reindex` does not):

<!-- verify: skip: only a graph that acetone 0.7.0 or earlier wrote needs this; acetone's own tests cover it -->

```console
$ acetone commit --allow-empty -m "Record storage format 2"
```

Commits made before that keep the cost when you query them with `--at`.

### A key has a type

Every property of a key needs a type. Without one, `1`, `1.0` and `"1"` would name
three nodes, though a query takes the first two for one value:

```console
$ acetone declare-label Rack --key id
error: saving workspace: label "Rack" needs a type for every property of its key: declare what "id" holds (`--type 'id:<type>'`, or "types" in a schema document; types are bool, int, float, string, bytes, date, time, datetime, duration, list)
```

Up to 0.7.0 a key could be declared without one. Such a label still reads and
takes writes as it did, and an export that has it still imports. It needs its type
when you next change its declaration, and the error then names the type that
takes what is stored. `fsck` lists the ones you have, in the workspace and on
each branch, with the command to run:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone fsck
[advisory] workspace refs/worktree/acetone/workspace / schema: label "Host" gives no type to "name" in its key; declare it with `acetone declare-label Host --key name --type name:string`
fsck: 0 error(s), 1 advisory(ies)
```

Run it, then commit. Branches that hold the same graph are named once, so run
`fsck` again afterwards: it names the next one that needs it. This changes the schema and no node, so no key and no older
commit is rewritten. Two cases need a step first:

- **The key holds values of several types**, such as text and numbers: the advisory
  says which. Commit, `acetone rekey` the nodes of one type, then declare.
- **The key is to be a float and there are nodes `1` and `1.0`**: they would become
  one, so the declaration is refused and names them. A match on `{id: 1}` finds
  both, and so does `WHERE n.id = 1.0`. Copy what you need from the integer's node
  to the other, then delete it by its text:
  `MATCH (n:Sensor) WHERE toString(n.id) = '1' DETACH DELETE n`.

### Integers in a float property

A `float` property stores floats: write `1` to it, by a query, a command, an
import or the library, and it holds `1.0`. This matters most in a key, where `1`
and `1.0` then name one node. An integer that no float equals, such as
9007199254740993, is refused; if you have such keys, declare them `int`.

Up to 0.7.0 a query stored the integer, and you can still declare `float` for a
property that has integers. Reads and writes find them by either number, but
they print and export as integers. `fsck` lists them:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone fsck
[advisory] workspace refs/worktree/acetone/workspace / nodes: node "Sensor" [1] property "id" is declared float but holds the integer 1; rekey it to the float
[advisory] workspace refs/worktree/acetone/workspace / nodes: node "Sensor" [1] property "x" is declared float but holds the integer 5; set it again
fsck: 0 error(s), 2 advisory(ies)
```

- **A property**: set it to itself, `MATCH (n:Sensor) SET n.x = n.x`.
- **A key**: commit, then `acetone rekey Sensor 1 1 -m "a float key"` for each
  node. A key of several properties is a list,
  `acetone rekey Reading '["web1", 1]' '["web1", 1]' -m "a float key"`.
- **A discriminator**: delete the relationship and create it again with the
  same properties.

- **An integer that no float equals**: give the property another value, or
  declare it `int`. Until then acetone refuses to change that node or
  relationship in any other way. In a key it does not stand in the way.

If `rekey` says that a node with that key already exists, there are two nodes, `1`
and `1.0`. A match on `{id: 1}` finds both; `get-node Sensor 1` and
`get-node Sensor 1.0` show each. Copy what you need from one to the other, then
delete it: `MATCH (n:Sensor) WHERE toString(n.id) = '1' DETACH DELETE n`.

### A node that contradicts its key

A node's key values live in its key, and its other properties beside it. Up to
0.7.0, `put-node` followed by `declare-label` could leave a node that held one
of its key properties a second time, with another value. Such a node answers to
two names: `h.name` reads the value held beside the key, and `h` in a
relationship or `get-node` goes by the key. A write that keeps the disagreement
is now refused, and `fsck` names the nodes that have it:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone fsck
[advisory] workspace refs/worktree/acetone/workspace / nodes: node contradicts its label's key: "Host" ["db1"] holds "name" = "db01" beside it; replace the node
fsck: 0 error(s), 1 advisory(ies)
```

A null counts as another value, though a query reads it as absent and shows the
key's. A key with more or fewer values than the label declares is named too.

If the node's key has as many values as the label's key has properties,
`put-node` replaces the node and keeps its relationships. Give it every property the node
should have, as it also drops those you leave out and the node's secondary
labels:

<!-- verify
cp -a /srv/registry /srv/kept
-->

```console
$ acetone put-node Host '"db1"' --prop 'os="linux"'
put node "Host" ["db1"]
```

<!-- verify
cd /srv; rm -rf registry; mv kept registry; cd registry
-->

Otherwise delete the node in a query, then create it and its relationships
again. A query sees what the node holds, not its key: here `h.name` is `db01`.
A key with fewer values than the label's reads as null for the ones it lacks,
unless the node holds that property beside its key, so list by a value the key
does have. One with more reads as if it stopped at the label's last. Another node may
really have the key this one seems to have, and a query finds both, so list first:

```console
$ acetone query 'MATCH (h:Host) WHERE h.name = "db01" RETURN h'
┌───┐
│ h │
├───┤
└───┘
0 rows
```

(In this graph no node is wrong, so the list is empty.)

If the list has more than one node, add a property that only the wrong one has. Then
put `DETACH DELETE h` in place of `RETURN h` and change nothing else. If no
property tells them apart, that deletes them all: create each again. A commit
that holds such a node keeps it, and `fsck` goes on naming that commit.

### A relationship type that nothing declares

Up to 0.7.0, `import` and `put-edge` stored a relationship whose type was not
declared, and so did a merge of a branch that renamed a type with one that had
added a relationship of the old one. An untyped match finds it, but no pattern
can name its type. `fsck` names each such type:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone fsck
[advisory] workspace refs/worktree/acetone/workspace / edges_fwd: 2 relationship(s) have the type "ON_RACK", which the schema does not declare; declare it with `acetone declare-rel-type ON_RACK`
fsck: 0 error(s), 1 advisory(ies)
```

Declare the type, or, if the name is an old or a misspelt one, move the
relationships to the right type: `acetone rename-rel-type ON_RACK IN_RACK
-m "..."`, with `--merge` if the same nodes are already joined by one of that
type.

A merge now stops on each such relationship instead, with a `rel-undeclared-type`
conflict. Declare the old type again, or delete the relationship, then commit the
merge. If you declared it, run `acetone rename-rel-type` once more afterwards. To
delete it, match any type and compare the name, as a pattern cannot name a type
that is not declared:

<!-- verify: skip: only acetone 0.7.0 or earlier stores this; acetone's own tests cover it -->

```console
$ acetone query 'MATCH ()-[r]->() WHERE type(r) = "ON_RACK" DELETE r'
…
```

### How large a node may be

All of a node's properties together, with its secondary labels, may take up to
8 MiB as stored. So may the properties of a relationship. A key may take up to
1 MiB: a relationship's holds the keys of both its nodes, and an index entry
holds the indexed values and the node's key. A secondary label and the key of
the node that bears it come under that limit together too. A write that goes over is refused,
and the error names the largest property:

```text
node "Doc" ["guide"] is too large to store: its labels and properties together take 9437197 bytes, and the limit is 8388608 (8 MiB). The largest part is property "body"
```

Keep a large document outside the graph, and store where it is.

A merge can go over the limit when each branch added a large property to one
node. It is refused and changes nothing: shorten one of them on either branch,
commit, and merge again.

Versions up to 0.7.0 had no limit. A larger value that one of them stored can
still be read, and other writes and merges go on around it. The next change to
that node must bring it within the limit, and so must a merge in which each
branch added something to that node. `resolve` may refuse such a node for the same
reason. Take the other side, or `SET` the conflicted property and a shorter large one in
one query.

## Changing schema on a populated graph

Schema declarations are ordinary workspace writes: they take effect
immediately, travel through `commit`, `diff` and `merge` like data, and are
versioned with everything else. Three rules govern changing them once data
exists.

**1. A populated label's key cannot change.** Identity is immutable at the
label level too:

```console
$ acetone declare-label Host --key serial --type serial:string
error: saving workspace: cannot change the key of label "Host": nodes already exist under its current key (node identity is immutable — redeclare before adding data, or use migrate)
```

A merge is held to the same rule. If one branch redeclares the key of a label
it has no nodes of, while another branch adds nodes under the old key, the merge
stops with a `stale-key` conflict for each of those nodes. `CALL
acetone.conflicts()` gives the key now declared in `base` and the one the node
was written under in `ours`.

The merged workspace already reads these nodes under the new key, so a query
shows an old key value under the new name, and in place of a property of that
name. Before you delete a node, take its old key values from the `key` column,
where they stand in the order of the names in `ours`. To see its other
properties and its relationships as they were, query the branch that has it
with `--at`. Then `DETACH DELETE` it, commit the merge, and create it again
under the new key. If the label now has no key (`base` is an empty list), create
it under another label that has one. If you would rather keep the old key, run
`acetone merge --abort` and declare it again on the other branch first.

**2. Redeclaring a label replaces its whole constraint set.** `declare-label`
is declarative, not additive: the label's constraints become exactly what the
latest declaration says. To add a constraint, restate the existing ones
alongside it; a declaration that omits them drops them.

**3. Retrofitted constraints are validated against the existing data.** A
constraint declared over data that already violates it is refused outright,
with every violating node named — it does not become a landmine that
detonates on the next unrelated write. Watch what happens when we require a
`slack` property of teams that do not have one:

```console
$ acetone declare-label Team --key name --type name:string --type oncall:string \
    --type slack:string --require slack
error: cannot declare label "Team": existing data violates the declared constraints: 3 constraint violations:
  node "Team" ["payments"] is missing required property "slack"
  node "Team" ["platform"] is missing required property "slack"
  node "Team" ["web"] is missing required property "slack"
```

The schema is unchanged — the refusal staged nothing — so ordinary writes
carry on as before. The error is the to-do list: **backfill first, declare
after**. Supply the property, and the same declaration is accepted:

```console
$ acetone query 'MATCH (t:Team) SET t.slack = t.oncall'
3 properties set
note: property is not among the label's declared types: "Team"."slack" — accepted (declared types do not close a label's shape, ADR-0070), but check for a typo.
$ acetone declare-label Team --key name --type name:string --type oncall:string \
    --type slack:string --require slack
declared label "Team" key ["name"] types ("name": string, "oncall": string, "slack": string)
```

(`--unique` retrofits are validated the same way: a duplicated value among
existing nodes is refused with the colliding nodes named.) Here we drop the
experiment, which also demonstrates rule 2 — restating the label without
`--require slack` removes the constraint:

```console
$ acetone declare-label Team --key name --type name:string --type oncall:string
declared label "Team" key ["name"] types ("name": string, "oncall": string)
```

## Indexes

A declared index accelerates equality lookups on a property — Part I's
`host_by_region` is one. `--property` repeats for a **composite** index over
an ordered tuple of properties. Declare one for the new label, and a
composite one for hosts:

```console
$ acetone declare-index if_by_mac --label Interface --property mac
declared index "if_by_mac" on "Interface"("mac")
$ acetone declare-index host_by_region_os --label Host --property region --property os
declared index "host_by_region_os" on "Host"("region", "os")
```

Nothing about your queries changes — the planner simply uses an index when
one covers the predicate:

```console
$ acetone query 'MATCH (h:Host {region: "eu-west", os: "linux"}) RETURN h.name ORDER BY h.name'
┌────────┐
│ h.name │
├────────┤
│ app1   │
│ app3   │
│ db1    │
└────────┘
3 rows
```

Indexes are **derived data**: built from the nodes map at declaration time,
maintained transactionally with every write thereafter, and — by another
load-bearing invariant — exactly reproducible from their sources.
`acetone reindex` rebuilds every declared index, and the reverse edge map and
the map of secondary labels, which are derived in the same way, and the
[list of labels that a node contradicts](#two-places-that-trust-is-qualified). It must produce byte-identical results; it
is a no-op on a healthy repository and
[the repair](../recovery/runbook.md#a-wrong-index-or-reverse-edge-map) when
`fsck` reports that one is wrong:

```console
$ acetone reindex
reindexed
```

Two small print items: indexes are null- and NaN-blind (a node without the
property simply is not in the index), and equality is what they serve —
range queries fall back to scans in this release.

An indexed property cannot hold a list nested about 128 deep, because an index
entry has no room for it. acetone refuses the write, or the index declaration
if the value is already stored, and names the node. An indexed value also counts
towards the 1 MiB that [a key may take](#how-large-a-node-may-be), so do not index
long text.

## Schema is versioned too

Because schema lives in the same commits as data, history queries resolve
against the schema *of the version being queried*. Ask a time-travelled
question about a label that did not exist then, and it is not "zero rows" —
it is not a label at all:

```console
$ acetone query --at refs/tags/inventory-v1 'MATCH (i:Interface) RETURN count(i)'
error: line 1, column 7: unknown label "Interface" (not declared in the schema) — declare it first, e.g. `acetone declare-label Interface --key <property> --type <property>:<type>`, or with `--no-key` for a label that nodes bear beside another
```

(`acetone schema` takes `--at` too, printing the declarations of exactly
that version. The `schema entries` count in `acetone status` is a quick
check of how many declarations a version carries.)

Everything this chapter added is still sitting in the workspace; seal it:

```console
$ acetone status
On branch main
HEAD: 1487065ec7ecaa45297ca5cb0cc333fc6e1ef672
workspace: dirty
nodes: 16, edges: 15, schema entries: 11
$ acetone commit -m "interface inventory: schema and first entries"
committed 9a85a178c76bf71268ece2e6e327ed470f5af9e2
$ acetone schema
Labels
  "Host"       key ("name")  types ("name": string, "os": string, "region": string)
  "Interface"  key ("host", "name")  types ("host": string, "mac": string, "mtu": int, "name": string)  required ("mtu")  unique ("mac")
  "Service"    key ("name")  types ("name": string, "tier": string, "version": string)  required ("tier")
  "Team"       key ("name")  types ("name": string, "oncall": string)
Relationship types
  "DEPENDS_ON"
  "ON_HOST"
  "OWNS"
  "RUNS_ON"
Indexes
  "host_by_region"     on "Host" ("region")
  "host_by_region_os"  on "Host" ("region", "os")
  "if_by_mac"          on "Interface" ("mac")
```

The registry now has eleven schema entries and its first sub-host inventory.
Next: keeping the repository itself healthy, in
[maintenance and migration](maintenance-and-migration.md).
