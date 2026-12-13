#!/bin/bash
# Check a packaged managed gateway against its detached manifest, failing closed: the archive
# digest and size, its member list (flat, regular files, nothing else), then verify-build.sh on
# the unpacked files, whose mercury-build.json must equal the detached manifest minus `archive`.
#
# Usage: verify-archive.sh <archive.tar.gz> <archive.tar.gz.manifest.json> [expected-fork-sha] [unpack-dir]
set -euo pipefail
fail() { printf 'verify-archive: %s\n' "$1" >&2; exit 1; }
archive=${1:?usage: verify-archive.sh <archive> <manifest> [expected-fork-sha] [unpack-dir]}
manifest=${2:?usage: verify-archive.sh <archive> <manifest> [expected-fork-sha] [unpack-dir]}
expected_sha=${3:-}
unpack=${4:-}
here=$(cd "$(dirname "$0")" && pwd)
jq -e '.archive.sha256 | test("^[0-9a-f]{64}$")' "$manifest" >/dev/null 2>&1 || fail "$manifest has no archive digest"
[ "$(basename "$archive")" = "$(jq -r .archive.name "$manifest")" ] || fail "archive name differs from the manifest"
[ "$(shasum -a 256 "$archive" | awk '{print $1}')" = "$(jq -r .archive.sha256 "$manifest")" ] || fail "archive digest differs from the manifest"
[ "$(stat -f %z "$archive")" = "$(jq -r .archive.size "$manifest")" ] || fail "archive size differs from the manifest"
listing=$(tar -tvzf "$archive") || fail "the archive does not unpack"
while IFS= read -r line; do
    case $line in -*) ;; *) fail "archive member is not a regular file: $line" ;; esac
done <<<"$listing"
while IFS= read -r member; do
    case $member in */*|.*|'') fail "archive member is not a flat file name: $member" ;; esac
done < <(tar -tzf "$archive")
if [ -z "$unpack" ]; then
    unpack=$(mktemp -d)
    trap 'rm -rf "$unpack"' EXIT
fi
mkdir -p "$unpack"
[ -z "$(ls -A "$unpack")" ] || fail "$unpack is not empty"
tar -xzf "$archive" -C "$unpack"
[ "$(jq -S 'del(.archive)' "$manifest")" = "$(jq -S . "$unpack/mercury-build.json")" ] ||
    fail "the detached manifest differs from the archive's mercury-build.json"
"$here/verify-build.sh" "$unpack" "$expected_sha"
