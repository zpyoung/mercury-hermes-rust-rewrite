#!/bin/bash
# Find the newest unexpired qualified managed artifact from an earlier run of this repository,
# download it, and prove it still verifies and passed its smoke, so Quirky can roll back to it.
# Only an artifact that a successful Quirky managed build run produced from a commit in a reviewed
# branch's history is a candidate, and its manifest must name that commit; an artifact from any
# other run or from an unmerged development commit is skipped, whatever its name says. Writes the
# result to <rollback.json>. Fails when the chosen artifact no longer verifies, when an API answer
# needed to rule a candidate in or out is missing, and when a target from reviewed history has
# expired. Only when no qualified artifact from reviewed history ever existed does it record that
# this run starts the chain, and succeed.
#
# Usage: check-rollback.sh <owner/repo> <current-run-id> <download-dir> <rollback.json>   (needs GH_TOKEN)
# QM_REVIEWED_REFS lists the reviewed branches (default: avatar-bots-mercury main).
set -euo pipefail
repo=$1 current=$2 dir=$3 out=$4
here=$(cd "$(dirname "$0")" && pwd)
reviewed=${QM_REVIEWED_REFS:-avatar-bots-mercury main}
workflow=.github/workflows/quirky-managed.yml

# Whether commit $1 is in the history of a reviewed branch: 0 when a compare proves it, 1 when every
# reviewed branch answered that it is not, 2 when any answer was missing or unrecognized.
reviewed_commit() {
    local ref status unknown=0
    for ref in $reviewed; do
        if ! status=$(gh api "repos/$repo/compare/$1...$ref" --jq .status); then
            unknown=1
            continue
        fi
        case $status in
            identical | ahead) return 0 ;;
            behind | diverged) ;;
            *) unknown=1 ;;
        esac
    done
    [ "$unknown" = 0 ] && return 1
    return 2
}

# Whether artifact $1 came from a successful managed build of its commit: 0 yes, 1 no.
built_here() {
    local run sha origin
    run=$(jq -r .workflow_run.id <<<"$1")
    sha=$(jq -r .workflow_run.head_sha <<<"$1")
    origin=$(gh api "repos/$repo/actions/runs/$run" --jq '[.path, .conclusion, .head_sha] | @tsv') || {
        echo "check-rollback: could not read run $run, so its artifact can be neither used nor ruled out" >&2
        exit 1
    }
    [ "$origin" = "$(printf '%s\t%s\t%s' "$workflow" success "$sha")" ]
}

all=$(gh api --paginate "repos/$repo/actions/artifacts?name=quirky-managed-qualified&per_page=100" \
    --jq ".artifacts[] | select(.workflow_run.id != $current)") || {
    echo "check-rollback: could not list qualified artifacts" >&2
    exit 1
}
candidates=$(jq -sc 'map(select(.expired == false)) | sort_by(.created_at) | reverse | .[]' <<<"$all")
expired=$(jq -sc 'map(select(.expired == true)) | .[]' <<<"$all")
previous=
unknown=()
skipped=()
while IFS= read -r artifact; do
    [ -n "$artifact" ] || continue
    run=$(jq -r .workflow_run.id <<<"$artifact")
    sha=$(jq -r .workflow_run.head_sha <<<"$artifact")
    if ! built_here "$artifact"; then
        skipped+=("run $run: not a successful managed build of $sha")
        continue
    fi
    verdict=0
    reviewed_commit "$sha" || verdict=$?
    case $verdict in
        0) previous=$artifact; break ;;
        1) skipped+=("run $run: $sha is not in the history of $reviewed") ;;
        *) unknown+=("run $run: could not prove whether $sha is in the history of $reviewed") ;;
    esac
done <<<"$candidates"
for reason in ${skipped[@]+"${skipped[@]}"}; do
    echo "::notice::check-rollback skipped $reason"
done
if [ -z "$previous" ] && [ ${#unknown[@]} -gt 0 ]; then
    printf 'check-rollback: %s\n' "${unknown[@]}" >&2
    echo "check-rollback: no earlier artifact is proven eligible and at least one could not be checked; refusing to start a new rollback chain" >&2
    exit 1
fi
if [ -z "$previous" ]; then
    # an expired target from reviewed history means the chain existed and lapsed: that is not a first run
    while IFS= read -r artifact; do
        [ -n "$artifact" ] || continue
        built_here "$artifact" || continue
        run=$(jq -r .workflow_run.id <<<"$artifact")
        verdict=0
        reviewed_commit "$(jq -r .workflow_run.head_sha <<<"$artifact")" || verdict=$?
        case $verdict in
            1) ;;
            0) echo "check-rollback: the rollback target from run $run expired and no later one is retained" >&2; exit 1 ;;
            *) echo "check-rollback: could not prove whether the expired artifact of run $run came from reviewed history" >&2; exit 1 ;;
        esac
    done <<<"$expired"
fi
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
