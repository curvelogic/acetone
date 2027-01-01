# Changelog

All notable changes to acetone are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and acetone follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html) from 0.1.

The section for each released version below **is** that GitHub release's notes
(the `Release` workflow reads it verbatim), so keep entries human-readable and
summarised: group related work, say what changed and why it matters, and leave
the commit-by-commit detail to git history. Add new entries under
`[Unreleased]` as work merges; move them under a new version heading when a
release is cut. (One extractor caveat: don't begin an entry line with a
reference-style link definition — `[label]: url` at column 0 — as the release
workflow reads that as the end of the section. Inline `[text](url)` links are
fine.)

## [Unreleased]

### Added

- **A limit on the memory a query holds** (ADR-0087):
  `QueryLimits::max_memory_bytes`, 4 GiB by default, with
  `with_max_memory_bytes` to change it. It counts what the query's rows,
  values and pending changes hold at one moment, the index entries a write
  adds and removes included, by a fixed estimate, so a query meets it at the
  same point on every machine.

- **`MERGE` takes a relationship with no direction** (acetone-ujss.5).
  `MERGE (a)-[:R]-(b)` matches one either way round, and creates one from left
  to right if there is none, as openCypher defines.

- **`CALL acetone.diff` names what changed** (acetone-6jxh). A new last column,
  `entity`, holds the changed node or relationship as typed fields, as in
  `acetone.conflicts`, where a relationship had only its display text in `key`.
  A script that does not name the columns in `YIELD` sees one more.
  Library: `Snapshot::get_edge` and `ConflictBase::edge_property`.

- **A label can be declared with no key** (acetone-5ji3.2, ADR-0133), so a
  query can give a node a second label: after `declare-label Audited --no-key`,
  `CREATE (:Host:Audited {…})`, `SET n:Audited` and `REMOVE n:Audited` work. They
  were refused, as a label had to have a key and a node can have only one that
  does. In a schema document, give `"key": []`. A graph that uses it can be read
  only by an acetone with this change. Library: `LabelDef::keyless` and
  `is_keyless`; `LabelDef::key` is empty for such a label.

- **Import makes keys for a `KEY SURROGATE` label** (acetone-3r0z.5, ADR-0124).
  A row whose `_id` is absent, an empty CSV cell or null was refused as
  "missing key property"; it now makes a new node with a new ULID, as `CREATE`
  does, and the summary says how many did. An `_id` that is given is kept, as
  before. What to do: if you import the same source more than once, give it an
  `_id` column, or each run makes its nodes again. The manual has a new section
  on surrogate keys. Library: `ImportOutcome::Committed` gains `minted`, so a
  pattern that lists every field needs it or `..`; the daemon's `import` reply
  has it too.

- **`SET` and `REMOVE` take a target in parentheses** (acetone-2ck.12), as in
  `SET (n).name = 'x'`.

- **The library can be used from the crate root alone** (acetone-smvq.8,
  ADR-0145). `acetone-core` now exports every type that its frozen methods use,
  raw storage aside: the schema (`SchemaEntry`, `LabelDef`, `PropertyType`, …),
  `Signature`, diffs, merge outcomes and conflicts, `ChunkParams`, and what
  errors carry. `fsck` and `fsck_path` are there too. These names are now
  covered by `STABILITY.md`. The old paths through `acetone_core::model` and the
  other modules still work.

- **A store counts its chunks** (acetone-1qw, ADR-0134). Library:
  `GitStore::chunks_read` and `GitStore::chunks_written` give how many a handle
  has fetched and stored, a measure of cost that is the same on every machine.

### Changed

- **Saving or committing one change no longer slows down as the graph grows**
  (acetone-taf, ADR-0099). At 400,000 nodes a commit took 78 ms and now takes
  4 ms, and a `put-node` went from 10 ms to 5 ms: about the same as on an empty
  graph. The `README.md` in a commit's tree no longer says how many nodes and
  relationships the version has, which took a scan of both; use `MATCH (n)
  RETURN count(n)`. Existing commits keep theirs, through `migrate` too. If
  `fsck` finds a workspace chunk that is not anchored, `reindex` now repairs it;
  a save may not. Format impact: none. Library: new
  `acetone_prolly::chunk_set_change`, `NewCommit::anchor_tree`,
  `GitStore::commit_summary`, and `AnchorTree` with the `GitStore` methods that
  make one.

- **Breaking: new commits have storage format 2** (acetone-5ji3.1, ADR-0132).
  acetone 0.7.0 and earlier cannot read a commit or a workspace that 0.8.0 has
  written: they stop with `unsupported format version 2`. Existing commits are
  read as they are and keep their hashes, and nothing needs migrating. Format 2
  has the contents of format 1, a map of secondary labels (ADR-0139) and a list
  of labels that a node contradicts (ADR-0141), and lets later releases add to a
  schema definition without a new format. **What to do:** upgrade everyone who shares a graph, daemons and scripts too, before
  anyone commits to it with 0.8.0. A plain
  `acetone migrate`, which used to change no hash in a sound repository, now
  brings a history in format 1 to format 2, so its commits get new hashes: run it
  only if you want that. Library: `FORMAT_VERSION` is 2, and
  `ManifestDecodeError` and `SchemaError` gain `UnknownField`.

- **Breaking: every property of a key needs a type** (acetone-5ji3.3, ADR-0136).
  `declare-label Sensor --key id` is refused: say `--type id:int`, or give `types`
  in a schema document. Without a type, `1` and `1.0` were two nodes, though a
  query takes them for one value. Nothing stored changes: a label declared without
  one still reads and takes writes, and old exports still import. It needs its type
  when its declaration next changes. **What to do:** add the types to scripts and
  schema documents that declare a key; the error suggests each from what is stored.
  Then run `fsck`, which lists the labels in your workspace and branches that have
  none, with the command to run for each. It names branches that hold the same
  graph once, so run it again after a repair. A key cannot be declared `float` while
  nodes `1` and `1.0` both exist; the error names them. Format impact: none.
  Library: `put_schema` takes such a label, and saving refuses it with
  `GraphError::UntypedKey` or `KeysBecomeEqual`; `Snapshot::check_key_types` asks
  in advance, and `FindingKind` gains `UntypedKey`.

- **Breaking: null is no value** (acetone-h7j3, ADR-0061, ADR-0112). `CREATE`,
  `MERGE`, import and the library's `put_node` and `put_edge` now leave out a
  property given as null, as `SET` did; they used to store the null. `REQUIRE`
  takes only a value, and two nulls no longer collide under `UNIQUE`. The rest
  of the statement sees the property as absent, in `keys()` for example. A null
  already stored reads as absent, in queries and exports too, and goes when its
  node or relationship is next written. **What to do:** run `fsck`: it names
  the nodes that have null for a required property. Give each a value. The first
  import of a source with nulls may make one commit that only drops them.
  Format impact: none.

- **Breaking: a relationship type cannot be declared with a required property**
  (acetone-7qw.23, ADR-0121). Nothing ever enforced one. `schema apply`, the
  daemon's `schema-apply`, an import of a whole-graph export and the library's
  `put_schema` now refuse it. A schema that already has one still reads, and
  `acetone schema` marks it as not enforced. **What to do:** take `required`
  out of the relationship types of your schema documents, and out of the
  manifest of an export you want to import. Library: new
  `GraphError::RequiredOnRelType` and `constraints::check_rel_type_def`.
  Format impact: none.

