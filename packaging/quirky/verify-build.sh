#!/bin/bash
# Check an unsigned managed gateway directory against its mercury-build.json, failing closed:
# exact file set, every digest and size, the executable's own report, its linked libraries,
# the absence of any Python host, and the notices and source offer it must carry.
#
# Usage: verify-build.sh <dir> [expected-fork-sha]
# Needs only stock macOS tools and jq. Runs the executable once, with --build-info and --licenses.
set -euo pipefail
dir=${1:?usage: verify-build.sh <dir> [expected-fork-sha]}
expected_sha=${2:-}
problems=()
problem() { problems+=("$1"); }
manifest="$dir/mercury-build.json"

expected_files="DIVERGENCES.md
LICENSE
LICENSE-HERMES-AGENT
LODESTONE-LICENSE
RELIQUARY-MPL-2.0
RELIQUARY-NOTICE
SOURCE-OFFER
THIRD-PARTY-NOTICES
hermes-gateway
mercury-build.json"
actual_files=$(cd "$dir" && LC_ALL=C ls -A)
[ "$actual_files" = "$(LC_ALL=C sort <<<"$expected_files")" ] ||
    problem "file set differs: $(diff <(LC_ALL=C sort <<<"$expected_files") <(printf '%s\n' "$actual_files") | grep '^[<>]' | tr '\n' ' ')"
for name in $actual_files; do
    [ -f "$dir/$name" ] && [ ! -L "$dir/$name" ] || problem "$name is not a regular file"
done

if ! jq -e . "$manifest" >/dev/null 2>&1; then
    printf 'verify-build: %s is missing or not JSON\n' "$manifest" >&2
    exit 1
fi
field() { jq -r "$1" "$manifest"; }

jq -e '
  .schemaVersion == 1 and .name == "mercury-gateway-quirky-managed"
  and (.version | type == "string") and .target == "aarch64-apple-darwin" and .profile == "release"
  and (.upstream.repository | type == "string") and (.upstream.sha | test("^[0-9a-f]{40}$"))
  and (.fork.repository | type == "string") and (.fork.sha | test("^[0-9a-f]{40}$"))
  and (.rust.rustc | startswith("rustc ")) and (.cargoLockSha256 | test("^[0-9a-f]{64}$"))
  and any(.features[]; . == "quirky-managed") and (.sourceDateEpoch | type == "number")
  and (.wireContract.name == "hermes-gateway-v1") and (.minimumQuirkyBuild | type == "string")
  and (.profileSchema.min | type == "number") and (.profileSchema.max >= .profileSchema.min)
  and .runtimeAuthorization.contract == "execution-policy-v1" and .runtimeAuthorization.required == true
  and .runtimeAuthorization.supportedVersions == [1]
  and (.runtimeAuthorization.methods | type == "array")
  and (["session.policy.bind", "session.policy.get", "session.policy.revoke"] - .runtimeAuthorization.methods | length == 0)
  and .eligibleForSigning == true
  and (.unsupportedCapabilities | type == "array" and length > 0)
  and .binary.name == "hermes-gateway" and (.files | type == "array")
' "$manifest" >/dev/null || problem "mercury-build.json is missing a required field or has a wrong value"
if [ -n "$expected_sha" ] && [ "$(field .fork.sha)" != "$expected_sha" ]; then
    problem "built from $(field .fork.sha), expected $expected_sha"
fi

listed=$(jq -r '.files[].name' "$manifest" | LC_ALL=C sort)
[ "$listed" = "$(grep -vx mercury-build.json <<<"$actual_files")" ] || problem "files[] does not list exactly the shipped files"
while IFS=' ' read -r name sha size; do
    [ -f "$dir/$name" ] || continue
    [ "$(shasum -a 256 "$dir/$name" | awk '{print $1}')" = "$sha" ] || problem "$name digest differs from the manifest"
    [ "$(stat -f %z "$dir/$name")" = "$size" ] || problem "$name size differs from the manifest"
done < <(jq -r '.files[] | "\(.name) \(.sha256) \(.size)"' "$manifest")
[ "$(jq -c '.binary' "$manifest")" = "$(jq -c '.files[] | select(.name == "hermes-gateway")' "$manifest")" ] ||
    problem "binary does not match its files[] entry"

