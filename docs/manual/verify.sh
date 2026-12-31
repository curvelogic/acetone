#!/usr/bin/env bash
# Verify the manual's runnable artefacts against a real acetone binary
# (acetone-4zy.8, acetone-smvq.1), in two ways.
#
# transcripts.py replays every console example of the task chapters and the
# runbook, and compares what each command prints with what the page shows, with
# stdout apart from stderr. Its header says what may differ. To write new output
# into the pages after a deliberate change:
#   docs/manual/transcripts.py path/to/acetone --bless
#
# The sections below assert outcomes that matter whatever the pages show: counts,
# exit codes and key strings, so that new output cannot be written into a page
# and one of these be lost unnoticed.
#   A. getting-started/asset-registry.{md,sh} — the committed build script,
#      end to end: seed counts, schema entries, constraint error, one query.
#   B. working/importing.md — the committed data files through the documented
#      import commands: counts, provenance (incl. the chapter's exact source
#      hash), no-op re-import, error strings, the mirror-branch curation
#      merge, and the JSON export round trip.
#   D. working/parallel-relationships.md — every example in a fresh
#      repository: declaration, CREATE/MERGE rules, edits, import --disc,
#      diff/report/export rendering, merges, and the JSON round trip.
#   E. working/history-branch-merge.md — settling a conflict property by
#      property, and the worktree examples: a branch checked out elsewhere, a
#      branch moved under a workspace, and rescuing that work.
#   C. reference/library-api.md — the compiled cargo example's documented
#      output (compilation itself is cargo's job).
#
# Usage:
#   ACETONE=path/to/acetone EXAMPLE_BIN=path/to/manual_library_api \
#     docs/manual/verify.sh
set -euo pipefail

MANUAL_DIR="$(cd "$(dirname "$0")" && pwd)"
SRC="$MANUAL_DIR/src"

ACETONE="${ACETONE:?set ACETONE to the acetone binary to verify against}"
ACETONE="$(cd "$(dirname "$ACETONE")" && pwd)/$(basename "$ACETONE")"
EXAMPLE_BIN="${EXAMPLE_BIN:?set EXAMPLE_BIN to the built manual_library_api example}"
EXAMPLE_BIN="$(cd "$(dirname "$EXAMPLE_BIN")" && pwd)/$(basename "$EXAMPLE_BIN")"

# asset-registry.sh invokes plain `acetone`; give it the binary under test.
PATH="$(dirname "$ACETONE"):$PATH"
export PATH

# Commits need an identity; default one so the script runs anywhere (CI included).
export GIT_AUTHOR_NAME="${GIT_AUTHOR_NAME:-manual-verify}"
export GIT_AUTHOR_EMAIL="${GIT_AUTHOR_EMAIL:-manual-verify@acetone.invalid}"
export GIT_COMMITTER_NAME="${GIT_COMMITTER_NAME:-manual-verify}"
export GIT_COMMITTER_EMAIL="${GIT_COMMITTER_EMAIL:-manual-verify@acetone.invalid}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

CHECKS=0

fail() {
    echo "FAIL: $1" >&2
    if [ -n "${2:-}" ]; then
        echo "--- output ---" >&2
        printf '%s\n' "$2" >&2
        echo "--------------" >&2
    fi
    exit 1
}

ok() {
    CHECKS=$((CHECKS + 1))
    echo "  ok: $1"
}

# assert_contains HAYSTACK NEEDLE LABEL — quoted pattern, so needles may
# contain [, ], ( etc. without glob interpretation.
assert_contains() {
    case "$1" in
        *"$2"*) ok "$3" ;;
        *) fail "$3 — expected output to contain: $2" "$1" ;;
    esac
}

# expect_error CMD... — runs the command, requiring a non-zero exit. What it
# wrote to stderr lands in $ERR_OUT, and to stdout in $OUT, for a follow-up
# assert_contains.
expect_error() {
    if OUT="$("$@" 2> "$WORK/stderr")"; then
        fail "expected failure but command succeeded: $*" "$OUT"
    fi
    ERR_OUT="$(cat "$WORK/stderr")"
}

