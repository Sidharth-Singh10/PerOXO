#!/usr/bin/env bash
# Opt-in evaluation-only WAL commit-frame seam.
#
# The preload fixture is the repository fixture:
#   scripts/fixtures/crash-wal-pwrite.c
# It parks after the real 24-byte WAL commit-frame header pwrite64 returns and
# before the following page-data pwrite64. The controller SIGKILLs only after
# validating the marker and WAL frame-header offset.
#
# This is ONE in-flight WAL point, not every inside-commit phase. It uses a new
# synthetic --out-dir owned by the harness; no external PID, live database, or
# arbitrary LD_PRELOAD target is accepted.
#
# Build (when the sustained slot is free; not done by this script):
#   cc -O2 -fPIC -shared -Wall -Wextra \
#      -o libcrash-wal-pwrite.so crash-wal-pwrite.c -ldl
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/crash_oracle"
SO="$JOURNAL/scripts/fixtures/libcrash-wal-pwrite.so"
RUN_ID="crash-wal-seam-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
DEADLINE_S="${CRASH_ORACLE_DEADLINE_S:-300}"
SEED="${1:-23}"
RESTARTS="${2:-3}"

[[ -x "$BIN" ]] || { echo "build release first: cargo build --release --bin crash_oracle" >&2; exit 2; }
[[ -f "$SO" ]] || {
  echo "missing evaluation fixture: $SO" >&2
  echo "build: cc -O2 -fPIC -shared -Wall -Wextra -o '$SO' '$JOURNAL/scripts/fixtures/crash-wal-pwrite.c' -ldl" >&2
  exit 2
}
if ! [[ "$DEADLINE_S" =~ ^[0-9]+$ ]] || [[ "$DEADLINE_S" -le 0 ]]; then
  echo "CRASH_ORACLE_DEADLINE_S must be a positive integer" >&2
  exit 2
fi
command -v timeout >/dev/null 2>&1 || {
  echo "GNU timeout is required for bounded seam cleanup" >&2
  exit 2
}

cd "$ROOT"

ORACLE_ARGS=(
  --runs 1
  --restarts "$RESTARTS"
  --seed "$SEED"
  --min-acks 0
  --kill-after-acks 0
  --completion published
  --reclaim simulator
  --completion-batch 4
  --max-admits 200000
  --max-storage-mb 8192
  --max-identities 3000000
  --wal-pwrite-seam
  --wal-pwrite-preload "$SO"
  --wal-pwrite-timeout-ms 10000
  --ready-timeout-s 15
  --ack-timeout-s 20
  --kill-timeout-s 10
  --out-dir "$OUT"
)

BEFORE="$("$BIN" --print-provenance)"
BIN_SHA_BEFORE="$(sha256sum "$BIN" | cut -d' ' -f1)"
SO_SHA_BEFORE="$(sha256sum "$SO" | cut -d' ' -f1)"

ORACLE_PID=""
cleanup() {
  local rc=$?
  if [[ -n "$ORACLE_PID" ]] && kill -0 "$ORACLE_PID" 2>/dev/null; then
    kill -TERM "$ORACLE_PID" 2>/dev/null || true
    for _ in {1..20}; do
      kill -0 "$ORACLE_PID" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$ORACLE_PID" 2>/dev/null || true
  fi
  ORACLE_PID=""
  exit "$rc"
}
trap cleanup EXIT INT TERM

set +e
timeout --signal=TERM --kill-after=10 "$DEADLINE_S" \
  "$BIN" "${ORACLE_ARGS[@]}" &
ORACLE_PID=$!
wait "$ORACLE_PID"
RC=$?
set -e
ORACLE_PID=""

AFTER="$("$BIN" --print-provenance)"
BIN_SHA_AFTER="$(sha256sum "$BIN" | cut -d' ' -f1)"
SO_SHA_AFTER="$(sha256sum "$SO" | cut -d' ' -f1)"

mkdir -p "$OUT/provenance"
{
  printf '%s\n' "$BEFORE"
} > "$OUT/provenance/provenance-before.json"
{
  printf '%s\n' "$AFTER"
} > "$OUT/provenance/provenance-after.json"
{
  printf '%s  %s\n' "$BIN_SHA_BEFORE" "$BIN"
} > "$OUT/provenance/binary-before.sha256"
{
  printf '%s  %s\n' "$BIN_SHA_AFTER" "$BIN"
} > "$OUT/provenance/binary-after.sha256"
{
  printf '%s  %s\n' "$SO_SHA_BEFORE" "$SO"
} > "$OUT/provenance/preload-before.sha256"
{
  printf '%s  %s\n' "$SO_SHA_AFTER" "$SO"
} > "$OUT/provenance/preload-after.sha256"
{
  printf 'cwd=%q\n' "$ROOT"
  printf 'deadline_s=%q\n' "$DEADLINE_S"
  printf 'runner=%q' "$0"
  printf ' %q' "$@"
  printf '\nbin=%q' "$BIN"
  printf ' %q' "${ORACLE_ARGS[@]}"
  printf '\n'
} > "$OUT/provenance/runner-command.txt"

if [[ "$BEFORE" != "$AFTER" ]] \
  || [[ "$BIN_SHA_BEFORE" != "$BIN_SHA_AFTER" ]] \
  || [[ "$SO_SHA_BEFORE" != "$SO_SHA_AFTER" ]]; then
  echo "INVALID: crash oracle or WAL seam fixture changed during the run" >&2
  exit 1
fi
echo "WAL seam artifacts: $OUT (exit $RC; 2 = seam not fully hit, not a pass)"
echo "label: actual in-flight WAL 24-byte commit-frame header before page data"
echo "scope: synthetic child only; not every inside-commit/WAL phase"
echo "cleanup: Linux PR_SET_PDEATHSIG plus runner timeout/trap; best-effort, not a cgroup"
exit "$RC"
