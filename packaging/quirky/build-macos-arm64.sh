#!/bin/bash
# Build the unsigned Quirky managed gateway for macOS arm64 into one flat directory: the
# executable, mercury-build.json and the notice and source files it ships with. Signing and
# notarization happen later, in Quirky's trusted CI; this script reads no secrets.
#
# Usage, from any directory: packaging/quirky/build-macos-arm64.sh <out-dir>
# <out-dir> must be missing or empty. QUIRKY_FORK_REPOSITORY names the fork the manifest cites
# (default zpyoung/mercury-hermes-rust-rewrite).
set -euo pipefail
fail() { printf 'build-macos-arm64: %s\n' "$1" >&2; exit 1; }

out=${1:-}
[ -n "$out" ] || fail "usage: build-macos-arm64.sh <out-dir>"
root=$(cd "$(dirname "$0")/../.." && pwd)
here="$root/packaging/quirky"
cd "$root"

[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || fail "build on an Apple Silicon Mac (found $(uname -s)/$(uname -m))"
for tool in jq shasum otool lipo git rustup; do
    command -v "$tool" >/dev/null || fail "$tool is required"
done
if [ -e "$out" ] && [ -n "$(ls -A "$out")" ]; then fail "$out is not empty"; fi
[ -z "$(git status --porcelain --untracked-files=no)" ] || fail "commit or discard tracked changes first; the manifest cites one commit"
mkdir -p "$out"
out=$(cd "$out" && pwd)

# Signing credentials never reach this build, whatever the caller's environment holds.
unset CODESIGN_IDENTITY NOTARY_KEY NOTARY_KEY_ID NOTARY_ISSUER

toolchain=$(tr -d '[:space:]' < "$here/rust-toolchain")
target=aarch64-apple-darwin
rustup toolchain list | grep -q "^$toolchain-" ||
    rustup toolchain install "$toolchain" --profile minimal --target "$target" --no-self-update
rustup target list --installed --toolchain "$toolchain" | grep -qx "$target" ||
    rustup target add --toolchain "$toolchain" "$target"

cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
export SOURCE_DATE_EPOCH
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct HEAD)
export CARGO_INCREMENTAL=0
export CARGO_TARGET_DIR="$root/target/quirky-managed"
# Build-host paths stay out of panic locations, so two machines produce the same bytes.
export RUSTFLAGS="--remap-path-prefix=$root=/mercury --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$rustup_home=/rustup"
# ld derives LC_UUID before rustc strips the binary, so the debug map's object paths (inside the
# checkout) would still change it: leave stabs out and drop the checkout prefix from them.
RUSTFLAGS="$RUSTFLAGS -C link-arg=-Wl,-S -C link-arg=-Wl,-oso_prefix,$root/"
# The same for C and assembly that build scripts compile (bundled SQLite, ring).
export CFLAGS="-ffile-prefix-map=$root=/mercury -ffile-prefix-map=$cargo_home=/cargo"
export CXXFLAGS="$CFLAGS" ASMFLAGS="$CFLAGS"
export ZERO_AR_DATE=1
unset RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER

features=quirky-managed
build=(cargo "+$toolchain" build --offline --locked --release -p hermes-gateway --bin hermes-gateway --features "$features" --target "$target")
cargo "+$toolchain" fetch --locked
"${build[@]}"
install -m 755 "$CARGO_TARGET_DIR/$target/release/hermes-gateway" "$out/hermes-gateway"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"$here/stage-notices.sh" "$out" "$work" "$toolchain" "$target" "$features"
"$here/write-manifest.sh" "$out" "$work" "$toolchain" "$target" "$features" "${build[*]}"
"$here/verify-build.sh" "$out"
printf 'Built %s\n' "$out"