binary="$dir/hermes-gateway"
if [ -f "$binary" ]; then
    [ "$(lipo -archs "$binary" 2>/dev/null)" = arm64 ] || problem "hermes-gateway is not a thin arm64 executable"
    dylibs=$(otool -L "$binary" | tail -n +2 | awk '{print $1}' | LC_ALL=C sort)
    [ "$dylibs" = "$(jq -r '.nativeLibraries.dynamic[]' "$manifest")" ] || problem "linked libraries differ from nativeLibraries.dynamic"
    while IFS= read -r lib; do
        case $lib in
            *[Pp]ython*) problem "links a Python library: $lib" ;;
            /usr/lib/*|/System/Library/Frameworks/*) ;;
            *) problem "links a library outside the system: $lib" ;;
        esac
    done <<<"$dylibs"
    # Text only the standard build embeds: the Python plugin bridge and the CPython C API.
    for marker in "Serve one Python Hermes plugin's tools over MCP stdio" "def add_compatible_packages" "Py_Initialize" "PyRun_SimpleString"; do
        if grep -aqF "$marker" "$binary"; then problem "embeds Python host code: $marker"; fi
    done
    # Build-host paths would make the bytes depend on where the checkout was.
    for marker in /Users/runner/ /private/var/folders/ /home/runner/; do
        if grep -aqF "$marker" "$binary"; then problem "embeds a build-host path: $marker"; fi
    done
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    if env -i PATH=/usr/bin:/bin HOME="$scratch" "$binary" --build-info > "$scratch/info.json" 2>/dev/null; then
        jq -e --slurpfile m "$manifest" '
          .profile == "quirky-managed"
          and .unsupported_capabilities == $m[0].unsupportedCapabilities
          and .authorization.contract == $m[0].runtimeAuthorization.contract
          and .authorization.required == $m[0].runtimeAuthorization.required
          and .authorization.supported_versions == $m[0].runtimeAuthorization.supportedVersions
          and .authorization.methods == $m[0].runtimeAuthorization.methods
          and .protocol == $m[0].wireContract.name and .version == $m[0].wireContract.version
          and .version == $m[0].version' "$scratch/info.json" >/dev/null ||
            problem "the executable's --build-info disagrees with the manifest"
    else
        problem "hermes-gateway --build-info failed"
    fi
    if env -i PATH=/usr/bin:/bin HOME="$scratch" "$binary" --licenses > "$scratch/licenses.txt" 2>/dev/null; then
        head -c "$(stat -f %z "$dir/RELIQUARY-NOTICE")" "$scratch/licenses.txt" | cmp -s - "$dir/RELIQUARY-NOTICE" ||
            problem "the executable's --licenses does not carry RELIQUARY-NOTICE"
    else
        problem "hermes-gateway --licenses failed"
    fi
fi

fork_tree="https://github.com/$(field .fork.repository)/tree/$(field .fork.sha)"
[ -f "$dir/SOURCE-OFFER" ] && grep -qF "$fork_tree/vendor/reliquary-project-environment" "$dir/SOURCE-OFFER" ||
    problem "SOURCE-OFFER does not offer the modified Reliquary crate at the built commit"
[ -f "$dir/SOURCE-OFFER" ] && grep -qF "$fork_tree" "$dir/SOURCE-OFFER" || problem "SOURCE-OFFER does not offer the built commit"
reliquary_rev=$(grep -oE 'Reliquary commit [0-9a-f]{40}' "$dir/RELIQUARY-NOTICE" 2>/dev/null | awk '{print $3}' || true)
[ -n "$reliquary_rev" ] && grep -qF "https://github.com/Lokee86/Reliquary/tree/$reliquary_rev" "$dir/SOURCE-OFFER" ||
    problem "SOURCE-OFFER does not offer the Reliquary commit RELIQUARY-NOTICE names"
grep -q 'Mozilla Public License' "$dir/RELIQUARY-MPL-2.0" 2>/dev/null || problem "RELIQUARY-MPL-2.0 is not the MPL text"
grep -q 'MIT' "$dir/LICENSE" 2>/dev/null || problem "LICENSE is not the MIT license"
grep -q 'MIT' "$dir/LICENSE-HERMES-AGENT" 2>/dev/null || problem "LICENSE-HERMES-AGENT is not the MIT license"
sections=$(grep -c '^=== crate ' "$dir/THIRD-PARTY-NOTICES" 2>/dev/null || true)
[ "$sections" = "$(field .thirdPartyCrates)" ] || problem "THIRD-PARTY-NOTICES has $sections crates, the manifest lists $(field .thirdPartyCrates)"
grep -q '^=== crate reliquary-memory ' "$dir/THIRD-PARTY-NOTICES" 2>/dev/null || problem "THIRD-PARTY-NOTICES omits Reliquary"
grep -q "$(field .upstream.sha)" "$dir/DIVERGENCES.md" 2>/dev/null || problem "DIVERGENCES.md does not name the upstream commit"

if [ ${#problems[@]} -gt 0 ]; then
    printf 'verify-build: %s\n' "${problems[@]}" >&2
    exit 1
fi
printf 'verify-build: %s matches its manifest (fork %s, eligibleForSigning %s)\n' "$dir" "$(field .fork.sha)" "$(field .eligibleForSigning)"
