#!/bin/bash
# Find the newest unexpired qualified managed artifact from an earlier run of this repository,
# download it, and prove it still verifies and passed its smoke, so Quirky can roll back to it.
# Only an artifact that a successful Quirky managed build run produced from a commit in a reviewed
# branch's history is a candidate, and its manifest must name that commit; an artifact from any
# other run or from an unmerged development commit is skipped, whatever its name says. Writes the
# result to <rollback.json>. Fails when the chosen artifact no longer verifies; with no candidate
# retained yet it records that and succeeds.
#
# Usage: check-rollback.sh <owner/repo> <current-run-id> <download-dir> <rollback.json>   (needs GH_TOKEN)
# QM_REVIEWED_REFS lists the reviewed branches (default: avatar-bots-mercury main).
set -euo pipefail
repo=$1 current=$2 dir=$3 out=$4
here=$(cd "$(dirname "$0")" && pwd)
reviewed=${QM_REVIEWED_REFS:-avatar-bots-mercury main}
workflow=.github/workflows/quirky-managed.yml

# Whether commit $1 is in the history of a reviewed branch.
reviewed_commit() {
    local ref status
    for ref in $reviewed; do
        status=$(gh api "repos/$repo/compare/$1...$ref" --jq .status 2>/dev/null) || continue
        case $status in identical | ahead) return 0 ;; esac
    done
    return 1
}

candidates=$(gh api --paginate "repos/$repo/actions/artifacts?name=quirky-managed-qualified&per_page=100" --jq \
    ".artifacts[] | select(.expired == false and .workflow_run.id != $current)" | jq -sc 'sort_by(.created_at) | reverse | .[]')
previous=
skipped=()
while IFS= read -r artifact; do
    [ -n "$artifact" ] || continue
    run=$(jq -r .workflow_run.id <<<"$artifact")
    sha=$(jq -r .workflow_run.head_sha <<<"$artifact")
    origin=$(gh api "repos/$repo/actions/runs/$run" --jq '[.path, .conclusion, .head_sha] | @tsv')
    if [ "$origin" != "$(printf '%s\t%s\t%s' "$workflow" success "$sha")" ]; then
        skipped+=("run $run: not a successful managed build of $sha")
        continue
    fi
    if ! reviewed_commit "$sha"; then
        skipped+=("run $run: $sha is not in the history of $reviewed")
        continue
    fi
    previous=$artifact
    break
done <<<"$candidates"
for reason in ${skipped[@]+"${skipped[@]}"}; do
    echo "::notice::check-rollback skipped $reason"
done
if [ -z "$previous" ]; then
    jq -n '{previous: null, status: "none retained yet; this run becomes the first rollback target"}' > "$out"
    echo "::warning::no earlier qualified artifact from reviewed history is retained; this run's becomes the first rollback target"
    exit 0
fi
run=$(jq -r .workflow_run.id <<<"$previous")
sha=$(jq -r .workflow_run.head_sha <<<"$previous")
mkdir -p "$dir"
gh run download "$run" -R "$repo" -n quirky-managed-qualified -D "$dir"
archive=$(ls "$dir"/*.tar.gz)
manifest="$archive.manifest.json"
[ "$(jq -r .fork.sha "$manifest")" = "$sha" ] || {
    echo "check-rollback: the retained artifact from run $run names a commit other than the one its run built ($sha)" >&2
    exit 1
}
"$here/verify-archive.sh" "$archive" "$manifest" "$sha"
jq -e '.failed == 0 and .passed > 0' "$dir/smoke/smoke-results.json" >/dev/null || {
    echo "check-rollback: the retained artifact from run $run did not pass its smoke" >&2
    exit 1
}
jq -n --argjson artifact "$previous" --slurpfile m "$manifest" --arg reviewed "$reviewed" '{
    status: "verified",
    previous: {run_id: $artifact.workflow_run.id, artifact_id: $artifact.id, expires_at: $artifact.expires_at,
               fork_sha: $m[0].fork.sha, archive: $m[0].archive, reviewed_refs: ($reviewed | split(" "))}
  }' > "$out"
cat "$out"
