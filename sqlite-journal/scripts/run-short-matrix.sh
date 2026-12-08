#!/usr/bin/env bash
# Diagnostic short matrix. This is NOT acceptance evidence and must not be
# cited as a pass. Requires ALLOW_DIAGNOSTIC=1 to avoid accidental long runs.
set -euo pipefail

if [[ "${ALLOW_DIAGNOSTIC:-0}" != "1" ]]; then
  echo "run-short-matrix: refusing to run; set ALLOW_DIAGNOSTIC=1" >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }

RUN_ID="matrix-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
mkdir -p "$OUT"

COMMON=(--rate 1000 --warmup 5 --duration 20 --producers 8
  --queue-capacity 1024 --sample-queue-capacity 65536
  --backlog-interval-ms 100 --idle-interval-ms 500
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50
  --storage-check-interval 256 --completion-reserve-mb 128 --overshoot-mb 64
  --disk-reserve-mb 640 --max-storage-mb 2048 --max-identities 3000000 --max-outstanding-targets 4096)

run_cell() {
  local name="$1"; shift
  echo "diagnostic: $name"
  "$BIN" "${COMMON[@]}" --out-dir "$OUT/$name" "$@"
}

run_cell size64 --size-mode 64 --duplicate-per-mille 20 --completion-mode balanced --reclaim
run_cell size1024 --size-mode 1024 --duplicate-per-mille 20 --completion-mode balanced --reclaim
run_cell size16000 --size-mode 16000 --duplicate-per-mille 20 --completion-mode balanced --reclaim
run_cell mix --size-mode mix --duplicate-per-mille 20 --completion-mode balanced --reclaim
run_cell heavy_dup_20pct --size-mode mix --duplicate-per-mille 200 --completion-mode balanced --reclaim
run_cell completion_heavy --size-mode mix --duplicate-per-mille 20 --completion-mode heavy --reclaim
run_cell backlog --size-mode mix --duplicate-per-mille 20 --completion-mode backlog --reclaim
run_cell no_reclaim --size-mode mix --duplicate-per-mille 20 --completion-mode balanced --no-reclaim
run_cell no_completion --size-mode mix --duplicate-per-mille 20 --completion-mode none --no-reclaim

echo "diagnostic artifacts: $OUT"
