#!/usr/bin/env bash
# Check release archives before anything points at them.
#
# Usage: verify-release-archives.sh <dir> <owner/repo> <commit>
#
# For every `.sha256` file in <dir>: the archive it is named for is there, has
# that hash, and carries a build attestation from the repository's Release
# workflow, run on main at <commit> (the full SHA the release's tag names).
# Fails on the first that does not, and when there are none.
#
# Used by .github/workflows/homebrew-bump.yml. Needs `gh`, signed in.

set -euo pipefail

die() {
  echo "verify-release-archives: $*" >&2
  exit 1
}

[ "$#" -eq 3 ] || die "usage: verify-release-archives.sh <dir> <owner/repo> <commit>"
dir=$1
repo=$2
commit=$3
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || die "not a full commit SHA: '$commit'"

shopt -s nullglob
sums=("$dir"/*.tar.gz.sha256)
[ "${#sums[@]}" -gt 0 ] || die "no checksum files in $dir"

for sum in "${sums[@]}"; do
  archive=${sum%.sha256}
  [ -f "$archive" ] || die "no archive for $sum"
  expected=$(awk 'NR == 1 { print $1 }' "$sum")
  actual=$(sha256sum "$archive" | awk '{ print $1 }')
  [ "$expected" = "$actual" ] \
    || die "$archive has the hash $actual, and its checksum file says $expected"
  gh attestation verify "$archive" --repo "$repo" \
    --signer-workflow "$repo/.github/workflows/release.yml" \
    --source-ref refs/heads/main \
    --source-digest "$commit" \
    --deny-self-hosted-runners \
    || die "could not verify that $archive was built by the Release workflow on main at $commit"
  echo "verified $archive"
done
