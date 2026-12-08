#!/usr/bin/env bash
# SEPARATE WAL-reset stress cell. Unconditional TRUNCATE hammer + reserve-0 is
# not production policy evidence and is never acceptance evidence.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/crash_oracle"
RUN_ID="crash-stress-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }

"$BIN" --runs 3 --restarts 2 --seed 11 --kill-after-acks 32 --min-acks 8 \
  --max-admits 200000 --max-storage-mb 8192 --max-identities 3000000 --completion published --reclaim simulator \
  --checkpoint-hammer --stress-reserve0 --boundary random \
  --out-dir "$OUT"
echo "stress artifacts (NOT policy evidence): $OUT"