head_hash() {
    "$ACETONE" status | sed -n 's/^HEAD: //p'
}

# --- The console examples ----------------------------------------------------

echo "== transcripts.py: the console examples of every chapter"

"$MANUAL_DIR/transcripts.py" "$ACETONE" || fail "the console examples differ from the pages"
ok "every console example prints what its page shows"

# --- A. The asset registry (getting-started/asset-registry.md + .sh) --------

echo "== A: asset-registry.sh end to end"

mkdir -p "$WORK/getting-started/registry"
cd "$WORK/getting-started/registry"
if ! BUILD_LOG="$(sh "$SRC/getting-started/asset-registry.sh" 2>&1)"; then
    fail "asset-registry.sh did not run cleanly" "$BUILD_LOG"
fi
ok "asset-registry.sh ran cleanly"

STATUS="$("$ACETONE" status)"
assert_contains "$STATUS" 'nodes: 12, edges: 15, schema entries: 7' \
    "seed status counts (12 nodes, 15 edges, 7 schema entries)"

SCHEMA="$("$ACETONE" schema)"
for entry in '"Host"' '"Service"' '"Team"' '"DEPENDS_ON"' '"OWNS"' '"RUNS_ON"' \
    'required ("tier")' '"host_by_region"'; do
    assert_contains "$SCHEMA" "$entry" "schema lists $entry"
done

# The documented existence-constraint rejection.
expect_error "$ACETONE" query 'CREATE (:Service {name: "search"})'
assert_contains "$ERR_OUT" 'missing required property "tier"' \
    "CREATE without required tier is rejected"

# The blast-radius query: every service is affected, owners resolved.
OUT="$("$ACETONE" query 'MATCH (h:Host {name: "db1"})<-[:RUNS_ON]-(s:Service)<-[:DEPENDS_ON*0..]-(affected:Service)<-[:OWNS]-(t:Team) RETURN DISTINCT affected.name, t.name, t.oncall ORDER BY affected.name')"
assert_contains "$OUT" '4 rows' "blast-radius query returns 4 rows"
assert_contains "$OUT" 'storefront' "blast radius reaches storefront"
assert_contains "$OUT" '#payments-oncall' "blast radius resolves on-call channels"

# --- B. Importing data end to end (working/importing.md) --------------------

echo "== B: importing.md against the committed data files"

mkdir -p "$WORK/importing/registry"
cp "$SRC/working/hosts.csv" "$SRC/working/runs_on.csv" \
    "$SRC/working/services.json" "$SRC/working/hosts-updated.csv" \
    "$WORK/importing/"
cd "$WORK/importing/registry"
if ! BUILD_LOG="$(sh "$SRC/getting-started/asset-registry.sh" 2>&1)"; then
    fail "asset-registry.sh (fresh copy for importing.md) did not run cleanly" "$BUILD_LOG"
fi
SEED="$(head_hash)"

# Nodes from CSV: 7 rows processed, only app3/db3 actually new.
OUT="$("$ACETONE" import --format csv ../hosts.csv --label Host)"
assert_contains "$OUT" 'imported 7 node(s) and 0 edge(s)' "hosts.csv imports 7 node rows"

LOG="$("$ACETONE" log)"
assert_contains "$LOG" 'Acetone-Source: ../hosts.csv' "provenance: source trailer"
assert_contains "$LOG" 'Acetone-Extractor: csv' "provenance: extractor trailer"
assert_contains "$LOG" \
    'Acetone-Source-Hash: f961337fe6981739e07185c4d11473688ca4e72df0126105cff5cf0aebe9afb2' \
    "provenance: the chapter's exact sha256 of hosts.csv"

DIFF="$("$ACETONE" diff "$SEED" main)"
assert_contains "$DIFF" '+ node "Host" ["app3"]' "diff shows app3 added"
assert_contains "$DIFF" '+ node "Host" ["db3"]' "diff shows db3 added"

# Re-importing an unchanged source is a no-op.
OUT="$("$ACETONE" import --format csv ../hosts.csv --label Host)"
assert_contains "$OUT" 'import produced no graph changes; nothing to commit' "unchanged re-import is a no-op"

