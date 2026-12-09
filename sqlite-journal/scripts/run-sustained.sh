#!/usr/bin/env bash
# Sustained acceptance cell: 1000 offered/s, approved warmup (30 s floor), 1800 s measured.
# Refuses to run unless a frozen/approved preregistration matches the current
# source manifest, configuration bundle and bench binary.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
PREREG="${1:-}"
[[ -n "$PREREG" ]] || { echo "usage: $0 <approved-prereg.json>" >&2; exit 2; }
[[ -f "$PREREG" ]] || { echo "missing prereg: $PREREG" >&2; exit 2; }
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }
grep -q '"approved": true' "$PREREG" || { echo "prereg not approved" >&2; exit 2; }
grep -q '"status": "approved"' "$PREREG" || { echo "prereg status is not approved" >&2; exit 2; }
grep -q '"engineering_approved": true' "$PREREG" || { echo "lead engineering approval is not recorded" >&2; exit 2; }

# This wrapper accepts only preregs produced after the configuration-schema
# change. Older preregs lack the required schema/digest binding and must be
# re-frozen; there is no silent fallback for that binding.
PREREG_TIMING="$(python3 - "$PREREG" <<'PY'
import json, sys
try:
    doc = json.load(open(sys.argv[1], encoding="utf-8"))
    required = (
        "approved",
        "status",
        "engineering_approved",
        "rate",
        "duration_s",
        "warmup_s",
        "configuration_bundle_sha256",
        "configuration_bundle_schema",
        "bench_binary_sha256",
        "source_manifest_sha256",
    )
    if [key for key in required if key not in doc]:
        raise SystemExit(2)
    print(int(doc["warmup_s"]), int(doc["duration_s"]))
except Exception:
    raise SystemExit(2)
PY
)" || { echo "prereg lacks a required schema/timing key" >&2; exit 2; }
read -r WARMUP_S DURATION_S <<< "$PREREG_TIMING"
[[ "$WARMUP_S" -ge 30 ]] || { echo "prereg warmup_s is below the approved 30 s floor" >&2; exit 2; }
[[ "$DURATION_S" -ge 1800 ]] || { echo "prereg duration_s is below the approved 1800 s floor" >&2; exit 2; }

CAMPAIGN_ID="${CAMPAIGN_ID:-ACC-2026-12-08-001}"
COMMON=(--campaign-id "$CAMPAIGN_ID"
  --rate 1000 --warmup "$WARMUP_S" --duration "$DURATION_S" --producers 8
  --queue-capacity 1024 --sample-queue-capacity 65536
  --size-mode mix --duplicate-per-mille 20 --duplicate-lag 1
  --completion-mode balanced --completion-batch 64 --completion-delay-ms 0
  --completion-max-batches 1 --reclaim --reclaim-batch 256
  --backlog-interval-ms 100 --idle-interval-ms 500
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50
  --storage-check-interval 256 --completion-reserve-mb 128 --overshoot-mb 64
  --disk-reserve-mb 640 --max-storage-mb 8192 --max-identities 3000000
  --max-outstanding-targets 4096 --readers 0 --reader-hold-ms 0 \
  --resource-interval-ms 1000 --resource-detail-every 5)

BENCH_SHA="$(sha256sum "$BIN" | awk '{print $1}')"
grep -q "\"bench_binary_sha256\": \"$BENCH_SHA\"" "$PREREG" || { echo "bench binary does not match frozen prereg" >&2; exit 2; }
PROVENANCE_BEFORE="$("$BIN" --print-provenance "${COMMON[@]}")"
SOURCE_SHA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"source_manifest_sha256":"\([^"]*\)".*/\1/p')"
CONFIG_SHA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"configuration_bundle_sha256":"\([^"]*\)".*/\1/p')"
CONFIG_SCHEMA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"configuration_bundle_schema":"\([^"]*\)".*/\1/p')"
[[ -n "$SOURCE_SHA_BEFORE" && -n "$CONFIG_SHA_BEFORE" && -n "$CONFIG_SCHEMA_BEFORE" ]] \
  || { echo "provenance lacks source/config/schema binding" >&2; exit 2; }
grep -q "\"source_manifest_sha256\": \"$SOURCE_SHA_BEFORE\"" "$PREREG" || { echo "source manifest does not match frozen prereg" >&2; exit 2; }
grep -q "\"configuration_bundle_sha256\": \"$CONFIG_SHA_BEFORE\"" "$PREREG" || { echo "configuration bundle does not match frozen prereg" >&2; exit 2; }
grep -q "\"configuration_bundle_schema\": \"$CONFIG_SCHEMA_BEFORE\"" "$PREREG" || { echo "configuration schema does not match frozen prereg" >&2; exit 2; }

RUN_ID="accept-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
set +e
"$BIN" "${COMMON[@]}" --acceptance --prereg "$PREREG" --out-dir "$OUT"
RC=$?
set -e
echo "acceptance artifacts: $OUT (bench exit $RC; 2 = incomplete measurement, not a pass)"

SOURCE_SHA_AFTER="$(printf '%s' "$("$BIN" --print-provenance "${COMMON[@]}")" | sed -n 's/.*"source_manifest_sha256":"\([^"]*\)".*/\1/p')"
BENCH_SHA_AFTER="$(sha256sum "$BIN" | awk '{print $1}')"
if [[ "$SOURCE_SHA_AFTER" != "$SOURCE_SHA_BEFORE" || "$BENCH_SHA_AFTER" != "$BENCH_SHA" ]]; then
  echo "INVALID: source or bench binary changed during the run" >&2
  exit 1
fi
exit "$RC"
