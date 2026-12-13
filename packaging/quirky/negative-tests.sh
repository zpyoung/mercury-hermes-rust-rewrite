#!/bin/bash
# Prove the verifiers fail closed: each case damages a copy of a good package in one way and
# expects verify-archive.sh, verify-build.sh or verify-signature.sh to refuse it with a named
# reason. A case passes only when the verifier exits non-zero AND prints that reason.
#
# Usage: negative-tests.sh <archive.tar.gz> <archive.tar.gz.manifest.json> <report.jsonl>
set -euo pipefail
archive=$1 manifest=$2 report=$3
here=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
: > "$report"
failed=0

# expect <case> <reason substring> <command...>
expect() {
    local name=$1 reason=$2 output status=0
    shift 2
    output=$("$@" 2>&1) || status=$?
    if [ "$status" -ne 0 ] && grep -qF -- "$reason" <<<"$output"; then
        jq -nc --arg case "$name" --arg reason "$reason" '{case: $case, result: "refused", reason: $reason}' >> "$report"
        printf 'ok    %s: refused (%s)\n' "$name" "$reason"
    else
        jq -nc --arg case "$name" --arg reason "$reason" --argjson status "$status" --arg output "$output" \
            '{case: $case, result: "NOT REFUSED AS EXPECTED", expected: $reason, status: $status, output: ($output | .[-2000:])}' >> "$report"
        printf 'FAIL  %s: exit %s, expected "%s"\n%s\n' "$name" "$status" "$reason" "$output"
        failed=1
    fi
}

# A fresh unpacked copy of the good package.
fresh() {
    local dir="$scratch/$1"
    mkdir -p "$dir"
    tar -xzf "$archive" -C "$dir"
    printf '%s\n' "$dir"
}

# Record a file's new digest and size in mercury-build.json, as a careless repack would.
rehash() {
    local dir=$1 name=$2 sha size
    sha=$(shasum -a 256 "$dir/$name" | awk '{print $1}')
    size=$(stat -f %z "$dir/$name")
    jq -S --arg name "$name" --arg sha "$sha" --argjson size "$size" '
      .files |= map(if .name == $name then .sha256 = $sha | .size = $size else . end)
      | if $name == "hermes-gateway" then .binary.sha256 = $sha | .binary.size = $size else . end' \
        "$dir/mercury-build.json" > "$dir/m.json"
    mv "$dir/m.json" "$dir/mercury-build.json"
}

good_sha=$(jq -r .fork.sha "$manifest")
"$here/verify-archive.sh" "$archive" "$manifest" "$good_sha" >/dev/null || { echo "the good package does not verify" >&2; exit 1; }

# Archive and detached manifest.
jq '.binary.sha256 = ("0" * 64)' "$manifest" > "$scratch/drift.json"
expect detached-manifest-drift "differs from the archive's mercury-build.json" "$here/verify-archive.sh" "$archive" "$scratch/drift.json"
jq '.archive.sha256 = ("1" * 64)' "$manifest" > "$scratch/digest.json"
expect archive-digest "archive digest differs" "$here/verify-archive.sh" "$archive" "$scratch/digest.json"
truncated="$scratch/truncated/$(basename "$archive")"
mkdir -p "$(dirname "$truncated")"
head -c "$(( $(stat -f %z "$archive") / 2 ))" "$archive" > "$truncated"
jq --arg sha "$(shasum -a 256 "$truncated" | awk '{print $1}')" --argjson size "$(stat -f %z "$truncated")" \
    '.archive.sha256 = $sha | .archive.size = $size' "$manifest" > "$scratch/truncated.json"