- **Breaking: a `float` property stores floats, and `1` equals `1.0` under
  `UNIQUE`** (acetone-3r0z.1, acetone-3r0z.2, ADR-0116). A query or a library
  call that wrote `1` to a property, key or discriminator declared `float`
  stored the integer, so `CREATE (:N {id: 1})` and `CREATE (:N {id: 1.0})` made
  two nodes. They now name one, and an integer that no float equals is refused. If one is
  already in such a property, its node or relationship cannot be changed until
  the property has another value or is declared `int`.
  `UNIQUE` takes `1` and `1.0` for one value, whatever type is declared, as
  `DISTINCT` does. `acetone.blame` finds a float key by either number, and takes
  a float. **What to do:** run `fsck`. It lists integers stored in float
  properties, which are still found by either number, and values that now
  collide. The manual gives the
  [repair](docs/manual/src/working/schema-and-indexes.md#integers-in-a-float-property).
  Library: new `PropertyType::stored_form`, `coerce::equal_number`,
  `keys::equality_key`, `Snapshot::stored_node_keys` and
  `GraphError::InexactFloat`. Format impact: none.

- **A merge is no longer lost when another worktree of a co-tenant graph
  checks out the merged branch** (acetone-dxhx.17, ADR-0089). The worktrees
  share one `HEAD`. If the merge had been settled for the other side, the next
  write and `commit` in its worktree landed on the merged branch as an ordinary
  commit, and the merge was dropped without a word. `commit` now refuses.
  **What to do:** check out the branch the merge began on, in the worktree that
  moved, then commit.
  Meanwhile `resolve --all-ours` and `acetone.conflicts` take "ours" from the
  branch the merge began on, not from the one checked out. Format impact: none.

- **Breaking: an integer and a float compare exactly** (acetone-7qw.18, ADR-0122).
  `9007199254740993 = 9007199254740992.0` was true, because the integer was
  rounded first; it is now false, and `<`, `IN`, `ORDER BY`, `min` and `max`
  follow, as `DISTINCT` already did. Numbers up to 2^53 compare as before. A
  key or index lookup of a float past 2^53 no longer scans the label. **What to
  do:** in a query or a parameter, write an integer past 2^53 as an integer, not
  as a float such as `9007199254740992.0`, or it finds only the integer that is
  exactly that. Format impact: none.

- **Following relationships, importing them and merging are faster**
  (acetone-yljb.11, ADR-0125). An open repository now keeps up to 32 MiB of what
  it has read in memory, so a lookup by key no longer reads the same data from
  disk each time. On a graph of 200,000 nodes, following 300,000 relationships
  took 54 s and takes 8 s, and importing 60,000 took 13 s and takes 1.8 s. A
  merge no longer compares a map that only one side changed. Format impact: none.

- **The markdown change report puts everything from the graph in code
  spans** (ADR-0091): names, keys, values and commit subjects, with
  invisible characters in names escaped. **What to do:** a script that
  reads the markdown should read `report --json` instead, which has not
  changed.

- **CSV for a spreadsheet marks formulas as text.** `query --format csv` gives
  text that starts with `=`, `+`, `-` or `@` a leading apostrophe, unless it
  is a number. `export --format csv` still writes the exact text; its new
  `--spreadsheet` option does the same as `query`. Open either with the comma
  as the only separator. JSON exports write
  direction-changing characters as `\uXXXX`, which reads back the same.

- **The text of a commit message may not set an `Acetone-…` trailer.** Those
  record where imported data came from; give one with `commit --trailer`.
  Other trailers, such as `Signed-off-by:`, work as before. `commit`, `merge`,
  `import`, `rekey` and `rename-rel-type` now check the message before they
  change anything, so a refused one, an empty one included, leaves the
  workspace as it was.

- **`schema apply` reads at most 16 MiB**, as the daemon already did.

- **Breaking: a node, a relationship and a key have a size limit**
  (acetone-5ji3.4, ADR-0137). All of a node's properties together may take 8 MiB as
  stored, and so may a relationship's; a key may take 1 MiB. An indexed value
  counts as a key. Before, two large nodes could each be stored alone and fail
  together, with an error that named neither. A write, an import, a new index or a
  merge that goes over is refused, and the error names the largest property. Larger
  values stored already stay readable, and other writes and merges go on around
  them. **What to do:** keep large documents outside the graph and store where they
  are, and do not index long text. Format impact: none. Library:
  `GraphError::TooLarge`, `TooLarge` and `LargeEntry`, and
  `acetone_model::MAX_ENTRY_KEY_BYTES` and `MAX_ENTRY_VALUE_BYTES`.

- **The daemon refuses a request that it cannot follow to the letter**
  (acetone-6dzw.1, ADR-0113). An unknown parameter or field, a value of the
  wrong type, and parameters that contradict each other are now `bad-request`,
  and nothing runs. They were ignored, so `{"dry_run": "true"}` applied the
  schema. A refused `import` or `schema-apply` leaves the connection usable,
  and a frame that is not JSON is answered before the connection closes.
  **What to do:** send only the names in `docs/protocol.md`, and leave out a
  parameter instead of sending `null` (only `author` may be `null`).

- **One of the daemon's queries may hold 1 GiB** (ADR-0108), where the command
  line and the library allow 4 GiB, because the daemon runs several at once. A
  `MATCH` that names a small node meets it at some 400,000 matches, and at
  fewer the more a node holds: about 100,000 for 9 KB of text. 0.7.0 had no
  limit on memory, only one of 100,000 rows. **What to do**
  if a query is refused with `query exceeded the memory resource limit`: match
  less at a time, give no name to a node that is only counted, write in
  batches, or run it with `acetone query`.

- **`CALL` works in a query that writes** (acetone-i8z), as in
  `CALL acetone.log() YIELD subject CREATE (:Note {id: subject})`. It used to
  fail with a message about a provider. A procedure reads what is saved, not
  what the same query has changed so far.

- **Breaking: `acetone fsck` treats a wrong index or reverse edge map as an
  error and exits non-zero** (acetone-i0at.3). Queries answer from these
  maps, so a wrong one gives wrong rows; until now it was only an advisory.
  The check compares whole maps, so it also catches a wrong value or a tree
  that is not in canonical form. A repository that used to pass may now
  fail: `acetone reindex` repairs the workspace, now including the reverse
  edge map, and a no-flag `acetone migrate` repairs versions already
  committed. `reindex` is refused during a merge. Format impact: none.
  Library: `FindingKind::EdgeAsymmetry` and `IndexInconsistency` now carry
  `Severity::Error`, and an asymmetry is always reported against
  `edges_rev`. New: `acetone_prolly::build_sorted`, and
  `acetone_store::ChunkHasher` from `GitStore::chunk_hasher`.

- **`acetone fsck` says what it did not check, names damaged pack files and
  keeps its list short** (acetone-i0at.4). A check that cannot run used to be
  passed over: now an advisory names each check that needs a damaged map, and
  one that fails for another reason is an error. Every pack and pack index is
  first compared with its checksum, so a truncated index is reported as that
  file, not only as missing objects. The first 20 findings of a kind in a map
  are listed and the rest counted, relationships without an end node included;
  the totals, in the daemon's reply too, count them all. A long history is
  quicker to check: 11 to 15% with small records, about half the time with
  larger ones (5,000 nodes, 1,000 commits). Format impact: none.
  **Breaking (library):** `Finding` gains `stands_for`; `FindingKind::PackFile`
  and `Origin::File` are new; a finding of kind `Unverified` can be an error;
  `GitStore::commit_anchors` takes an `AnchorCache` and returns an `AnchorSet`.
  New: `FsckReport::error_count` and `advisory_count`, `GitStore::check_packs`
  and `remembering_reads`, and `acetone_prolly::ChunkWalker`.

- **The daemon serves others while a client is still sending a payload**
  (ADR-0090). Payloads arrive before `schema-apply` and `import` take a
  place among the running requests, and `status` and `schema` answer while
  queries run. A client that reads its reply slowly still holds its place
  until it is done. Large frames share a fixed amount of memory. A client that
  stays below 64 KiB a second, after 30 seconds, is disconnected, and
  `busy` can now answer a request too. **What to do:** collect a slow
  source before importing it over the socket, and retry on `busy`.

- **An error from a `query` on the daemon means that nothing was saved**
  (ADR-0117). A write that returned a row too large for one frame was saved and
  then answered with an error; it is now refused before it is saved. For the
  same reason a request's `id` may take at most 1 KiB, and a merge that stops on
  more conflicts than one frame can list is answered with a `report` error,
  where the connection just closed. An advisory over 1 MiB is cut short: one
  too long for a frame closed the connection too, even after a write was saved.
  **What to do:** return less from a write,
  such as the key alone. Library: `Session::run_checked` lets a caller refuse a
  write's result before it is saved. **Breaking (library):** `QueryError` gains
  `Refused`.

- **A daemon with idle clients stops at once on SIGTERM.** It waited for each
  one, up to 30 seconds. A request in progress is still finished. A connection
  with none in progress is no longer served a last one after the signal.

- **`acetone --graph <NAME> serve` serves the graph it names**, and fails if
  there is none. The flag was ignored, so a repository with several graphs could
  not be served at all.

- **The example Python client covers every verb** and sends a document in pieces
  of 64 KiB, so one larger than a frame works.

- **`serve --socket` refuses a path that holds anything but a socket**, and
  leaves it as it is.

- **A streamed import waits in the repository's git directory**, not in the
  temporary directory.

- **Breaking: the form of a refspec decides what it means** (ADR-0085). A
  full commit hash is always that commit, `HEAD` (or `@`, now accepted) is
  always the current head, and `refs/…` is always that exact path, whatever
  refs a repository holds. A short name that is both a tag and a branch is
  refused, naming the two full paths; it used to mean the tag. **What to
  do:** where a script uses such a name, write `refs/tags/<name>` or
  `refs/heads/<name>`.

- **Breaking: some names are refused for new branches, tags and co-tenant
  graphs.** None may be `HEAD`, `@`, another git `*_HEAD` word or a full
  hash, or start with `-` or `refs/`; a graph also may not take a word
  acetone uses for its own refs, such as `graphs` or `workspace`. Refs and
  graphs that already have such names keep working, and the manual shows how
  to rename them. To attach such a graph in a fresh clone, name it with
  `--graph`.

- **Breaking: `rekey` and `rename-rel-type` refuse uncommitted changes and a
  merge in progress** (acetone-dxhx.6), before writing anything. Their commit
  used to take in whatever else was in the workspace, and a rekey during a
  merge completed it and dropped both sides of a conflict on that node. **What
  to do:** commit, `acetone discard`, or finish the merge first. A rekey to
  the same key, or of a label whose key has several properties, now says so.
  The library's `rekey` no longer changes a node's label. A rekey reads only
  the node's own edges, not every edge. Format impact: none. Library: new
  `GraphError::RekeySameKey`, `RekeyAcrossLabels` and `KeyLengthMismatch`.

- **Breaking: `import` and `put-edge` refuse a relationship type that is not
  declared** (acetone-3r0z.3, ADR-0126), as Cypher does. They used to store the
  relationship, though no query could then name its type. `fsck` names the types
  already stored so. **What to do:** run `acetone declare-rel-type` first, or
  pass the new `--autodeclare`, which declares the type with the data; the
  daemon's `import` takes `autodeclare`. To import an export of a graph that
  `fsck` names, pass it too. Library: new `ImportOptions::autodeclare` and
  `ImportOutcome::Committed::autodeclared`; `put_edge` has not changed. Format
  impact: none.

- **Breaking: `acetone init --co-tenant` refuses a graph name that already
  has branches in the repository** (ADR-0092, acetone-dxhx.3), local or
  remote-tracking. In a clone it used to put an empty graph over the real
  one. **What to do:** run `acetone attach`, or choose another name; to start
  again under the old name, delete its old branches first. `attach` now works
  in a bare or mirror clone too: it adopts the local branches, and puts a
  graph `HEAD` that a mirror clone copied as a commit back on its branch.
  Format impact: none. Library: new `GraphError::GraphBranchesExist`.

- **Breaking: `WHERE` after `WITH DISTINCT`, or after a `WITH` that
  aggregates, reads only what the `WITH` keeps** (acetone-7qw.24), as
  `ORDER BY` already did. `MATCH (n:P) WITH count(*) AS c WHERE n.id = 1
  RETURN c` used to test one arbitrary node of the group and answer with the
  count of all of them; it is now refused as an undefined variable. **What to
  do:** add the value to the `WITH`, or move the test to a `WHERE` before it.
  A long chain of `WITH` clauses also no longer slows down with each clause.

- **Breaking: a number that does not fit is refused, not rounded**
  (ADR-0101). `import` turned a JSON integer past 64 bits into a rounded
  float, so two records could become one node; it rounded a large integer in a
  `float` column, and made `1e999` infinity. Import errors now name the row,
  the column and the value. JSON's `-0` is now the integer 0. CSV, JSON and
  the plumbing commands share one table of what each declared type takes.
  `export --format csv` writes a float with its
  fraction or exponent, `8.0` and not `8`. **What to do:** quote a large JSON
  number to import it as text, or write it with an exponent to import a float.
  Library: `PropertyType::coerce` is the table, and `SourceExtractor` has two
  new methods with defaults.

- **Breaking: the plumbing commands take literals, and keys of several
  properties** (ADR-0114). `put-node --prop b=true --prop f=1.5` stored two
  strings. Keys and `--prop` values are now Cypher literals, as `--param`'s
  are, in `put-node`, `get-node`, `put-edge` (`--disc` too), `rekey` and
  `blame`. A list names a node with a key of several properties, which these
  commands could not reach: `get-node Port '["web1", 8080]'`. `CALL
  acetone.blame` also takes a list, and a key of any type, and uses the key's
  own type: `'7'` used to find the node 7 and never the node '7'. Where an
  earlier version left both 8 and 8.0 under a `float` key, each is found as it
  is written. **What to do:** put text in quotes,
  `get-node Host '"web1"'` and not `get-node Host web1`, which is refused; pass
  `acetone.blame` a number, not text, for a number key; and to store `true`,
  `null` or a decimal number as text, quote it, since these now have their own
  type. Library: new `Snapshot::node_key_spellings`.

- **A match starts from its cheapest node, and lookups take values from
  earlier rows** (ADR-0100). `(a)-[:R]->(b:N {id: 5})` now costs the same as
  the pattern written from `b`, where it used to read every node. A key or
  index lookup serves joins, `IN`, computed values, and batches such as
  `UNWIND $rows AS r MATCH (n:N {id: r.id})`; and it serves a composite key
  or index whose values are partly in the pattern and partly in the `WHERE`.
  Rows without an `ORDER BY` may come in another order. A key that is not
  there still costs a scan of its label, for one key or for one in an `IN`
  list. Library
  (`acetone-cypher`): `IndexHint` now holds `Pin`s, `RangeBound` is gone, and
  `GraphSource` has a new method, `seek_budget`, with a default.

- **Breaking: a pattern reads the variables it names** (acetone-7qw.24), so
  these are refused where the variable is not projected: in `ORDER BY` after
  `DISTINCT` or an aggregation, as in `RETURN DISTINCT m.x AS x ORDER BY
  size([(n)-->(b) | 1])`, and in a returned expression that also aggregates,
  as in `RETURN m.x AS x, size([(n)-->(b) | 1]) + count(*) AS c`. **What to
  do:** project the variable too, here `n`.

- **A `WHERE` applies while its `MATCH` is being searched, and a `LIMIT` stops
  the search** (ADR-0104, acetone-yljb.4). Each condition joined by `AND`
  applies as soon as the match has bound what it reads, so
  `MATCH (a:N), (b:N) WHERE a.x = b.y` no longer holds every pair. A `LIMIT`
  with no `ORDER BY`, `DISTINCT` or aggregate before it ends the match once it
  has its rows, and an error that a later row would have raised is not seen.
  A condition may now be evaluated before one written to its left, so a query
  close to a work limit can in a rare case meet it. **What to do:** put the
  first condition in an earlier `MATCH … WHERE`, or raise the limit.
  Library: `GraphSource` has a new method, `visit_nodes`, with a default.

- **Breaking: the row limit counts only the rows a query returns** (ADR-0104,
  acetone-yljb.6). It counted every set of rows on the way, so the daemon
  refused `MATCH (n:N) RETURN count(n)` over 100,000 nodes. The memory limit
  bounds those rows now. Past its limit the daemon answers with the kind
  `result-too-large`, not `exec`. **What to do:** a client that looks for
  `exec` there should look for the new kind; a caller of the library that used
  `max_result_rows` to bound a query's memory should set `max_memory_bytes`.
  Library: `Governor::row` takes no argument.

- **Query text longer than 1 MiB is refused.** Pass bulk data as parameters,
  which the limit does not count.

- **The time limit covers the whole statement.** `--timeout` and
  `QueryLimits::wall_clock` now start before parsing, and also bound working
  out what a write will save. A write that runs out of time changes nothing.

- **Creating many nodes in one statement takes time in proportion to their
  number**, where it grew with the square of it (acetone-yljb.1).

- **Checking a long query with many pattern comprehensions no longer copies
  every name in scope for each** (acetone-yljb.13). A 789 KB query took 16 s
  before any limit applied.

- **A match on a label no longer decodes every other label's nodes**
  (ADR-0115, acetone-yljb.2). On 200,000 nodes, counting another label's 4
  took 0.59 s and now takes 0.06 s, and with `LIMIT 1` or `list-nodes --label`
  3 ms. Without an `ORDER BY`, a node that bears the label as a secondary one
  now comes after the others. Library: new `Snapshot::nodes_bearing`,
  `Snapshot::nodes_of_label` and `NodeRecord::decode_secondary_labels`.

- **A match on a label reads only the nodes that bear it** (acetone-5ji3.5,
  ADR-0139). Finding those that bear it beside their primary label used to pass
  over every node: to find three of 8,000 now reads 6 chunks, not 227. Each
  version now has a map from secondary label to node, kept by every write,
  checked by `fsck` and rebuilt by `reindex`. A graph with no secondary labels
  is stored as before. **What to do:** nothing. A graph that 0.7.0 wrote gets
  the map with its first change, which reads every node once; versions before
  that are read as they were. A node's key and a secondary label may take up to
  1 MiB together. Format impact: a new field, `secondary_labels`, in the
  manifest of format 2. Library: `Manifest::secondary_labels` and `LabelMap`;
  `Manifest::is_same_graph`, to use in place of `==`, since a version of format
  1 does not have the map; `graph_keys::LabelEntry` and `label_entry_prefix`;
  `acetone_prolly::Cursor`; `MapId::SecondaryLabels`,
  `FindingKind::LabelInconsistency` and `LargeEntry::SecondaryLabel`.

- **Looking up a key that no node has no longer scans the label** (ADR-0120,
  acetone-yljb.7). On 200,000 nodes one such lookup took 0.52 s and now takes
  0.15 s, and 20 in one query took 2.1 s and now take the same 0.15 s; 200
  passed the scan limit. A `MERGE` of a new key gains too. Library:
  `GraphSource::nodes_by_key` may give an empty `Some`, for a key that no node
  has; new `GraphSource::has_key`, with a default.

- **A write no longer loads the whole graph** (ADR-0123, acetone-yljb.8,
  acetone-yljb.9, acetone-yljb.10). On 200,000 nodes and as many relationships,
  setting a property on one node took 1.7 s and now takes 0.01 s. Lookups also
  see what the statement itself has changed, where they used to scan: merging
  10,000 new keys into 50,000 nodes met the scan limit and now takes 0.6 s. A
  statement that touches most of a graph loads it once that is cheaper: setting
  a property on all 200,000 nodes takes about three fifths longer than before,
  and no statement should take over twice as long. A write
  that finds nodes by a range with a list as its bound, over an indexed
  property, no longer misses lists whose numbers are of another type:
  `n.v >= [1.0, 2]` missed `[1, 2]`.
  Library: new `GraphSource::key_names`, with a default,
  `Snapshot::estimate_edges` and `Snapshot::stored_edge_keys`.

- **Breaking: every save enforces the declared constraints** (ADR-0129,
  acetone-7qw.25). `Transaction::save` and `commit` now refuse a missing
  required property, a duplicate `UNIQUE` value and a new relationship without
  its type's discriminator, for library callers as for Cypher and the commands,
  and do it under the writer lock, so that two writers cannot slip a breach
  past each other. A save answers for what it writes and what it newly declares;
  a breach stored before stops no unrelated write. Refusals read alike
  everywhere, and name up to 20 of the nodes that share a `UNIQUE` value:
  `node "Host" ["db1"] property "cores" is declared int but holds a string
  value`. Declaring a label again no longer raises constraints it already had
  (`fsck` lists what breaches them). **What to do:** a
  program that must store a breach, to build or mend a graph, calls the new
  `Transaction::save_unchecked`, which still enforces declared types and keys;
  a script that reads these messages needs the new words; and a node that
  breaches a constraint already must be mended before `rekey`, or in the next
  write to it. Library, breaking:
  `GraphError::Constraints` replaces `PropertyTypeViolation` and
  `EdgePropertyTypeViolation`; `PersistError::Constraints` replaces
  `MissingRequired`, `UniqueViolation`, `WrongType` and `RelWrongType`;
  `ConstraintViolation` is `#[non_exhaustive]` and covers relationships;
  `constraints::check_label` and `check_upsert` are gone, as the save does their
  work. New:
  `Transaction::set_deadline`, and `GraphError::DeadlinePassed` for a save that
  runs past it. Format impact: none.

- **Breaking: a node answers to every label it bears** (acetone-3r0z.4,
  ADR-0130). `REQUIRE`, `UNIQUE` and declared types held only for the nodes whose
  primary label declared them. They now hold for a node with the label as a
  secondary one too, as `import --labels` stores: in every write, in an import,
  in a merge, when they are declared, and in `fsck`. A refusal names the label:
  `node "Host" ["db1"] is missing required property "owner", required by its
  label "Audited"`. The key of a secondary label still asks nothing. Import
  converts a value to the type that a row's labels declare, if they agree.
  Cypher can now change a stored node that has two labels with keys, which it
  refused as ambiguous. A save that writes a `UNIQUE` value with no index, and a
  new declaration, now read through all the nodes and not one label's.
  **What to do:** if you use secondary labels, run `fsck`, which names the nodes
  that breach a rule of one, and correct them with `SET`, in a query that matches
  the node by its primary label (matched by another, that label's key properties
  cannot be set); nothing else is stopped by them. Give a `UNIQUE` property of a large graph an index. Library, breaking:
  `ConstraintViolation::MissingRequired` and `WrongType` gain `label`. New:
  `LabelDef::agreed_type`. Format impact: none.

- **`AT` no longer misses rows where a label's key has since changed**
  (ADR-0120). It looked up values of today's key property among the older
  version's keys.

- **A statement that writes to a label with an unindexed `UNIQUE` property
  scans that label once**, not the whole graph for each node it writes
  (ADR-0115, acetone-7qw.15).

- **Breaking (library, `acetone-cypher`):** `Mutation` and
  `MutableGraph::into_log` are gone, as nothing read the log they exposed.
  `MutableGraph::changes` is now `into_changes` and takes the graph; its
  lists come in id order. `PersistError` has a new variant, `Limit`, for a
  write that meets a limit while its changes are checked. **What to do:** add
  a match arm for it, and call `into_changes` last.

- **Breaking: a node and its label's key can no longer disagree** (ADR-0094,
  acetone-dxhx.5). `put-node` refuses an undeclared label, as Cypher does.
  Declaring a label over nodes already stored under it, by any route, is
  refused if one of them holds another value, or null, for a key property or
  has a key of another length, and the error lists the nodes. So is writing
  such a node. Otherwise the declaration now rebuilds the indexes that it
  changes, which used to go wrong silently: a lookup by the new key could miss
  a node. `rekey` drops a key property the record repeats, which kept the old
  value. **What to do:** declare a label before `put-node`; where a
  declaration is refused, name the key something those records do not hold.
  Run `acetone reindex` once if an earlier version declared a label over
  existing nodes. Format impact: none. Library: new
  `GraphError::KeyDeclarationContradicted` and `NodeContradictsKey`.

