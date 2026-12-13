#!/bin/bash
# Check a signed managed gateway executable, failing closed. It passes only when every one holds:
#   - its SHA-256 equals the pinned signed digest
#   - codesign verifies it strictly, with a Developer ID Application authority, the expected team,
#     the hardened runtime and a secure timestamp, and no ad-hoc or linker-only signature
#   - Gatekeeper assesses it as notarized (needs Apple's notarization service to answer)
#   - when an unsigned manifest is given, it names the given unsigned digest as its binary
#
# Usage: verify-signature.sh <executable> <expected-team-id> <expected-signed-sha256> [<mercury-build.json> <unsigned-sha256>]
# Signing itself happens only in Quirky's trusted CI; the fork tests the refusals.
set -euo pipefail
fail() { printf 'verify-signature: %s\n' "$1" >&2; exit 1; }
binary=${1:-} team=${2:-} signed_sha=${3:-} manifest=${4:-} unsigned_sha=${5:-}
[ -n "$binary" ] && [ -n "$team" ] && [ -n "$signed_sha" ] ||
    fail "usage: verify-signature.sh <executable> <expected-team-id> <expected-signed-sha256> [<mercury-build.json> <unsigned-sha256>]"
[[ $team =~ ^[A-Z0-9]{10}$ ]] || fail "the expected team ID must be 10 uppercase letters or digits"
[[ $signed_sha =~ ^[0-9a-f]{64}$ ]] || fail "the expected signed digest must be 64 lowercase hex digits"
[ -f "$binary" ] && [ ! -L "$binary" ] || fail "$binary is not a regular file"

if [ -n "$manifest" ]; then
    [[ $unsigned_sha =~ ^[0-9a-f]{64}$ ]] || fail "give the unsigned digest with the unsigned manifest"
    [ "$(jq -r .binary.sha256 "$manifest" 2>/dev/null)" = "$unsigned_sha" ] || fail "the unsigned manifest names a different binary"
    jq -e '.eligibleForSigning == true' "$manifest" >/dev/null 2>&1 || fail "the unsigned manifest is not eligible for signing"
    [ "$unsigned_sha" != "$signed_sha" ] || fail "the signed digest equals the unsigned one; it was never signed"
fi
[ "$(shasum -a 256 "$binary" | awk '{print $1}')" = "$signed_sha" ] || fail "the executable's digest differs from the pinned signed digest"

codesign --verify --strict --verbose=2 "$binary" >/dev/null 2>&1 || fail "codesign does not verify the signature"
details=$(codesign -d --verbose=4 "$binary" 2>&1) || fail "codesign cannot read the signature"
# A linker signature is also ad hoc; name it first so each refusal keeps its own reason.
grep -q 'linker-signed' <<<"$details" && fail "only the linker signed it"
grep -q '^Signature=adhoc' <<<"$details" && fail "the signature is ad hoc"
grep -q '^Authority=Developer ID Application: ' <<<"$details" || fail "the signing authority is not a Developer ID Application certificate"
grep -q '^Authority=Developer ID Certification Authority$' <<<"$details" || fail "the certificate does not chain to the Developer ID CA"
grep -q '^Authority=Apple Root CA$' <<<"$details" || fail "the certificate does not chain to the Apple Root CA"
[ "$(sed -n 's/^TeamIdentifier=//p' <<<"$details")" = "$team" ] || fail "the signing team is not $team"
grep -Eq '^CodeDirectory .*flags=0x[0-9a-f]*\(.*runtime.*\)' <<<"$details" || fail "the hardened runtime is off"
grep -q '^Timestamp=' <<<"$details" || fail "the signature has no secure timestamp"
assessment=$(spctl --assess --type open --context context:primary-signature --verbose=4 "$binary" 2>&1) ||
    fail "Gatekeeper rejects the executable"
grep -q 'source=Notarized Developer ID' <<<"$assessment" || fail "Gatekeeper does not report a notarized Developer ID signature"
printf 'verify-signature: %s is signed by team %s, notarized, and matches %s\n' "$binary" "$team" "$signed_sha"
