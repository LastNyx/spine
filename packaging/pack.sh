#!/usr/bin/env bash
# Packs the built program into the release archive and writes its manifest:
# version, file name, size and SHA-256. The same input gives the same bytes.
set -euo pipefail
export LC_ALL=C
unset GZIP TAR_OPTIONS
umask 022

fail() {
    printf 'pack.sh: %s\n' "$1" >&2
    exit "${2:-1}"
}

(($# <= 1)) && [[ ${1-} != -* ]] || fail 'usage: pack.sh [OUTDIR]' 2

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
out=${1:-$root/target/dist}
binary=${SPINE_BINARY:-$root/target/release/spine}
[[ -f $binary ]] || fail "no program at $binary; build it first with: cargo build --release"

id=$(cargo pkgid --offline --manifest-path "$root/Cargo.toml")
version=${id##*[#@]}
# The files carry the date of the commit, not of the checkout.
epoch=${SOURCE_DATE_EPOCH:-$(git -C "$root" log -1 --format=%ct)}

archive=spine-$version-x86_64-linux.tar.gz
# The same name in every release, so that the newest one can be asked for it.
manifest=spine-x86_64-linux.manifest

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

# install.sh expects its files beside it, so the archive has no folders.
install -m 755 -- "$binary" "$stage/spine"
install -m 755 -- "$root/packaging/install.sh" "$stage/install.sh"
install -m 644 -- "$root/packaging/spine.desktop" "$root/assets/brand/spine.svg" \
    "$root/LICENSE" "$root/assets/fonts/OFL.txt" "$stage"

mkdir -p -- "$out"
tar --format=gnu --owner=0 --group=0 --numeric-owner --mtime="@$epoch" -C "$stage" -cf - \
    LICENSE OFL.txt install.sh spine spine.desktop spine.svg |
    gzip -9 -n >"$out/$archive"

size=$(stat -c %s -- "$out/$archive")
sum=$(sha256sum -- "$out/$archive")
printf 'version=%s\nfile=%s\nsize=%s\nsha256=%s\n' \
    "$version" "$archive" "$size" "${sum%% *}" >"$out/$manifest"

printf '%s  %s\n' "${sum%% *}" "$out/$archive"