# Relationships from CSV.
OUT="$("$ACETONE" import --format csv ../runs_on.csv --edge RUNS_ON \
    --from Service=service --to Host=host \
    -m "placement: the new hosts take billing and postgres")"
assert_contains "$OUT" 'imported 0 node(s) and 2 edge(s)' "runs_on.csv imports 2 edges"

# Typed values from JSON: ports arrive as integers.
OUT="$("$ACETONE" import --format json ../services.json --label Service)"
assert_contains "$OUT" 'imported 4 node(s) and 0 edge(s)' "services.json imports 4 node rows"
OUT="$("$ACETONE" query 'MATCH (s:Service) WHERE s.port < 1024 RETURN s.name, s.port')"
assert_contains "$OUT" 'storefront' "numeric port comparison finds storefront"
assert_contains "$OUT" '1 row' "numeric port comparison finds exactly one service"

assert_contains "$("$ACETONE" status)" 'nodes: 14, edges: 17, schema entries: 7' \
    "post-import status counts (14 nodes, 17 edges)"

# When the source is wrong: an undeclared label fails before touching the graph.
printf 'name,site\nr1,dc-lux\n' > ../racks.csv
expect_error "$ACETONE" import --format csv ../racks.csv --label Rack
assert_contains "$ERR_OUT" 'no schema for label "Rack"' "undeclared label is refused"
expect_error "$ACETONE" import --format csv ../runs_on.csv --edge RUNS_IN \
    --from Service=service --to Host=host
assert_contains "$ERR_OUT" 'unknown relationship type "RUNS_IN"' \
    "undeclared relationship type is refused"

# ... and a dangling relationship is refused.
printf 'service,host\nbilling,ghost9\n' > ../runs_on-ghost.csv
expect_error "$ACETONE" import --format csv ../runs_on-ghost.csv --edge RUNS_ON \
    --from Service=service --to Host=host
assert_contains "$ERR_OUT" 'dangling RUNS_ON relationship' "dangling edge is refused"

# ... and a row violating a declared constraint fails the whole import
# (acetone-9gw: the chapter documents enforcement, not a gap).
printf '[{"name": "search", "version": "0.9.1", "port": 9200}]\n' > ../services-notier.json
expect_error "$ACETONE" import --format json ../services-notier.json --label Service
assert_contains "$ERR_OUT" 'import violates declared constraints' \
    "constraint-violating import is refused"
assert_contains "$ERR_OUT" 'missing required property "tier"' \
    "the violation names the missing property"

assert_contains "$("$ACETONE" status)" 'nodes: 14, edges: 17' \
    "failed imports left the graph untouched"

# Import as curation: the mirror branch. First --branch run creates the branch.
OUT="$("$ACETONE" import --format csv ../hosts.csv --label Host --branch ingest)"
assert_contains "$OUT" 'import produced no graph changes; nothing to commit' "mirror bootstrap is a no-op"
assert_contains "$("$ACETONE" branch)" 'ingest' "mirror branch exists"

# Curate on main.
"$ACETONE" query 'MATCH (h:Host {name: "app3"}) SET h.note = "canary: new capacity, watch error rates"' > /dev/null
"$ACETONE" commit -m "annotate app3 as the canary host" > /dev/null

# The next export lands on the mirror; main does not move.
OUT="$("$ACETONE" import --format csv ../hosts-updated.csv --label Host --branch ingest)"
assert_contains "$OUT" 'imported 8 node(s) and 0 edge(s) onto ingest' \
    "hosts-updated.csv lands on the mirror branch"
assert_contains "$("$ACETONE" status)" 'On branch main' "still on main after --branch import"
assert_contains "$("$ACETONE" status)" 'nodes: 14, edges: 17' "main unmoved by mirror import"

# Merge: curation survives, the source's updates land.
OUT="$("$ACETONE" merge ingest -m "take the July host inventory")"
assert_contains "$OUT" 'merge commit' "mirror merge is clean"
OUT="$("$ACETONE" query 'MATCH (h:Host {name: "app3"}) RETURN h.region, h.note')"
assert_contains "$OUT" 'canary: new capacity, watch error rates' \
    "curated note survived the re-import merge"
