#!/usr/bin/env bash
# Finite-capacity cell: force the typed cap/rejection path. Diagnostic unless
# pointed at an approved preregistration; never a latency acceptance cell.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
RUN_ID="capacity-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }

"$BIN" --rate 1000 --warmup 2 --duration 30 --producers 4 --size-mode 16000 \
  --completion-mode backlog --completion-delay-ms 10000 --reclaim --expect-capacity-rejection \
  --max-storage-mb 256 --disk-reserve-mb 640 --max-identities 20000 --max-outstanding-targets 4096 \
  --storage-check-interval 32 --completion-reserve-mb 128 --overshoot-mb 64 \
  --backlog-interval-ms 100 --idle-interval-ms 500 \
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32 \
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64 \
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50 \
  --out-dir "$OUT"
echo "capacity artifacts: $OUT"
