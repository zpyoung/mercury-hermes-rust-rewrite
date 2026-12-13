#!/bin/bash
# Pack a verified build directory into a reproducible .tar.gz and write its detached manifest:
# mercury-build.json plus archive {name, sha256, size}. The archive never contains its own digest.
#
# Usage: package.sh <build-dir> <dest-dir>
# Prints the archive path. Two runs over identical files give identical bytes.
set -euo pipefail
dir=${1:?usage: package.sh <build-dir> <dest-dir>}
dest=${2:?usage: package.sh <build-dir> <dest-dir>}
here=$(cd "$(dirname "$0")" && pwd)
"$here/verify-build.sh" "$dir" >&2
mkdir -p "$dest"
dest=$(cd "$dest" && pwd)
manifest="$dir/mercury-build.json"
epoch=$(jq -r .sourceDateEpoch "$manifest")
name="mercury-gateway-quirky-managed-$(jq -r .version "$manifest")-$(jq -r '.fork.sha[:12]' "$manifest")-$(jq -r .target "$manifest").tar.gz"
stamp=$(date -u -r "$epoch" +%Y%m%d%H%M.%S)
(
    cd "$dir"
    for file in *; do
        if [ "$file" = hermes-gateway ]; then chmod 755 "$file"; else chmod 644 "$file"; fi
        TZ=UTC touch -h -t "$stamp" "$file"
    done
    LC_ALL=C ls | LC_ALL=C sort > "$dest/.members"
    COPYFILE_DISABLE=1 tar --format ustar --uid 0 --gid 0 --uname root --gname root \
        --no-mac-metadata --no-xattrs --no-acls --no-fflags -cf - -T "$dest/.members" | gzip -n -9 > "$dest/$name"
)
rm "$dest/.members"
jq -S --arg name "$name" --arg sha "$(shasum -a 256 "$dest/$name" | awk '{print $1}')" \
    --argjson size "$(stat -f %z "$dest/$name")" '. + {archive: {name: $name, sha256: $sha, size: $size}}' \
    "$manifest" > "$dest/$name.manifest.json"
printf '%s\n' "$dest/$name"
