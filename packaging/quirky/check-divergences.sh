#!/bin/bash
# Fail when a file differs from the upstream pin without a line in DIVERGENCES.md naming it, or
# a directory above it, in backticks. Keeps every downstream change visible to whoever rebases.
#
# Usage: check-divergences.sh [commit]   (default HEAD; needs the upstream pin in local history)
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
head=${1:-HEAD}
upstream=$(jq -r .sha packaging/quirky/upstream.json)
git cat-file -e "$upstream^{commit}" 2>/dev/null || { echo "check-divergences: upstream pin $upstream is not in this clone's history" >&2; exit 1; }
listed=$(grep -oE '`[^`]+`' packaging/quirky/DIVERGENCES.md | tr -d '`')
missing=()
while IFS= read -r path; do
    covered=0
    while IFS= read -r entry; do
        if [ "$path" = "$entry" ] || { [[ $entry == */ ]] && [[ $path == "$entry"* ]]; }; then covered=1; break; fi
    done <<<"$listed"
    [ "$covered" = 1 ] || missing+=("$path")
done < <(git diff --name-only "$upstream" "$head")
if [ ${#missing[@]} -gt 0 ]; then
    printf 'check-divergences: not recorded in packaging/quirky/DIVERGENCES.md: %s\n' "${missing[@]}" >&2
    exit 1
fi
printf 'check-divergences: every change since %s is recorded\n' "$upstream"
