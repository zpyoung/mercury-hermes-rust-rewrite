#!/bin/bash
# Stage the license, notice and source-offer files for the crates the managed gateway ships, and
# record that crate set in <work>/shipped.json for write-manifest.sh.
#
# Usage: stage-notices.sh <out-dir> <work-dir> <toolchain> <target> <features>
set -euo pipefail
fail() { printf 'stage-notices: %s\n' "$1" >&2; exit 1; }
out=$1 work=$2 toolchain=$3 target=$4 features=$5
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
fork_repo=${QUIRKY_FORK_REPOSITORY:-zpyoung/mercury-hermes-rust-rewrite}
fork_sha=$(git rev-parse HEAD)

cargo "+$toolchain" metadata --offline --locked --format-version 1 --filter-platform "$target" > "$work/metadata.json"
# The shipped graph: normal dependencies of the gateway with these features, without proc-macros
# and build scripts, which run on the build machine and are not part of the executable.
cargo "+$toolchain" tree --offline --locked -p hermes-gateway --features "$features" --target "$target" \
    -e normal,no-proc-macro --prefix none --format '{p}' |
    awk 'NF { sub(/^v/, "", $2); print $1 " " $2 }' | LC_ALL=C sort -u > "$work/tree.txt"
[ -s "$work/tree.txt" ] || fail "cargo tree listed no crates"

