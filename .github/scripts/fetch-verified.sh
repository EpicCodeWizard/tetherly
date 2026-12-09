#!/usr/bin/env bash
# Downloads a pinned upstream file and refuses it unless its SHA-256 matches the pin below.
# Every upstream binary or archive that CI consumes is listed here, once.
# usage: fetch-verified.sh <pin-name> <dest-file>
set -euo pipefail

# name -> "url sha256"
declare -A PIN=(
  # NASM 2.16.03 (FFmpeg and libjpeg-turbo assembler)
  [nasm]="https://www.nasm.us/pub/nasm/releasebuilds/2.16.03/win64/nasm-2.16.03-win64.zip 3ee4782247bcb874378d02f7eab4e294a84d3d15f3f6ee2de2f47a46aa7226e6"
  # Ninja 1.13.2 (CMake generator for libde265 in build.bat)
  [ninja]="https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-win.zip 07fc8261b42b20e71d1720b39068c2e14ffcee6396b76fb7a795fb460b78dc65"
  # WinFsp 2.1.25156 (SDK for tetherfs_volume.dll, and the MSI the setup installs)
  [winfsp]="https://github.com/winfsp/winfsp/releases/download/v2.1/winfsp-2.1.25156.msi 073a70e00f77423e34bed98b86e600def93393ba5822204fac57a29324db9f7a"
  # libusb-win32 release_1.4.0.2, the official signed package (libusb0.sys, libusb0.inf, libusb0.cat)
  [libusb]="https://github.com/mcuee/libusb-win32/releases/download/release_1.4.0.2/libusb-win32-bin-1.4.0.2.zip 00004c92cdb99be36e17fb2377165eb97e63b48ba895bfc04a642ea9c3e26d94"
  # libvips 8.18.7, x64 "all" (libvips DLLs, dependencies, and bin/vips-modules-8.18)
  [vips-x64]="https://github.com/libvips/build-win64-mxe/releases/download/v8.18.7/vips-dev-x64-all-8.18.7.zip 78e56ba30c267ba32ff965200534bd5721364cadbead8c4d595e44b58dfeff15"
  # xtool 1.24.0 (macOS app bundle that contains the CLI)
  [xtool]="https://github.com/xtool-org/xtool/releases/download/1.24.0/xtool.app.zip a56e98d69dea02a97a17e609f0ae8771c57ffaab23f1d62513fd9ada222026b3"
)

name=${1:?pin name}; dest=${2:?destination file}
if [ -z "${PIN[$name]:-}" ]; then echo "::error::no pin named $name"; exit 2; fi
read -r url want <<<"${PIN[$name]}"

mkdir -p "$(dirname "$dest")"
if [ -f "$dest" ] && echo "$want  $dest" | sha256sum -c --status 2>/dev/null; then
  echo "cached: $dest"
  exit 0
fi
curl -fsSL --retry 5 --retry-delay 5 -o "$dest.part" "$url"
got=$(sha256sum "$dest.part" | cut -d' ' -f1)
if [ "$got" != "$want" ]; then
  echo "::error::SHA-256 mismatch for $name ($url): expected $want, got $got"
  rm -f "$dest.part"
  exit 1
fi
mv "$dest.part" "$dest"
echo "verified $name: $dest"
