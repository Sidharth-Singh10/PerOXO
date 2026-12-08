# WAL reset validation — failed status, no acceptance claim

**Status:** **FAIL** for this bounded validation. Exploratory, non-acceptance run. No acceptance,
performance, capacity, or production-readiness claim is made. No 1800 s measurement and no crash
campaign were run. Per the bounded milestone rules the run was **not** tuned or repeated after the
failure.

## Provenance

| Item | Value |
|---|---|
| Branch | `feat/sqlite-journal` |
| Core fix | `6e1c91d` — logical-byte WAL reset |
| Harness metrics | `dfa881b` — reset/pressure counters |
| Docs | `6b20e32` — rev 7 defect, rev 8 semantics |
| Source tree | `f542e921072497a02c4ee5eb7e613707f8e2e68d` |
| Source manifest (working tree) | `a9cf1230df6d8b87818961b54878d68bac9a548f5c8088f1ccef45308d3a0748` |
| Configuration bundle | `45f695fe1836a4bb43d3bfc5ecaa666a6d548ed88a7bb9bb767e88d55e18b196` |
| `bench` SHA-256 | `bd0840cf70652cba3ec20723dc77e9a364b82d2f21f62f996aa959fc23f63d6a` |
| `crash_oracle` SHA-256 | `2c560347cb5748d69cfe13187eae9fb76eac3d4cb0be4ef291f0202bc660d3c1` |
| Runtime | SQLite 3.54.1 (`3054001`), bundled; source id `2026-10-16 14:45:20 555e07ef33f69a0957d24d8e555b702464a131d6f1607f4c3c1e4551e8e6ca76` |
| Rust | `rustc 1.98.1` / `cargo 1.98.1`, release `--locked` |

Source and tracked files were unchanged during the run: the pre and post binary hashes are
identical, the pre and post source manifests are identical, and the worktree was clean before and
after. Only ignored `harness-data/` artifacts were written.

## Configuration (identical to the aborted baseline)

1000 offered/s, 30 s warmup, 120 s requested measurement, 8 producers, queue 1024, mix payloads,
20‰ duplicates, balanced completion batches of 64, reclaim 256. Policy: logical backlog 8/64/32 MiB,
logical WAL soft/hard 64/256 MiB, `journal_size_limit` 64 MiB, completion reserve 128 MiB, disk
reserve 640 MiB, overshoot 64 MiB, storage cap 8192 MiB, 3M identities, 4096 outstanding targets,
storage check every 256 admissions, checkpoint busy timeout 100 ms. Run in exploratory mode against
the existing approved baseline preregistration
(`prereg/baseline-acc-20261208T134429Z.json`, SHA-256
`0aad92958297fa10ff0928e0acad646140f65c0acb436c9cf3a0cc3f46c5357a`); no preregistration was
fabricated and no M-16 proof is claimed.

## Evidence

- Run artifacts: `sqlite-journal/harness-data/validation-walreset2-20261208T145024Z/`
- Evidence: `sqlite-journal/harness-data/evidence-validation-walreset2-20261208T145024Z/`
  (pre/post binary hashes, provenance, environment, log, exit code, artifact hashes)
- `summary.json` SHA-256 `133201057b2afb0e4139fc1206cae569916814c7d28aab2e4895a1e33fce831a`
- `manifest.json` SHA-256 `497d00a19f78ddd09edd744e6b0fc41eb658ef1a108b567c22b994cbce0d4a74`
- `checkpoint-events.csv` SHA-256 `7317f9627e9eb9f90c7045b1f59fa42dc6ce26f5a7e61c648774266253fd6277`
- Bench exit code 1; wall 14:50:47–14:51:57 UTC, elapsed 69.8 s.

## Results

