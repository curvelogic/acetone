#!/usr/bin/env bash
# Phase 1 exit script (acetone-63m.8, roadmap Phase 1 exit criteria).
#
# Drives the acetone CLI end to end against a real repository: init,
# plumbing writes, commit, branch, mutate, root-level diff, fsck, native
# git interop, gc survival, and a push and clone through a remote that
# knows nothing about acetone (spec §3.5: "a remote need not know
# acetone exists"). The remote is a bare repository made by plain git,
# unless E2E_REMOTE names another: an empty one, which keeps what is pushed.
#
# Every step asserts; any failure exits non-zero. CI runs all of it, with
# the local remote.
#
# Usage:
#   cargo build --release -p acetone-cli
#   scripts/phase1-e2e.sh
#   E2E_REMOTE=git@github.com:owner/private-repo.git scripts/phase1-e2e.sh

set -euo pipefail

ACETONE="${ACETONE:-target/release/acetone}"
if [ ! -x "$ACETONE" ]; then
    echo "acetone binary not found at $ACETONE — build with:" >&2
    echo "  cargo build --release -p acetone-cli" >&2
    exit 2
fi
ACETONE="$(cd "$(dirname "$ACETONE")" && pwd)/$(basename "$ACETONE")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
REPO="$WORK/graph.git"

step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# Assertion style: `cmd | grep -q X || fail` composes correctly with
# pipefail. grep -q closing the pipe early sends the writer EPIPE
# regardless of output volume (buffer capacity only prevents blocking,
# not EPIPE) — that panicked the CLI until acetone-8ng; the CLI now
# treats a closed stdout as clean exit 0. Do NOT assert with
# `cmd | grep X && fail || true` — a non-zero cmd skips the && branch
# and the failure is swallowed.

step "init"
"$ACETONE" init "$REPO"

step "plumbing writes"
"$ACETONE" --repo "$REPO" declare-label Host --key name --type name:string
"$ACETONE" --repo "$REPO" declare-label Service --key name --type name:string
"$ACETONE" --repo "$REPO" declare-rel-type DEPENDS_ON
"$ACETONE" --repo "$REPO" put-node Host '"web1"' --prop 'os="linux"' --prop cores=8
"$ACETONE" --repo "$REPO" put-node Host '"web2"' --prop 'os="bsd"'
"$ACETONE" --repo "$REPO" put-node Service '"db"' --prop tier=0
"$ACETONE" --repo "$REPO" put-edge Host '"web1"' DEPENDS_ON Service '"db"'
"$ACETONE" --repo "$REPO" status | grep -q "nodes: 3, edges: 1" \
    || fail "status must count 3 nodes, 1 edge"

step "commit with trailer"
"$ACETONE" --repo "$REPO" commit -m "initial infrastructure" \
    --trailer Acetone-Source=phase1-e2e
"$ACETONE" --repo "$REPO" log | grep -q "initial infrastructure" \
    || fail "log must show the commit"
"$ACETONE" --repo "$REPO" log | grep -q "Acetone-Source: phase1-e2e" \
    || fail "log must show the trailer"

step "branch, mutate, commit"
"$ACETONE" --repo "$REPO" branch feature
"$ACETONE" --repo "$REPO" checkout feature
"$ACETONE" --repo "$REPO" put-node Host '"web3"' --prop 'os="linux"'
"$ACETONE" --repo "$REPO" commit -m "add web3"

step "root-level diff: diverged branches have different manifest roots"
MAIN_MANIFEST=$(git -C "$REPO" rev-parse main:.acetone/manifest)
FEATURE_MANIFEST=$(git -C "$REPO" rev-parse feature:.acetone/manifest)
[ "$MAIN_MANIFEST" != "$FEATURE_MANIFEST" ] \
    || fail "diverged branches must differ at the manifest root"

step "checkout back: workspace returns to main's version"
"$ACETONE" --repo "$REPO" checkout main
"$ACETONE" --repo "$REPO" list-nodes --label Host | grep -c '"Host"' | grep -qx 2 \
    || fail "main must have exactly 2 hosts"

step "fsck (acetone)"
"$ACETONE" --repo "$REPO" fsck | grep -q "fsck: clean" || fail "fsck must be clean"

step "native git interop"
git -C "$REPO" log --oneline main | grep -q "initial infrastructure" \
    || fail "git log must render the acetone commit"
# git fsck exits non-zero on real damage; dangling objects (superseded
# workspace manifests, spec §4 garbage) are warnings and exit 0. Assert
# on the exit code — a grep over its output composes badly with pipefail
# (a non-zero fsck would skip the && branch and be swallowed).
FSCK_OUT="$(git -C "$REPO" fsck --strict 2>&1)" \
    || fail "git fsck reported problems: $FSCK_OUT"

step "gc survival: committed versions survive git gc --prune=now"
git -C "$REPO" gc --prune=now --quiet
"$ACETONE" --repo "$REPO" get-node Host '"web1"' | grep -q '"os": "linux"' \
    || fail "node data must survive gc"
"$ACETONE" --repo "$REPO" fsck | grep -q "fsck: clean" || fail "fsck must be clean after gc"

step "remote round trip: push"
if [ -z "${E2E_REMOTE:-}" ]; then
    E2E_REMOTE="$WORK/remote.git"
    git init --quiet --bare "$E2E_REMOTE"
fi
git -C "$REPO" push --quiet "$E2E_REMOTE" main feature

step "remote round trip: clone back and verify"
# The clone is opened as it comes: a workspace never travels, so what it
# shows is the branch checked out.
CLONE="$WORK/clone.git"
git clone --quiet --bare --branch main "$E2E_REMOTE" "$CLONE"
FSCK_OUT="$(git -C "$CLONE" fsck --strict 2>&1)" \
    || fail "cloned repository must be connected: $FSCK_OUT"
"$ACETONE" --repo "$CLONE" fsck | grep -q "fsck: clean" \
    || fail "clone must fsck clean"
"$ACETONE" --repo "$CLONE" get-node Host '"web1"' | grep -q '"os": "linux"' \
    || fail "clone must serve node data"
"$ACETONE" --repo "$CLONE" log | grep -q "initial infrastructure" \
    || fail "clone must serve history"
"$ACETONE" --repo "$CLONE" status | grep -q "nodes: 3, edges: 1" \
    || fail "clone must be on main, with 3 nodes and 1 edge"

step "remote round trip: work in the clone and push it back"
"$ACETONE" --repo "$CLONE" checkout feature
"$ACETONE" --repo "$CLONE" put-node Host '"web4"' --prop 'os="linux"'
"$ACETONE" --repo "$CLONE" commit -m "add web4"
"$ACETONE" --repo "$CLONE" fsck | grep -q "fsck: clean" \
    || fail "clone must fsck clean after a commit"
git -C "$CLONE" push --quiet origin feature
git -C "$REPO" fetch --quiet "$E2E_REMOTE" feature:feature
"$ACETONE" --repo "$REPO" checkout feature
"$ACETONE" --repo "$REPO" get-node Host '"web4"' | grep -q '"os": "linux"' \
    || fail "the commit made in the clone must come back"
"$ACETONE" --repo "$REPO" fsck | grep -q "fsck: clean" \
    || fail "fsck must be clean after the fetch"

echo
echo "PHASE 1 E2E: OK"
