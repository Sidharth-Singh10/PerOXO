#!/usr/bin/env bash
# Sustained cell runner.
#
# Acceptance (unchanged interface):
#   run-sustained.sh <approved-prereg.json>
#
# Explicit short exploratory diagnostic (no --acceptance / --prereg):
#   WARMUP_S=15 DURATION_S=60 CAMPAIGN_ID=EXP-... \
#     PIN_CPUS=0-11 run-sustained.sh --exploratory
#
# Exploratory mode keeps the same balanced workload but defaults to 15 s warmup
# + 60 s measured. It cannot exceed 300 s wall including the fixed stop grace:
# the external GNU timeout is <=290 s and gets a 10 s SIGKILL fallback. Requested
# windows that cannot fit are refused before the bench starts. The timeout wraps
# the whole bench process: startup, measurement, drain and summary.
# The historical acceptance entry point remains available and is not shortened.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
MODE="acceptance"
PREREG=""

if [[ "${1:-}" == "--exploratory" ]]; then
  MODE="exploratory"
  shift
  [[ "$#" -eq 0 ]] || { echo "usage: $0 --exploratory (with WARMUP_S/DURATION_S env)" >&2; exit 2; }
else
  PREREG="${1:-}"
  [[ -n "$PREREG" ]] || { echo "usage: $0 <approved-prereg.json> | --exploratory" >&2; exit 2; }
fi

[[ -x "$BIN" ]] || { echo "build release first: $BIN" >&2; exit 2; }
command -v timeout >/dev/null 2>&1 || { echo "GNU timeout is required" >&2; exit 2; }

if [[ "$MODE" == "acceptance" ]]; then
  [[ -f "$PREREG" ]] || { echo "missing prereg: $PREREG" >&2; exit 2; }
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
  STARTUP_GRACE_S=120
  POST_WINDOW_GRACE_S=120
  KILL_AFTER_S=30
else
  WARMUP_S="${WARMUP_S:-15}"
  DURATION_S="${DURATION_S:-60}"
  case "$WARMUP_S" in
    ''|*[!0-9]*) echo "WARMUP_S must be an integer" >&2; exit 2 ;;
  esac
  case "$DURATION_S" in
    ''|*[!0-9]*) echo "DURATION_S must be an integer" >&2; exit 2 ;;
  esac
  [[ "$WARMUP_S" -ge 1 ]] || { echo "WARMUP_S must be at least 1 s" >&2; exit 2; }
  [[ "$DURATION_S" -ge 1 ]] || { echo "DURATION_S must be at least 1 s" >&2; exit 2; }
  STARTUP_GRACE_S=20
  POST_WINDOW_GRACE_S=30
  KILL_AFTER_S=10
fi

if [[ "$MODE" == "acceptance" ]]; then
  CAMPAIGN_ID="${CAMPAIGN_ID:-ACC-2026-12-08-001}"
else
  CAMPAIGN_ID="${CAMPAIGN_ID:-EXP-$(date -u +%Y%m%dT%H%M%SZ)}"
fi
PIN_CPUS="${PIN_CPUS:-}"
DEADLINE_S=$((STARTUP_GRACE_S + WARMUP_S + DURATION_S + POST_WINDOW_GRACE_S))
if [[ "$MODE" == "exploratory" && "$DEADLINE_S" -gt 290 ]]; then
  echo "refusing exploratory cell: ${WARMUP_S}s warmup + ${DURATION_S}s measured + fixed grace = ${DEADLINE_S}s timeout; maximum is 290s (300s wall with 10s kill fallback)" >&2
  exit 2
