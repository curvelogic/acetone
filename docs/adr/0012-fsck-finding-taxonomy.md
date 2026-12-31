# ADR-0012: fsck finding taxonomy and severity model

*Status: accepted — ratified by Greg at the pre-0.1 boundary review (2026-07-11); originally an agent decision flagged for phase-boundary review · Date: 2026-07-04 · Bead: acetone-63m.7 · PR: pending · Amended by: ADR-0143 (every worktree, and what a workspace started from)*

## Context

Spec §7 lists `fsck` among the operational commands; bead acetone-63m.7
scopes a skeletal version — "chunk reachability from refs, manifest
parses, map roots resolve", with edge-symmetry and index checks
deferred to later phases. Greg's Phase 0 security review made fsck the
enforcement point for the hostile-repo checklist: it must surface
corrupted and missing chunks **distinctly**, with corrupted-input
corpora asserting error-not-panic and error-not-wrong-answer.

A verifier's output is only useful if its categories mean something
precise. Two questions had to be answered before writing it: (1) what is
the finding vocabulary — what kinds of damage exist and how are they
named — and (2) what does "healthy" mean, so that a clean repo is
unambiguous and any damage produces a signal. The load-bearing
distinction the bead calls out is MISSING (a referenced chunk is absent)
versus CORRUPT (a chunk is present but wrong); conflating them would
hide whether damage is a lost object (recoverable by refetch) or a
mutated one (a format/integrity failure).

## Decision

**A report is structured data, not a boolean.** `fsck::check(repo)`
returns an `FsckReport { findings: Vec<Finding> }`. A healthy repository
yields an **empty** findings list (`is_clean()`); `has_errors()` is true
iff any finding has `Error` severity.

**Two severities.** `Error` — the version is damaged (missing/corrupt
chunk, undecodable manifest, unreadable commit, out-of-range map root).
`Advisory` — a consistency property not yet enforced by the write path
is violated; the data is structurally intact. Edge-map symmetry (spec
§3.3) is the only advisory in this phase because the Phase 1 mutation
path maintains it by construction but nothing yet *verifies* a
hand-built or foreign repository, so a violation is a warning, not a
hard failure. Advisories still count as findings, so `is_clean()` is
false when one fires.

**Six finding kinds.**

- `MissingChunk` — a map root transitively references a chunk the store
  does not have (`get` → `Ok(None)` / `ProllyError::MissingChunk`).
- `CorruptChunk` — a chunk exists but is not a valid prolly node at its
  position in the tree (wrong level tag, keys out of order, truncated
  frames, a parent boundary the child does not honour), **or** the store
  could not return it at all (a physically damaged loose object that no
  longer inflates, or whose contents do not hash to its address, surfacing
  as `ProllyError::Store`).
  Both mean "the chunk cannot be trusted as the node the tree requires",
  which is the operator-relevant fact; the underlying reason string
  preserves the distinction for diagnosis.
- `Manifest` — a manifest blob is missing, the wrong object kind, or does
  not decode under the strict decoder.
- `Commit` — a ref target or ancestor reachable from `refs/heads/*` is
  not a readable acetone commit.
- `MapRoot` — a manifest map root records a height outside `1..=MAX_HEIGHT`
  (in practice unreachable via the strict manifest decoder, which already
  validates heights; kept so the walk stays total against hand-built
  manifests).
- `EdgeAsymmetry` (advisory) — the forward and reverse edge maps disagree
  on the edge set, **or** an edge entry could not be decoded as an edge so
  symmetry could not be checked. Full semantic validation of map *contents*
  (that every key/value is a well-formed edge or index entry) is a
  later-phase concern; a decode failure encountered while computing the
  symmetry advisory is surfaced as an advisory rather than silently passed,
  so the repository does not read as clean.
- `Unverified` (advisory) — a reachable version was found but deliberately
  not verified in this phase (an annotated tag, whose tag-object peeling is
  deferred). It is named, not silently skipped: the sin a verifier must
  avoid is silence, not incompleteness.

Every chunk-level finding **names the offending chunk** (`chunk:
Option<Hash>`), including `CorruptChunk` — the walk that produces them
(`acetone_prolly::verify_reachable`) attaches the hash to every fault,
not only the missing ones.

**MISSING/CORRUPT is decided structurally, not heuristically.**
`verify_reachable` is a dedicated integrity walk: it reads each chunk and
classifies the outcome as `Missing` (the store reports absence) or
`Corrupt` (present but not a valid node at its position, or the store
could not return it). It applies the same structural checks the read
paths apply in `read_node` — level tag, parent boundary claim, inherited
lower bound — so the classification is exactly as trustworthy as the tree
reader, and a wrong-but-well-formed chunk is `Corrupt`, never a wrong
answer.