- **Breaking: typed conflict keys in the change report and the daemon's
  `merge` reply.** `acetone report --json` (and the daemon's `report`
  verb) is now `report_version` 2: each `conflicts.items[]` entry names
  its entity in the same typed shape as `nodes[]`/`edges[]` (`label` +
  `key` for a node; `rel_type`, `src`, `dst`, `disc` for a
  relationship; `schema_key` for a schema-key conflict) instead of a
  display string, so a consumer matches a conflict to its change without
  parsing. An item's `base`/`ours`/`theirs` values use the same JSON
  forms as `nodes[]` properties, so bytes and temporal values are
  tagged `{"$type": …}` objects. The markdown report renders from those fields and no longer
  shows escaped quotes. The daemon's `merge` verb lists the same items
  in place of rendered strings. See `docs/protocol.md`.

- **Breaking: a whole-graph export writes to two directories, all or nothing**
  (ADR-0102): `nodes/<label>.<ext>` and `relationships/<type>.<ext>`, in place
  of `<label>.<ext>` and `rel-<type>.<ext>`. A label `rel-K` and a type `K`
  used to share a file, and the nodes were lost. An export that fails now
  leaves the directory as it was. Two labels, or two types, that differ only
  in case, or only in how an accent is encoded, are refused, by the daemon
  too. A symbolic link at a table's place is replaced, not written through.
  **What to do:** read the files from their new places, and export the names
  that are refused one at a time.

- **Breaking: stdout holds data alone** (ADR-0102, acetone-d5is.15).
  `export` to stdout, and a `query` that writes with `--format json` or
  `csv`, now print the line about the result (`exported 5 T edge(s)`,
  `1 node created`) on stderr. A redirected table imports again, and piped
  JSON parses. **What to do:** a script that reads that line beside data
  should read stderr. The `table` format of `query` has not changed. A table
  exported to stdout also keeps the spaces and blank cells at its end.

- **Breaking: an import is judged by the state its whole source leaves**
  (ADR-0110, acetone-rrbj.5), so `--batch-size` no longer changes whether a
  source passes: rows may swap two unique values, or give a required property
  in a later row for the same key. Rows that repeat a key still pass and the
  last is used, but the summary now counts them, and counts each node and
  relationship once. A CSV header that repeats a column, and a JSON object that
  repeats a key, are refused; the last used to win in silence. One column can
  name both endpoints of a relationship. A CSV row of the wrong length is
  reported with its own line. **What to do:** rename or drop a repeated column.
  Library: `ImportOutcome` has a `repeated` count in both variants. Daemon:
  `import` answers with `repeated`. Import uses 16 to 32 more bytes of memory a
  row, and also holds the key of each node that lacks a required property until
  the source ends.

- **Breaking: a whole-graph export describes itself** (ADR-0111,
  acetone-6g5.9). `export --out <dir>` also writes `acetone-export.json`, with
  the schema and the meaning of each table's columns, and `acetone import <dir>`
  rebuilds the graph from it in one commit, to identical map roots from JSON or
  NDJSON. An export now takes composite endpoint keys, types that connect
  several pairs of labels (a table for each pair, in
  `relationships/<type>/<from>/`), and properties named `src`, `dst` or `disc`.
  It refuses a node whose label is not declared, or whose key has the wrong
  number of values, which it wrote with key values missing.
  Secondary labels, which it left out in silence, are in a `labels` column, and
  `import --label` reads that with `--labels <FIELD>`. **What to do:** add
  `--labels labels` where you import such a node table on its own; without it
  the column becomes a property. Library: `ImportRecord::Node` has `labels` and
  `ImportOptions` has `schema` (give both an empty list for what they did
  before), and `acetone_graph::projection` builds the tables. Daemon: `import`
  takes `labels`, and `table` frames say what `import` has to be told.

- **Breaking: a value has one JSON form** (ADR-0105, acetone-rrbj.3), in
  `query --format json`, the daemon's rows, exports and the change report, and
  import reads it back. Bytes, dates, times, datetimes and durations are
  objects such as `{"$type": "date", "days": 20000}` where `query` and `export`
  gave bare hex or debugging text; CSV exports hold the text of that object. A
  float that is not a number, or is infinite, is `{"$type": "float", "value":
  "NaN"}`, where it was null or a string. A map with a key `$type` in a query
  result is wrapped as `{"$type": "map", "entries": {…}}`. A whole float always
  shows a fraction or an exponent, so 1e15 no longer reads as an integer, in
  `toString` too, and `diff`, `get-node` and messages show the keys `1` and
  `1.0` apart. The daemon sends a value nested past 128 levels, which used to
  arrive as null. Import now takes lists in lists. **What to do:** a client that
  reads these kinds of value should read the objects; `docs/protocol.md` lists
  them. Format impact: none. Library: new `acetone_model::json`.

- **Breaking: an empty CSV cell is an absent property** (ADR-0109,
  acetone-rrbj.4). `import` used to read it as the empty string, or fail where
  the column is a number. `""` in a cell is the empty string, and `export`
  writes the two that way, so a sparse CSV with declared types reads back to
  the same graph. **What to do:** where a source means the empty string, write
  `""`. The first import of an unchanged file after upgrading drops the empty
  strings that earlier imports stored. A row with an empty key, or an empty
  `--disc` cell where the type declares a discriminator, is now refused; both
  used to be the empty string.

- **Breaking: the exit code says what kind of failure it was** (ADR-0118,
  acetone-rrbj.7). 3 means that conflicts are left, by `merge` or in the way of
  `commit`; 4 that `fsck` found errors; 5 that another writer was at work and
  the command can be run again. All were 1, which is every other failure. A
  shell that reads a script from a pipe or a file still runs all of it, but now
  exits 1 at the end if a statement failed. **What to do:** test for not 0, or
  for the new code, where a script tests for 1.

- **Breaking: `branch --delete` keeps commits that nothing else reaches**
  (ADR-0119, acetone-rrbj.7). It refuses a branch if no other branch or tag
  reaches its last commit. **What to do:** add `--force` to delete it anyway.
  The daemon's `branch` verb and the library's `delete_branch` have not changed;
  the library's new `delete_merged_branch` makes the check.

- **A merge in progress is no longer mistaken for a clean workspace**
  (ADR-0119, acetone-rrbj.7). With every conflict settled by `resolve
  --all-ours`, `checkout`, `merge` and `import` went ahead: another `merge`
  dropped the one in progress, an import's commit became its merge commit, and
  after a `checkout` the next commit on that branch did. All three now refuse
  until the merge is committed or aborted. During any merge they say so, where
  they said to commit first, and the daemon answers `merge-in-progress` instead
  of `dirty-workspace`.

- **A commit's hash can be shortened** (ADR-0119, acetone-rrbj.7) wherever a
  commit is asked for, to four or more digits that begin no other commit's. A
  branch or tag of that name comes first, so scripts should keep full hashes.

- **Clearer refusals** (acetone-rrbj.7). An empty commit message is called
  empty, not corrupt. `init` in a directory that is not empty says what is
  there, and names `--co-tenant` for a git repository. `fsck` with a `--graph`
  that a standalone repository does not have is refused; it used to check the
  repository and say "clean". Library: `GraphError::DirectoryNotEmpty` and
  `StoreError::EmptyMessage`.

- **The commands that write take `--json`** (ADR-0118, acetone-rrbj.7):
  `commit`, `checkout`, `discard`, `merge`, `resolve`, `reindex`, `fsck`, `gc`,
  `migrate`, `rekey`, `rename-rel-type`, and the `declare-` and `put-` commands.
  Where the daemon has the same verb, the answer is the same. A `--json` command
  that fails, one that reads included, now prints `{"error": {"kind",
  "message"}}` on stdout, which used to stay empty.

- **Breaking: `IS NULL` covers a whole sum** (acetone-ujss.1). `a + b IS NOT
  NULL` now means `(a + b) IS NOT NULL`, as in the openCypher grammar; it
  used to mean `a + (b IS NOT NULL)`, a type error for numbers. **What to
  do:** where a query appends the answer of a null test to a list, as in
  `xs + b IS NULL`, write `xs + (b IS NULL)`.

- **Breaking: some numeric functions answer differently at the edges**
  (acetone-ujss.2). `toInteger` of a number no integer can hold, or of
  not-a-number, is an error instead of the nearest integer or 0. `round`
  takes a tie towards positive infinity, so `round(-2.5)` is -2, not -3.
  `sum` no longer reports an overflow that a later row or a float would have
  avoided. `'\u+041'` is no longer accepted as an escape. **What to do:**
  test a value's range before `toInteger` if it may be out of it, as in
  `CASE WHEN abs(x) < 9e18 THEN toInteger(x) END`; to round a negative tie
  away from zero, write `-round(-x)`.

- **Breaking: a `CREATE` or `MERGE` pattern can no longer read what it has
  not created yet** (acetone-ujss.3). `CREATE (a:P {id: 1, name: a.name})`
  stored no name; it is now refused, naming the variable. The same goes for a
  relationship, or the path, read from its own pattern before it exists. An
  element created earlier in the pattern can still be read. **What to do:**
  write the value itself, or `SET` it after the `CREATE`.

- **Breaking: `SKIP` and `LIMIT` refuse a variable from the rows before the
  query runs** (acetone-ujss.3), as openCypher does. `LIMIT n.id` failed
  later, with a message about null, and `LIMIT coalesce(n.id, 5)` ran as if
  every `n.id` were null. **What to do:** use a number or a parameter.

- **`SET n = {…}` and `SET n += {…}` accept a map that keeps the key**
  (acetone-ujss.4). Naming the label used to refuse any whole map, even one
  that repeated the key as it was. What counts now is whether the key
  changes, judged when the statement is saved, with or without the label.
  **Breaking:** that also covers a node the same statement created, so
  `CREATE (n:P {id: 1}) SET n += $map` with another `id` in the map is
  refused. **What to do:** create the node with the key it should have.
  Library: new `BindError::VariableNotYetCreated` and
  `RowVariableInSkipOrLimit`, and `PersistError::KeyDropped`; `WriteChanges`
  has a private field, so take one from `MutableGraph::into_changes`.

- **`AND` and `OR` stop at a left side that decides the answer**
  (acetone-ujss.2), so `x = 0 OR 4 / x = 2` no longer divides by zero. A
  right side written as a number, string, list or map is still an error, as
  in `false AND 1`.

- **Errors name the Cypher that acetone does not support** (acetone-ujss.5).
  `UNION`, `FOREACH`, `LOAD CSV`, `shortestPath()`, `exists()` and the `CALL`,
  `EXISTS`, `COUNT` and `COLLECT` subqueries each say so where they stand, with
  what to write instead. So does a misplaced `ORDER BY`, `SKIP`, `LIMIT` or
  `WHERE`. A chain of too many operators is refused for its length, and an
  error about a `CALL` points at the procedure or the yielded column.
  Library: new `ParseError::Unsupported` and `ExpressionTooLong` (a long chain
  used to give `RecursionLimit`) and `BindError::UnsupportedFunction`;
  `CallClause` has a `name_span` and `YieldItem` a `span`.

- **A merge can no longer land a discriminator change over the other
  branch's relationships unchecked** (acetone-7qw.26, ADR-0082).
  Changing a relationship type's discriminator was already refused while
  relationships of that type existed, but only within one workspace. A
  branch with none could declare, rename or drop it while another branch
  wrote relationships under the old declaration, and the merge combined
  the two without a check. The relationships' discriminator values were
  then shadowed, erased on the next write, or read as a different
  property. Each such relationship is now a merge conflict: a new
  `rel-stale-discriminator` row kind in `CALL acetone.conflicts()` (the
  relationship type in `label`; the declared discriminator in `property`
  and `base`; the one it was written under in `ours`, null for none),
  also listed by the report and the daemon's `merge` reply. Completion
  is refused until the relationship is deleted. **Format impact: none.**
  The conflicts-map marker is a new graph tag that readers never decode,
  so `format_version` stays 1, as it did for 0.5's `rel-wrong-type`.
  Library: `GraphViolation` gains a `StaleDiscriminator` variant, which
  breaks an exhaustive match.

- **Breaking: a merge no longer joins nodes to a key they were not written
  under** (ADR-0096, acetone-dxhx.7). One branch could change the key of a
  label it had no nodes of while another added nodes under the old key. The
  merge was clean, and each node's key was then read as a different property.
  Each such node is now a conflict: a new `stale-key` kind in `CALL
  acetone.conflicts()` (the declared key in `base`, the one the node was
  written under in `ours`), the report and the daemon's `merge` reply. **What
  to do:** note the node's old key values from the `key` column there, as a
  query already reads them under the new key; delete the node, commit the
  merge, then create it again under the new key. Format impact: none. Library: `GraphViolation` gains a `StaleKey`
  variant, which breaks an exhaustive match.

