# The acetone daemon protocol, version 1

*The canonical cross-language surface (ADR-0076): a host embeds acetone by
speaking this protocol to `acetone serve`, over a unix socket or stdio.
The Python example client (`examples/acetone_daemon_client.py`) is the
reference implementation. This document describes protocol major
**1** as of the 0.8 development head (the next release); the governing design record is ADR-0074,
with ADR-0076 (protocol-first strategy) and ADR-0077 (daemon
exclusivity).*

## Compatibility

Pre-1.0, the protocol is **CHANGELOG-guarded**: every breaking change to
a frame shape is noted in the release that makes it (`STABILITY.md`'s
machine-interface promise). The protocol **major** in the hello changes
only by ADR. History of note within major 1:

- **0.7**: the `status` verb's `ok` body was reshaped to be exactly the
  `acetone status --json` document — it gained `schema_entries`,
  `workspace` (`"clean"`/`"dirty"`) and the `merge` block, reports the
  branch by short name, and dropped the `dirty` boolean. 0.6.0 clients
  reading `dirty` must read `workspace` instead.
- **0.7**: `CALL acetone.blame` yields a fourth column, `subject`.
- **0.8**: the `query` verb accepts `parameters` (additive).
- **0.8**: the `merge` verb's `conflicts` are typed items, not
  rendered strings, and the change report is `report_version` 2
  (breaking; see "The change report").
- **0.8**: a value has one JSON form wherever it is sent (breaking; see
  "Values").
- **0.8**: `commit`, `import` and `merge` accept `author` (additive),
  with the `invalid-author` error kind.
- **0.8**: `busy` can also answer a request, and a peer that stays too
  slow is disconnected (ADR-0090; see "Keeping up").
- **0.8**: `status` gains `workspace_commit` (additive).
- **0.8**: a relationship's conflict item carries `base`, `ours` and
  `theirs`, which were always null, and `CALL acetone.diff` yields a fifth
  column, `entity`, which names a changed node or relationship as
  `acetone.conflicts` does (additive).
- **0.8**: a request is held to what its verb takes (breaking; ADR-0113).
  An unknown name, a wrong type or parameters that contradict each other are
  `bad-request`, where they used to be ignored; see "What a request may say".
  A frame that cannot be read is answered before the connection closes.
- **0.8**: a write is saved only if its rows can be sent, and an `id` takes at
  most 1 KiB (ADR-0117; see "Budgets and bounds" and "Framing").