## Consequences

- **Distinctness is preserved end to end.** A lost object and a mutated
  object land in different finding kinds with the same chunk address, so
  an operator can tell "refetch this" from "this repository has been
  tampered with or has bit-rot".
- **Totality is the contract.** `verify_reachable` is a non-aborting,
  non-panicking walk: it reads every chunk (leaves included, unlike the
  anchoring walk `collect_reachable_chunks`, which only needs their
  addresses) and classifies every read outcome. It terminates and does
  bounded work on any input — a visited set plus strictly decreasing levels
  bound the descent, and each read is size-capped by the store. Hostile
  chunks, manifests and ref targets are designed to produce findings, never
  panics or a wrong "clean" — the adversarial corpus and the review of this
  change are what hold that line (the review found and fixed a real
  wrong-"clean" in an earlier revision).
- **Under-reporting beneath a corrupt parent is accepted.** A missing or
  corrupt *internal* node hides the addresses of its descendants, so
  faults strictly beneath a reported fault are not enumerated. The
  reported parent is the actionable signal; this is a bounded,
  documented limitation, not a false-clean (any damaged map still yields
  at least one finding).
- **Store read errors are treated as corruption.** A `ProllyError::Store`
  from reading a referenced chunk is classified `CorruptChunk`, not a
  propagated error. This is deliberate for a hostile-repo verifier — a
  referenced-but-unreadable object is damage — but it means a genuine
  transient I/O fault would also read as `CorruptChunk`; the reason
  string carries the underlying store error for disambiguation.
- **The advisory tier is where deferred invariants live.** As later
  phases add index maintenance and edge-symmetry enforcement to the
  write path, their fsck checks can start as advisories and be promoted
  to `Error` once the write path guarantees them, without changing the
  report shape.
- **Position checks match the read paths exactly.** The walk threads each
  node's exclusive lower bound down the tree the way `tree::get` and the
  scan cursor do — including *inheriting* the ancestor bound onto a node's
  first child — so a chunk that the read paths would reject (keys below its
  position) is a `CorruptChunk`, never a false clean. Losing that
  first-child inheritance was a real false-clean caught in review. Inner
  nodes are hash-deduplicated so a shared subtree is walked once; a chunk's
  `last_key` is content-addressed and every parent's boundary claim is
  checked, which (as the review independently verified) forces any
  misplaced shared subtree to be flagged at its shallowest reference or on
  fresh descent — so deduplication cannot hide a stricter-bound violation
  and no separate re-expansion pass is needed.
- **Deep history stays close to O(distinct chunks).** Map roots and whole
  manifests are content-addressed, so one verified clean is memoised and a
  later version reusing it is not re-walked; only genuinely new chunk sets
  cost work.
- **Scope boundaries, with follow-ups filed.** The verifier walks
  workspaces (`refs/acetone/workspaces/*`), branch history (`refs/heads/*`)
  and tags (`refs/tags/*`). A *lightweight* tag is verified like a branch; an
  *annotated* tag is reported as an `Unverified` advisory because peeling
  tag objects to their commit is deferred (`acetone-8t3`). The per-version
  map/manifest memoisation above is in place; streaming the edge-symmetry
  advisory so it need not materialise all edges per version is deferred
  (`acetone-7fe`). Neither is a correctness (false-clean) gap.
- **Revisit** when index verification and cross-map referential checks
  (every edge endpoint resolves to a node) arrive: those are new kinds,
  and some current advisories may become errors.

## Update: derived-map checks are errors (2026-12-29, acetone-i0at.3)

The promotion this record planned. The write path has long maintained
`edges_rev` and the indexes, and queries read them, so one that is wrong
gives wrong answers while `fsck` exits zero.

- `EdgeAsymmetry` and `IndexInconsistency` are now `Error`. The second kind
  was added after this record.
- Each check works out, in memory, the root the source map implies and
  compares roots. Comparing key sets missed wrong values and non-canonical
  trees. `EdgeAsymmetry` is attributed to `edges_rev`, the derived side,
  whichever direction the difference runs.
- `acetone reindex` rebuilds `edges_rev` as well as the indexes. It mends the
  workspace only, so the `Rechunk` history rewrite (ADR-0025) now derives
  both kinds of map from their sources rather than copying them. That gives
  committed versions a repair, and the same hashes as before when nothing
  was wrong.
- Deriving a map means decoding its source, so a rewrite now refuses a
  history it used to copy: one where any commit holds a node, edge or schema
  record that does not decode and a derived map needs it. No ref moves, and
  the error names the commit.