| Metric | Observed | Bound / target |
|---|---|---|
| Physical WAL peak (`stat`) | 185,103,392 B (176.5 MiB) | ≤ 276,824,064 B (256 MiB + 8 MiB) — pass |
| Checkpoint-observed WAL peak | 196,997,832 B (187.9 MiB) | ≤ 276,824,064 B — pass |
| Logical WAL peak | 184,025,088 B (44,928 frames) | ≤ 276,824,064 B — pass |
| Total peak (DB+WAL+SHM) | 218,235,936 B (208.1 MiB) | reported |
| `reset_attempts` / `reset_ok` / `reset_busy` | 44 / **23** / 21 | `reset_ok > 0` — pass |
| Reset count vs `ceil(frames·page/64 MiB)+2` | 23 ≤ 30 (reported frame counter) | bounded, not thousands — pass |
| `truncate_attempts` / `ok` / `busy` | 0 / 0 / 0 | no load TRUNCATE |
| Physical pressure passes | 0 | 0 |
| Physical soft / hard alarms | 100 / 0 | hard must stay 0 |
| Rejections: storage cap / WAL pressure | 0 / 0 | 0 in a healthy run |
| Rejections: backlog pressure / busy | 554 / 5 | backlog burst in warmup seconds 27–28 |
| Measurement windows | 13 of 120 | exactly 120 — **fail** |
| Accepted p50 / p95 / p99 / max | 14.881 s / 25.992 s / 26.955 s / 27.787 s | 0.5/1/2 ms — severe fail |
| Throughput cohort / wall | 98.78/s / 98.78/s | 1000/s offered — fail |
| Checkpoint pass p50 / p95 / p99 / max | 120.5 ms / 839.2 ms / 1.363 s / 1.367 s | reported |
| Completion persisted / published | 40,591 / 41,176 | reported |
| Completion errors / pending at close | 4 / 127 | zero — **fail** |
| Late drain | 0.0 s | ≤ 5 s |

## Why this is a failure

1. **The measurement is incomplete.** Only 13 of 120 one-second windows are present (107 missing).
   The benchmark aborted with `completion phase 3 failed for 4 targets: Busy`, leaving 127
   completion targets pending and 4 error records. Accepted-but-unsettled work therefore exists at
   close, so the bounded-WAL criterion "no accepted work loss" is not met.
2. **Accepted latency is severe.** p50 14.9 s against a 0.5 ms budget. Even where the WAL bound
   passed, this is blocking for any sustained milestone or acceptance claim.
3. **Throughput collapsed.** Offered load held near 1000/s for the first ~41 s of wall time, then
   the producer queue saturated: the measured cohort delivered 98.8 accepted/s. 554 admissions were
   rejected for backlog pressure during warmup seconds 27–28.

The bounded-WAL mechanics themselves behaved as intended while the process was running: the file
and logical WAL stayed below 256 MiB + 8 MiB, 23 controlled RESTARTs succeeded, there were no
TRUNCATEs, no hard physical alarms, no `WalPressure` rejects, and no storage-cap rejects. The
failure is in completion/settlement and measurement validity, not in the WAL size bound.

## Confounder

The host was not quiet during the run. An Android emulator (`qemu-system-x86_64`, about 9.6 cores)
plus a Gradle daemon and a concurrent Tauri/Android Rust build were active; load average was about
23 on 16 cores. This is recorded as a confounder, not as a pass: the run is invalid as milestone
evidence either way, and it was not repeated.

## Remaining blockers

- R1/R2 — reserve and completion cost model; M-16 proof still absent.
- R3 — identity/index growth at 1M+ identities.
- R4 — reset semantics: WAL bound verified only in a failed, exploratory run; no clean sustained
  evidence yet.
- Completion reliability under checkpoint reset contention (`Busy` during phase-3 publish) and the
  backlog-pressure burst at first WAL growth.
- Accepted-latency budgets and throughput at 1000/s remain unmet by orders of magnitude.
- A quiet-host 1800 s measurement and the crash campaign remain unrun.

This document records a failed bounded validation only. It is **not** acceptance evidence and does
not authorize integration or a performance claim.