- **0.8**: on SIGTERM a connection with no request in progress closes at once,
  where it used to be served one more request (see "Transports and
  lifecycle").
- **0.8**: `import` refuses a relationship type that is not declared (breaking;
  ADR-0126). It accepts `autodeclare`, and its reply lists the types declared.

## Transports and lifecycle

**Unix socket** — `acetone serve --socket <PATH>`. The socket is created
mode `0600`; the kernel's ACL **is** the authentication: the daemon
holds no auth code and trusts every connected peer, treating only their
*data* as untrusted. On start the daemon prints exactly one readiness
line to stdout — `{"ready": true, "pid": <n>, "protocol": 1}` — then
serves. A socket path that is already served by a live daemon is
refused, and so is a path that holds anything but a socket; a dead
daemon's leftover socket is reclaimed. On SIGTERM the
daemon drains: it stops accepting, unlinks the socket and closes each
connection that has no request in progress, all within a second. A request is
in progress from its first byte. It is served to its end, payload included, and
its connection then closes. The daemon exits 0 when none is left, or when the
grace period is over (30 s, `ACETONE_SERVE_DRAIN_GRACE_SECS`), which abandons
what is still running. A second SIGTERM forces an immediate nonzero exit. On
clean exit the socket is unlinked. A connection that closes before a request is
answered does not say whether the request ran: connect again, and before you
repeat a write, look whether it was made.

**Stdio** — `acetone serve --stdio`, the LSP child-process pattern: the
host spawns the daemon and owns the pipe. Stdout carries **nothing but
frames** — there is no readiness line; the server-first hello is the
readiness signal. Logs go to stderr. Graceful shutdown is the host
closing stdin: the in-flight request completes and the process exits 0.

**One daemon per worktree** (ADR-0077): at startup the daemon takes a
kernel lock (released on process death); a second `serve` on the same
worktree — either transport — fails fast naming the running holder.

**One graph per daemon.** In a repository that holds several graphs,
`acetone --graph <NAME> serve` says which one is served, to every verb. As the
lock is the worktree's, two of its graphs cannot be served at one time.

## Framing

Every frame is a 4-byte **big-endian length** followed by that many
bytes of **UTF-8 JSON** (one object). Frames above **16 MiB** are
refused at the framing layer. An inbound frame that is too large, or is not
JSON, is answered with a `bad-request` without an `id`, and the connection
closes. Requests and responses are JSON objects; responses echo the
request's `id` verbatim, so an `id` may take at most 1 KiB as JSON: a longer
one is a `bad-request`, answered with `"id": null`. Four error frames can arrive **without** an
`id`: `bad-request` for a frame that cannot be read, `busy` (sent in place of the hello by a daemon at its connection
cap, or in answer to a large frame it has no room for),
`protocol-mismatch`, and a connection-setup `internal` error — a
client must tolerate an id-less error as its first frame.

## Keeping up

On the socket transport a peer must keep up. While the daemon waits for
one message, it waits at most 30 seconds in all
(`ACETONE_SERVE_IO_TIMEOUT_SECS`), and a second more for each 64 KiB that
has arrived or been taken; past that, or after 30 seconds in which nothing
moves, it closes the connection. For a reply that stops being read, those 30
seconds can be up to twice as long. A message is one frame, one whole chunk
stream, or one whole reply. A reply is held to this inside a large frame too.
The time the daemon spends working does not count.

What connections share is bounded, each thing apart from the others
(ADR-0090):

| What | How many at one time |
|---|---|
| Open connections | 256 |
| Requests executing | `--max-concurrent` (4) |
| `status` and `schema` requests | 4 |
| Payloads being received or applied (`schema-apply`, `import`) | 8 |
| Frames over 128 KiB, as text | 64 MiB of them in all |
| Frames that need over 1 MiB once parsed | 256 MiB of memory in all, by estimate |

A payload takes its execution permit once it has arrived. A payload or a
large frame that finds no place within the same 30 seconds is answered with
`busy`, and the connection closes: connect again and retry. Send a payload
as chunks of about 64 KiB, which count as small frames. The frames of a
payload may take at most sixteen times its cap, and 1 MiB, on the wire, so
chunks of a few bytes are refused in a very long payload.

## Hello

The daemon speaks first:

```json
{"acetone": {"protocol": 1, "version": "<crate version>"}}
```

The client replies `{"acetone": {"protocol": 1}}`. A protocol mismatch
is answered with a terminal `error` frame (kind `protocol-mismatch`)
and the connection closes.

## Requests and responses

A request is `{"id": <any>, "verb": "<name>", "params": {…}}`. The
response is a sequence of **streamed frames** (zero or more), then
exactly one **terminal frame**: `{"id", "ok": {…}}` or
`{"id", "error": {"kind", "message"}}`. One request at a time per
connection; a client wanting parallelism opens connections (socket
transport). Connections are views onto the **one shared per-worktree
workspace**, exactly like concurrent CLI processes.

### What a request may say

Each verb below lists the parameters it takes. Before anything runs, a
request is refused with `bad-request`, naming the fault, if

- it has a field other than `id`, `verb` and `params`, or `params` is not an
  object;
- `params` has a name the verb does not take, or lacks one it needs;
- a value is not of its type: a flag is `true` or `false`, not `"true"` or
  `1`. `null` is no value, so leave out what you do not want to give; only
  `author` may be `null`;
- two parameters contradict each other: `abort: true` with anything else,
  `delete` with `name` or `refspec`, `refspec` without `name` on `branch`,
  `all_ours` with `all_theirs`, and `label` with `edge`; on `import`, also
  `label` with `from`, `to` or `disc`, and `edge` with `labels`.

A name given twice in one JSON object is not detected: the last one counts.

The payload of a `schema-apply` or `import` that is refused this way is read
to its `chunk_end` before the answer is sent, so send it all the same; the
connection then serves the next request. A `chunk` or `chunk_end` frame where
a request belongs, as after a misspelt `schema-apply`, closes the connection.

Streamed frame vocabulary (each carries the request's `id`):

| Frame | Direction | Meaning |
|---|---|---|
| `{"row": {"columns", "values"}}` | out | one query result row |
| `{"advisory": <string>}` | out | the stderr channel (did-you-mean, plan lines) |
| `{"chunk": <string>}` | in | a piece of a streamed text/bytes payload |
| `{"chunk_end": true}` | in | ends an inbound payload stream |
| `{"chunk": <string>}` | out | a piece of a streamed result (export, report) |
| `{"table": {"name", "kind", "rows", …}}` | out | announces a whole-graph export table |
| `{"finding": <string>}` | out | one fsck finding |

## Values

A value from the graph has one JSON form (ADR-0105) in a `row` frame, an
exported JSON table, the change report and a conflict item, and `import`
reads it back as the same value:

| Value | JSON |
|---|---|
| null, boolean, string, list | the same |
| integer | a number with no fraction or exponent |
| float | a number with one or the other: `1.0`, `1000000000000000.0`, `1e+16` |
| a float that is no number | `{"$type": "float", "value": "NaN"}`, or `"Infinity"` or `"-Infinity"` |
| bytes | `{"$type": "bytes", "hex": …}` |
| date | `{"$type": "date", "days": …}`, days since 1970-01-01 |
| time | `{"$type": "time", "nanos": …}`, nanoseconds since midnight |
| datetime | `{"$type": "datetime", "epoch_nanos": …, "offset_minutes": …}` |
| duration | `{"$type": "duration", "months": …, "days": …, "nanos": …}` |

A `row` frame can also hold what a query builds. A map is an object, and one
with a key named `$type` is `{"$type": "map", "entries": {…}}`, so no map can
pass for a value above. A node is `{"labels", "properties"}`, where
`properties` is always the plain object of its properties, whatever their
names; a relationship is `{"type"}` and a path `{"length"}`. An expression that uses a
bytes or temporal value, such as `toString(n.d)`, gives text.

A stored list can nest 128 deep, and one a query builds 256. Some JSON
parsers stop at 128 levels unless told otherwise. A value that could not be
written would be a `result-too-large` error, never `null`.

Before 0.8, `row` frames and exports gave bytes as bare hex and the temporal
types as debugging text, a large whole float had no fraction, and a value
nested past 128 levels arrived as `null`.

## Verbs

- **`query`** `{cypher, parameters?, autodeclare?, at?}` — read or write.
  Rows stream as `row` frames, advisories as `advisory` frames; the
  terminal `ok` carries `{"rows": n}` plus, for a write, a `write`
  object with the summary counts (`nodes_created`,
  `relationships_created`, `properties_set`, `properties_removed`,
  `labels_added`, `labels_removed`, `nodes_deleted`,
  `relationships_deleted`).
  `autodeclare: true` opts a write into relationship-type coinage
  (ADR-0060). `at: "<refspec>"` runs a **read** against that version
  (git ancestry syntax accepted, e.g. `main~1`); a write with `at` is
  refused (`write-at-version`). The `CALL acetone.log/diff/blame/
  conflicts` procedures are reachable through this verb.
  `parameters` is a JSON object `{name: value}` bound as `$name`, the
  socket's counterpart of the CLI's `query --param` — pass untrusted
  input this way rather than interpolating it into `cypher`; it binds as
  data, never as Cypher. A name may carry the `$` sigil, as with
  `--param`; binding one name both ways is refused. Values map as:
  `null` → `NULL`; a boolean → `BOOLEAN`; a string → `STRING` (never
  parsed as a temporal); an array → `LIST`; an object → `MAP`
  (recursively); a number written without a fraction or exponent and
  within the 64-bit signed range → `INTEGER`, and any other number →
  `FLOAT` (so `1.0` is a float). A number whose value is integral and
  at or beyond ±2^63 is refused however it is written: JSON parsing
  cannot tell `10000000000000000000` from `1e19`, so an out-of-range
  integer is never silently a float (the cost is that floats of that
  magnitude cannot be bound; pass such a value as a string and convert
  it in the query). For the same reason a negative zero (`-0` or
  `-0.0`) is refused: `--param` types the two differently, and once
  parsed they are the same number. A name given twice in one JSON
  object is not detected (the parser keeps the last value), whereas
  `--param` refuses a second binding. Temporal and bytes values have no parameter form on
  either channel: an object with `$type` is bound as the `MAP` it is. An ill-typed `parameters` is `bad-request`, naming
  the parameter, before the query runs; a `$name` the query uses but
  `parameters` does not bind is the CLI's `exec` error (`missing
  parameter 'name'`). Parameters compose with `at` and `autodeclare`,
  and count toward the request frame's cap.
- **`status`** `{}` — terminal `ok` body is exactly the
  `acetone status --json` document: `{branch, head, workspace,
  workspace_commit, nodes, edges, schema_entries, merge}` (`merge` is
  `{in_progress, conflicts_remaining}` or null). `workspace_commit` is
  null, or the commit whose graph the workspace holds unchanged when that
  is not `head`: a checkout or merge was interrupted, or something moved
  the branch (see "Concurrency and isolation").
- **`schema`** `{at?}` — terminal `ok` body is exactly the
  `acetone schema --json` document (`labels`, `relationship_types`,
  `indexes`). With `schema-apply` this closes the read-modify-apply
  loop, which is the daemon's incremental schema path; there are
  deliberately no `declare-*` verbs.
- **`schema-apply`** `{dry_run?}` + inbound chunks — the schema
  document's text streams in as `chunk` frames ending with
  `chunk_end`; plan lines stream back as `advisory` frames; terminal
  `ok` is `{"applied": n}` (`{"dry_run": true, "applied": 0}` for a dry
  run). Refused while a merge is unresolved (by design). **No paths
  cross the wire** (ADR-0074 §4) — this and `import` receive bytes,
  never file names.
- **`import`** `{format, label?|edge?, from?, to?, disc?, labels?, branch?,
  message?, author?, batch_size?, autodeclare?}` + inbound chunks — the source streams to a
  daemon-private file the peer never names; terminal `ok` carries
  `{"imported": true, "commit", "nodes", "edges", "repeated", "minted",
  "autodeclared"}` or
  `{"imported": false, "repeated"}` for a no-change import. `nodes` and
  `edges` count each key once; `repeated` is how many rows had the key of an
  earlier row, the last of which was used; `minted` is how many rows of a
  `KEY SURROGATE` label had no `_id`, so that each made a new node (sending
  them again makes new nodes again); `autodeclared` lists the relationship types
  that `autodeclare: true` declared. Without it, an undeclared type is refused.
  A bad `author` is refused after the chunks are drained, so the connection
  stays in sync.
- **`commit`** `{message, trailer?, allow_empty?, author?}` → `ok {"commit":
  <hex>}`. `trailer` is an array of `"Key=value"` strings recorded as
  commit trailers. A `message` that is empty, or whose last paragraph
  reads as an `Acetone-…` trailer, is refused and changes nothing.
- **`author`** (on `commit`, `import` and `merge`) is `{"name":
  <string>, "email": <string>}`, the commit's git author. Absent or
  `null`, the commit is authored by the neutral `acetone
  <acetone@acetone.invalid>`: the daemon **never** reads an ambient
  identity (its environment or any git config), so whoever launched it
  is never stamped on a client's commit. The committer is always the
  neutral identity. Any other shape, including an unknown key beside
  `name` and `email`, is a `bad-request`; a non-empty
  name is required, and angle brackets or control characters in either
  field are refused as `invalid-author` (a newline would forge further
  commit headers), as are a field that starts or ends with whitespace
  (git would not read it back as written) and a field over 1024 bytes. There is no `tag` verb; tags take an author through
  the CLI and the library only.
- **`branch`** `{name?, refspec?, delete?}` — with `name` creates (→
  `ok {"created": <name>, "at": <hex>}`); with `delete` removes (→
  `ok {"deleted": <name>, "was": <hex>}`); with neither, lists (→
  `ok {"branches": [{"name", "head"}]}`). `refspec` is where to create
  `name`, and is refused without it. `delete` does not ask whether another
  branch or tag reaches the branch's commits, as `acetone branch --delete`
  does without `--force`.
- **`checkout`** `{branch}` → `ok {"checked_out"}`.
- **`merge`** `{refspec, message?, author?}` or `{abort: true}` → `ok
  {"outcome": "merged"|"fast-forward"|"up-to-date"|"conflicts"}` plus,
  for conflicts, `{"count", "conflicts": [<conflict items>]}`, the
  items exactly as the `report` verb's `conflicts.items[]` (see
  "The change report" below), and `count` is their number; an
  abort answers `ok {"aborted": true}`. Conflicts are **data**, not
  errors, resolved via `resolve`/writes then `commit` (`message`
  defaults to `"merge"`, and is checked before the merge starts, by
  `commit`'s rule). `author` applies to the commit a clean merge
  writes; a fast-forward writes none, and a conflicted merge is
  completed by `commit`, which takes its own `author`.
  If the conflicts cannot be listed after the merge has stopped on them, or
  the list is over the frame cap,
  the reply is a `report` error, yet the merge **is** in progress on the
  shared workspace: read `status`, and list the conflicts with `report`
  or `CALL acetone.conflicts()`.
- **`resolve`** `{all_ours|all_theirs}` → `ok {"resolved": n}`. The resolved
  graph may still have graph-level violations, such as a relationship to a
  node that side deleted: `status` counts them and `commit` refuses until they
  are repaired.
- **`discard`** `{}` → `ok {"discarded": bool}`. Resets the shared
  workspace to the checked-out commit (the empty graph on an unborn
  branch), throwing away **every** connection's staged changes, not
  only this connection's (see "Concurrency and isolation").
  `discarded` is `false` when nothing was staged. Refused as
  `merge-in-progress` while a merge is in progress: `merge` with
  `{abort: true}` is the way out of a merge.
- **`export`** `{format, label?|edge?}` — one table's rendered text
  streams as outbound `chunk` frames (terminal `ok {"rows": n}`); with
  neither `label` nor `edge`, every table streams, each announced by a
  `table` frame (terminal `ok {"tables": n}`). The text is rendered by
  the same code as `acetone export`; the peer names its own files. In
  the whole-graph mode, a name the CLI would refuse a file for is refused
  on the wire too, as are two labels, or two types, that differ only in
  case or in how an accent is encoded (an explicitly named single-table export is the escape hatch, as
  in the CLI). A label and a type can have the same name: `kind` tells
  their tables apart. A type that connects several pairs of labels has a
  table for each pair (since 0.8). A `table` frame also says what `import`
  has to be told (since 0.8, ADR-0111): `from` and `to`, each `{"label",
  "columns"}`, for a type that has relationships, `disc` for the column with
  the discriminator, and `labels` for the one with secondary labels, where
  the table has them. With `label`, the terminal `ok` has `labels` in the
  same way. The CLI's manifest is not sent: `schema` gives the schema.
- **`fsck`** `{}` — findings stream as `finding` frames (raw strings —
  sanitising for a terminal is the displaying side's job); terminal
  `ok {"clean", "errors", "advisories"}`. Integrity errors are data.
- **`report`** `{from, to, json?}` — the change report (property-level
  before/after, endpoint metadata, merge conflicts) streamed as
  outbound `chunk` frames: the structured JSON document with
  `json: true` (byte-identical to `acetone report --json` stdout), the
  markdown artefact otherwise, with everything that comes from the graph
  in code spans. Terminal `ok {"nodes", "edges",
  "conflicts"}` counts.

An unknown verb is a typed `unknown-verb` error naming the served set;
the connection survives every typed refusal except a payload-protocol
violation (see the error-kinds section).

## The change report

The `report` verb's JSON document (and `acetone report --json`) carries
`report_version`, currently **2**. It holds `from` and `to` (each
`{refspec, commit, subject}`), `nodes[]` (`{kind, label, key,
properties, labels}`), `edges[]` (`{kind, rel_type, src: {label, key},
dst: {label, key}, disc, properties}`), `summary`, and `conflicts`:
null with no merge in progress, else `{"in_progress": true, "items":
[…]}`. Keys are typed JSON arrays, never display strings. Property
values (in `nodes[]`/`edges[]` and a conflict item's `base`, `ours` and
`theirs`) and key components have the form given under [Values](#values). Each conflict item carries `kind`, the conflicted entity in
the change list's own shape, and `property`, `base`, `ours` and
`theirs` (a JSON object: rely on the names, not their order):

- a node (`cell` on a node, `missing-required`, `wrong-type`,
  `stale-key`, `unique`): `label` and `key`, matching that node's `nodes[]`
  entry. For `stale-key`, `base` and `ours` are arrays of property names, the
  key the merged schema declares and the one the node was written under: empty
  for a label declared with no key, null for no declaration;
- a relationship (`cell` on an edge, `dangling-edge`,
  `rel-wrong-type`, `rel-stale-discriminator`, `rel-undeclared-type`): `rel_type`, `src`, `dst`
  and `disc`, matching its `edges[]` entry;
- a schema-key conflict: `schema_key`, the encoded key in hex.

The items are derived from `CALL acetone.conflicts()`, whose `entity`
column carries the same entity as a map, so the report, the `merge`
verb and the query surface agree. Version history: **2** (0.8) replaced
each item's display-string `key` (and, for a relationship, the type in
`label`) with the typed fields above, and renders `base`, `ours` and
`theirs` with the tagged forms, as `nodes[]` properties already were; and
a non-finite float is a tagged object, where it was a string.

### Relationships and their discriminator

A relationship type may declare a **discriminator** (spec §2), making
parallel relationships between one pair distinct. Wherever the protocol
names a relationship by identity it carries the discriminator: the
report's `edges[]` entries and relationship conflict items have `disc`
(null for a type without one), and an `export` edge table of a type that
declares a discriminator has a `disc` column. A whole relationship in a `query` `row` frame serialises as
`{"type": <name>}` only, with no properties and no discriminator, so
project what you need by name (`RETURN r.source`), where the
discriminator reads back under its declared property name. The manual's
[Parallel relationships](manual/src/working/parallel-relationships.md)
guide covers the feature end to end.

## Error kinds

`bad-request`, `unknown-verb`, `protocol-mismatch`, `parse`, `bind`,
`exec`, `persist`, `graph`, `locked` (the single-writer conflict —
retriable), `write-at-version`, `result-too-large`, `payload-too-large`,
`schema-apply`, `import`, `export`, `report`, `busy` (a bound under
["Keeping up"](#keeping-up) is reached; retry on a new connection),
`internal`, and the ref-verb refusals mapped from typed graph errors:
`dirty-workspace`, `no-such-branch`, `branch-exists`,
`no-current-branch`, `no-commits` (a new branch or tag has no commit to
start from), `ambiguous-ref` (a name that is both a tag and a
branch, or a short hash of several commits; send the full ref path or hash),
`branch-held` (another worktree has it checked out), `branch-moved` (the
workspace started from an older commit of its branch; retrying does not help), `nothing-to-commit`,
`merge-in-progress`, `concurrent-modification`, and `invalid-author` (a `params.author` git
cannot store). A CLI command with `--json` gives the same kinds for an error of
the graph library, and `other` for the rest. New kinds may be added; clients should treat
unknown kinds as terminal errors.

A **payload-protocol violation** — an over-cap stream, a non-chunk
frame inside a payload, a frame with both `chunk` and `chunk_end`, a chunk
frame outside a payload, or EOF before `chunk_end` — answers its typed
error and then **closes the connection**: the chunk stream is
desynchronised and cannot be resumed. `busy` closes it too, and so does a frame that cannot be read. Every
other typed refusal leaves the connection usable.

## Budgets and bounds

Per-query budgets are the CLI's (wall-clock via `--timeout`, the
governed scan budget, 1 MiB of query text), but a query may hold 1 GiB of rows
and values at once, by estimate, where the CLI allows 4 GiB. Past that it is
answered `exec`, with `query exceeded the memory resource limit`, and a write
changes nothing. The daemon additionally caps the rows a
query returns at 100,000 (it materialises results before streaming, and the peak sums
across `--max-concurrent`, default 4), and answers `result-too-large` past that. Rows
that a query only passes from clause to clause do not count. A write that
returns too many rows is refused before anything is written, and so is one
that returns a single row over the frame cap: an error in answer to a `query`
always means that nothing was saved. An `advisory` over 1 MiB is cut short, and
says so. A read finds an over-long row only when it
comes to it, so rows can come before that `result-too-large`. A separate cap bounds open
connections (256, socket transport); on the socket transport,
a peer that does not [keep up](#keeping-up) is disconnected — the
stdio transport sets no such limit (the pipe peer is the parent by
construction). Payload verbs cap inbound streams
(schema-apply 16 MiB, import 1 GiB). Writes serialise on the
single-writer lock: a concurrent write returns `locked` to retry,
exactly as two CLI processes would; a stale lock left by a killed
writer is recovered automatically (pid- and start-time-checked on
Linux).

## Concurrency and isolation

Every connection, and every CLI process on the same worktree, shares
one repository: one workspace, one current branch, one merge state.
What one changes, the others see on their next read. There is no
per-connection workspace and no isolation *between* writers'
uncommitted work: two connections staging changes interleave them in
the same workspace, and a `commit`, `checkout`, `discard` or
`merge --abort` on one connection commits or resets that shared
workspace for all.

**Writers serialise; readers never wait.** The verbs that change the
workspace, the current branch or the object store — a write `query`,
`commit`, `checkout`, `merge` (and `abort`), `resolve`, `discard`, `import`,
`schema-apply`, and the CLI's `gc` and `reindex` — take the
single-writer lock (a second writer gets `locked`). No read takes it: a
read proceeds while a writer holds the lock, during a merge or an abort,
and during `gc`'s repack and prune.

**What a request pins.** A read sees the graph through one immutable
manifest, chosen when the request starts, and never a later write:

| Request | Pinned at the start | Read live, as the request runs |
|---|---|---|
| `query` (read) | the workspace manifest: all graph data, schema and indexes | whether a merge is in progress (one ref read; see below); each clause-group `AT <ref>`, resolved when the clause runs; the `CALL acetone.*` procedures (`log`, `diff`, `blame`, `conflicts`), which read the refs as they run |
| `query` with `at` | `at` resolved once to a commit, and that commit's manifest | as for a read `query` |
| `query` (write) | — (runs under the lock over the then-current workspace; the save is one ref update, so a reader sees all of the write or none of it) | — |
| `schema` | one manifest (the workspace's, or `at`'s) | — |
| `export` | one workspace manifest for every table | — |
| `status` | nothing: it is assembled from separate reads | branch, head, workspace-vs-head, merge state, conflicts, counts |
| `report` | nothing: `from` and `to` are resolved once for the diff and again for their `commit` fields | the refspecs; the `conflicts` section |
| `fsck` | nothing: it walks the refs as it goes | everything |

So graph data is always consistent within a read. Merge state is not
pinned with it: a query's merge-in-progress check reads the merge-head
ref once, separately from its manifest (the check is conservative — a
spurious "in progress" only turns an index seek into a scan, never
changes a result). A `status` or `report` taken while a writer changes
the repository can combine facts from before and after the change; a
`status`, a `report`'s `conflicts` section or a query calling
`CALL acetone.conflicts()` that races the end of a merge can fail
rather than combine them. Retry any of these. Pass commit hashes rather than branch names to `report`
for a stable answer.

**Two-step ref changes.** A few operations move two refs one after the
other, and a reader between the two sees an intermediate state. Each
keeps the order that is safe if the writer dies between the steps:

- **A conflicted merge** replaces the workspace with the partial merge,
  then records the merge head. Between them, reads see the partial
  merge (and treat it as a merge), but `status` shows a dirty workspace
  with no `merge` block and `CALL acetone.conflicts()` yields nothing.
- **`merge --abort`** clears the merge head, then resets the workspace
  to the branch tip. Between them, reads still see the merge's
  workspace and treat it as a merge, while `status` shows a dirty
  workspace with no `merge` block; every write and `commit` is refused
  until `merge --abort` finishes. (Over a merge whose conflicts are all
  resolved, the abort first marks the workspace with an empty
  conflicts map, so this holds there too.)
- **Completing a merge** (`commit` with a merge in progress) advances
  the branch to the merge commit, then clears the merge head. Between
  them, reads and `head` show the completed merge, but `status` still
  shows a `merge` block with no conflicts remaining.

Separately, every commit, an ordinary one or a merge completion, saves
the workspace before it advances the branch, so a reader between the two
sees the new content as uncommitted work (`workspace: "dirty"`) on the
old head. `checkout`, a fast-forward and a clean `merge` also move the
workspace first. Between their steps `status` shows `workspace: "dirty"`
with `workspace_commit` naming the commit they are moving to.

Each intermediate state lasts only until the writer's next step, and a
writer that dies between the steps leaves a state that `commit` refuses
or records correctly, and that has a way out:

- a conflicted merge or an abort: `merge --abort` finishes it;
- a checkout, a fast-forward or a clean merge: `commit` is refused as
  `branch-moved`. Run the same `checkout` or `merge` again to finish it,
  or `discard` to give it up;
- a completion: the next `commit` clears the merge head it left.

## Measured: wire vs process-per-command

ADR-0074 promised this comparison; measured on the 0.7 development head
(release binary, macOS, 20-node repo, N=50 medians, one warm
connection vs one process spawn per operation):

```
N=50 per operation, release binary, 20-node repo
status : wire    0.52 ms | process    5.00 ms | x  9.7
query  : wire    0.26 ms | process    4.92 ms | x 18.6
```

On Linux the ratio is smaller. The same method on the 0.8 development
head (release binary, Linux 6.18, 4-vCPU Intel Xeon at 2.8 GHz, a cloud
VM) gives:

```
N=50 per operation, release binary, 20-node repo
status : wire    0.51 ms | process    3.45 ms | x  6.7
query  : wire    0.57 ms | process    4.95 ms | x  8.6
```

A second run gave 5.7x and 8.7x, so read these as roughly 6-9x. The
process side is about the same as on macOS for `query` (4.95 vs 4.92
ms); the ratio is smaller mainly because the wire round trip took
longer on this machine. The Linux figures come from
`scripts/measure-wire-vs-process.py`, which times `status` and
`MATCH (n:Demo) RETURN count(n) AS n` and needs only Python's standard
library. The macOS figures predate the script: they were taken by the
same method but with a harness that was not checked in.

The daemon's advantage is the process spawn plus repository open
amortised across a connection — the qualitative claim ADR-0076's ruling
rests on, now with numbers.