assert_contains "$OUT" 'eu-west' "app3 region intact after merge"
OUT="$("$ACETONE" query 'MATCH (h:Host) RETURN h.name ORDER BY h.name')"
assert_contains "$OUT" 'edge2' "new host edge2 arrived via the mirror"
assert_contains "$OUT" '8 rows' "host count after merge is 8"
OUT="$("$ACETONE" query 'MATCH (h:Host {name: "app2"}) RETURN h.region')"
assert_contains "$OUT" 'eu-west' "app2 rebuild (region change) landed from the source"

# Round trips: JSON export re-imports as a no-op.
"$ACETONE" export --format json --label Service -o ../service-export.json > /dev/null
OUT="$("$ACETONE" import --format json ../service-export.json --label Service)"
assert_contains "$OUT" 'import produced no graph changes; nothing to commit' "JSON round trip is faithful"

# --- D. Parallel relationships (working/parallel-relationships.md) ----------

echo "== D: parallel-relationships.md in a fresh repository"

cd "$WORK"
"$ACETONE" init deps > /dev/null
cd deps
cp "$SRC/working/parallel-schema.json" "$SRC/working/deps.csv" ..
expect_error "$ACETONE" declare-label Rack --key id
assert_contains "$ERR_OUT" 'label "Rack" needs a type for every property of its key: declare what "id" holds (`--type' "a key needs a type (schema-and-indexes.md)"
"$ACETONE" declare-label Service --key name --type name:string > /dev/null
OUT="$("$ACETONE" schema apply ../parallel-schema.json)"
assert_contains "$OUT" 'relationship type "DEPENDS_ON": add' "schema apply declares the discriminated type"
"$ACETONE" query "CREATE (:Service {name: 'web'}), (:Service {name: 'api'}), (:Service {name: 'db'})" > /dev/null
"$ACETONE" commit -m "Declare parallel DEPENDS_ON" > /dev/null

PAIR="MATCH (a:Service {name: 'web'}), (b:Service {name: 'api'})"
OUT="$("$ACETONE" query "$PAIR CREATE (a)-[:DEPENDS_ON {source: 'scanner', seen: '2026-11-01'}]->(b)")"
assert_contains "$OUT" '1 relationship created' "first parallel relationship"
OUT="$("$ACETONE" query "$PAIR CREATE (a)-[:DEPENDS_ON {source: 'manifest'}]->(b)")"
assert_contains "$OUT" '1 relationship created' "a different discriminator coexists"

expect_error "$ACETONE" query "$PAIR CREATE (a)-[:DEPENDS_ON {source: 'scanner'}]->(b)"
assert_contains "$ERR_OUT" 'same identity (source, type, target, discriminator' "the same discriminator is a duplicate"
expect_error "$ACETONE" query "$PAIR CREATE (a)-[:DEPENDS_ON]->(b)"
assert_contains "$ERR_OUT" 'declares discriminator property "source": a created relationship must supply it' "an absent discriminator is refused"
expect_error "$ACETONE" query "$PAIR CREATE (a)-[:DEPENDS_ON {source: null}]->(b)"
assert_contains "$ERR_OUT" 'must supply a non-null value' "a null discriminator is refused"

OUT="$("$ACETONE" query "$PAIR MERGE (a)-[r:DEPENDS_ON {source: 'runtime'}]->(b) RETURN r.source")"
assert_contains "$OUT" '1 relationship created' "MERGE with a new discriminator creates"
OUT="$("$ACETONE" query "$PAIR MERGE (a)-[r:DEPENDS_ON {source: 'runtime'}]->(b) RETURN r.source")"
case "$OUT" in *created*) fail "MERGE again should create nothing" "$OUT" ;; *) ok "MERGE again matches" ;; esac

