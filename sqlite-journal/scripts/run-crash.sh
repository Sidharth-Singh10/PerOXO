#!/usr/bin/env bash
# Repeated SIGKILL oracle on the SAME journal across restarts. Normal policy
# only: no checkpoint hammer, no reserve-0. Random kill times are labelled
# boundary-random; exact boundary coverage stays incomplete until the core
# exposes deterministic hooks.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/crash_oracle"
RUN_ID="crash-$(date -u +%Y%m%dT%H%M%SZ)-$$"
OUT="$JOURNAL/harness-data/$RUN_ID"
[[ -x "$BIN" ]] || { echo "build release first" >&2; exit 2; }

ARGS=(--runs 5 --restarts 3 --seed 3 --kill-after-acks 32 --min-acks 8
  --max-admits 200000 --max-storage-mb 8192 --max-identities 3000000 --completion published --reclaim none
  --boundary random --kill-delay-min-ms 1 --kill-delay-max-ms 80
  --ready-timeout-s 15 --ack-timeout-s 20 --kill-timeout-s 10
  --out-dir "$OUT")

if [[ "${1:-}" == "--acceptance" ]]; then
  PREREG="${2:-}"
  [[ -f "$PREREG" ]] || { echo "usage: $0 --acceptance <approved-prereg.json>" >&2; exit 2; }
  grep -q '"crash_approved": true' "$PREREG" || { echo "crash oracle not approved in prereg" >&2; exit 2; }
  grep -q '"engineering_approved": true' "$PREREG" || { echo "lead engineering approval missing" >&2; exit 2; }
  ARGS+=(--acceptance --prereg "$PREREG")
fi

BEFORE="$("$BIN" --print-provenance)"
set +e
"$BIN" "${ARGS[@]}"
RC=$?
set -e
AFTER="$("$BIN" --print-provenance)"
if [[ "$BEFORE" != "$AFTER" ]]; then
  echo "INVALID: crash oracle binary/source changed during the run" >&2
  exit 1
fi
echo "crash artifacts: $OUT (exit $RC; 2 = incomplete coverage, not a pass)"
exit "$RC"
