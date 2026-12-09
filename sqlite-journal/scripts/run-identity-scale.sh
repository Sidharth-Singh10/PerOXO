#!/usr/bin/env bash
# Identity-scale Phase 1 launcher.
#
# Identity-specific only. It does not touch the shared benchmark or crash
# harness. It requires an explicit disposable base, refuses accidental
# 100k+ runs, and never grants "external data" permission automatically.
set -euo pipefail

if [[ "${ALLOW_IDENTITY_SCALE:-0}" != "1" ]]; then
  echo "run-identity-scale: refusing to run; set ALLOW_IDENTITY_SCALE=1" >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="${IDENTITY_BIN:-$JOURNAL/target/release/identity_scale}"
DISPOSABLE_BASE="${DISPOSABLE_BASE:-}"
COUNT="${COUNT:-2000}"
IDENTITY_CAP="${IDENTITY_CAP:-3000000}"
MIN_FREE_GB="${MIN_FREE_GB:-8}"
ALLOW_TMPFS="${ALLOW_TMPFS:-0}"
ALLOW_UNKNOWN_FILESYSTEM="${ALLOW_UNKNOWN_FILESYSTEM:-0}"
SEED="${SEED:-42}"
SIZE_MODE="${SIZE_MODE:-mix}"
OLD="${OLD:-32}"
RECENT="${RECENT:-32}"
RANDOM_PROBES="${RANDOM_PROBES:-256}"
CONFLICTS="${CONFLICTS:-64}"
MISSES="${MISSES:-16}"
OPEN_REPEATS="${OPEN_REPEATS:-1}"
CAP_CHECK="${CAP_CHECK:-1}"
DIAGNOSTIC="${DIAGNOSTIC:-1}"
DBSTAT="${DBSTAT:-1}"
RUN_ID="${RUN_ID:-identity-$(date -u +%Y%m%dT%H%M%SZ)-$$}"

if [[ -z "$DISPOSABLE_BASE" ]]; then
  echo "run-identity-scale: DISPOSABLE_BASE is required (explicit disposable directory)" >&2
  exit 2
fi
if [[ "$DISPOSABLE_BASE" != /* ]]; then
  echo "run-identity-scale: DISPOSABLE_BASE must be an absolute path" >&2
  exit 2
fi
RUN_DIR="$DISPOSABLE_BASE/$RUN_ID"

if [[ ! -x "$BIN" ]]; then
  echo "run-identity-scale: build the release binary first: $BIN" >&2
  exit 2
fi

if (( COUNT < 1 || COUNT > 10000000 )); then
  echo "run-identity-scale: COUNT must be in 1..10000000" >&2
  exit 2
fi
if (( IDENTITY_CAP < COUNT || IDENTITY_CAP > 10000000 )); then
  echo "run-identity-scale: IDENTITY_CAP must be >= COUNT and <= 10000000" >&2
  exit 2
fi
if (( COUNT > 100000 )) && [[ "${ALLOW_LARGE_IDENTITY_SCALE:-0}" != "1" ]]; then
  echo "run-identity-scale: COUNT > 100000 requires ALLOW_LARGE_IDENTITY_SCALE=1 and a lead-scheduled slot" >&2
  exit 2
fi

if [[ -e "$RUN_DIR" ]]; then
  echo "run-identity-scale: refusing existing run directory: $RUN_DIR" >&2
  exit 2
fi

COMMON_ARGS=(
  --disposable-base "$DISPOSABLE_BASE"
  --min-free-gb "$MIN_FREE_GB"
)
if [[ "$ALLOW_TMPFS" == "1" ]]; then
  COMMON_ARGS+=(--allow-tmpfs)
fi
if [[ "$ALLOW_UNKNOWN_FILESYSTEM" == "1" ]]; then
  COMMON_ARGS+=(--allow-unknown-filesystem)
fi

PREPARE_ARGS=(
  --db "$RUN_DIR/journal.db"
  --count "$COUNT"
  --identity-cap "$IDENTITY_CAP"
  --seed "$SEED"
  --size-mode "$SIZE_MODE"
  --out "$RUN_DIR/prepare.json"
)
MEASURE_ARGS=(
  --db "$RUN_DIR/journal.db"
  --old "$OLD"
  --recent "$RECENT"
  --random "$RANDOM_PROBES"
  --conflicts "$CONFLICTS"
  --misses "$MISSES"
  --open-repeats "$OPEN_REPEATS"
  --out "$RUN_DIR/measure.json"
)
if [[ "$CAP_CHECK" == "1" ]]; then
  MEASURE_ARGS+=(--cap-check)
fi
if [[ "$DIAGNOSTIC" != "1" ]]; then
  MEASURE_ARGS+=(--no-diagnostic)
fi
if [[ "$DBSTAT" != "1" ]]; then
  MEASURE_ARGS+=(--no-dbstat)
fi

echo "identity-scale base=$DISPOSABLE_BASE count=$COUNT identity_cap=$IDENTITY_CAP min_free_gb=$MIN_FREE_GB"
echo "identity-scale prepare: count=$COUNT seed=$SEED size_mode=$SIZE_MODE"
"$BIN" prepare "${COMMON_ARGS[@]}" "${PREPARE_ARGS[@]}"

echo "identity-scale measure (separate process): $RUN_DIR"
"$BIN" measure "${COMMON_ARGS[@]}" "${MEASURE_ARGS[@]}"

echo "identity-scale artifacts: $RUN_DIR"
