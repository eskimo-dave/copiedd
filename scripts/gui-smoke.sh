#!/usr/bin/env bash
# GUI smoke test: start copiedd under a virtual X display and check that it
# survives startup, opens a window and really draws something.
# Writes app.log and startup.png into the output directory (CI uploads them).
#
# Needs: Xvfb, xdotool, ImageMagick (import, convert), Mesa software GL.
# Usage: scripts/gui-smoke.sh [path/to/copiedd] [output-dir]
set -euo pipefail

BIN=${1:-target/debug/copiedd}
OUT=${2:-gui-smoke}
SECS=${SMOKE_SECONDS:-8}
mkdir -p "$OUT"

export DISPLAY=:99
export LIBGL_ALWAYS_SOFTWARE=1

fail() { echo "FAIL: $*" >&2; [ -f "$OUT/app.log" ] && sed 's/^/  app.log: /' "$OUT/app.log" | head -40 >&2; exit 1; }

Xvfb :99 -screen 0 1000x1000x24 >"$OUT/xvfb.log" 2>&1 &
XPID=$!
APID=""
cleanup() { [ -n "$APID" ] && kill "$APID" 2>/dev/null || true; kill "$XPID" 2>/dev/null || true; }
trap cleanup EXIT
sleep 2

"$BIN" >"$OUT/app.log" 2>&1 &
APID=$!
sleep "$SECS"

kill -0 "$APID" 2>/dev/null || fail "the app exited during startup"
grep -qi "panicked" "$OUT/app.log" && fail "the app panicked"
xdotool search --name copiedd >/dev/null 2>&1 || fail "no window titled 'copiedd' appeared"

import -window root "$OUT/startup.png"
# A window that opened but drew nothing is a flat colour: standard deviation ~0.
sd=$(convert "$OUT/startup.png" -crop 600x800+0+0 -format '%[fx:standard_deviation]' info:)
awk -v s="$sd" 'BEGIN { exit !(s > 0.02) }' || fail "the window looks blank (pixel deviation $sd)"

echo "OK: copiedd started, opened a window and rendered it (deviation $sd)"
