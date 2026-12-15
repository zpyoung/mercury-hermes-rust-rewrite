#!/bin/bash
# Write <out-dir>/mercury-build.json, the unsigned build manifest, from the built files, the
# locked dependency graph and what the executable reports about itself (`--build-info`).
#
# Usage: write-manifest.sh <out-dir> <work-dir> <toolchain> <target> <features> <build-command>
set -euo pipefail
fail() { printf 'write-manifest: %s\n' "$1" >&2; exit 1; }
out=$1 work=$2 toolchain=$3 target=$4 features=$5 command=$6
root=$(cd "$(dirname "$0")/../.." && pwd)
here="$root/packaging/quirky"
cd "$root"
binary="$out/hermes-gateway"
fork_repo=${QUIRKY_FORK_REPOSITORY:-zpyoung/mercury-hermes-rust-rewrite}

# The executable is the authority on its own profile, refusals and policy contract.
env -i PATH=/usr/bin:/bin HOME="$work" "$binary" --build-info > "$work/build-info.json" ||
    fail "hermes-gateway --build-info failed"
jq -e '.profile == "quirky-managed"' "$work/build-info.json" >/dev/null || fail "the executable is not the quirky-managed build"

otool -L "$binary" | tail -n +2 | awk '{print $1}' | LC_ALL=C sort > "$work/dylibs.txt"

files=$(cd "$out" && for name in $(LC_ALL=C ls); do
    [ "$name" = mercury-build.json ] && continue
    printf '%s %s %s\n' "$name" "$(shasum -a 256 "$name" | awk '{print $1}')" "$(stat -f %z "$name")"
done)

jq -n -S \
    --arg forkRepo "$fork_repo" --arg forkSha "$(git rev-parse HEAD)" \
    --slurpfile upstream "$here/upstream.json" --slurpfile compat "$here/compatibility.json" \
    --slurpfile info "$work/build-info.json" --slurpfile shipped "$work/shipped.json" \
    --arg target "$target" --arg features "$features" --arg command "$command" \
    --arg rustc "$(rustc "+$toolchain" -V)" --arg cargo "$(cargo "+$toolchain" -V)" \
    --arg lock "$(shasum -a 256 Cargo.lock | awk '{print $1}')" \
    --arg epoch "$SOURCE_DATE_EPOCH" --rawfile dylibs "$work/dylibs.txt" --arg files "$files" '
  ($info[0]) as $info
  | ($files | split("\n") | map(select(length > 0) | split(" ") | {name: .[0], sha256: .[1], size: (.[2] | tonumber)})) as $files
  | {
      schemaVersion: 1,
      name: "mercury-gateway-quirky-managed",
      version: $info.version,
      upstream: $upstream[0],
      fork: {repository: $forkRepo, sha: $forkSha},
      target: $target,
      rust: {rustc: $rustc, cargo: $cargo},
      profile: "release",
      features: ($features | split(",") + ["reliquary", "quirky-native-providers-v1"] | unique),
      buildCommand: $command,
      sourceDateEpoch: ($epoch | tonumber),
      cargoLockSha256: $lock,
      wireContract: {name: $info.protocol, version: $info.version},
      minimumQuirkyBuild: $compat[0].minimumQuirkyBuild,
      profileSchema: $compat[0].profileSchema,
      runtimeAuthorization: {
        contract: $info.authorization.contract,
        required: $info.authorization.required,
        supportedVersions: $info.authorization.supported_versions,
        methods: $info.authorization.methods
      },
      eligibleForSigning: ($info.authorization.required and ($info.authorization.supported_versions | length > 0)),
      unsupportedCapabilities: $info.unsupported_capabilities,
      binary: ($files[] | select(.name == "hermes-gateway")),
      nativeLibraries: {
        dynamic: ($dylibs | split("\n") | map(select(length > 0))),
        static: [$shipped[0][] | select(.links != null) | {crate: .name, version, links}]
      },
      thirdPartyCrates: ([$shipped[0][] | select(.kind != "workspace")] | length),
      files: $files
    }' > "$out/mercury-build.json"
jq -e '.binary.sha256 | test("^[0-9a-f]{64}$")' "$out/mercury-build.json" >/dev/null || fail "binary digest missing"
