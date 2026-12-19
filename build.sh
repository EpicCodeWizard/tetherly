#!/usr/bin/env bash
# Release (dist profile) build of tetherly.exe from Git Bash on Windows.
#
#   ./build.sh            dist build: fat LTO, stripped, the one that ships
#   ./build.sh fast       quick test build: no LTO, incremental
#
# CARGO_TARGET_DIR defaults to D:\cargo-shared-target\tetherly-app; set it to build elsewhere.
# The iPhone app comes from a tetherly-ios checkout next to this repo (built with xtool in WSL),
# or from the release pinned in ios-pin.json when there is none. TETHERLY_SKIP_IOS_BUILD=1 skips it.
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
pnpm build:ios

# a CL=/std:c++20 left in the environment breaks the C builds of FFmpeg's shims and libopus
env -u CL pnpm tauri build -- --profile "$profile"

out="$(cygpath -u "$CARGO_TARGET_DIR")/$profile"
# the sideload step looks for the iPhone app at <exe folder>\ios\Tetherly.ipa
if [ -f src-tauri/resources/ios/Tetherly.ipa ]; then
  mkdir -p "$out/ios"
  cp src-tauri/resources/ios/Tetherly.ipa* "$out/ios/"
fi

echo
echo "built $(cygpath -w "$out/tetherly.exe")"