OUT="$("$ACETONE" query --format csv "MATCH (:Service {name: 'web'})-[r:DEPENDS_ON]->(b) RETURN r.source, r.seen, b.name ORDER BY r.source")"
assert_contains "$OUT" "$(printf 'manifest,NULL,api\nruntime,NULL,api\nscanner,2026-11-01,api')" "the discriminator reads back under its name"
OUT="$("$ACETONE" query --format csv "MATCH ()-[r:DEPENDS_ON]->() WHERE r.source = 'scanner' RETURN count(r)")"
assert_contains "$OUT" "$(printf 'count(r)\n1')" "WHERE on the discriminator selects one"

OUT="$("$ACETONE" query "MATCH ()-[r:DEPENDS_ON {source: 'manifest'}]->() SET r.seen = '2026-11-02'")"
assert_contains "$OUT" '1 property set' "SET of an ordinary property"
expect_error "$ACETONE" query "MATCH ()-[r:DEPENDS_ON {source: 'scanner'}]->() SET r.source = 'probe'"
assert_contains "$ERR_OUT" 'cannot modify or remove discriminator property "source"' "SET of the discriminator is refused"
expect_error "$ACETONE" query "MATCH ()-[r:DEPENDS_ON {source: 'scanner'}]->() REMOVE r.source"
assert_contains "$ERR_OUT" 'cannot modify or remove discriminator property "source"' "REMOVE of the discriminator is refused"

"$ACETONE" commit -m "Record web's dependencies" > /dev/null
expect_error "$ACETONE" import -f csv ../deps.csv --edge DEPENDS_ON --from Service=from --to Service=to
assert_contains "$ERR_OUT" 'name its source field with --disc' "import without --disc is refused"
OUT="$("$ACETONE" import -f csv ../deps.csv --edge DEPENDS_ON --from Service=from --to Service=to --disc source)"
assert_contains "$OUT" 'imported 0 node(s) and 2 edge(s)' "import --disc lands two parallel edges"
OUT="$("$ACETONE" query --format csv "MATCH (:Service {name: 'api'})-[r:DEPENDS_ON]->() RETURN r.source, r.seen ORDER BY r.source")"
assert_contains "$OUT" "$(printf 'manifest,2026-10-30\nscanner,2026-11-01')" "imported discriminator reads back"

OUT="$("$ACETONE" diff HEAD~1 HEAD)"
assert_contains "$OUT" "$(printf '+ edge "Service" ["api"] -"DEPENDS_ON"-> "Service" ["db"] ["manifest"]\n+ edge "Service" ["api"] -"DEPENDS_ON"-> "Service" ["db"] ["scanner"]')" "diff names the discriminator"
OUT="$("$ACETONE" report HEAD~1 HEAD)"
assert_contains "$OUT" '+ `Service` `["api"]` `DEPENDS_ON` [`"manifest"`] → `Service` `["db"]`' "markdown report names the discriminator"
assert_contains "$OUT" '    - `seen`: `"2026-10-30"`' "markdown report shows the property"
OUT="$("$ACETONE" report --json HEAD~1 HEAD)"
assert_contains "$OUT" '"disc": "scanner"' "JSON report carries disc"
OUT="$("$ACETONE" export -f csv --edge DEPENDS_ON 2> "$WORK/stderr")"
assert_contains "$OUT" "$(printf 'src,dst,disc,seen\napi,db,manifest,2026-10-30\napi,db,scanner,2026-11-01\nweb,api,manifest,2026-11-02\nweb,api,runtime,\nweb,api,scanner,2026-11-01')" "edge export has the disc column"
assert_contains "$(cat "$WORK/stderr")" 'exported 5 DEPENDS_ON edge(s)' "five parallel edges export, as stderr says"
OUT="$("$ACETONE" query --format json "MATCH (:Service {name: 'web'})-[r:DEPENDS_ON {source: 'scanner'}]->() RETURN r, r.source")"
assert_contains "$OUT" '{"r": {"type": "DEPENDS_ON"}, "r.source": "scanner"}' "a whole relationship in a JSON row carries only its type"