- **Breaking: a merge no longer leaves a relationship of an undeclared type**
  (acetone-3r0z.7, ADR-0131). One branch could rename a relationship type while
  another added a relationship of the old one. The merge was clean, and no pattern
  could then name that relationship's type. It is now a conflict: a new
  `rel-undeclared-type` kind in `CALL acetone.conflicts()` (the type in `label`),
  the report and the daemon's `merge` reply. **What to do:** run `acetone
  declare-rel-type` with the old name, commit the merge, then rename the type
  again; or delete the relationship, with `MATCH ()-[r]->() WHERE type(r) = 'OLD'
  DELETE r`. Format impact: none. Library: `GraphViolation` gains an `UndeclaredType` variant, which breaks an exhaustive
  match.

- **A command that a message suggests can be pasted as it is** (acetone-3r0z.8).
  `declare-label` and `declare-rel-type` came with the name in double quotes,
  inside which a shell expands `$` and backticks, so an unusual name could reach
  acetone as another. The name is now quoted for the shell, and only when it must
  be.

- **Breaking: a query can no longer read or change what it has deleted**
  (acetone-2w0). `MATCH (n:P {id: 9}) DETACH DELETE n SET n.v = 5 RETURN n.v`
  gave the deleted node's old value and reported success. `SET`, `REMOVE`, a
  property, `properties()`, `keys()`, `labels()`, a label test, and creating a
  relationship at a deleted node are now errors that say so. So are
  `startNode()` and `endNode()` when that end is deleted; they gave null.
  `RETURN n` still gives the node as it was, and `type(r)` still works. An
  older version of the node, read with `AT`, can still be read. **What to do:**
  take what you need with `WITH` before the `DELETE`.

- **`DELETE` of something that is never a node, relationship or path is
  refused before the query runs** (acetone-2w0): a label (`DELETE n:Person`),
  a sum, a list and so on. It used to fail only if a row reached it. **What to
  do:** delete the element itself, as in `DELETE xs[0]`; to take a label off,
  use `REMOVE n:Person`.

- **Breaking: a write's summary counts removed properties apart**
  (acetone-in0). `REMOVE`, a null and a `SET n = {…}` that leaves properties
  out now give `1 property removed` instead of adding to `properties set`, and
  only for a property that was there. The daemon's `write` object has
  `properties_removed` beside `properties_set`. **What to do:** a script that
  reads `properties set` should read both. Library: `WriteSummary` has a new
  field, `properties_removed`; new `ExecError::DeletedEntity`,
  `BindError::DeleteOfLabel` and `DeleteOfValue`.

- **Breaking: `MERGE` refuses a null in its pattern** (acetone-ujss.8,
  ADR-0127), as openCypher does. `MERGE (:P {id: 3, num: null})` made a node
  that the same `MERGE` could not find, so a second run failed. The error names
  the property, and nothing is saved. **What to do:** leave the property out of
  the pattern and set it: `MERGE (n:P {id: 3}) ON CREATE SET n.num = $num`.
  There a null still leaves it out. Library: new `ExecError::MergeOnNull`.
  Format impact: none.

- **Breaking: a write to something that only another version has is refused**
  (acetone-ujss.9, ADR-0127). `MATCH … AT` and `acetone.diff` can give a query a
  node or relationship that the workspace has since lost. `SET` and `REMOVE` on
  such a node did nothing, and on a relationship brought it back. Both are now
  errors that name it, as is creating a relationship at such a node. `DELETE`
  of one does nothing, and is no longer counted. **What to do:** `CREATE` it
  again if you want it back, or `MATCH` it in the workspace as well to write
  only to what is there. Library: new `ExecError::AbsentEntity`;
  `MutableGraph::current_rel`, `set_rel_property` and `set_rel_properties`
  return an `Option`. Format impact: none.

- **An error found while a query is saved says where the query wrote it**
  (acetone-ujss.7, ADR-0127): `line 1, column 8: cannot persist: …`, as other
  query errors do. An integer that a `float` property cannot hold gets a
  position too, and the daemon now gives its kind as `persist`, not `graph`.
  **Breaking (library):** `QueryError::Persist` holds the new `SaveError`, with
  the `PersistError` in its `error` and the place in its `span`. A
  `PersistError` no longer turns into a `QueryError` by itself: after
  `persist_changes`, write `.map_err(SaveError::from)?`.

- **Breaking: a map is refused as soon as a property is given one**
  (acetone-ujss.12, ADR-0127), and so is a list that holds one, or a node, a
  relationship or a path. It was refused when the query was saved, so a query
  passed if it had removed the property or deleted the node by then, as in
  `SET n.x = {a: 1} SET n.x = null`. The error is now a type error, and the
  daemon gives its kind as `exec`, not `persist`. **What to do:** keep such a
  value in a variable, with `WITH`, and give the property only what it can hold.
  Format impact: none.

- **`MATCH … AT` reads only what it needs** (acetone-75o, ADR-0128). It loaded
  the whole version for each clause that named one. Finding one node by its key
  in a version of 100,000 nodes took 0.8 s and takes 0.007 s; following every
  relationship takes about as long as it did. Rows without an `ORDER BY` may
  come in another order. **Breaking (library):** `VersionResolver::at` returns an
  `Rc`, not a `Box`. Format impact: none.

- **Assignments in one `SET` see each other under every name**
  (acetone-in0). Where `a` and `b` are the same node, `SET a.v = 1, b.w = b.v`
  read the old `v`.

- **A `SET` or `REMOVE` leaves what `MATCH … AT` read as it was**
  (acetone-in0). After `SET n.v = 6`, the same node read `AT 'HEAD~1'` gave 6
  too, so restoring several properties from an older version in more than one
  clause lost all but the first. A write to a relationship through its older
  version keeps what has changed since; it put the older properties back.
  **Breaking in the library:** `EntityId` no longer has a public field.
  **What to do:** make one with `EntityId::from_bytes` and read it with
  `bytes()`.

- **Breaking: a write during a merge resolves only the properties it
  names** (ADR-0088). When a merge conflicted on two properties of one node or
  relationship, fixing one with `SET` cleared the conflict on the other as
  well. `status` said all conflicts were resolved, and the commit dropped
  both sides' value of the second property. Now the second conflict stands,
  and `commit` refuses until it is resolved. `SET`, `SET … +=` and `REMOVE`
  resolve the properties they name. Replacing a relationship's whole map
  (`SET r = {…}`), or deleting the node or relationship, resolves them all.
  **Library users:** `Transaction::put_node` and `put_edge` resolve the
  properties the record carries a value for; to resolve one by leaving it
  out, name it with the new `Transaction::resolve_node` or `resolve_edge`,
  which take the new `NamedProperties` (at the `acetone-core` root).
  `conflicts::clear_written` is no longer public, and
  `exec::WriteChanges` has two new fields. **What to do with an old merge:**
  if a merge commit settled a conflict by hand, check the other properties
  that merge listed for the same node.

- **Breaking: a `CALL` beside other clauses needs `YIELD`** (acetone-i8z), as
  in openCypher. `CALL acetone.log() MATCH (n) RETURN n` gave no rows, and
  `MATCH (n) CALL acetone.log()` dropped `n`. **What to do:** name the columns,
  as in `CALL acetone.log() YIELD commit, subject`; the error lists them. A
  `CALL` that is the whole query still needs none. Library: new
  `BindError::CallNeedsYield`.

- **A query that ends in `CALL … YIELD …` gives the columns of every `CALL`
  in it**, not only the last (acetone-i8z). A `WITH` between them still ends
  what came before it.

- **Breaking: two worktrees can no longer undo each other's commits**
  (ADR-0089). `checkout` refuses a branch another worktree has checked out,
  and so does `branch -d`. `commit` refuses when the branch has moved off the
  commit the workspace started from, whatever moved it; it used to write the
  old graph over the new commits. **What to do** when `commit` refuses:
  `acetone discard` if there is nothing to keep, otherwise commit the changes
  on a branch at the commit the message names, and merge it. The manual's
  *Several worktrees* has the steps. Library: new `GraphError::BranchHeld` and
  `BranchMoved` (daemon kinds `branch-held` and `branch-moved`), and in
  `acetone_store`, `WorkspaceStart` and the `GitStore` methods that read and
  write it, `other_worktrees_on` and `delete_ref_at`. A workspace now records
  its starting commit; older versions ignore the record, and a workspace they
  wrote commits as before. Format impact: none.

- **Breaking (library behaviour): a caller-supplied author no longer
  also becomes the committer.** `Transaction::commit(.., Some(author))`,
  `commit_allow_empty` and `ImportOptions::author` used to stamp that
  identity as both author and committer; the committer is now always
  acetone's neutral signature, as with `git commit --author`. The
  signatures are unchanged, but the curated `acetone-core` surface can
  no longer produce a commit whose committer is the author. Only the
  store-level `NewCommit::committer` field sets a committer directly.

- **acetone now builds on gix 0.90** (acetone-cnbg), the library it reads and
  writes git repositories with. Stored data and hashes are unchanged. Three
  things look different. Errors that come from git storage are worded
  differently, and give the whole chain of causes. The message of a tag
  signed with SSH or X.509 no longer includes the signature, as was already
  so for PGP; a tag message holding a `-----BEGIN PGP MESSAGE-----` block now
  counts as signed. A search for the repository that starts inside a
  symlinked directory climbs from the directory the link points to, as git
  does.

- **The conformance figure counts more disagreements as failures**
  (ADR-0098). A query that the openCypher TCK refuses at compile time and
  acetone accepts is now a failure, as is a valid write that acetone refuses;
  both were reported as unsupported. The engine has not changed. The figure
  goes from no failures to more than 200, and `docs/conformance.md` breaks
  them down. More scenarios are run: those with query parameters, those that
  expect an error when the query runs, and those whose lists may come in any
  order. The manual now shows that page instead of an older one of its own.

- **Four library functions that nothing used are gone** (acetone-smvq.9), all
  outside the stable surface: `Catalogue::is_key_prefix`,
  `graph_keys::index_prefix`, `cell_merge::merge_node_record` and
  `cell_merge::merge_edge_record`. What to do: compare with
  `LabelDef::key().first()`, encode the label and the list of properties with
  `keys::encode_key`, and merge a record's labels and
  properties with `cell_merge::merge_labels` and `merge_properties`.

- **Breaking (library): `ChunkParams` has no default** (acetone-smvq.18,
  ADR-0147). `ChunkParams::default()` gave a test profile, with a maximum of
  16 KiB, and not the one that new graphs get. What to do: take
  `InitOptions::default().chunk_params`. If you created a graph with the old
  value and want another that chunks as it does, write
  `ChunkParams::new(1024, 12, 16384)`. Existing graphs keep the parameters that
  they record. Format impact: none.

### Added

- **Discard uncommitted changes.** `acetone discard`, and the daemon's
  `discard` verb, reset the workspace to the checked-out commit, so a host
  that abandons a failed batch has a way back. The workspace is shared, so
  a discard throws away every writer's staged changes. It is refused while
  a merge is in progress (`merge --abort` backs out of a merge), and the
  merge check and the reset run under one write lock. See
  `docs/protocol.md`.
- **A guide to parallel relationships.** The manual's new "Parallel
  relationships" chapter walks through declaring a discriminator,
  creating, querying, editing, importing, exporting and merging parallel
  relationships; its examples run in the manual's verification script.
  `docs/protocol.md` notes where the discriminator appears on the wire.

- **`acetone log --oneline`** (and `blame --oneline`): one line per
  commit, the full hash and the subject, without trailers or merge
  parents. The hash stays in full so it can be pasted as a refspec.

- **`CALL acetone.conflicts()` yields `entity`**, the conflicted node or
  relationship as a typed map (`{label, key}` or `{rel_type, src, dst,
  disc}`; null for a schema-key conflict). Additive: the display `key`
  column stays.

- **Parameterised queries over the daemon**: the `query` verb accepts
  `params.parameters`, a JSON object bound as `$name` — the socket's
  counterpart of `query --param`, so a client never interpolates
  untrusted input into Cypher. The JSON-to-value mapping is specified in
  `docs/protocol.md`; it matches `--param` on every type both can
  express. Two numbers JSON parsing cannot type are refused rather than
  guessed: an integral number at or beyond ±2^63, and negative zero. The Python example client takes a
  `parameters` argument.

- **Reader isolation is documented and tested.** `docs/protocol.md`
  gains a "Concurrency and isolation" section (and the user guide a
  "Concurrent use" one): what each request pins and what it reads live,
  the shared workspace, and the brief intermediate states a merge,
  `merge --abort` and a merge's completing commit expose between their
  two ref updates. Tests pin reads at a ref and of the workspace while a
  writer holds the lock, during a merge, an abort and `gc`.

### Fixed

- **Three integrity checks run in every build, not only in debug builds**
  (acetone-i0at.8). A write that gives an indexed property a value no index can
  hold (a list nested about 128 deep) is refused; the node used to be left out
  of the index without a word, so a query could miss it. A repository that holds
  such a value may now fail `fsck`, and `reindex` stops at it. Storing a
  shallower value mends the workspace and later commits. A commit that already
  holds the value cannot be mended: `fsck` keeps reporting it, `migrate` refuses
  that history, and the runbook says what is still possible (ADR-0027). Merging
  versions with different chunk parameters is an error. Reads, scans, diffs
  and `fsck` now share one check that a chunk lies where the tree says, so a
  scan or diff refuses some damaged trees it used to read. Format impact:
  none. Library: new `GraphError::Unindexable`.

- **A lookup no longer misses a value of another type than its label declares**
  (acetone-7qw.16, ADR-0141). Until 0.4.0 the library could declare a type over
  values that contradicted it. In such a graph a match on a text key or an
  indexed text property could give fewer rows than there are, and only `fsck`
  told. Each version now names the labels with such a value, and a text value is
  scanned for in those. **What to do:** nothing, if you made your graph with
  `acetone` commands or with 0.4.0 or later; but in a graph that 0.7.0 or earlier
  wrote, each query that looks up a text value first reads every node (0.23 s at
  200,000), until you make a change or a commit with this version. `acetone
  commit --allow-empty` is enough. If `fsck` lists a value of another type than its
  label declares, correct it or redeclare the type, to have fast lookups there
  again. Format impact: a new field, `mistyped_labels`, in the manifest of format
  2, which only such a graph has. Library: `Manifest::mistyped_labels`,
  `Snapshot::mistyped_labels` and `FindingKind::MistypedInconsistency`.

- **A lookup no longer misses a node that contradicts its key** (acetone-ujss.13,
  acetone-ujss.14, ADR-0142). Up to 0.7.0, `put-node` and then `declare-label` could
  leave a node that held a key property a second time, with another value. A match
  on that value left the node out where another node had the key, or where an index
  served the match. While a merge was unfinished, a match by an index could do the
  same with a node stored under the key that only one branch declared. Such labels
  are now scanned. **What to do:** nothing, but a query, or a `SET` or `DELETE`, may now
  reach a node that it left out. `fsck` lists the nodes; mend them to have fast
  lookups by key there again. In a graph that 0.7.0 or earlier wrote, each query that
  looks up a key, or a key property by an index, first passes over every node (up to 0.07 s
  more at 200,000), until you make a change or a commit with this version. Format
  impact: `mistyped_labels`, new in format 2, names these labels too.

- **A value over 16 MiB can be read back** (acetone-yljb.17). A node or
  relationship may take up to 64 MiB, but one over 16 MiB was saved and then
  stopped every query, `fsck` and `gc` that read it ("the object exceeds the
  configured allocation limit"); so did one over about 8 MiB that `gc` had
  packed against an earlier version of itself. Both can be read now, in
  repositories that already hold them too. The exception is a value of many
  megabytes that an earlier `gc` packed as one of a long run of versions, each
  mostly rewritten: where reading it would take over 512 MiB it is still refused
  ("Entry too large to fit in memory"), and git can still read it. `gc` no longer
  packs values so. Reading a large value can take up to 512 MiB of memory.
  Format impact: none.

- **A conflict on a relationship shows its three values** (acetone-6jxh).
  `base`, `ours` and `theirs` were null for a relationship's property in
  `acetone.conflicts`, `report` and the daemon's `merge` reply. They hold the
  value on each side now, as they do for a node.

- **`put-edge` and `fsck` know about discriminators** (acetone-d5is.16,
  acetone-d5is.17). `put-edge` stored a relationship without the discriminator
  its type declares; it now refuses, and takes the value with the new `--disc`.
  `fsck` reports such relationships already stored, as advisories: a repository
  that was clean may now have some, and the manual says how to mend them
  (*Parallel relationships*). The refusal to change a discriminator in use no
  longer points to `migrate`, which cannot do it. **What to do:** add
  `--disc <value>` where a script calls `put-edge` for such a type.

- **A match by key finds nodes that bear the label as a secondary one**
  (acetone-ujss.11, ADR-0140). `import --labels` and the library can write such
  a node, and `MATCH (n:L {k: 1})` left it out where another node was stored
  under that key, though a scan found both. So it did, while a merge was
  unfinished, with a node stored under the key that only one branch declared.
  **What to do:** nothing, but if you have such nodes, a query by key may now
  return rows that it left out. Without secondary labels a lookup takes as long
  as it did. In a version that 0.7.0 or earlier wrote, the first lookup of a
  label in a query passes over the nodes of other labels: 12 ms for 100,000. The
  first change to the graph ends that, but for its older versions. Library: new
  `Snapshot::nodes_of_secondary_label` and `Snapshot::scan_nodes_outside`.
  Format impact: none.

- **A pattern in a `WHERE` tests the properties it gives** (acetone-ujss.10).
  `WHERE (a)-[:R]->(:N {id: 9})` held for any node with an `R` to an `N`,
  whatever its `id`, and the properties of its relationships were ignored too.
  Such a pattern now also takes each relationship only once, as `MATCH` does.
  A query with one may return fewer rows than before.

- **A long pattern takes no more stack than a short one.** The steps of a
  pattern are walked from a list and not by nested calls, in `MATCH` and in a
  `WHERE`. In a debug build, the longest chain of operators the parser accepts
  now fits the stack a thread has by default. Answers, their order and the
  limits do not change.

- **`fsck` checks every worktree, and what each workspace started from**
  (acetone-smvq.15, acetone-smvq.16, ADR-0143). Run in a linked worktree, it said
  `clean` though the main one's uncommitted changes were damaged. Whichever
  worktree it runs in, it now checks the workspace and the detached `HEAD` of them
  all, and names one it cannot read, and any ref of acetone's own that it cannot
  read. It also reports a workspace whose record of
  the commit it started from is lost or damaged, which stopped `status` and every
  write while `fsck` said `clean`. **What to do:** if `fsck` now fails, the
  damage was there before; the manual's new section "A lost workspace base" says
  how to make the record again. Format impact: none. Library:
  new `FindingKind::WorkspaceBase`, which an exhaustive `match` must handle,
  `GitStore::other_worktrees`, `OtherWorktree`,
  `GitStore::list_every_ref` and `ListedRefs`.

- **`fsck` reports a ref of acetone's own that is symbolic** (acetone-smvq.17,
  ADR-0143). `status` and every write stop at a symbolic
  `refs/worktree/acetone/merge-head`, and every command at a symbolic workspace
  ref, while `fsck` said `clean`. It is now an error, in any worktree and wherever
  the ref leads; one that leads nowhere was an advisory for some of these refs.
  Symbolic branches and tags are followed, as before. **What to do:** the manual's
  "A ref of acetone's own that is symbolic" says how to repair one. Format
  impact: none.

- **`fsck` names a node that contradicts its label's key** (ADR-0094,
  acetone-dxhx.13), as an advisory. Up to 0.7.0 a node could hold a key
  property a second time with another value, or have a key of another length
  than its label declares, and `fsck` said clean. The manual says how to repair
  one. Format impact: none.

- **`resolve --all-ours` or `--all-theirs` no longer stops at a relationship
  whose node that side deleted** (ADR-0028, acetone-dxhx.15). It was refused
  until the relationship was deleted. The resolution is now saved and names
  the relationship, and `commit` refuses until it is repaired, as when the
  merge itself leaves one. The library's `Repository::resolve_all` and the
  daemon's `resolve` behave the same. Format impact: none.

- **A relationship added and deleted in one transaction no longer needs its
  ends** (acetone-dxhx.14). Such a transaction, which only the library can
  write, was refused with `DanglingEdge` if it also deleted one of the ends,
  though its result was sound. Format impact: none.

- **A merge between branches that merged each other no longer drops a value in
  silence** (ADR-0106, ADR-0107, acetone-dxhx.11, acetone-dxhx.16). If the two
  had met a conflict and each settled it its own way, their next merge kept one
  of the values and said nothing; which one depended on when the commits were
  made. It now reports the conflict again, as git does, with a null `base`. The
  same holds where one branch deleted what the other kept, or where they
  repaired a dangling relationship or a constraint differently. What the
  branches did not disagree on still merges cleanly, and some merges that
  reported a conflict on such a value no longer do. Format impact: none.

- **A detached worktree shows its commit** (acetone-dxhx.10). `status` said
  "no commits yet", `log` and `blame` found nothing, and `HEAD` did not
  resolve. `branch` and `tag` now also start from the detached commit. A
  repository that holds code and no graph is no longer called corrupt:
  every command, `fsck` included, says there is no graph and how to start one.
  `fsck` used to call an empty repository clean, or one without the graph that
  `--graph` names, and now refuses both. It also checks the commit of a
  detached `HEAD`, and reports a `HEAD` that cannot be read.
  In the library, `Repository::head_commit` gives a detached commit where it
  gave `None`; ask `current_branch` whether a branch is checked out.
  New: `Repository::merge_ours`.

- **Clearer messages** (acetone-6g5.8, acetone-7bn.20, acetone-becn).
  `branch`, `tag` and `import --branch` in a repository with no commit now say
  that nothing is committed yet, not that a branch is missing; the library
  returns `GraphError::NoCommits` and the daemon the kind `no-commits`, where
  both had `NoCurrentBranch` for this: a program that matches on that one, or on
  `no-current-branch`, should match the new one too. A path that cannot be opened is named
  once. `fsck` escapes an invisible character in the name of a ref or an index.
  A mistyped name is no longer compared with names of a very different length,
  so a schema with an enormous name cannot slow down the error.

- **`acetone migrate` refuses to copy a damaged object** (acetone-i0at.9). A
  well-formed object with the wrong contents, left by bit rot or a disk fault,
  used to be rewritten under a new, valid hash, after which `fsck` said clean.
  `migrate` now compares every object it reads with its hash, names one that
  does not match and stops before it moves any branch or tag. If it does, see
  "A corrupt object" in the manual's recovery chapter. Format impact: none.

- **`acetone gc` needs far less memory** (acetone-627). It writes the new pack
  to disk as it goes, where it used to build it in memory, and reads each
  object once: a first run over 300,000 nodes peaks at 20 MiB, down from 95.
  It also cuts down its record of which chunk replaced which
  (`acetone-pack-bases`), which used to grow with every write. In a repository
  shared with code, `gc` no longer compares the project's own files with their
  hashes, which git does. Format impact: none.

- **`acetone gc` packs a history smaller** (acetone-yljb.18, ADR-0138). The trees
  that list each version's chunks were stored whole, and are now deltas against
  the version before. On a graph of 10,000 hosts, 20 commits of a 1% change add
  0.91 MB, down from 1.37; 300 commits of 5 hosts pack to 3.1 MB, down from 5.2.
  The next `gc` does it for the history you have. Format impact: none.

- **`acetone gc` deletes unreachable objects after a grace period**
  (acetone-i0at.6, ADR-0095). Every save leaves the previous workspace
  unreachable, and `gc` used to leave all of them, so a store grew with each
  write. Now a run notes what is unreachable, and a run 14 days later deletes
  what still is. A commit that no branch or tag reaches is therefore no longer
  readable by its hash for ever: put a branch on one you may want. Beside code,
  only acetone's own objects go. `--grace-days <DAYS>` changes the grace period
  and `--keep-unreachable` keeps the old behaviour. `gc` also removes temporary
  files and packs that an interrupted run left. Format impact: none. Library:
  `Repository::gc` now deletes as described; `Repository::gc_with` takes
  `ConsolidateOptions`, which gains `expire_unreachable` and
  `whole_repository`; `ConsolidateStats` gains `expired`, `unexpired` and
  `expiry_skipped`; new `DEFAULT_EXPIRY` and
  `GraphRefNamespace::owns_whole_repo`.

- **Breaking: `acetone migrate` keeps a way back and strands no worktree**
  (ADR-0097, acetone-dxhx.4). It moved every branch and tag but only its own
  worktree's workspace, so work in another worktree could never be committed
  after a change of chunk parameters. It now refuses while another worktree has a
  workspace, and names it. The branches and tags it moves are kept under
  `refs/acetone/migrate-backups/<n>/`, where nothing kept the old history before,
  and the manual says how to go back and how to delete them. In a repository
  shared with code, the graph's own workspace was left behind; it now moves. The
  output counts only what changed. `migrate` also refuses a merge whose conflicts
  were all resolved to this branch's side, which it used to leave impossible to
  finish. **What to do:** commit or discard
  the changes in other worktrees, then delete their workspace refs as the refusal
  says; delete the backups when you no longer need them, as the repository holds
  both histories until then. Format impact: none.
  Library: `FormatTransform` needs a `describe` method, `MigrateReport`
  gains `backup_prefix` and `recovered`, `MigrateJournal` gains `transform`, and
  `GraphError::OtherWorkspaces` and `GraphError::AfterRecovery` are new.

- **`acetone gc` frees the space of its earlier packs** (acetone-i0at.5,
  ADR-0093). An earlier pack used to stay whenever it held one unreachable
  object, and it nearly always did, so every run added a pack. Now `gc` writes
  any unreachable objects out as loose objects and deletes the pack. The first
  run on an existing repository clears the packs that have built up. A pack
  stays if another graph or a code branch needs it, if an object in it cannot
  be read back intact, or if its index is damaged, or is missing along with
  objects the graph needs; the output says so. Format impact: none.
  Library: `ConsolidateStats` gains `unpacked` and `kept_packs`.

- **`acetone fsck` reports every record that does not decode**
  (acetone-i0at.2). Garbage in the nodes, schema or conflicts map used to pass
  as clean. An unreadable entry in any map is now an error naming the map and
  the entry; after 20 in one map the rest are counted. `fsck` also checks the
  declared property types of relationships in every version, where it used to
  skip one in which only the relationships had changed. A repository that used
  to pass may now fail: see "A record that does not decode" in the manual's
  recovery chapter. Format impact: none. Library: new
  `FindingKind::UndecodableRecord`, which an exhaustive `match` must handle.

- **`acetone fsck` and `acetone gc` compare every object with its hash**
  (acetone-i0at.1). An object left well formed but wrong by bit rot or a disk
  fault used to pass `fsck`, and `gc` packed it and deleted the original.
  `fsck` now reports it as an error, and `gc` names it and stops before
  it installs a pack or deletes any object. Both take roughly a quarter longer.
  Queries still do not check. Format impact: none. Library: new
  `GitStore::verifying_reads` and `StoreError::HashMismatch`.

- **Deleting nearly everything at the start of a large map no longer gives
  it a different hash from a fresh build** (acetone-i0at.7). One batch that
  deleted every key before the last subtree could leave the tree a level too
  tall, so two graphs with equal contents hashed differently and `commit`,
  `merge` and `diff` could see a change where there was none. No data was
  lost. `acetone fsck` reports such a tree as an error; the next write to
  that map puts it right, and a no-flag `acetone migrate` repairs committed
  history. Format impact: none.

- Creating a branch `a/b` beside a branch `a`, or a tag likewise, says which
  existing name is in the way instead of reporting a git backend error.

- **`acetone serve` says it is ready only once it can shut down gracefully.**
  A SIGTERM sent straight after the readiness line could kill the daemon
  outright and leave its socket behind.

- **A commit or tag author is stored exactly as given, within a size
  limit.** A name or email that starts or ends with whitespace is now
  refused, because git reads it back trimmed. A name or email over 1024
  bytes is refused too, so one request can no longer write megabytes of
  identity into history. Over the socket both are `invalid-author`
  errors. The CLI's `--author` and `GIT_AUTHOR_*` forms trim surrounding
  spaces first, as git does.
- **The help says what the program does.** `query --help` no longer calls
  itself read-only. `graph`, `discard`, `serve` and `rename-rel-type` are in
  the groups at the foot of `acetone --help`. That footer no longer says that
  git's `status` and `pull` work on a graph: for a pull, run `git fetch`, then
  `acetone merge refs/remotes/origin/main`, or for a co-tenant graph
  `acetone merge refs/remotes/origin/acetone/<graph>/main`. The manual's
  command reference now takes every command's usage and options from the
  program, and covers `blame`, `report`, `graph list` and `rename-rel-type`,
  which it left out.
- **`serve --help` lists every verb.** It now names `schema`, `discard`
  and `report`.
- **An interrupted merge can no longer be committed as ordinary work**
  (ADR-0103). A clean merge killed halfway left the merged graph as
  uncommitted changes, and the next `commit` recorded it without the other
  side as a parent. That commit is now refused, and merging again finishes the
  merge. `status` says when a checkout or merge was interrupted and what to do;
  its JSON form, which the daemon shares, gains `workspace_commit`.
  Library: new `Repository::workspace_commit`.
- **An interrupted `merge --abort` can no longer turn the next commit
  into a spurious merge.** The abort cleared the merge head last, so a
  crash between its two steps left the branch tip under a live merge
  head, and the next commit recorded a two-parent merge without the
  merged content. The abort now clears the merge head first, after
  marking a fully resolved merge, so every interrupted state is either
  the merge still in progress or one `commit` refuses and a re-run
  `merge --abort` finishes.
- **A new relationship type can no longer be declared with a
  discriminator over relationships already stored under it.** The
  declare-time stability check now treats an absent declaration as
  declaring no discriminator, as the merge-time check (ADR-0082) does,
  so such a declaration is refused rather than leaving the stored
  relationships under a key slot they were never written for. Removing a
  relationship-type entry is judged the same way. A change that deletes
  every relationship it would falsify in the same transaction now lands.
  Renaming a relationship type now judges an undeclared side the same
  way: renaming an undeclared type with relationships into one that
  declares a discriminator (or the reverse) is refused as a rename
  conflict.
- **Help and manual mention ancestry refspecs.** Git ancestry suffixes
  (`main~1`, `HEAD^`, `main^2`) have resolved everywhere a refspec is
  accepted since 0.7. The help for `branch`, `tag`, `diff`, `report`,
  `merge`, `schema --at` and `query --at` now says so, and the manual no
  longer calls them unsupported.

- **The markdown change report names a relationship's discriminator**
  after its type (`DEPENDS_ON ["scanner"]`), as `diff` and the report's
  conflict lines already did, so parallel relationships between one pair
  no longer render identically.

- **`import --edge` enforces the declared discriminator.** Importing into
  a relationship type that declares a discriminator without `--disc`
  used to collapse every row between a pair onto one relationship with
  the default discriminator, stored the column as a shadowed property,
  and reported every row as imported. It is now refused, as are a null
  discriminator value, the declared discriminator property arriving as an
  ordinary field beside `--disc`, and `--disc` on a type that declares
  no discriminator (the spec's rule that parallel relationships declare
  one), and a bytes or temporal discriminator, as on the Cypher path. The
  value is coerced to the property's declared type; a blank CSV cell is the
  empty string, a valid value. The rule lives in the library's import, so
  the daemon's `import` verb and library callers get it too. **Note:**
  re-importing edges that an earlier version imported with `--disc` into
  an undeclared type now needs the type declared with a discriminator
  first.

- **A read running alongside `gc` in another process could fail** with
  an object "not found": the object database could see a loose object
  listed, find it pruned into the new pack when it opened it, and report
  a miss without rescanning the packs. Object lookups now retry a miss
  before believing it.

- **Commits and tags carry a real author.** `acetone commit`, `import`,
  `merge` (the clean-merge commit) and `tag` take `--author 'Name
  <email>'`; without it the CLI uses `GIT_AUTHOR_NAME` and
  `GIT_AUTHOR_EMAIL` when both are set (one alone is refused), and
  otherwise the neutral `acetone <acetone@acetone.invalid>` as before.
  The daemon's `commit`, `import` and `merge` verbs take
  `params.author` (`{name, email}`); the daemon never reads its own
  environment, so a socket client's commit is neutral unless it names
  an author. A malformed or header-injecting identity is refused before
  any work (the daemon's error kind is `invalid-author`). Git config is
  not read. The committer stays acetone's own neutral identity, as with
  `git commit --author`. `acetone log --json` gains `author` and
  `committer` (`{name, email}`) on each entry. Library:
  `Repository::merge_with_author`, `Repository::create_tag_with_tagger`,
  `Signature::parse` and `Signature::validate`; `NewCommit` gains a
  `committer` field. The Python example client takes an `author`
  argument.

## [0.7.0] - 2026-08-13

### Added

- **The daemon protocol is a documented, versioned artefact**
  (`docs/protocol.md`, protocol 1 — ADR-0076's deliverable): transports
  and lifecycle, framing, the full per-verb frame vocabulary, the
  error-kind registry, budgets, the compatibility policy with the
  status-body history, and the measured wire-vs-process-per-command
  comparison ADR-0074 promised (the daemon is ~10–19× faster per
  operation on a warm connection). The Python example client is named
  as the reference implementation.

- **`acetone attach`** — reattach a cloned co-tenant graph in one
  command (tenant-pulled): recreates the local-only state a `git clone`
  does not transfer (the graph marker, the graph's HEAD, local branches
  from their remote-tracking refs), idempotently — an existing branch
  is never moved and a HEAD the user has since pointed elsewhere is
  never reset. With several attachable graphs, `--graph` picks one;
  with none, a clean typed refusal. `clone` + `attach` replaces the
  three-command git plumbing dance (and the "don't run `init` in a
  clone" footgun). Library: `Repository::attach_co_tenant`.

- **Git ancestry refspecs** — `main~1`, `HEAD^`, `<rev>~N`, `^N` (a
  merge's N-th parent) resolve everywhere a refspec is accepted: `--at`
  time travel, `diff`, `report`, `log`, tags, the daemon's `params.at`,
  and `CALL acetone.diff('main~1', 'main')` — the convenience spec
  §5.2 planned under this bead — now work as written. `HEAD` names the current head (a real ref of
  that name still wins).

- **Daemon `schema` verb** — the declared schema as the same document
  `acetone schema --json` prints, optionally at a past version
  (`params.at`). With `schema-apply` this closes the read-modify-apply
  loop over the socket, which is the daemon's incremental schema path
  (documented in the manual, along with why there are deliberately no
  `declare-*` verbs and why `schema-apply` refuses mid-merge). The
  Python example client gains `schema(at=None)`.

- **`params.at` on the daemon's `query` verb** — whole-query time
  travel over the socket, exactly the CLI's `query --at`: a read runs
  against the named past version; a write with `at` is refused typed
  (`write-at-version`). The Python example client gains the matching
  `at=` keyword.

- **One daemon per worktree, enforced** (ADR-0077): `acetone serve` —
  socket or `--stdio` — takes a kernel lock at startup (released on
  process death, so a crashed daemon never wedges its successor); a
  second daemon on the same worktree is refused, naming the running
  holder. This closes the double-writer window two daemons could
  otherwise open through concurrent stale-lock recovery. Stale-lock
  recovery itself now also covers the `schema-apply` and `import`
  verbs, and detects **pid reuse** on Linux (the writer lock records
  the holder's kernel start time; a live pid with a different start
  time is positively stale) — macOS keeps the conservative
  refuse-if-pid-live behaviour.

- **`acetone report FROM TO`** — the PR-style change report
  (tenant-pulled, ADR-0072 decision 4): property-level before/after for
  every node and relationship change, commit metadata on both
  endpoints, and — while a merge is in progress — the workspace's
  conflicts with their three-way base/ours/theirs values (the same rows
  `CALL acetone.conflicts()` yields). Markdown by default (paste it
  into a review), `--json` for the structured document a curation
  surface consumes; the daemon serves the same artefact as a `report`
  verb streaming chunk frames, so the report is buildable entirely over
  the socket.

- **`acetone blame LABEL KEY`** — "why is this fact here" as one line
  per commit (tenant-pulled, ADR-0072 decision 4): every commit that
  introduced, changed or deleted the node, newest first along the
  first-parent chain, rendered as `log` renders — hash and subject,
  import provenance trailers indented beneath — with `--json` mirroring
  `log --json`'s row shape. An absent node is "not found"; a node that
  exists only uncommitted says so. **Breaking (CALL surface):**
  `CALL acetone.blame` now yields a fourth column, `subject`, so the
  same one-line answer is buildable entirely over the daemon socket.

- **`acetone serve --stdio`** — the frame protocol over stdin/stdout
  (the LSP child-process pattern; ADR-0076's companion feature): the
  host spawns the daemon and owns the pipe, so there is no socket path,
  no stale-socket reclaim and no kernel-ACL question. Stdout carries
  nothing but frames (no readiness line — the server-first hello is the
  readiness signal; logs go to stderr), and closing stdin is the
  graceful shutdown. Same verbs, same budgets; `--socket` and `--stdio`
  are mutually exclusive and one must be chosen.

- **Daemon `export` and `fsck` verbs** (Phase 12 verb parity): `export`
  streams a table — or, with neither `label` nor `edge`, every table,
  each announced by a `table` frame — as `chunk` frames rendered by the
  same code as the CLI's `acetone export`, with no path ever crossing
  the wire (the peer names its own files); `fsck` streams findings as
  frames and reports `{clean, errors, advisories}`. `serve --help` now
  describes the full verb set rather than the unit-1 build.
- **Graceful SIGTERM drain for `acetone serve`** (ADR-0074 §7's
  anticipated refinement): on SIGTERM the daemon stops accepting,
  unlinks its socket immediately (new connections fail fast), lets each
  in-flight request complete before its connection closes, waits up to a
  grace period (default 30 s, `ACETONE_SERVE_DRAIN_GRACE_SECS`) for
  handlers to finish, and exits 0. A second SIGTERM during the drain
  forces an immediate exit (nonzero).

### Fixed

- **The standalone-workspace guard sees every worktree**: `init
  --co-tenant` and `attach` refused to layer a graph onto a standalone
  acetone repository, but probed only the invoking worktree's refs —
  from a linked worktree they were blind to the main worktree's
  workspace. The guard now scans all worktrees.
- **`fsck` of a multi-graph repository checks every graph** (the
  auto-detecting path, no `--graph`): it now scopes to the union of the
  graph namespaces instead of falling back to the whole-store walk that
  reported the user's own code commits as findings.
- **The pre-split shared workspace ref is cleaned up** by the first
  write after a sole co-tenant graph migrates to its per-graph ref —
  previously it lingered as a dead ref (harmless: the per-graph ref
  always wins; the correctness hazard was closed in 0.6.0).
- **Per-graph linked-worktree durability anchors** (the known limitation
  recorded at the Phase 11 boundary): two co-tenant graphs saved from
  one linked worktree no longer clobber a single shared anchor — each
  keeps its own foreign-`git gc` protection, under a new
  `refs/acetone/worktree-graph-anchors/<worktree>/<graph>` namespace
  (separate from the legacy flat one, whose ref files git's D/F rule
  would forbid writing beneath). Legacy and standalone anchors keep
  their exact lifecycle; gc's staleness sweep and fsck's coverage scan
  handle both forms with one rule.

### Changed

- **Breaking (daemon protocol):** the `status` verb's `ok` body is now
  exactly the document `acetone status --json` prints — it gains
  `schema_entries`, `workspace` (`"clean"`/`"dirty"`) and the
  `merge: {in_progress, conflicts_remaining}` block (null outside a
  merge), reports the branch by its short name (`main`, not
  `refs/heads/main`), and **drops the `dirty` boolean** in favour of
  `workspace`. One shape for both machine surfaces, rendered from one
  gathered set of facts, so a daemon embedding no longer reconstructs
  merge state by peeking git refs (acetone-sye1).

## [0.6.0] - 2026-08-11

### Added

- **`acetone serve`** — the per-repository daemon over a local `0600`
  unix domain socket (ADR-0074): versioned hello, length-prefixed JSON
  frames with a 16 MiB cap, the `query` verb (read and write — a
  write's terminal frame carries its summary counts, and a write may
  opt into relationship-type coinage with `params.autodeclare`) with
  streamed rows and the advisory channel, a read-only `status` verb,
  `schema-apply` and `import` verbs whose document/source streams in as
  `chunk` frames (no path ever crosses the wire, ADR-0074 §4 — a
  streamed import is staged to a daemon-private file the peer never
  names), and the `CALL acetone.log/conflicts/diff/blame` procedures
  reachable through `query`, the ref-advancing verbs `commit`, `branch`,
  `checkout`, `merge` and `resolve` (operating on the one shared
  per-worktree workspace — a connection is a view onto it, like
  concurrent CLI processes; per-connection isolated sessions are
  anticipated future work), **daemon-only stale-writer-lock recovery**
  (a write that hits a lock left by a SIGKILLed writer breaks it and
  retries once when the recorded pid names no live process — so
  `acetone serve` no longer crash-loops on a dead writer's lock; a live
  pid is always refused, never wrongly broken; ADR-0074 §8), writes
  serialising on the existing single-writer lock, per-query budgets unchanged, and a
  `--max-concurrent` bound (default 4) on their sum, a separate
  connection cap, read/write idle timeouts against slow/stalled peers,
  typed error kinds with span-aware rendering, and stale-socket reclaim
  so a host restart after a crash rebinds cleanly. A worked **non-Rust
  client** — `examples/acetone_daemon_client.py`, stdlib-only Python —
  drives an import/query/coin/schema-apply/status/commit/branch/merge
  session over the documented frame protocol, showing the daemon needs
  no acetone library to embed.
- **Multiple co-tenant graphs in one repository** (acetone-j6ui): a
  repository can now host several acetone graphs alongside its code,
  each on its own ref namespace and its own per-graph workspace, so
  their writes are isolated. `acetone init --co-tenant <name>` no
  longer refuses a second graph; a new global `--graph <name>` flag
  selects which one a command operates on (a repository with a single
  graph still needs no flag); `acetone graph list` shows the names; and
  a command that cannot choose says so, naming `--graph`. Library:
  `Repository::open_graph`, `Repository::list_graphs`,
  `fsck::check_path_graph`.

- **`acetone rename-rel-type OLD NEW`** — rename a relationship type,
  healing the near-duplicate predicates that autodeclare (ADR-0060)
  otherwise accumulates one-way (`was influenced by` → `influenced by`,
  ADR-0072 / acetone-lwv2). It rewrites every edge of OLD to NEW in one
  commit (both the forward and reverse maps, so `edges_rev` stays
  consistent) and moves the schema declaration. Renaming into a type
  that already exists is a **merge**: edges that would collapse onto an
  identical key are refused (naming them) unless `--merge` is given,
  which unions their properties and still refuses a property the two
  edges disagree on; irreconcilable declarations (differing
  discriminator regimes or property types) are refused. Workspace-level
  — past versions keep the old type. Library:
  `Repository::rename_rel_type`.

### Changed

- **A co-tenant graph's uncommitted workspace now lives on a per-graph
  ref** (acetone-j6ui): `refs/worktree/acetone/<graph>/workspace` and
  `.../<graph>/merge-head`, rather than the shared
  `refs/worktree/acetone/workspace`, so two graphs in one worktree no
  longer race a single workspace ref. Disposable per-worktree state, so
  no format bump: a graph written before this reads its workspace
  through a fallback to the old shared name, and the first write moves
  it to the per-graph ref (the pre-ADR-0014 migration path, extended).
  Standalone repositories are unchanged — they keep the global names.

### Fixed

- **fsck of a co-tenant graph now scopes to that graph's namespace**
  (acetone-j6ui): it walked `refs/heads/*`/`refs/tags/*`
  unconditionally, so in a repository shared with the user's own code
  (Phase 8 co-tenancy) it reported their non-acetone branch commits as
  findings. It now walks only the opened graph's
  `refs/heads/acetone/<graph>/` and tag namespace; `check_path`
  (the damaged-workspace entry) resolves the namespace the same way,
  falling back to standalone scope on an ambiguous marker.

## [0.5.0] - 2026-08-06

Acetone 0.5.0 is the "used in anger" release: the first project to build on acetone has begun doing so, and this release ships what that early use pulled — an **open vocabulary** (opt-in relationship-type autodeclare, declarative `schema apply`, surrogate `_id` minting, phrase-shaped type names) and **parallel relationships completed end-to-end** (declarable, importable, and now creatable and editable from Cypher), alongside the 0.4.x quality tier: stricter openCypher scoping (conformance 56.07% → 56.92%, still zero failures), bounded-and-cheap refusal of pathological queries, and per-record import memory bounds.

**Compatibility**: `format_version` stays **1** — repositories written by 0.1–0.4.x binaries are read and written unchanged. One data note: edges imported with `--disc` by earlier binaries may carry a stale record value under a property name that a schema later declares as the discriminator; reads now shadow such values (the key is the identity) and the next write heals them.

**Behaviour changes to note when upgrading**: the `schema --json` `relationship_types` shape changed from name strings to objects (the shape is explicitly unstable pre-1.0; every breaking change is CHANGELOG'd — now a recorded commitment in STABILITY.md); a typo'd property in Strict-mode `MATCH` now binds and returns 0 rows with a did-you-mean advisory instead of erroring (ADR-0070's open shape); `SET`/`DELETE` on discriminated edges now target the matched edge exactly (previously the wrong key — see Fixed); and library consumers: `BindError::UnknownProperty` is removed and `EvalCtx` is no longer struct-literal constructible.

### Added

- **Cypher-created parallel edges** (acetone-z093.5, ADR-0073, completing ADR-0030's reserved slot): when a relationship type declares a discriminator property, `CREATE`/`MERGE` resolve that property's value into the edge key — two creates with different values coexist; the same value is the usual duplicate refusal; MERGE matches per value. The discriminator is stored key-only and **re-exposed on read under its declared name, with the key winning any collision with a stale record value** (which the next write drops) — so `r.<disc>` also works on record-empty `import --disc` edges. `SET`, `REMOVE` and a whole-map `SET` that drop or change it are refused as identity changes, compared against the key; a declared discriminator absent from a `CREATE` map — or supplied as null, the unset-parameter trap — is refused: explicit identity, the node-key rule. Deferred-typed values (bytes, temporals) are refused from discriminators exactly as from node keys.

- **Relationship property types are now real** (acetone-7qw.12): `declare-rel-type` takes repeatable `--type <property>:<type>` flags, `acetone schema` renders them (JSON note: `relationship_types` entries are now objects `{name, discriminator, types, required}` rather than bare name strings — the `--json` shape is unstable pre-1.0), and declared types are enforced exactly as node ones are — on write, at declare time against existing relationships, re-validated at merge (a new `rel-wrong-type` conflict row kind in `CALL acetone.conflicts()`, with the relationship type in the `label` column), and checked by `fsck` as an advisory. Previously a relationship property type was declarable through the library, stored, and silently meaningless. A discriminator-named property is judged in both stored positions.

- **Relationship-type autodeclare, strictly opt-in** (ADR-0060, acetone-nc91): `acetone query --autodeclare`, the shell's `:autodeclare on|off`, and the library's `Session::autodeclare(bool)` let a write coin an unknown relationship type in `CREATE`/`MERGE` position — a deterministic empty definition appended to the schema in the same transaction as the data, announced by an advisory. Off by default; reads never coin a type; while a merge is unresolved a coining write is refused (it would otherwise silently resolve a schema conflict by-write). Convergent coinage of the same type on two branches merges cleanly.

- **`acetone schema apply`** (acetone-yx1o.1): consume the `schema --json` document declaratively — diff against the current schema, report per-entry outcomes, stage additions and changes in one transaction (a declare-time refusal rejects the whole document), never remove, idempotent on re-apply; `--dry-run` prints the plan. Within an entry the document is desired state (omitting a facet drops it — the plan says so); across entries apply never removes. Also the first CLI surface that can declare a surrogate label (`"surrogate": true`). Hand-edited documents are guarded: unknown fields, unknown type names, and duplicate JSON keys within one object are refused, and `apply` refuses outright while a merge is unresolved (it would otherwise silently resolve conflicted schema entries).
- **Surrogate `_id` minting** (spec §2, acetone-yx1o.4): `CREATE` on a `KEY SURROGATE` label mints a ULID `_id` at creation, visible to the creating query's rows; an explicit `_id` is respected; `MERGE` matches before minting again. Natural-key labels are untouched.

### Changed

- **ORDER BY and aggregation scoping now enforce the openCypher grouping-key rules** (acetone-1qj): an aggregate in ORDER BY after a non-aggregating projection, an ORDER BY reference that does not reduce to projected grouping keys/aliases after DISTINCT or aggregation, and a projection item mixing an aggregate with anything but simple projected grouping keys are now compile-time errors (`InvalidAggregation`, `UndefinedVariable`, `AmbiguousAggregationExpression`) instead of over-accepted. Published TCK pass rate rises 2185 → 2218 of 3897 (56.07% → 56.92%), still with zero failures.
- **Changing a relationship type's discriminator while relationships of that type exist is now refused** (`GraphError::RelDiscriminatorChanged`) — including the silent wipe a definition-replacing redeclare performed: a library caller that redeclared a discriminated relationship type over live relationships previously succeeded and dropped the discriminator; it now errors and requires an explicit `migrate`.
- **Declared property types no longer close a label's shape** (ADR-0070). Previously, declaring any property type made node-pattern map literals reject undeclared property names (`CREATE (:Host {…, ip: …})` failed `unknown property`) while `SET` accepted them. Now undeclared properties are legal on every path, symmetrically; on a typed label they produce a stderr typo advisory (with did-you-mean) instead of an error. Note the flip side: a Strict-mode `MATCH (h:Host {typo_prop: v})` that previously errored now binds, matches nothing, and advises — check stderr when a query unexpectedly returns 0 rows. Type *enforcement* on declared properties (ADR-0066) is unchanged.

- `acetone query` and `acetone shell` now arm a **60-second wall-clock budget by default** (each takes `--timeout <seconds>` to change it, `0` to disable; a cut-off query fails with a typed error naming the flag). The deterministic work caps are unchanged and still apply; the timeout bounds how long they may take to be reached on a store-backed graph (ADR-0069). The library's `QueryLimits::default()` is untouched — embeddings stay deterministic unless they opt in.
- Deep-access API: `acetone-cypher`'s `EvalCtx` gained a private cache field, so it can no longer be constructed by struct literal outside the crate (use `EvalCtx::new`); `BindError::UnknownProperty` is removed (no longer produced — ADR-0070) and `BoundQuery` gained the public `undeclared_shape_properties` field. The curated `acetone-core` surface is unaffected.

### Fixed

- **The import UNIQUE-violation path is no longer quadratic** (acetone-7qw.2, Phase 9 security review): violation reporting re-scanned every interned unique value per violation; an inverse claim-key index makes reconstruction O(1) per violation (measured 6.10 s → 0.72 s at 400k workspace values).
- **CSV/NDJSON import memory is now bounded per record** (acetone-7qw.4, Phase 9 security review): a single pathological record — a newline-less multi-gigabyte NDJSON file, one huge quoted CSV field — previously allocated its whole size despite ADR-0062's bounded-memory promise. A 64 MiB per-record cap now refuses with a typed error (`--format json` still whole-parses, per the ADR's recorded residual). And a schema declaring more than 65536 distinct UNIQUE (label, property) pairs now yields a typed import error instead of panicking the process (acetone-7qw.3).

- **Item-wise Cypher edits on discriminated (parallel) edges targeted the wrong edge** (acetone-z093.4, the o8r hazard, live since `import --disc` in 0.1): `MATCH` binds an edge by its full key — including the discriminator — but `SET`/`DELETE` recomputed identity with a `Null` discriminator. Shipped symptoms in 0.4.0: `DELETE` reported deletions that did not happen; `SET` silently minted phantom `Null`-key edges (`fsck`-clean corruption); `DETACH DELETE` of a node with discriminated edges failed outright with a dangling-relationship error; and a delete-plus-create in one statement could silently overwrite an unrelated edge's record. All four now use the bound edge's exact key. Cypher `CREATE` still writes a `Null` discriminator — the create side is acetone-z093.5.

- With several usable index hints on one pattern, the planner now sizes every alternative (candidate counts only — no point reads) and materialises the smallest, instead of taking the first that fits its budget: an under-cap unselective equality no longer beats a far more selective range on the same pattern (previously measured 65× off the best available plan). Sources that cannot size keep the previous serve-order behaviour. Two knock-ons worth knowing: sizing is unmetered enumeration work (bounded per probe by the cost model's candidate cap), and a store read error on a *losing* probe's index can now surface on a query that previously never touched that index — stricter, not looser.
- The chained-comparison expansion budget now counts string payload bytes as well as expression nodes, so a long string literal duplicated by a comparison chain is refused up front rather than admitted at ~1/780th of its real allocation weight (a 4 MB query could transiently allocate 3.1 GB inside the old cap). Long strings outside chains are unaffected.
- The governed scan pathology (a fresh anchor in a pattern comprehension or pattern predicate, re-evaluated per row) is now refused in seconds rather than minutes: label-scan materialisations and expansion probes are memoised per evaluation context, while the governor's deterministic charges stay byte-identical — limits trip at exactly the same point as before (measured on the shipped CLI against a 20k-node store-backed repository: 702.9 s → 9.9 s to the typed refusal). Both memos' retention is capped (1M cached tuples for expansion probes, 1M nodes for label scans — the latter added by the phase's milestone security review, which measured 2.36 GB retained from a 2.5 KB query before the cap); past a cap, scans and probes still run and still charge, they just stop being retained.
- The ORDER BY/aggregation grouping-key validation runs in linear time on large queries (a structural-digest index replaces a probe that measured quadratic — 32.8 s of bind time at 408 KB of query text; found by the milestone security review, which also noted binding runs before the wall-clock governor and so was otherwise uncovered).

- The public-API freeze gate now signature-tracks the library crates behind the façade (`acetone-graph`, `acetone-model`, `acetone-store` and `acetone-prolly` join `acetone-cypher` as full-signature snapshots, alongside `acetone-core`'s re-export list), closing the blind spot the 0.4.0 notes described: a shape, attribute or method change to a re-exported type now fails CI in the crate that hosts it, wherever it lives. See STABILITY.md.

## [0.4.0] - 2026-08-01

**At scale, and in conformance** (Phase 9). The query engine stops declining
large parts of openCypher, and the storage and verification paths stop
assuming everything fits in memory or in one pass. openCypher TCK conformance
rises to **2185 / 3897 (56.07%) with zero failures**, from 1602 (41.1%) at
0.3.1; every residual parse rejection is individually enumerated and justified
in `docs/conformance.md`.

Indexing becomes *beneficial* rather than merely present: seeks now reach the
shipped read path and win outright where they should — 17× on a
0.27%-selective range and ~600× proving a bucket empty, both against an
identical unindexed twin repository; 1104× on a primary-key lookup, against
the label scan it replaces (the twin cannot show that one, since both twins
declare the same key and so run the same plan). All measured through
`Session` at 110,200 nodes. Where a seek would lose, it now **declines to the
scan** — the regime that at that scale ran up to 37× *slower* than no index
before ADR-0065.

A minor bump, so pre-1.0 it carries deliberate breaking changes: three frozen
types are now `#[non_exhaustive]`, and a declared property type is enforced
where it previously was not. Both are called out below. No on-disk format
change — `format_version` stays 1 and 0.1–0.3.x repositories are read and
written unchanged.

### Added

- **Query-language coverage**: pattern comprehensions
  (`[ (a)-[r]->(b) WHERE p | expr ]`), label predicates in expression
  position (`WHERE n:Label`), chained comparisons (`1 < 2 < 3`),
  `CALL … YIELD` aliasing and `YIELD *`, and bidirectional relationship
  patterns.
- **Streaming import** (ADR-0062): a source larger than memory imports in
  bounded resident memory — records are pulled one at a time and staged in
  batches (`--batch-size`, default 8192). The bound is unconditional for
  UNIQUE-free imports; with unique-constrained labels the tracker is
  compact but grows with those labels.
- **Index range seeks and primary-key point lookups** reach the shipped
  read path: inequality/range predicates on an indexed property, composite
  index seeks, and `KeySeek` on a label's declared key are planned and
  served through `Session`, declining to a scan when unselective (see the
  cost model under *Changed*).
- **Index-backed UNIQUE enforcement**, including uniqueness within a single
  statement's writes, keyed by the memcomparable value encoding (so
  `0.0`/`-0.0` and NaN behave correctly).
- **`fsck` anchor-completeness checks** (ADR-0063) for commits and
  workspace refs — the "clean now, data gone after `git gc` later" class is
  reported while it is still recoverable, including for pre-ADR-0014 legacy
  workspaces.
- **Worktree-aware `gc`** and a streaming `fsck` canonical-map rebuild, so
  both operate on repositories whose node maps exceed memory.
- An **advisory when a query names an undeclared label** in expression
  position, catching typo'd labels that would otherwise just return no rows.
- **`declare-label --type <property>:<type>`** — property types are
  declarable through the CLI, taking `bool`, `int`, `float`, `string`,
  `bytes`, `date`, `time`, `datetime`, `duration` and `list`. `acetone
  schema` renders what is declared, in both the text and `--json` forms.
  They were previously reachable only from the library.

### Changed

- **`WITH … WHERE` now filters after `SKIP`/`LIMIT`**, matching
  openCypher's sub-clause order. Queries combining them can return
  different (now-conformant) results, and an `ORDER BY` key error can
  surface on rows the `WHERE` would previously have discarded first.
- **Aggregates inside comprehension, quantifier and `reduce` bodies are
  compile-time errors** (`InvalidAggregation`) rather than silently wrong
  answers; aggregate slots are keyed by expression identity, fixing wrong
  values when an aggregate sat in a skipped `CASE` branch.
- **`merge_base` runs in two linear walks** (paint-down maximal-common
  ancestors), flat across histories that previously grew its cost
  quadratically.
- **Parse-time resource bounds**: a chained-comparison desugar bomb and
  allocation-amplifying query shapes are refused in milliseconds at
  megabytes (previously unbounded before any governor existed), and anchor
  scans in pattern comprehensions/predicates are charged against a
  dedicated scanned-candidate budget (ADR-0064) with a typed
  `ResourceExceeded` error.
- **A declared property type is now a constraint, not an annotation**
  (ADR-0066). It is enforced when a transaction saves, when a type is newly
  declared or changed over existing data (which is refused, naming a
  violating node — `declare-label` still names them all), and at merge —
  where a breach is reported as a conflict rather than an error. `float`
  admits an integer, matching what import already did; nothing else widens.
  This is a deliberate spec change (§2): writes that contradicted a
  declaration were previously accepted, and were already getting wrong
  answers from any seek over that property. No on-disk format change.

  **Library consumers: `Transaction::save`/`commit` can now fail where they
  previously succeeded.** Installing a declaration that the data already
  present contradicts is refused, not only through `declare-label` but
  through `put_schema` on any transaction. Nodes the same transaction
  rewrites or deletes are excluded, so a retype and its backfill still land
  together. No signature changed; both already returned `Result`.
- **An unfinished merge no longer trusts its own declared types.** A merge
  that produces graph-level violations persists the merged manifest as the
  workspace and rebuilds indexes over it; the commit is refused, but that
  workspace stays queryable, and in it one branch's declaration can sit
  beside the other's contradicting data. A seek relying on the declaration
  could then return fewer rows than the equivalent scan. Until the merge is
  completed or aborted, seeks that would depend on a declared type fall back
  to a scan — correct, and slower only for string pins. This holds for the
  whole merge, including after conflicts have been resolved but before the
  merge commit lands.
- **A primary-key point lookup is served by a seek.** `MATCH (h:Host
  {hostname: "db1"})` previously scanned every node of the label, because
  a string key pin could not rule out a `bytes`/temporal value equal to
  the pin's text rendering. It now consults the key property's declared
  type, exactly as an equality seek does — so typing your key properties
  is what buys the lookup. On a 110,200-node graph: 240.9 ms to 0.25 ms.
- **Indexes are now chosen by estimated cost** (ADR-0065). A seek does one
  random point read per matching row where a scan reads sequentially, so a
  seek only wins while selective. Both the equality/composite and range
  paths now estimate what the scan would cost, spend a fixed fraction of it,
  and otherwise decline to the scan. The cliff this removes was severe:
  cases measured at 53x, 18x and 12.5x slower than no index at all now run
  within 1.04-1.23x of a scan, while selective queries gain outright
  (0.16-0.24x). The residual is a constant — a declining seek has still paid
  for its index probe and one cardinality sample — so it is only negligible
  relative to a scan worth avoiding: within ~1% at 110,200 nodes, but
  1.2-2x on a graph small enough for the whole scan to take a millisecond.
- **`WHERE` equality predicates use indexes.** `MATCH (n:L) WHERE n.p = 1`
  previously scanned; only the inline form `MATCH (n:L {p: 1})` used an
  index. Seek hints now carry their own pinned values, so both forms plan
  the same way.
- Seek hints are an ordered candidate list rather than a single choice, so a
  hint the cost model declines at runtime falls through to the next instead
  of discarding a usable plan.
- **BREAKING (library): `GraphError` is now `#[non_exhaustive]`.** A downstream
  `match` over it must carry a wildcard arm; add one and every future variant
  becomes a non-event for your build. This is a one-time break taken
  deliberately at a minor boundary, because the alternative is breaking
  consumers every time the repository layer grows an error (`NothingToCommit`
  in 0.3.1, `PropertyTypeViolation` in this release).
- **BREAKING (library): `QueryLimits` and `ResourceLimit` are now
  `#[non_exhaustive]` too**, and `QueryLimits` gains chainable setters —
  `QueryLimits::default().with_max_result_rows(1_000)` — because a
  non-exhaustive struct cannot be built from another crate even with
  `..Default::default()`. Both types grow whenever the governor grows a cap
  (this release added `max_scanned_candidates` / `ScannedCandidates` with
  ADR-0064, itself source-breaking), so closing them now makes every future
  cap a non-event. Read access to the fields is unchanged.
- **Note on the public-API gate.** It caught the `acetone-cypher` changes
  above (that snapshot is signature-tracked) but is blind to the `GraphError`
  one: types re-exported from `acetone-graph`/`-model`/`-store` appear in the
  core snapshot by name only, so a change to their internals re-blesses to an
  empty diff (`acetone-7qw.5`). Hence the manual notes here. See STABILITY.md.

### Fixed

- `UNWIND` streams into a following `LIMIT` instead of tripping the
  result-row governor, and bound relationship-list var-length patterns no
  longer over-match.

## [0.3.1] - 2026-07-24

A **quality, security, and documentation** release. No new headline capability
and no on-disk format change (`format_version 1`; 0.1–0.3.0 repositories are
read and written unchanged) — this release hardens the workbench against
hostile input, closes constraint-enforcement and terminal-spoofing gaps found
by dogfooding, ships a complete operator's manual, and automates the release
path. openCypher TCK conformance rises to **1602 / 3897 (41.1%)** from 1596 at 0.3.0.

### Added

- **The acetone operator's manual** — an mdBook (`docs/manual/`, published to
  GitHub Pages) covering installation, a worked asset-registry example, a
  Cypher query cookbook, importing, history/branch/merge, schema and indexes,
  maintenance and migration, a recovery runbook, and a library/CLI reference.
  Every command and output in it is driven against the real CLI, and a CI job
  (`docs/manual/verify.sh`) plus link-checking keep the examples honest.
- **Query parameters on the CLI**: `acetone query --param KEY=VALUE`
  (repeatable) binds `$KEY`; VALUE is parsed as a Cypher literal — number,
  quoted string, `true`/`false`, `null`, or a list/map of literals — so
  quoting and typing match the language, and a bare unquoted word errors
  rather than silently binding a string. The shell gains `:param`/
  `:param-clear`, `--param` composes with `--at`, and the library gains
  `Session::query_at_with` and `acetone_cypher::parse_literal`.
- **`acetone log --all`** walks every branch tip, not just the first-parent
  chain, so a merged-in branch's commits are visible; merge commits show their
  parents on a structural line that repository-controlled message content
  cannot forge. Default `log` output is unchanged.
- **`acetone branch NAME [REFSPEC]`** creates a branch at an arbitrary start
  point (commit, branch or tag), and **`acetone branch --delete NAME`** removes
  one (refusing the checked-out branch), so branch recovery no longer needs raw
  `git update-ref`.
- **`acetone commit --allow-empty`** (and library
  `Transaction::commit_allow_empty`): deliberately record a commit with no
  content change — a marker commit — now that plain `commit` refuses one
  (ADR-0056).
- **Streaming counts**: `Snapshot::node_count`/`edge_count`/
  `schema_entry_count` count without materialising records; `acetone status`
  uses them, so status stays cheap on large graphs.
- **Release automation**: publishing a release now triggers a workflow that
  opens the Homebrew-tap formula-bump PR automatically, and each release
  archive carries a signed SLSA build-provenance attestation
  (`gh attestation verify …`). The release flow is also encoded as a tracked
  beads formula (`.beads/formulas/release.formula.toml`, ADR-0057).

### Changed

- **Constraints are enforced on every write surface.** `import`, `put-node`,
  and `declare-label` (retrofitting `--require`/`--unique` over existing data)
  now run the same existence and UNIQUE checks as a Cypher write, failing
  atomically and naming the offending nodes, and `fsck` reports pre-existing
  breaches as advisories. Previously `import` and `put-node` could commit a
  node a Cypher `CREATE` would reject.
- **`AT`/`--at` resolve short tag names and peel annotated tags** with
  git-parity precedence (exact ref path → tag → branch → commit hash), so time
  travel to a tag works the way `log`/`fsck` already did.
- **Graph-level merge violations surface through the whole resolution flow**
  (ADR-0058): while a merge is in progress and every cell conflict is
  resolved, `Repository::conflicts()` re-derives graph violations (dangling
  edge, missing required property, UNIQUE collision) live over the resolved
  workspace, so a violation the merge composed — or one a resolution
  introduced — is visible before commit refuses it: `acetone resolve` warns
  about violations it leaves, `status` counts them, and the merge-completion
  refusal now **names each violation** (`GraphError::MergeViolations`)
  instead of refusing anonymously. `CALL acetone.conflicts()` gains a leading
  `kind` column (`cell` | `dangling-edge` | `missing-required` | `unique`)
  and yields one row per violation. Library note: `PersistedConflict` is
  renamed `WorkspaceConflict`, whose `Graph` variant now carries the
  violation record.
- **Repository lifecycle hardening** (ADR-0056): `Transaction::commit` now
  refuses a commit that would record no change
  (`GraphError::NothingToCommit`) — merge completions are exempt, and the
  guard now lives in the library rather than as a CLI-side check; an
  interrupted `checkout` (crash between its two ref updates) is recovered by
  simply re-running the same checkout, and the update ordering is a
  documented contract; `Repository::open` is now strictly read-only — a
  fresh `git worktree add` worktree reads its checked-out commit directly
  and gains its workspace ref on first write, so read-only commands work on
  read-only filesystems and never contend with a writer.
- **`migrate` rewrites annotated tags** onto the rewritten history and swings
  every ref (branches, tags, workspace) in a single journalled, crash-safe
  transaction that a re-run completes; signed tags are refused rather than
  silently invalidated.
- **Clearer errors and cleaner output**: an undeclared-label error now suggests
  `declare-label`; write-only queries no longer print a spurious `(no columns)`
  line; map projections, out-of-range integer literals, and blame key-arity
  mismatches get actionable messages; and a duplicated error cause on lock/init
  failures is fixed.

### Fixed

- **Denial-of-service via deeply nested runtime values**: a query building a
  200 000-deep value with `reduce` (then `DISTINCT`/`ORDER BY`/grouping) aborted
  the process with a stack overflow. Runtime value construction is now bounded
  (`ResourceLimit::ValueDepth`), and query parameters are bounded at ingestion.
- **Executor resource accounting**: variable-length expansion, aggregation
  grouping, and `replace()` string amplification are now charged against the
  work/collection budget, and CBOR array/map preallocation is capped — closing
  memory-amplification and expansion-blow-up vectors.
- **`gc` hardening**: a crafted pack-sidecar stem could delete files outside
  the object directory (path traversal, now validated); a co-tenant graph could
  claim another graph's refs (now an explicit ownership allow-list); a graph
  name from a hand-crafted marker is revalidated on open; and a TOCTOU against a
  concurrent `git worktree add` is closed by re-checking under the writer lock.
- **fsck** now peels annotated tags and follows symbolic refs (rather than
  aborting), and dedups shared chunk sets across history so deep repositories
  are not re-walked per commit.
- **Cypher lexer** accepts the `i64::MIN` literal and its hex/octal forms; the
  `SET x = <entity>` and `MERGE … ON CREATE`/`ON MATCH` gaps the TCK pins are
  closed (+4 scenarios: 1598→1602).

### Security

- **Terminal spoofing**: zero-width and invisible Unicode characters in
  identifier-shaped output (labels, keys, relationship types, branch names,
  including identifiers projected into query result cells) are now escaped,
  completing the bidirectional-override defence shipped in 0.1.1; property
  values keep legitimate emoji sequences.
- **Persistence guard**: values that do not round-trip through query semantics
  (bytes and temporals) are rejected as node-key properties, so node identity
  can never diverge from comparison semantics.
- A milestone security review over the whole release diff accompanies this
  release; see `docs/reports/phase-0.3.1.md`.


## [0.3.0] - 2026-07-23

A **co-tenancy** release: an acetone graph can now live inside an ordinary git
code repository — its own refs alongside the code's history in one object
store — with the destructive operations provably staying in the graph's lane.

No on-disk format change: the format stays at `format_version 1`, and 0.1/0.2
repositories are read and written unchanged.

### Added

- **Co-tenant mode** (ADR-0049/0050): `acetone init --co-tenant <graph>`
  initialises a graph inside an existing code repository. Graph branches live
  under `refs/heads/acetone/<graph>/*`, graph tags under
  `refs/tags/acetone/<graph>/*`, and the graph's current-branch pointer at a
  local-only symref — the user's code branches and git `HEAD` are never
  touched. Co-tenant repositories are detected on open via an on-disk marker;
  standalone repositories behave exactly as before, byte for byte.
- **Format evolution machinery** (ADR-0048/0052): manifest decoding now
  dispatches on the stored `format_version` to retained per-version decoders
  (read-old-write-new). A future format bump will leave old commits readable
  in place — no history rewrite, no force-push — which is what makes a format
  change safe for a graph sharing a repository with code. The rewrite-based
  `migrate` remains available as a deliberate opt-in for standalone
  repositories.

### Changed

- **`gc` is graph-scoped** (ADR-0051, reading B): consolidation packs only the
  objects reachable from the graph's refs, with an explicit guard so nothing
  reachable from a non-graph ref (including `refs/remotes/*` in clones) is
  ever repacked or pruned — the user's code storage is left exactly as git had
  it. Tests prove a code-only object survives `gc` untouched and code refs
  survive `migrate`.
- **Consolidation packs are `.keep`-marked** (ADR-0053), so a foreign
  `git gc`/`git repack` — including git's automatic `gc.auto` — leaves
  acetone's content-aware deltas intact. Proven against the real
  `git repack -a -d`.
- `merge()` on a detached HEAD now reports `NoCurrentBranch` before
  `DirtyWorkspace`, matching the actual precondition failure. Co-tenant init
  refuses to layer a graph onto a repository that already holds a legacy
  (pre-workspace) standalone acetone graph, rather than misbehaving later.

## [0.2.0] - 2026-07-20

### Changed

- **The `acetone-core` library API is frozen** (ADR-0046). The curated headline
  surface re-exported at the crate root now follows semantic versioning —
  additive-only within 0.2.x, breaking changes require 0.3 — and is guarded
  against silent drift by committed public-API snapshots checked in CI (the API
  analogue of the format goldens). `QueryLimits`, `QueryResult`, `ResourceLimit`
  and `QueryValue` (the query result/parameter value type) are now re-exported
  at the crate root, completing the query surface. The whole-crate module
  re-exports remain available as *unstable* deep access. See `STABILITY.md`.

  No on-disk format change: `format_version 1` repositories are read and written
  unchanged.

## [0.1.1] - 2026-07-14

A CLI and Cypher **ergonomics** release — no on-disk format change, so 0.1.0
repositories are read and written unchanged. It makes the workbench pleasant
to drive by hand and gives error messages the same discipline the storage
engine already had. Every user-facing wording change is now pinned by
snapshot tests, so it can't silently regress.

**Clearer, actionable errors.** Node keys render readably (`Person [alice]`)
instead of leaking Rust internals; every Cypher error carries a `line L,
column C:` location (execution errors gained it — the byte-offset noise is
gone); unknown labels, properties, functions and relationship types suggest
the nearest declared name (`did you mean "hostname"?`); a bare `(Topic {…})`
or `[LINK]` explains the missing colon; and `DuplicateKey` gives the correct
MERGE idiom instead of misadvising. All attacker-writable text reaching the
terminal is escaped — including the bidirectional "Trojan-source" control
characters, so a hostile clone's labels, values or branch names can't visually
reorder your terminal.

**A CLI that reads like one.** `acetone --help` is grouped by role (everyday /
schema / data & query / maintenance / plumbing) with a note on how each
command relates to git; `cypher` is an alias for `query`; unique command
prefixes resolve (`acetone st` → status); `import`/`export` take a consistent
`--format` flag; and `acetone` from a **subdirectory** now finds the
enclosing repository (like `git -C`), preserving the config-isolation
boundary.

**See and script the graph.** New `acetone schema [--at <ref>]` displays the
declared labels, keys, relationship types and indexes for any version. A
`--json` flag on `status`, `log`, `branch`, `diff`, `list-nodes`, `get-node`
and `schema` makes the read commands scriptable (the JSON shape is not yet
frozen — it may change before 0.2).

**A real shell.** `acetone shell` now has readline line editing, history and
recall; a branch-aware prompt with a dirty marker; in-shell `:declare-*`,
`:commit`, `:status` and `:schema`; wide-character-aware table alignment; and
errors routed to stderr. It stays scriptable when input is piped.

## [0.1.0] - 2026-07-11

First release. Acetone is a **solo, git-native workbench for a
version-controlled asset registry**: a labelled property graph stored as
Dolt-style prolly trees inside an ordinary git object database, queried with
openCypher and driven from a single-binary CLI. Imports become audited commits,
diffs become change reports, and any git remote is backup and transport.

### Storage engine and data model

- **History-independent prolly trees** over the git object store: identical
  graph contents always yield identical tree hashes regardless of the order of
  operations that built them.
- **Deterministic encodings** — memcomparable keys (byte order equals logical
  order) and canonical CBOR values. The on-disk format is frozen at
  `format_version = 1` and golden-pinned; any change bumps the version.
- **Natural-key node identity** — a node is identified by its (primary label,
  key tuple), declared in the schema; key properties are immutable and `SET`
  can never change them.
- **Reproducible derived maps** — reverse edges and secondary indexes are
  rebuilt bit-for-bit from their sources (`reindex` yields identical roots).
- `acetone` graphs *are* git commits: `git log`, `git push`, `git clone` on the
  enclosing repository work untouched.

### Query and editing (openCypher)

- **Read path**: `MATCH` / `OPTIONAL MATCH` / `WHERE` / `RETURN` / `WITH` /
  `UNWIND`, aggregation, `ORDER BY` / `SKIP` / `LIMIT`, parameters, variable-
  length paths, and openCypher null semantics; time travel with `AT <ref>`.
  Published openCypher TCK conformance: **41.0% (1596 / 3897 scenarios)**, with
  the known gaps tracked.
- **Write path**: `CREATE`, `MERGE` (upsert on key), `SET`, `REMOVE`, `DELETE`,
  `DETACH DELETE`, batched into workspace commits. `MERGE`-based re-imports are
  idempotent — re-loading identical data leaves the root unchanged and `commit`
  reports nothing to commit.
- `query` for one-shot queries and an interactive `shell` REPL, both with table,
  JSON and CSV output.

### Versioning, diff and merge

- **Graph-level `diff`** as classified node/edge change streams and an
  `_Added`/`_Removed`/`_Modified` virtual graph.
- **Three-way merge** over the git commit graph: a pure, deterministic function
  whose conflicts are *data* (a queryable `conflicts` map), not errors —
  inspected and resolved in Cypher, recorded as merge commits.
- **Referential integrity** enforced at the transaction boundary, and **node
  blame** over history.

### Import, export and indexes

- **Import** from CSV and JSON/NDJSON with provenance trailers and `--branch`
  isolation, and no-op detection on unchanged snapshots so a scheduled import
  only commits real change.
- **Export** to CSV / JSON / NDJSON with round-trip fidelity.
- **Declared property indexes** with index-accelerated seeks and `reindex`.

### Operations and tooling

- `init`, `status`, `commit`, `log`, `branch`, `checkout`, `merge`, `diff`,
  `resolve`, `import`, `export`, `reindex`, `fsck`, `gc`, `migrate`, plus
  low-level plumbing.
- **`fsck`** verifies structural integrity (including index and reverse-edge
  consistency); **`gc`** reclaims unreachable objects idempotently and safely;
  **`migrate`** rewrites history under the `format_version` machinery.
- `#![forbid(unsafe_code)]` across the shipping surface.

### Packaging

- Distributed as a **single binary** — statically linked against musl on Linux,
  the platform binary on macOS — via GitHub Releases and a Homebrew tap.
- The library crates are **internal** for 0.1: no crates.io publication and no
  frozen public API. `acetone-core` is the intended library surface and
  stabilises at 0.2, gated on the query-engine resource governor.

The authoritative design record — data model, storage, encodings, query
language, diff/merge, and the phased roadmap — lives in `docs/`.

[Unreleased]: https://github.com/curvelogic/acetone/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/curvelogic/acetone/releases/tag/v0.7.0
[0.6.0]: https://github.com/curvelogic/acetone/releases/tag/v0.6.0
[0.5.0]: https://github.com/curvelogic/acetone/releases/tag/v0.5.0
[0.4.0]: https://github.com/curvelogic/acetone/releases/tag/v0.4.0
[0.3.1]: https://github.com/curvelogic/acetone/releases/tag/v0.3.1
[0.3.0]: https://github.com/curvelogic/acetone/releases/tag/v0.3.0
[0.2.0]: https://github.com/curvelogic/acetone/releases/tag/v0.2.0
[0.1.1]: https://github.com/curvelogic/acetone/releases/tag/v0.1.1
[0.1.0]: https://github.com/curvelogic/acetone/releases/tag/v0.1.0