expect truncated-archive "does not unpack" "$here/verify-archive.sh" "$truncated" "$scratch/truncated.json"
nested=$(fresh nested-src)
mkdir -p "$scratch/nested/pkg" && cp "$nested"/* "$scratch/nested/pkg/"
nested_archive="$scratch/nested-out/$(basename "$archive")"
mkdir -p "$(dirname "$nested_archive")"
(cd "$scratch/nested" && tar -czf "$nested_archive" pkg)
jq --arg sha "$(shasum -a 256 "$nested_archive" | awk '{print $1}')" --argjson size "$(stat -f %z "$nested_archive")" \
    '.archive.sha256 = $sha | .archive.size = $size' "$manifest" > "$scratch/nested.json"
expect nested-archive-member "not a regular file" "$here/verify-archive.sh" "$nested_archive" "$scratch/nested.json"
expect wrong-fork-commit "expected $(printf '0%.0s' {1..40})" "$here/verify-archive.sh" "$archive" "$manifest" "$(printf '0%.0s' {1..40})"

# Unpacked build directory.
dir=$(fresh binary-tamper)
printf 'x' | dd of="$dir/hermes-gateway" bs=1 seek=4096 conv=notrunc 2>/dev/null
expect binary-digest "hermes-gateway digest differs" "$here/verify-build.sh" "$dir"
dir=$(fresh python-marker)
printf "Serve one Python Hermes plugin's tools over MCP stdio" >> "$dir/hermes-gateway"
rehash "$dir" hermes-gateway
expect embedded-python-host "embeds Python host code" "$here/verify-build.sh" "$dir"
dir=$(fresh policy-downgrade)
jq -S '.runtimeAuthorization.supportedVersions = [] | .eligibleForSigning = false' "$dir/mercury-build.json" > "$dir/m.json" && mv "$dir/m.json" "$dir/mercury-build.json"
expect policy-downgrade "missing a required field or has a wrong value" "$here/verify-build.sh" "$dir"
dir=$(fresh policy-optional)
jq -S '.runtimeAuthorization.required = false' "$dir/mercury-build.json" > "$dir/m.json" && mv "$dir/m.json" "$dir/mercury-build.json"
expect policy-optional "missing a required field or has a wrong value" "$here/verify-build.sh" "$dir"
dir=$(fresh ineligible)
jq -S '.eligibleForSigning = false' "$dir/mercury-build.json" > "$dir/m.json" && mv "$dir/m.json" "$dir/mercury-build.json"
expect ineligible-manifest "missing a required field or has a wrong value" "$here/verify-build.sh" "$dir"
dir=$(fresh method-drift)
jq -S '.runtimeAuthorization.methods += ["session.policy.widen"]' "$dir/mercury-build.json" > "$dir/m.json" && mv "$dir/m.json" "$dir/mercury-build.json"
expect policy-method-drift "--build-info disagrees with the manifest" "$here/verify-build.sh" "$dir"
dir=$(fresh capability-drift)
jq -S '.unsupportedCapabilities -= ["python_plugins"]' "$dir/mercury-build.json" > "$dir/m.json" && mv "$dir/m.json" "$dir/mercury-build.json"
expect capability-drift "--build-info disagrees with the manifest" "$here/verify-build.sh" "$dir"
for notice in THIRD-PARTY-NOTICES RELIQUARY-NOTICE SOURCE-OFFER RELIQUARY-MPL-2.0 LICENSE; do
    dir=$(fresh "missing-$notice")
    rm "$dir/$notice"
    expect "missing-$notice" "file set differs" "$here/verify-build.sh" "$dir"
done
dir=$(fresh extra-file)
printf 'surprise' > "$dir/EXTRA"
expect extra-file "file set differs" "$here/verify-build.sh" "$dir"
dir=$(fresh symlinked-notice)
mv "$dir/LICENSE" "$dir/LICENSE.real" && ln -s LICENSE.real "$dir/LICENSE"
expect symlinked-notice "LICENSE is not a regular file" "$here/verify-build.sh" "$dir"
dir=$(fresh wrong-source)
sed -i '' "s/$good_sha/$(printf 'f%.0s' {1..40})/g" "$dir/SOURCE-OFFER"
rehash "$dir" SOURCE-OFFER
expect source-offer-commit "SOURCE-OFFER does not offer the built commit" "$here/verify-build.sh" "$dir"
dir=$(fresh notice-count)
printf '\n=== crate smuggled 0.0.0\nLicense: none\n' >> "$dir/THIRD-PARTY-NOTICES"
rehash "$dir" THIRD-PARTY-NOTICES
expect third-party-inventory "THIRD-PARTY-NOTICES has" "$here/verify-build.sh" "$dir"

# Signatures. Quirky's trusted CI holds the only Developer ID; here every case must be refused.
dir=$(fresh signatures)
unsigned="$dir/hermes-gateway"
unsigned_sha=$(shasum -a 256 "$unsigned" | awk '{print $1}')
team=ABCDE12345
expect linker-signature-only "only the linker signed it" "$here/verify-signature.sh" "$unsigned" "$team" "$unsigned_sha"
cp "$unsigned" "$scratch/adhoc"
codesign --force --sign - "$scratch/adhoc" 2>/dev/null
adhoc_sha=$(shasum -a 256 "$scratch/adhoc" | awk '{print $1}')
expect ad-hoc-signature "the signature is ad hoc" "$here/verify-signature.sh" "$scratch/adhoc" "$team" "$adhoc_sha"
cp "$scratch/adhoc" "$scratch/tampered"
printf 'x' | dd of="$scratch/tampered" bs=1 seek=65536 conv=notrunc 2>/dev/null
expect tampered-after-signing "codesign does not verify" "$here/verify-signature.sh" "$scratch/tampered" "$team" "$(shasum -a 256 "$scratch/tampered" | awk '{print $1}')"
expect unpinned-digest "differs from the pinned signed digest" "$here/verify-signature.sh" "$scratch/adhoc" "$team" "$(printf '2%.0s' {1..64})"
expect malformed-team "team ID must be" "$here/verify-signature.sh" "$scratch/adhoc" "not-a-team" "$adhoc_sha"
jq -S '.eligibleForSigning = false' "$dir/mercury-build.json" > "$scratch/ineligible.json"
expect ineligible-unsigned-input "not eligible for signing" "$here/verify-signature.sh" "$scratch/adhoc" "$team" "$adhoc_sha" "$scratch/ineligible.json" "$unsigned_sha"
expect eligible-input-still-needs-developer-id "the signature is ad hoc" "$here/verify-signature.sh" "$scratch/adhoc" "$team" "$adhoc_sha" "$dir/mercury-build.json" "$unsigned_sha"

exit "$failed"
