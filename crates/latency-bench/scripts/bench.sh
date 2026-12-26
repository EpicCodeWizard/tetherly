#!/usr/bin/env bash
# builds latency-bench (fast profile) and runs it: bench.sh [latency-bench arguments]
# example: bench.sh run --suite files,photos --rounds 3 --out out --label files-after
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
: "${CARGO_TARGET_DIR:?set CARGO_TARGET_DIR to your folder under D:\\cargo-shared-target}"
cd "$root"
# CL breaks the C builds; a shared shell may carry it
env -u CL cargo build -p latency-bench --profile fast
exe="$(cygpath -u "$CARGO_TARGET_DIR")/fast/latency-bench.exe"
if [ "$#" -eq 0 ]; then set -- list; fi
exec "$exe" "$@"