fi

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
if [[ "$MODE" == "acceptance" ]]; then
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
else
  PROVENANCE_BEFORE="$("$BIN" --print-provenance "${COMMON[@]}")"
  SOURCE_SHA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"source_manifest_sha256":"\([^"]*\)".*/\1/p')"
  CONFIG_SHA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"configuration_bundle_sha256":"\([^"]*\)".*/\1/p')"
  CONFIG_SCHEMA_BEFORE="$(printf '%s' "$PROVENANCE_BEFORE" | sed -n 's/.*"configuration_bundle_schema":"\([^"]*\)".*/\1/p')"
  [[ -n "$SOURCE_SHA_BEFORE" && -n "$CONFIG_SHA_BEFORE" && -n "$CONFIG_SCHEMA_BEFORE" ]] \
    || { echo "provenance lacks source/config/schema binding" >&2; exit 2; }
fi

RUN_ID="${MODE}-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
EVID="$JOURNAL/harness-data/evidence-$RUN_ID"
[[ ! -e "$OUT" ]] || { echo "run directory already exists: $OUT" >&2; exit 2; }
[[ ! -e "$EVID" ]] || { echo "evidence directory already exists: $EVID" >&2; exit 2; }
mkdir -p "$EVID"

BENCH_MODE=()
if [[ "$MODE" == "acceptance" ]]; then
  BENCH_MODE=(--acceptance --prereg "$PREREG")
fi

RUN_CMD=(timeout --foreground --signal=TERM --kill-after="${KILL_AFTER_S}s" "${DEADLINE_S}s" "$BIN" "${COMMON[@]}")
RUN_CMD+=("${BENCH_MODE[@]}")
RUN_CMD+=(--out-dir "$OUT")
if [[ -n "$PIN_CPUS" ]]; then
  command -v taskset >/dev/null 2>&1 || { echo "PIN_CPUS set but taskset is missing" >&2; exit 2; }
  RUN_CMD=(taskset -c "$PIN_CPUS" "${RUN_CMD[@]}")
fi

printf '%s\n' "mode=$MODE" "campaign_id=$CAMPAIGN_ID" "warmup_s=$WARMUP_S" "duration_s=$DURATION_S" \
  "startup_grace_s=$STARTUP_GRACE_S" "post_window_grace_s=$POST_WINDOW_GRACE_S" \
  "timeout_deadline_s=$DEADLINE_S" "kill_after_s=$KILL_AFTER_S" \
  "pin_cpus=${PIN_CPUS:-none}" > "$EVID/wrapper-config.txt"
printf '%s' "$PROVENANCE_BEFORE" > "$EVID/provenance.pre.json"
printf '%s\n' "$SOURCE_SHA_BEFORE" > "$EVID/source-manifest.pre.txt"
printf '%s\n' "$CONFIG_SHA_BEFORE" > "$EVID/config-bundle.pre.txt"
printf '%s\n' "$CONFIG_SCHEMA_BEFORE" > "$EVID/config-schema.pre.txt"
sha256sum "$BIN" > "$EVID/binary-sha256.pre.txt"
{
  printf 'command:'
  printf ' %q' "${RUN_CMD[@]}"
  printf '\n'
} > "$EVID/command.txt"

set +e
"${RUN_CMD[@]}"
RC=$?
set -e

TIMEOUT_STATE="completed"
if [[ "$RC" -eq 124 || "$RC" -eq 137 ]]; then
  TIMEOUT_STATE="timeout_or_killed"
fi
{
  echo "mode=$MODE"
  echo "campaign_id=$CAMPAIGN_ID"
  echo "warmup_s=$WARMUP_S"
  echo "duration_s=$DURATION_S"
  echo "startup_grace_s=$STARTUP_GRACE_S"
  echo "post_window_grace_s=$POST_WINDOW_GRACE_S"
  echo "timeout_deadline_s=$DEADLINE_S"
  echo "kill_after_s=$KILL_AFTER_S"
  echo "timeout_state=$TIMEOUT_STATE"
  echo "exit_code=$RC"
  echo "run_dir=$OUT"
  echo "note=timeout or incomplete status is not a pass; raw partial artifacts are preserved"
} > "$EVID/wrapper-status.txt"

PROVENANCE_AFTER="$("$BIN" --print-provenance "${COMMON[@]}")"
SOURCE_SHA_AFTER="$(printf '%s' "$PROVENANCE_AFTER" | sed -n 's/.*"source_manifest_sha256":"\([^"]*\)".*/\1/p')"
CONFIG_SHA_AFTER="$(printf '%s' "$PROVENANCE_AFTER" | sed -n 's/.*"configuration_bundle_sha256":"\([^"]*\)".*/\1/p')"
CONFIG_SCHEMA_AFTER="$(printf '%s' "$PROVENANCE_AFTER" | sed -n 's/.*"configuration_bundle_schema":"\([^"]*\)".*/\1/p')"
BENCH_SHA_AFTER="$(sha256sum "$BIN" | awk '{print $1}')"
sha256sum "$BIN" > "$EVID/binary-sha256.post.txt"
printf '%s' "$PROVENANCE_AFTER" > "$EVID/provenance.post.json"
printf '%s\n' "$SOURCE_SHA_AFTER" > "$EVID/source-manifest.post.txt"
printf '%s\n' "$CONFIG_SHA_AFTER" > "$EVID/config-bundle.post.txt"
printf '%s\n' "$CONFIG_SCHEMA_AFTER" > "$EVID/config-schema.post.txt"
if [[ "$SOURCE_SHA_AFTER" != "$SOURCE_SHA_BEFORE" || "$CONFIG_SHA_AFTER" != "$CONFIG_SHA_BEFORE" \
  || "$CONFIG_SCHEMA_AFTER" != "$CONFIG_SCHEMA_BEFORE" || "$BENCH_SHA_AFTER" != "$BENCH_SHA" ]]; then
  echo "INVALID: source, configuration or bench binary changed during the run" >&2
  exit 1
fi

if [[ "$TIMEOUT_STATE" == "timeout_or_killed" ]]; then
  echo "$MODE run TIMEOUT/KILLED after ${DEADLINE_S}s (exit $RC): incomplete; partial artifacts preserved; NOT a pass"
  echo "artifacts: $OUT (evidence: $EVID)"
  exit "$RC"
fi

if [[ "$MODE" == "acceptance" ]]; then
  echo "acceptance artifacts: $OUT (bench exit $RC; 2 = incomplete measurement, not a pass)"
else
  echo "exploratory artifacts: $OUT (bench exit $RC; not acceptance)"
fi
echo "evidence: $EVID"
exit "$RC"
