#!/usr/bin/env bash
# Deterministic external STAGE fences for the Phase 1 process-crash contract.
#
# The child emits a STAGE record, flushes it, and parks. The parent only sends
# SIGKILL after the record is durable in the fsync'd oracle log. A run passes
# only if the parent proves SIGKILL, the STAGE record is present, and the
# recovered row satisfies the stage's exact state check.
#
# These are after-return fences, not terminations inside SQLite COMMIT, WAL
# writes, checkpoints, or disk-reserve checks. Those in-core windows remain
# explicitly unhit in crash-summary.json.
#
# Linux cleanup note: the child sets PR_SET_PDEATHSIG=SIGKILL, so it dies when
# the oracle parent dies. The runner also traps EXIT/INT/TERM and kills the
# timeout/oracle process. This is best-effort process cleanup, not a cgroup or
# session guarantee.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/crash_oracle"
RUN_ID="crash-stage-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
DEADLINE_S="${CRASH_ORACLE_DEADLINE_S:-300}"

ALL_STAGES="ready,post-admit,post-ack,post-persist,post-publish,post-reclaim,post-recovery"
STAGES="${1:-$ALL_STAGES}"
SEED="${2:-17}"
if [[ "$STAGES" == "--all" ]]; then
  STAGES="$ALL_STAGES"
fi

IFS=',' read -r -a STAGE_ARR <<< "$STAGES"
if [[ "${#STAGE_ARR[@]}" -eq 0 ]]; then
  echo "usage: CRASH_ORACLE_DEADLINE_S=300 $0 [stage[,stage...]] [seed]" >&2
  exit 2
fi
RESTARTS="${#STAGE_ARR[@]}"

if ! [[ "$DEADLINE_S" =~ ^[0-9]+$ ]] || [[ "$DEADLINE_S" -le 0 ]]; then
  echo "CRASH_ORACLE_DEADLINE_S must be a positive integer" >&2
  exit 2
fi
command -v timeout >/dev/null 2>&1 || {
  echo "GNU timeout is required for bounded crash-oracle cleanup" >&2
  exit 2
}

[[ -x "$BIN" ]] || { echo "build release first: cargo build --release --bin crash_oracle" >&2; exit 2; }

cd "$ROOT"

ORACLE_ARGS=(
  --runs 1
  --restarts "$RESTARTS"
  --seed "$SEED"
  --kill-after-acks 0
  --min-acks 0
  --completion published
  --reclaim simulator
  --completion-batch 4
  --max-admits 200000
  --max-storage-mb 8192
  --max-identities 3000000
  --boundary stage
  --crash-stage "$STAGES"
  --stage-hold-ms 5000
  --kill-delay-min-ms 0
  --kill-delay-max-ms 0
  --ready-timeout-s 15
  --ack-timeout-s 20
  --kill-timeout-s 10
  --out-dir "$OUT"
)

BEFORE="$("$BIN" --print-provenance)"
BIN_SHA_BEFORE="$(sha256sum "$BIN" | cut -d' ' -f1)"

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
  printf 'cwd=%q\n' "$ROOT"
  printf 'deadline_s=%q\n' "$DEADLINE_S"
  printf 'runner=%q' "$0"
  printf ' %q' "$@"
  printf '\nbin=%q' "$BIN"
  printf ' %q' "${ORACLE_ARGS[@]}"
  printf '\n'
} > "$OUT/provenance/runner-command.txt"

if [[ "$BEFORE" != "$AFTER" ]] || [[ "$BIN_SHA_BEFORE" != "$BIN_SHA_AFTER" ]]; then
  echo "INVALID: crash oracle binary/source changed during the run" >&2
  exit 1
fi
echo "stage artifacts: $OUT (exit $RC; 2 = incomplete stage coverage, not a pass)"
echo "cumulative ACK/DONE expectations: $OUT/chain-*/chain-oracle.json"
echo "scope: external after-return fences only; in-SQLite commit/WAL windows are not covered"
echo "cleanup: Linux PR_SET_PDEATHSIG plus runner timeout/trap; best-effort, not a cgroup"
exit "$RC"
