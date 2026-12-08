#!/usr/bin/env bash
# Recovery cell: preload identities, then reopen in a fresh process and report
# time-to-open, time-to-first-admit, identity count and RSS separately.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BENCH="$JOURNAL/target/release/bench"
RUN_ID="recovery-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
COUNT="${COUNT:-1000000}"
[[ -x "$BENCH" ]] || { echo "build release first" >&2; exit 2; }
mkdir -p "$OUT/data"

COMMON=(--size-mode mix --duplicate-per-mille 20 --completion-mode balanced
  --reclaim --max-storage-mb 8192 --max-identities 3000000 --max-outstanding-targets 4096
  --disk-reserve-mb 640 --completion-reserve-mb 128 --overshoot-mb 64 --storage-check-interval 256
  --backlog-interval-ms 100 --idle-interval-ms 500
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50)

"$BENCH" "${COMMON[@]}" --dir "$OUT/data/journal.db" --preload "$COUNT" \
  | tee "$OUT/preload.json"
"$BENCH" "${COMMON[@]}" --dir "$OUT/data/journal.db" --recover-only \
  | tee "$OUT/recover.json"
sha256sum "$OUT/preload.json" "$OUT/recover.json"
echo "recovery artifacts: $OUT"
