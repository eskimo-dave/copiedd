#!/usr/bin/env bash
# Build the loop-device integration tests as the current user, then run the
# test binary as root. Needs: sudo, losetup, and (optionally) gzip xz zstd bzip2 mkfs.ext4.
#
# Usage: scripts/run-loop-tests.sh [extra test-binary args, e.g. a test name]
set -euo pipefail
cd "$(dirname "$0")/.."

exe=$(cargo test --test loopback --no-run --message-format=json \
  | jq -r 'select(.profile.test == true and .target.name == "loopback") | .executable' \
  | tail -n1)
[ -x "$exe" ] || { echo "could not locate the loopback test binary" >&2; exit 1; }

if [ "$(id -u)" -eq 0 ]; then SUDO=""; else SUDO="sudo"; fi
$SUDO env COPIEDD_LOOP_TESTS=1 "$exe" --test-threads=1 --nocapture "$@"
