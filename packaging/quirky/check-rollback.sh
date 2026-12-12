#!/bin/bash
# Find the newest unexpired qualified managed artifact from an earlier run of this repository,
# download it, and prove it still verifies and passed its smoke, so Quirky can roll back to it.
# Writes the result to <rollback.json>. Fails when a retained artifact no longer verifies; with
# none retained yet (the first qualified run) it records that and succeeds.
#
# Usage: check-rollback.sh <owner/repo> <current-run-id> <download-dir> <rollback.json>   (needs GH_TOKEN)
set -euo pipefail
repo=$1 current=$2 dir=$3 out=$4
here=$(cd "$(dirname "$0")" && pwd)
previous=$(gh api "repos/$repo/actions/artifacts?name=quirky-managed-qualified&per_page=100" --jq \
    "[.artifacts[] | select(.expired == false and .workflow_run.id != $current)] | sort_by(.created_at) | last // empty")
if [ -z "$previous" ]; then
    jq -n '{previous: null, status: "none retained yet; this run becomes the first rollback target"}' > "$out"
    echo "::warning::no earlier qualified artifact is retained; this run's becomes the first rollback target"
    exit 0
fi
run=$(jq -r .workflow_run.id <<<"$previous")
mkdir -p "$dir"
gh run download "$run" -R "$repo" -n quirky-managed-qualified -D "$dir"
archive=$(ls "$dir"/*.tar.gz)
manifest="$archive.manifest.json"
"$here/verify-archive.sh" "$archive" "$manifest" "$(jq -r .fork.sha "$manifest")"
jq -e '.failed == 0 and .passed > 0' "$dir/smoke/smoke-results.json" >/dev/null || {
    echo "check-rollback: the retained artifact from run $run did not pass its smoke" >&2
    exit 1
}
jq -n --argjson artifact "$previous" --slurpfile m "$manifest" '{
    status: "verified",
    previous: {run_id: $artifact.workflow_run.id, artifact_id: $artifact.id, expires_at: $artifact.expires_at,
               fork_sha: $m[0].fork.sha, archive: $m[0].archive}
  }' > "$out"
cat "$out"