- A repository that passed `fsck` may now fail it.

## Update: fsck hashes what it reads (2026-12-29, acetone-i0at.1)

This record assumed the store compares an object with its address on read. It
does not: git's checks on read are that the object inflates and its header
parses. A well-formed object under the wrong address passed `fsck`, and `gc`
packed it and deleted the original.

- `fsck` reads through `GitStore::verifying_reads`, which hashes every object
  body: chunks, manifests, trees, commits and tags. A mismatch is
  `StoreError::HashMismatch`, reported under the kind the unreadable object
  already had.
- `gc` checks each object as it walks and again as it packs, and stops before
  it writes a pack or deletes any object. (It has already removed the anchor
  refs of deleted worktrees, which it does first.) It also compares an already
  installed pack with the bytes it would write, where it used to trust the
  file name.
- `migrate` checks each object of the workspace and the old history as it reads
  it, and stops before it moves any ref (acetone-i0at.9). It rebuilds the
  reverse edge map and the indexes without reading the old ones, so damage
  there stops it only if the new history would use the damaged object: it
  reads every chunk of the new maps back.
- Ordinary reads stay unchecked, because they would pay on every query.
- There is no flag to turn the check off or on. On 200,000 nodes and 200,000
  edges (98 MB loose) `fsck` went from about 2.5 to 3.0 seconds and `gc` from
  1.1 to 1.4.

## Update: every entry is decoded (2026-12-29, acetone-i0at.2)

A sound chunk can hold bytes that are not what its map holds. Each content
check gave up silently on such an entry, on the belief that another reported
it, so a `nodes` or `schema` map full of garbage was clean.

- `UndecodableRecord` (error) is a new kind: an entry of any map (`nodes`,
  `edges_fwd`, `schema`, `edges_rev`, an index, `conflicts`) that does not
  decode. The first 20 in a map are named and the rest counted. A conflict
  entry holds the key of the record in conflict, and that must decode too. The
  entry of a graph violation is a marker whose details nothing reads
  (ADR-0058), so only its kind is checked.
- Each map is decoded once per root and the checks share the result. A check
  that needs a map with a bad entry is skipped: the error is already reported,
  and comparing part of a map would report faults that are not there.
- The declared property types of relationships are checked once per schema and
  `edges_fwd` pair. They were checked once per schema and `nodes` pair, which
  passed over a version where only the relationships had changed.

## Update: no check passes unseen (2026-12-29, acetone-i0at.4)

A check that could not run was passed over, on the belief that another finding
said why. A damaged pack index was reported only as the objects it hides. One
bad chunk in a long history gave a line for every commit.

- **Not checked is a finding.** Each version with a damaged map has one
  `Unverified` advisory that names the checks which need that map. The damage
  is already an error, so counting its consequences as errors would overstate
  it. A check that fails when nothing else is wrong is `Unverified` with
  severity error, so `fsck` never exits zero on a check it did not make. Damage
  above a map's leaves gives the version a second advisory, as its anchors
  cannot be compared either.
- **Pack files come first.** `GitStore::check_packs` compares each pack, index
  and multi-pack index with the checksum at its end, and each index with its
  pack, in this store and those it borrows. `PackFile` (error) names the file in
  `Origin::File`. A pack with no index is an advisory: git ignores it, and a
  killed `gc` or fetch leaves one. In a repository shared with code this reads
  the code's packs too, since the graph's objects can be in any of them.
- **One limit for all kinds.** The first 20 findings that share a kind, a
  severity and a map are named. One more line counts the rest, with the first
  version left out and how many there are. The cost is that with more than 20,
  not every damaged version is named. There is no option to list them all.
  Everything of kind `Unverified` that belongs to no map shares one limit, so
  after 20 damaged versions a dangling symbolic ref is only counted.
  Several graphs in one repository share the limits too, and a fault in a ref
  they share is counted once.
- **`fsck` writes nothing.** Comparisons hash the rebuilt map without storing
  it. This has been so since acetone-i0at.3, and now has a test.
- **What versions share is read once.** Each part of an anchor tree and the
  child list of each internal node, the schema's included, is kept by its hash
  for the run; each commit used to read them again. That alone made little
  difference, since most of the time went on reading each `nodes` map several
  times. So `fsck` also keeps up to 64 MiB of the chunks it has read and
  checked (`GitStore::remembering_reads`). On 5,000 nodes and 1,000 commits that
  change one node each, `fsck` went from 17 to 8 seconds, loose or packed, and
  its peak memory from 26 to 48 MiB. With small records it gains only 11 to 15%.