jq -n --rawfile tree "$work/tree.txt" --slurpfile metadata "$work/metadata.json" --arg root "$root" '
  ($tree | split("\n") | map(select(length > 0) | split(" ") | {name: .[0], version: .[1]})) as $wanted
  | [$metadata[0].packages[]
      | . as $p
      | select(any($wanted[]; .name == $p.name and .version == $p.version))
      | (.manifest_path | rtrimstr("/Cargo.toml")) as $dir
      | {name, version, license: (.license // null), license_file: (.license_file // null),
         source: (.source // null), links: (.links // null), dir: $dir,
         kind: (if .source != null then "third-party"
                elif ($dir | startswith($root + "/vendor/")) then "vendored"
                else "workspace" end),
         path: (if .source == null then ($dir | ltrimstr($root + "/")) else null end)}]
  | sort_by(.name, .version)' > "$work/shipped.json"
missing=$(jq -r --rawfile tree "$work/tree.txt" '
  . as $shipped | $tree | split("\n")[] | select(length > 0) | split(" ") as [$n, $v]
  | select(any($shipped[]; .name == $n and .version == $v) | not) | "\($n) \($v)"' "$work/shipped.json")
[ -z "$missing" ] || fail "cargo metadata has no package for: $missing"

package_dir() { jq -er --arg name "$1" '[.[] | select(.name == $name)] | if length == 1 then .[0].dir else error("expected one \($name), found \(length)") end' "$work/shipped.json"; }

cp LICENSE "$out/LICENSE"
cp LICENSE-HERMES-AGENT "$out/LICENSE-HERMES-AGENT"
cp RELIQUARY-NOTICE "$out/RELIQUARY-NOTICE"
reliquary=$(package_dir reliquary-memory)
cp "$reliquary/LICENSE" "$out/RELIQUARY-MPL-2.0"
cp "$(dirname "$(dirname "$(package_dir lodestone-core)")")/LICENSE.md" "$out/LODESTONE-LICENSE"
cp packaging/quirky/DIVERGENCES.md "$out/DIVERGENCES.md"

reliquary_rev=$(jq -er '.[] | select(.name == "reliquary-memory") | .source | split("#")[1]' "$work/shipped.json")
grep -qF "https://github.com/Lokee86/Reliquary/archive/$reliquary_rev.tar.gz" RELIQUARY-NOTICE ||
    fail "RELIQUARY-NOTICE must offer the locked Reliquary source ($reliquary_rev)"

license_texts() {
    local dir=$1 declared=$2 found=0 file
    while IFS= read -r file; do
        printf -- '--- %s\n' "$(basename "$file")"
        cat "$file"
        printf '\n'
        found=1
    done < <(
        { find "$dir" -maxdepth 1 -type f \( -iname 'LICEN[CS]E*' -o -iname 'COPYING*' -o -iname 'NOTICE*' -o -iname 'COPYRIGHT*' \)
          [ -n "$declared" ] && [ -f "$dir/$declared" ] && printf '%s\n' "$dir/$declared"
        } | LC_ALL=C sort -u)
    [ "$found" = 1 ] || printf '(This crate publishes no license file; its manifest declares the terms above.)\n'
}

{
    printf 'Third-party software in the Quirky managed Hermes gateway\n'
    printf 'Built from %s at %s for %s with features: %s\n\n' "$fork_repo" "$fork_sha" "$target" "$features"
    printf 'Each section names one crate linked into hermes-gateway, its declared license, where its\n'
    printf 'source comes from, and the license and notice files that crate publishes.\n'
    jq -c '.[] | select(.kind != "workspace")' "$work/shipped.json" | while IFS= read -r row; do
        name=$(jq -r .name <<<"$row") version=$(jq -r .version <<<"$row")
        printf '\n=== crate %s %s\nLicense: %s\nSource: %s\n' "$name" "$version" \
            "$(jq -r '.license // "not declared"' <<<"$row")" "$(jq -r '.source // ("this repository, " + .path)' <<<"$row")"
        license_texts "$(jq -r .dir <<<"$row")" "$(jq -r '.license_file // ""' <<<"$row")"
    done
} > "$out/THIRD-PARTY-NOTICES"

{
    printf 'Corresponding source for MPL-2.0 components of the Quirky managed Hermes gateway\n\n'
    printf 'This executable was built from %s at commit %s.\n' "$fork_repo" "$fork_sha"
    printf 'The complete source of that build is available at:\n'
    printf '  https://github.com/%s/tree/%s\n  https://github.com/%s/archive/%s.tar.gz\n' "$fork_repo" "$fork_sha" "$fork_repo" "$fork_sha"
    printf '\nThe Source Code Form of each MPL-2.0 component it contains, and of each crate this\n'
    printf 'repository vendors, whatever its license:\n'
    jq -c '.[] | select(.kind == "vendored" or ((.license // "") | test("MPL")))' "$work/shipped.json" |
        while IFS= read -r row; do
            name=$(jq -r .name <<<"$row") version=$(jq -r .version <<<"$row") source=$(jq -r '.source // ""' <<<"$row")
            printf '\n%s %s (%s)\n' "$name" "$version" "$(jq -r '.license // "MPL-2.0, per RELIQUARY-NOTICE"' <<<"$row")"
            case $source in
                git+*)
                    repo=${source#git+}; repo=${repo%%\?*}; repo=${repo%%#*}; repo=${repo%.git}
                    rev=${source##*#}
                    printf '  %s/tree/%s\n  %s/archive/%s.tar.gz\n' "$repo" "$rev" "$repo" "$rev" ;;
                registry+*)
                    printf '  https://static.crates.io/crates/%s/%s-%s.crate\n' "$name" "$name" "$version" ;;
                '')
                    path=$(jq -r .path <<<"$row")
                    printf '  https://github.com/%s/tree/%s/%s\n' "$fork_repo" "$fork_sha" "$path" ;;
                *) fail "no source offer for $name from $source" ;;
            esac
        done
    printf '\nThe MPL-2.0 text is in RELIQUARY-MPL-2.0 and at https://www.mozilla.org/MPL/2.0/\n'
} > "$out/SOURCE-OFFER"
grep -q "https://github.com/$fork_repo/tree/$fork_sha/vendor/reliquary-project-environment" "$out/SOURCE-OFFER" ||
    fail "SOURCE-OFFER must name the modified reliquary-project-environment at this commit"
grep -q "https://github.com/Lokee86/Reliquary/tree/$reliquary_rev" "$out/SOURCE-OFFER" ||
    fail "SOURCE-OFFER must name the locked Reliquary commit"
