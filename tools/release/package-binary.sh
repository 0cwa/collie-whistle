#!/usr/bin/env bash
# Package the native executable copied out of the scratch image.
set -euo pipefail
export LC_ALL=C
umask 022

if [[ $# != 4 ]]; then
    echo "Usage: $0 amd64|arm64 TAG BINARY OUTPUT_DIR" >&2
    exit 2
fi
arch=$1
tag=$2
binary=$(realpath -- "$3")
output=$4
repo=$(cd "$(dirname "$0")/../.." && pwd)
case "$arch" in
    amd64) machine='Advanced Micro Devices X86-64' ;;
    arm64) machine='AArch64' ;;
    *) echo "Unsupported architecture: $arch" >&2; exit 2 ;;
esac
version=$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb"))["package"]["version"])' "$repo/Cargo.toml")
if [[ $tag != "v$version" || ! $tag =~ ^v[0-9A-Za-z.-]{1,127}$ ]]; then
    echo "Expected v$version and an OCI-compatible tag" >&2
    exit 1
fi

[[ -f $binary && -x $binary ]] || { echo "Missing executable: $binary" >&2; exit 1; }
elf=$(readelf --file-header --program-headers --dynamic "$binary")
if ! grep -Eq "Machine: +$machine$" <<<"$elf" || grep -Eq 'INTERP|NEEDED' <<<"$elf"; then
    echo "Expected a static linux/$arch executable" >&2
    exit 1
fi
[[ $("$binary" --version) == "collie-whistle $version" ]] || { echo "Binary version mismatch" >&2; exit 1; }

bundle=collie-whistle-$tag-linux-$arch
mkdir -p -- "$output"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/$bundle"
install -m 0755 "$binary" "$stage/$bundle/collie-whistle"
install -m 0644 "$repo/LICENSE" "$repo/collie-whistle.service" "$stage/$bundle/"
epoch=$(git -C "$repo" show -s --format=%ct HEAD)
tar --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
    -C "$stage" -cf - "$bundle" | gzip -n > "$output/$bundle.tar.gz"
(cd "$output" && sha256sum "$bundle.tar.gz" > "$bundle.tar.gz.sha256")
