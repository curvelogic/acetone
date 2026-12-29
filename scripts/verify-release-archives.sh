#!/usr/bin/env bash
# Check release archives before anything points at them.
#
# Usage: verify-release-archives.sh <dir> <owner/repo>
#
# For every `.sha256` file in <dir>: the archive it is named for is there, has
# that hash, and carries a build attestation from the repository's Release
# workflow, run on main. Fails on the first that does not, and when there are
# none.
#
# Used by .github/workflows/homebrew-bump.yml. Needs `gh`, signed in.

set -euo pipefail

die() {
  echo "verify-release-archives: $*" >&2
  exit 1
}

[ "$#" -eq 2 ] || die "usage: verify-release-archives.sh <dir> <owner/repo>"
dir=$1
repo=$2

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
    --deny-self-hosted-runners \
    || die "$archive was not built by the Release workflow on main"
  echo "verified $archive"
done