# Merging: different discriminators on two branches merge cleanly; the same
# relationship edited both ways conflicts, named with its discriminator.
"$ACETONE" branch audit > /dev/null
"$ACETONE" checkout audit > /dev/null
"$ACETONE" query "MATCH (a:Service {name: 'web'}), (b:Service {name: 'db'}) CREATE (a)-[:DEPENDS_ON {source: 'audit'}]->(b)" > /dev/null
"$ACETONE" commit -m "Audit finds web -> db" > /dev/null
"$ACETONE" checkout main > /dev/null
"$ACETONE" query "MATCH (a:Service {name: 'web'}), (b:Service {name: 'db'}) CREATE (a)-[:DEPENDS_ON {source: 'scanner'}]->(b)" > /dev/null
"$ACETONE" commit -m "Scanner finds web -> db" > /dev/null
OUT="$("$ACETONE" merge audit)"
OUT="$("$ACETONE" query --format csv "MATCH (:Service {name: 'web'})-[r:DEPENDS_ON]->(:Service {name: 'db'}) RETURN r.source ORDER BY r.source")"
assert_contains "$OUT" "$(printf 'audit\nscanner')" "different discriminators on two branches both survive the merge"

"$ACETONE" branch audit2 > /dev/null
"$ACETONE" checkout audit2 > /dev/null
"$ACETONE" query "MATCH (:Service {name: 'web'})-[r:DEPENDS_ON {source: 'scanner'}]->(:Service {name: 'api'}) SET r.seen = '2026-11-03'" > /dev/null
"$ACETONE" commit -m "Audit re-sees web -> api" > /dev/null
"$ACETONE" checkout main > /dev/null
"$ACETONE" query "MATCH (:Service {name: 'web'})-[r:DEPENDS_ON {source: 'scanner'}]->(:Service {name: 'api'}) SET r.seen = '2026-11-04'" > /dev/null
"$ACETONE" commit -m "Scanner re-sees web -> api" > /dev/null
expect_error "$ACETONE" merge audit2
assert_contains "$OUT" 'merge produced 1 conflict(s):' "one conflict"
assert_contains "$OUT" 'edge "Service" ["web"] -"DEPENDS_ON"-> "Service" ["api"] ["scanner"] property "seen"' "the conflict names the discriminator"
"$ACETONE" merge --abort > /dev/null

# The JSON export round-trips through import --disc as a no-op.
"$ACETONE" export -f json --edge DEPENDS_ON -o ../deps.json > /dev/null
OUT="$("$ACETONE" import -f json ../deps.json --edge DEPENDS_ON --from Service=src --to Service=dst --disc disc)"
assert_contains "$OUT" 'import produced no graph changes; nothing to commit' "JSON edge export round-trips with --disc"

expect_error "$ACETONE" declare-rel-type DEPENDS_ON
assert_contains "$ERR_OUT" "cannot change relationship type \"DEPENDS_ON\"'s discriminator while relationships of that type exist" "declare-rel-type cannot drop a discriminator in use"

# --- E. Conflicts and worktrees (working/history-branch-merge.md) -----------

echo "== E: history-branch-merge.md in a fresh repository"

cd "$WORK"
"$ACETONE" init conflicts > /dev/null
cd conflicts
"$ACETONE" declare-label Service --key name --type name:string > /dev/null
"$ACETONE" query "CREATE (:Service {name: 'search', owner: 'web', tier: 'standard'})" > /dev/null
"$ACETONE" commit -m "Add search" > /dev/null
"$ACETONE" branch handover > /dev/null
"$ACETONE" checkout handover > /dev/null
"$ACETONE" query "MATCH (s:Service {name: 'search'}) SET s.owner = 'discovery', s.tier = 'core'" > /dev/null
"$ACETONE" commit -m "Hand search over" > /dev/null
"$ACETONE" checkout main > /dev/null
"$ACETONE" query "MATCH (s:Service {name: 'search'}) SET s.owner = 'platform', s.tier = 'best-effort'" > /dev/null
"$ACETONE" commit -m "Move search to platform" > /dev/null

