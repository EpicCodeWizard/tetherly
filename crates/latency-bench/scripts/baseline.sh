#!/usr/bin/env bash
# the standard set, one result file each: baseline.sh OUT_DIR [APP_EXE]
#   host      the feature host in process: starts, stages, the drive, stops, what Close waits on
#   app       the real exe (tetherly.exe) from outside: startup, idle, replug, Close to process exit
#   stress    reconnect storms, every cable shape, every kind of load, many requesters at once
#   cable     the base suites on a usb2 cable, 3 cold processes
# host, app and stress take the app lock (TETHERLY_APP_LOCK or --lock) when one is set.
# BENCH_SCALE and BENCH_ROUNDS shorten or lengthen the runs (defaults 1 and 3).
set -uo pipefail
out="${1:?usage: baseline.sh OUT_DIR [APP_EXE]}"
here="$(cd "$(dirname "$0")" && pwd)"
b="$here/bench.sh"
scale="${BENCH_SCALE:-1}"
rounds="${BENCH_ROUNDS:-3}"
failed=0
# a step that fails does not stop the rest
step() { "$b" run --out "$out" --scale "$scale" "$@" || { echo "step failed: $*" >&2; failed=1; }; }
step --label host --rounds 2 --suite host
if [ -n "${2:-}" ]; then step --label app --suite app --exe "$2"; fi
step --label stress --rounds 1 --suite storm,shaped,contention
step --label cable --rounds "$rounds" --suite link,files,photos,contacts,clipboard,status,media,cpu
exit "$failed"
