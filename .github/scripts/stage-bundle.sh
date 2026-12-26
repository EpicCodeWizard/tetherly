#!/usr/bin/env bash
# Copies what ships next to tetherly.exe (bin/) and what the setup steps install from (setup/)
# into crates/tetherly-gpui/bundle-staging, where cargo-packager's resources (the crate's
# [package.metadata.packager]) pick them up. scripts/stage-bundle.ps1 is the local equivalent.
#
# usage: stage-bundle.sh <x64|x86> <cargo-profile-dir> <repo-dir>
#   cargo-profile-dir  e.g. target/x86_64-pc-windows-msvc/dist
# Items marked "x64 only" are not built for i686; they are skipped there with a warning.
set -euo pipefail
arch=$1; rel=$2; repo=$3
crates="$repo/crates"
stage="$repo/crates/tetherly-gpui/bundle-staging"
bin="$stage/bin"; setup="$stage/setup"
rm -rf "$stage"
mkdir -p "$bin" "$setup"

# need <from> <to>: required, fails the job when missing
need() {
  if [ ! -e "$1" ]; then echo "::error::missing: $1 (build it first)"; exit 1; fi
  mkdir -p "$(dirname "$2")"; cp -r "$1" "$2"
}
# opt <from> <to> <why>: skipped with a warning when missing
opt() {
  if [ -e "$1" ]; then mkdir -p "$(dirname "$2")"; cp -r "$1" "$2"
  else echo "::warning::not staged for $arch ($3): $1"; fi
}

# bin/: runs inside tetherly.exe or is loaded by it
need "$rel/camerafy_mf.dll" "$bin/camerafy_mf.dll"
# the Files drive (P:): without it Files fails to mount, so x64 never ships without it
if [ "$arch" = x64 ]; then
  need "$rel/tetherfs_volume.dll" "$bin/tetherfs_volume.dll"
else
  opt  "$rel/tetherfs_volume.dll" "$bin/tetherfs_volume.dll" "x64 only: WinFsp SDK, see crates/files/windows/build.rs"
fi
opt  "$rel/resources" "$bin/resources" "build.rs copies it"
# WinFsp MSI once, beside the exe: the mount and the Files setup both look there first
need "$crates/files/windows/third_party/winfsp" "$bin/third_party/winfsp"
opt  "$rel/imaging" "$bin/imaging" "x64 only: cbpng build, see image-utils/native/build.bat"

# the iPhone app the install step signs and installs: <exe folder>\ios\Tetherly.ipa
need "$repo/resources/ios/Tetherly.ipa" "$bin/ios/Tetherly.ipa"
# its stamp, when it is a local build (the pinned release asset has none)
opt  "$repo/resources/ios/Tetherly.ipa.json" "$bin/ios/Tetherly.ipa.json" "the pinned release IPA has no stamp"

# libusb-win32 libusb0.dll: upstream binary, pinned by the workflow (LIBUSB_DIR)
libusb_dir=${LIBUSB_DIR:?LIBUSB_DIR must point at the upstream libusb-win32 bin/ folder}
case "$arch" in
  x64) need "$libusb_dir/amd64/libusb0.dll" "$bin/libusb0.dll" ;;
  x86) need "$libusb_dir/x86/libusb0_x86.dll" "$bin/libusb0.dll" ;;
esac

# DirectShow filters, built from crates/*/windows/native/ds_filter (both bitnesses in every leg)
ds_cam="$crates/camera/windows/native/ds_filter/build"
ds_mic="$crates/microphone/windows/native/ds_filter/build"
need "$ds_cam/x64/Release/camerafy_ds.dll" "$bin/camerafy_ds.dll"
need "$ds_cam/x86/Release/camerafy_ds.dll" "$bin/x86/camerafy_ds.dll"
# the app icon cache fills itself at runtime; a seed is optional
opt  "$crates/notifications/windows/app-icons.json" "$bin/app-icons.json" "runtime cache"
opt  "$crates/notifications/windows/icons" "$bin/icons" "runtime cache"

# setup/: what the setup steps install from
need "$crates/screen-mirror/windows/third_party" "$setup/screen-mirror/windows/third_party"
for a in x64 x86; do
  need "$ds_mic/$a/Release/continuitymicrophone_ds.dll" "$setup/microphone/native/ds_filter/build/$a/Release/continuitymicrophone_ds.dll"
  need "$ds_cam/$a/Release/camerafy_ds.dll" "$setup/camera/native/ds_filter/build/$a/Release/camerafy_ds.dll"
done

n=$(find "$stage" -type f | wc -l)
echo "staged $n files in $stage"
