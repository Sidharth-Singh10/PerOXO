#!/usr/bin/env bash
# Deliberate reader starvation cells: 5 s and 30 s holds. These are test
# conditions, never a production reader pattern.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
RUN_ID="starvation-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }

COMMON=(--rate 1000 --warmup 5 --duration 60 --producers 8
  --size-mode mix --duplicate-per-mille 20 --completion-mode balanced --reclaim
  --max-storage-mb 2048 --max-identities 3000000 --max-outstanding-targets 4096 --disk-reserve-mb 640 \
  --backlog-interval-ms 100 --idle-interval-ms 500
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50
  --storage-check-interval 256 --completion-reserve-mb 128 --overshoot-mb 64
  --readers 1 --reader-mode starvation)

"$BIN" "${COMMON[@]}" --reader-hold-ms 5000 --out-dir "$OUT/hold-5s"
"$BIN" "${COMMON[@]}" --reader-hold-ms 30000 --out-dir "$OUT/hold-30s"
echo "starvation artifacts: $OUT"
