#!/usr/bin/env bash
# Fetches the third-party sources the build compiles, so none of them live in the repo. Each one is
# pinned: tarballs by SHA-256, git sources by commit (git checks the object hashes). Local changes
# are in scripts/patches. A source that is already in place at the same pin is skipped.
#
#   bash scripts/fetch-deps.sh
#
# Needs curl, tar, git and patch (all in Git for Windows).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
crates="$root/src-tauri/crates"
patches="$root/scripts/patches"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# sha256 <file>: macOS has shasum, not sha256sum
sha256() { (sha256sum < "$1" 2>/dev/null || shasum -a 256 < "$1") | cut -d' ' -f1; }

# skip <dest> <pin>: true when <dest> already holds this pin
skip() { [ -f "$1/.fetched" ] && [ "$(cat "$1/.fetched")" = "$2" ]; }
mark() { printf '%s\n' "$2" > "$1/.fetched"; }

# tarball <url> <sha256> <file>
tarball() {
  curl -fsSL --retry 5 --retry-delay 5 -o "$3" "$1"
  local got
  got=$(sha256 "$3")
  [ "$got" = "$2" ] || { echo "fetch-deps: SHA-256 mismatch for $1: expected $2, got $got" >&2; exit 1; }
}

# sparse <repo-url> <commit> <path> <checkout-dir>
sparse() {
  git clone -q --filter=blob:none --no-checkout "$1" "$4"
  git -C "$4" sparse-checkout set --no-cone "$3"
  git -C "$4" -c advice.detachedHead=false checkout -q "$2"
  [ "$(git -C "$4" rev-parse HEAD)" = "$2" ] || { echo "fetch-deps: $1 is not at $2" >&2; exit 1; }
}

# libopus 1.6.1 (https://opus-codec.org, BSD-3-Clause), the files listed in scripts/opus-files.txt, compiled by
# microphone/ios/build.rs. The iPhone app builds the same version.
opus_pin="opus-1.6.1 6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1"
opus="$crates/microphone/ios/opus"
if ! skip "$opus" "$opus_pin"; then
  tarball https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz \
    6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1 "$tmp/opus.tar.gz"
  tar -xzf "$tmp/opus.tar.gz" -C "$tmp"
  rm -rf "$opus" && mkdir -p "$opus"
  (cd "$tmp/opus-1.6.1" && tr -d '\r' < "$root/scripts/opus-files.txt" | tar -cf - -T -) | tar -xf - -C "$opus"
  mark "$opus" "$opus_pin"
  echo "fetch-deps: libopus 1.6.1"
fi

# DirectShow base classes (MIT) from microsoft/Windows-classic-samples, with the MSVC fixes in
# patches/baseclasses.patch, for the camera and microphone filters.
bc_commit=434f6002bdf9cf9829406c3ff2b33387982d6168
bc_pin="baseclasses $bc_commit $(sha256 "$patches/baseclasses.patch")"
bc_todo=()
for t in camera microphone; do
  d="$crates/$t/windows/native/ds_filter/third_party/baseclasses"
  skip "$d" "$bc_pin" || bc_todo+=("$d")
done
if [ ${#bc_todo[@]} -gt 0 ]; then
  sparse https://github.com/microsoft/Windows-classic-samples "$bc_commit" \
    Samples/Win7Samples/multimedia/directshow/baseclasses "$tmp/wcs"
  src="$tmp/wcs/Samples/Win7Samples/multimedia/directshow/baseclasses"
  for d in "${bc_todo[@]}"; do
    rm -rf "$d" && mkdir -p "$d"
    cp "$src"/*.cpp "$src"/*.h "$d/"
    perl -pi -e 's/\r$//' "$d"/*
    patch -s -p2 -d "$d" < "$patches/baseclasses.patch"
    mark "$d" "$bc_pin"
  done
  echo "fetch-deps: DirectShow base classes"
fi

# playfair (GPL-3.0), FairPlay SAP key unwrap from UxPlay's lib/playfair, built by
# airplay/windows/build.rs.
pf_commit=02fd126c78f774dce7462fc17a0b4a09202cf63b
pf="$crates/airplay/windows/third_party/playfair"
if ! skip "$pf" "playfair $pf_commit"; then
  sparse https://github.com/FDH2/UxPlay "$pf_commit" lib/playfair "$tmp/uxplay"
  rm -rf "$pf" && mkdir -p "$pf"
  cp "$tmp/uxplay/lib/playfair/"*.c "$tmp/uxplay/lib/playfair/"*.h "$tmp/uxplay/lib/playfair/LICENSE.md" "$pf/"
  mark "$pf" "playfair $pf_commit"
  echo "fetch-deps: playfair"
fi

# plume_core (MPL-2.0) from Impactor v2.7.2 with the changes in patches/plume_core.patch, used
# through the workspace [patch] in src-tauri/Cargo.toml.
pc_commit=b13d99559febd63e3710dfdd0ef8cdd78d10ae13
pc="$crates/sideload/vendor/plume_core"
pc_pin="plume_core $pc_commit $(sha256 "$patches/plume_core.patch")"
if ! skip "$pc" "$pc_pin"; then
  sparse https://github.com/claration/Impactor "$pc_commit" crates/plume_core "$tmp/impactor"
  rm -rf "$pc" && mkdir -p "$pc"
  cp -r "$tmp/impactor/crates/plume_core/." "$pc/"
  patch -s -p2 -d "$pc" < "$patches/plume_core.patch"
  mark "$pc" "$pc_pin"
  echo "fetch-deps: plume_core"
fi

# srp 0.7.0-rc.3 (https://crates.io/crates/srp, MIT or Apache-2.0) from crates.io, with the constant-time compare fix in
# patches/srp.patch, used through the workspace [patch].
srp="$crates/sideload/vendor/srp"
srp_pin="srp 0.7.0-rc.3 $(sha256 "$patches/srp.patch")"
if ! skip "$srp" "$srp_pin"; then
  tarball https://static.crates.io/crates/srp/srp-0.7.0-rc.3.crate \
    4b5f622c2d21b826b3501f4c620ccc4696e4a09a6b51727fcb21036dec87c101 "$tmp/srp.crate"
  tar -xzf "$tmp/srp.crate" -C "$tmp"
  rm -rf "$srp" && mkdir -p "$srp"
  cp -r "$tmp/srp-0.7.0-rc.3/." "$srp/"
  patch -s -p2 -d "$srp" < "$patches/srp.patch"
  mark "$srp" "$srp_pin"
  echo "fetch-deps: srp"
fi

# quicktime_video_hack's packet fixtures (MIT) with its LICENSE, for the tests crate's
# mirror_protocol test.
qvh_commit=d81396e2e7758d98c2a594853b64f98b54a8a871
qvh="$crates/tests/data/mirror/qvh_fixtures"
if ! skip "$qvh" "qvh $qvh_commit"; then
  sparse https://github.com/danielpaulus/quicktime_video_hack "$qvh_commit" screencapture/packet/fixtures "$tmp/qvh"
  rm -rf "$qvh" && mkdir -p "$qvh"
  cp "$tmp/qvh/screencapture/packet/fixtures/"* "$qvh/"
  git -C "$tmp/qvh" show "$qvh_commit:LICENSE" > "$qvh/LICENSE-quicktime_video_hack"
  mark "$qvh" "qvh $qvh_commit"
  echo "fetch-deps: quicktime_video_hack fixtures"
fi

echo "fetch-deps: done"