# Resolving: a write settles only the property it names.
expect_error "$ACETONE" merge handover -m "merge handover"
assert_contains "$OUT" 'merge produced 2 conflict(s):' "both properties conflict"
assert_contains "$OUT" 'node "Service" ["search"] property "owner"' "the first conflict names its property"
assert_contains "$OUT" 'node "Service" ["search"] property "tier"' "and so does the second"
OUT="$("$ACETONE" query 'MATCH (s:Service {name: "search"}) SET s.owner = "discovery"')"
assert_contains "$OUT" '1 property set' "SET settles owner"
OUT="$("$ACETONE" status)"
assert_contains "$OUT" 'merge: in progress, 1 conflict(s) to resolve (`acetone resolve --all-ours|--all-theirs`, or SET or REMOVE each conflicted property), or `acetone merge --abort`' "tier is still in conflict"
expect_error "$ACETONE" commit -m "merge handover"
assert_contains "$ERR_OUT" 'cannot commit: 1 unresolved conflict(s)' "commit refuses while tier is in conflict"
OUT="$("$ACETONE" query 'MATCH (s:Service {name: "search"}) SET s.tier = "critical"')"
assert_contains "$OUT" '1 property set' "SET settles tier"
OUT="$("$ACETONE" commit -m "merge handover")"
assert_contains "$OUT" 'committed ' "the merge completes once both are settled"
OUT="$("$ACETONE" query --format csv "MATCH (s:Service) RETURN s.owner, s.tier")"
assert_contains "$OUT" 'discovery,critical' "the merge keeps both decisions"

# Several worktrees: a branch belongs to one of them.
START="$(head_hash)"
git worktree add -q --detach ../review
cd ../review
expect_error "$ACETONE" checkout main
assert_contains "$ERR_OUT" 'branch "main" is checked out in the worktree at ' "a branch checked out elsewhere is refused"
assert_contains "$ERR_OUT" 'switch that worktree to another branch first (if its directory is gone, `git worktree prune` forgets it)' "and the way on is named"
expect_error "$ACETONE" branch -d main
assert_contains "$ERR_OUT" 'branch "main" is checked out in the worktree at ' "nor can it be deleted from here"
"$ACETONE" checkout handover > /dev/null
"$ACETONE" query "CREATE (:Service {name: 'mail'})" > /dev/null
"$ACETONE" commit -m "Add mail" > /dev/null
MOVED="$(head_hash)"

# A branch that moves under a workspace: commit refuses and says how to keep
# the work, and doing as it says keeps it.
cd ../conflicts
"$ACETONE" query "CREATE (:Service {name: 'db3'})" > /dev/null
git update-ref refs/heads/main "$MOVED"
expect_error "$ACETONE" commit -m "add db3"
assert_contains "$ERR_OUT" "branch \"main\" is now at $MOVED, but this workspace started from $START, so the commit would overwrite whatever differs between the two" "commit refuses a branch that moved"
assert_contains "$ERR_OUT" "to keep its changes, run \`acetone branch <new> $START\`, \`acetone checkout <new>\` and commit there, then merge" "and says how to keep the changes"
OUT="$("$ACETONE" branch rescue "$START")"
assert_contains "$OUT" "created branch \"rescue\" at $START" "a branch at the commit the work started from"
OUT="$("$ACETONE" checkout rescue)"
assert_contains "$OUT" 'switched to branch "rescue"' "checkout takes the changes with it"
"$ACETONE" commit -m "add db3" > /dev/null
"$ACETONE" checkout main > /dev/null
OUT="$("$ACETONE" merge rescue -m "merge rescue")"
assert_contains "$OUT" 'merge commit ' "the rescued work merges"
OUT="$("$ACETONE" query --format csv "MATCH (s:Service) RETURN s.name ORDER BY s.name")"
assert_contains "$OUT" "$(printf 'db3\nmail\nsearch')" "nothing is lost from either side"

# --- C. The library API example (reference/library-api.md) ------------------

echo "== C: manual_library_api example output"

OUT="$("$EXAMPLE_BIN")"
assert_contains "$OUT" 'committed ' "example commits"
assert_contains "$OUT" '[String("web1"), Int(8)]' "example reads the documented row back"

echo "verify-manual: all $CHECKS checks passed"
