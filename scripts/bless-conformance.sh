#!/usr/bin/env bash
# Re-generate what a run of the openCypher TCK publishes: the list of passing
# scenarios, tck/passing.txt, and the tables of docs/conformance.md (ADR-0098).
# Run this after a change that moves a scenario on purpose, review the diff, and
# commit it alongside the change. A line removed from tck/passing.txt is a
# scenario that no longer passes: say why in the pull request.
set -euo pipefail

cd "$(dirname "$0")/.."
cargo run --release -p acetone-tck --bin tck_runner -- \
  --bless-page docs/conformance.md --bless-passing tck/passing.txt >/dev/null
echo "Done. Review the diff and commit:"
echo "  git diff -- docs/conformance.md tck/passing.txt"
