#!/usr/bin/env bash
# Release (dist profile) build of tetherly.exe from Git Bash on Windows.
#
#   ./build.sh            dist build: fat LTO, stripped, the one that ships
#   ./build.sh fast       quick test build: no LTO, incremental
#
# CARGO_TARGET_DIR defaults to D:\cargo-shared-target\tetherly-app; set it to build elsewhere.
set -euo pipefail
cd "$(dirname "$0")"

profile=${1:-dist}
case "$profile" in
  dist|fast) ;;
  *) echo "usage: ./build.sh [dist|fast]" >&2; exit 2 ;;
esac

for tool in node pnpm cargo; do
  command -v "$tool" >/dev/null || { echo "build.sh: $tool is not on PATH" >&2; exit 1; }
done

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-D:\\cargo-shared-target\\tetherly-app}"

bash scripts/fetch-deps.sh
pnpm install --frozen-lockfile

# a CL=/std:c++20 left in the environment breaks the C builds of FFmpeg's shims and libopus
env -u CL pnpm tauri build -- --profile "$profile"

out="$(cygpath -u "$CARGO_TARGET_DIR")/$profile"

echo
echo "built $(cygpath -w "$out/tetherly.exe")"
