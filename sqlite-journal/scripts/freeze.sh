#!/usr/bin/env bash
# Freeze provenance and emit a DRAFT preregistration. It does not run any
# benchmark and does not accept a run. The lead must review the draft, change
# "approved": true / "status": "approved" (and performance_targets_approved
# only after owner approval), then record its SHA-256 before acceptance.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
JOURNAL="$ROOT/sqlite-journal"
BIN="$JOURNAL/target/release/bench"
PREREG_DIR="$JOURNAL/prereg"
mkdir -p "$PREREG_DIR"

if [[ ! -x "$BIN" ]]; then
  echo "freeze: build first: cargo build --release --bin bench" >&2
  exit 2
fi

RUN_ID="${1:-frozen-$(date -u +%Y%m%dT%H%M%SZ)}"
CAMPAIGN_ID="${CAMPAIGN_ID:-ACC-2026-12-08-001}"
TARGET="$PREREG_DIR/$RUN_ID.json"
if [[ -e "$TARGET" ]]; then
  echo "freeze: refusing to overwrite $TARGET" >&2
  exit 2
fi

PROVENANCE="$("$BIN" \
  --print-provenance --campaign-id "$CAMPAIGN_ID" \
  --rate 1000 --warmup 30 --duration 1800 \
  --producers 8 --queue-capacity 1024 --sample-queue-capacity 65536 \
  --size-mode mix --duplicate-per-mille 20 --duplicate-lag 1 \
  --completion-mode balanced --completion-batch 64 --completion-delay-ms 0 \
  --completion-max-batches 1 --reclaim --reclaim-batch 256 \
  --backlog-interval-ms 100 --idle-interval-ms 500 \
  --soft-backlog-mb 8 --hard-backlog-mb 64 --resume-backlog-mb 32 \
  --physical-soft-mb 64 --physical-hard-mb 256 --journal-size-limit-mb 64 \
  --checkpoint-busy-timeout-ms 100 --writer-busy-timeout-ms 50 \
  --storage-check-interval 256 --completion-reserve-mb 128 --overshoot-mb 64 \
  --disk-reserve-mb 640 --max-storage-mb 8192 --max-identities 3000000 --max-outstanding-targets 4096 \
  --readers 0 --reader-hold-ms 0)"

SOURCE_TREE="$(printf '%s' "$PROVENANCE" | sed -n 's/.*"source_tree":"\([^"]*\)".*/\1/p')"
SOURCE_SHA="$(printf '%s' "$PROVENANCE" | sed -n 's/.*"source_manifest_sha256":"\([^"]*\)".*/\1/p')"
CONFIG_SHA="$(printf '%s' "$PROVENANCE" | sed -n 's/.*"configuration_bundle_sha256":"\([^"]*\)".*/\1/p')"
BINARY_SHA="$(printf '%s' "$PROVENANCE" | sed -n 's/.*"binary_sha256":"\([^"]*\)".*/\1/p')"
CRASH_SHA="$(printf '%s' "$PROVENANCE" | sed -n 's/.*"crash_oracle_binary_sha256":"\([^"]*\)".*/\1/p')"

python3 - "$TARGET" "$SOURCE_SHA" "$CONFIG_SHA" "$BINARY_SHA" "$CRASH_SHA" "$CAMPAIGN_ID" "$SOURCE_TREE" <<'PY'
import json, sys
target, source, config, binary, crash, campaign, tree = sys.argv[1:]
doc = {
  "campaign_id": campaign,
  "policy_revision": 6,
  "status": "draft",
  "approved": False,
  "engineering_approved": False,
  "performance_targets_approved": False,
  "owner_approval": "pending",
  "rate": 1000,
  "warmup_s": 30,
  "duration_s": 1800,
  "completion_reserve_bytes": 134217728,
  "total_reserve_bytes": 671088640,
  "overshoot_bytes": 67108864,
  "m16_reserve_cost_proof": False,
  "accepted_p50_ns_max": 500000,
  "accepted_p95_ns_max": 1000000,
  "accepted_p99_ns_max": 2000000,
  "zero_violations": True,
  "source_manifest_sha256": source,
  "source_tree": tree,
  "configuration_bundle_sha256": config,
  "bench_binary_sha256": binary,
  "crash_oracle_binary_sha256": crash,
  "crash_approved": False,
  "crash_min_restarts": 3,
  "crash_min_acks": 8,
  "notes": "Draft only. Lead must review engineering approval and freeze SHA-256 before any acceptance run. Do not edit after observing numbers."
}
with open(target, "w") as f:
    json.dump(doc, f, indent=2, sort_keys=True)
    f.write("\n")
PY

sha256sum "$TARGET"
echo "freeze: wrote draft $TARGET (not approved, not a run)"
