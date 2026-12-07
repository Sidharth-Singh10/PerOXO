#!/usr/bin/env bash
# Stage 0.5 benchmark matrix. Run from wal-experiments/.
#
#   ./scripts/run_matrix.sh [OUT_DIR]
#
# Captures provenance, freezes the decision rule and the fixture digest before
# the measurement run, then runs interleaved A/B cells. The script never
# changes a threshold after a result is seen.
set -euo pipefail

OUT="${1:-results/stage-0.5-$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$OUT" bench-data
BENCH=./target/release/bench
CRASH=./target/release/crash_oracle

if [[ ! -x "$BENCH" ]]; then
  echo "build first: cargo build --release" >&2
  exit 1
fi

# --- Provenance -------------------------------------------------------------
{
  echo "run_started_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "commit=$(git -C .. rev-parse HEAD 2>/dev/null || echo unknown)"
  echo "tree=$(git -C .. rev-parse HEAD^{tree} 2>/dev/null || echo unknown)"
  echo "dirty=$(git -C .. status --porcelain | wc -l)"
  echo "rustc=$(rustc --version)"
  echo "cargo=$(cargo --version)"
  echo "kernel=$(uname -srmo)"
  echo "cpu=$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs)"
  echo "cores=$(nproc)"
  echo "mem_total_kb=$(awk '/MemTotal/ {print $2}' /proc/meminfo)"
  echo "filesystem_home=$(df -T /home | tail -1 | awk '{print $2}')"
  echo "mount_home=$(findmnt -no TARGET,SOURCE,FSTYPE /home 2>/dev/null || echo unknown)"
  echo "load_before=$(cat /proc/loadavg)"
  echo "bench_sha256=$(sha256sum "$BENCH" | cut -d' ' -f1)"
  echo "crash_sha256=$(sha256sum "$CRASH" | cut -d' ' -f1)"
  echo "cargo_lock_sha256=$(sha256sum Cargo.lock 2>/dev/null | cut -d' ' -f1)"
} > "$OUT/env.txt"

"$BENCH" --dump-fixture 100000 --seed 42 > "$OUT/workload.json"
cp "$OUT/workload.json" "$OUT/workload-frozen.json"

cat > "$OUT/decision-rule.json" <<'JSON'
{
  "pre_registered_from": "docs/wal/BENCHMARK_AND_FAULT_TEST_PLAN.md §3.7",
  "required_rate_msg_per_s": 1000,
  "saturation_rate_msg_per_s": 20000,
  "latency_targets": {
    "live_p50_ms": 1.0,
    "live_p95_ms": 2.0,
    "live_p99_ms": 5.0,
    "accepted_p50_ms": 1.0
  },
  "sqlite_must_miss_by_factor": 1.5,
  "throughput_ratio_min": 1.30,
  "rss_ratio_max": 1.25,
  "recovery_ratio_max": 1.00,
  "oracle_violations_allowed": 0,
  "note": "Rates, thresholds and the saturation step are fixed before the matrix run. Post-run revision invalidates the run."
}
JSON
sha256sum "$OUT/decision-rule.json" > "$OUT/decision-rule.sha256"

RATES=(64 100 1000 10000 20000)
REPS=${REPS:-3}
DURATION=${DURATION:-10}
WARMUP=${WARMUP:-2}

# --- Timed cells (interleaved A/B) -----------------------------------------
for rep in $(seq 1 "$REPS"); do
  for rate in "${RATES[@]}"; do
    cell="rep${rep}-rate${rate}"
    if (( rep % 2 == 1 )); then
      order=(custom sqlite)
    else
      order=(sqlite custom)
    fi
    for engine in "${order[@]}"; do
      if [[ "$engine" == "custom" ]]; then
        dir="bench-data/$cell-a"
        rm -rf "$dir"
      else
        dir="bench-data/$cell-b.db"
        rm -f "$dir" "$dir-wal" "$dir-shm"
      fi
      echo "== $cell $engine =="
      "$BENCH" --engine "$engine" --dir "$dir" --rate "$rate" \
        --warmup "$WARMUP" --duration "$DURATION" --seed 42 \
        --out-dir "$OUT/$cell" | tee "$OUT/$cell-$engine.json"
    done
  done
done

# --- Completion-heavy cell: batch size 1 (flush each completion) ------------
for rep in 1 2; do
  cell="completion-heavy-rep${rep}-rate1000"
  for engine in custom sqlite; do
    if [[ "$engine" == "custom" ]]; then
      dir="bench-data/$cell-a"; rm -rf "$dir"
    else
      dir="bench-data/$cell-b.db"; rm -f "$dir" "$dir-wal" "$dir-shm"
    fi
    "$BENCH" --engine "$engine" --dir "$dir" --rate 1000 \
      --warmup 2 --duration 10 --seed 42 --completion-batch 1 \
      --out-dir "$OUT/$cell" | tee "$OUT/$cell-$engine.json"
  done
done

# --- Recovery scaling -------------------------------------------------------
for count in 10000 100000 250000; do
  for engine in custom sqlite; do
    if [[ "$engine" == "custom" ]]; then
      dir="bench-data/recovery-$count-a"; rm -rf "$dir"
    else
      dir="bench-data/recovery-$count-b.db"; rm -f "$dir" "$dir-wal" "$dir-shm"
    fi
    echo "== preload $count $engine =="
    "$BENCH" --engine "$engine" --dir "$dir" --preload "$count" --seed 42 \
      > "$OUT/recovery-$count-$engine-preload.json"
    "$BENCH" --engine "$engine" --dir "$dir" --recover-only --seed 42 \
      > "$OUT/recovery-$count-$engine.json"
    cat "$OUT/recovery-$count-$engine.json"
  done
done

# --- Crash campaigns (external oracle, SIGKILL) -----------------------------
"$CRASH" --engine custom --runs "${CRASH_RUNS:-200}" --seed 99 \
  --out-dir "$OUT/crash" | tee "$OUT/crash-custom.json"
"$CRASH" --engine sqlite --runs "${CRASH_RUNS:-200}" --seed 99 \
  --out-dir "$OUT/crash" | tee "$OUT/crash-sqlite.json"

{
  echo "run_finished_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "load_after=$(cat /proc/loadavg)"
} >> "$OUT/env.txt"

echo "results in $OUT"
