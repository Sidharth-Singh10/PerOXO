# Milestone 1 status — baseline aborted, no acceptance claim

**Status:** **incomplete measurement; aborted by lead decision.** This is **not** a pass and **not**
a fail. No acceptance, performance, capacity, or production-readiness claim is made. The 1800 s
balanced measurement was intentionally stopped at about 21 minutes and will not be rerun in this
milestone. The crash campaign was not started.

## Source and prerequisites

| Item | Value |
|---|---|
| Branch | `feat/sqlite-journal` |
| Docs commit | `2d27ac7` — checkpoint policy and evaluation gates |
| Core commit | `9ee4f19` — isolated admission journal core |
| Harness commit | `85477a7` — benchmark and crash harness (baseline source commit) |
| Security source | `eb7c5f7` — reviewed source, unchanged |
| Source tree | `9a9c3ca6c7c210e8ceb370e284263025b07bb5cf` |
| Source manifest | `3b717c4c48f73898a1088b003bfc1c5165ad0ad70a44abf21a80a22d5974a8ae` |
| Configuration bundle | `2d70afa45efb594d7a635def95f5c97263e5246610a18174505534052baab3e2` |
| `bench` SHA-256 | `b204b38e70abd63bbd9703065922a4f172683cd3c3e42d69c75b9924d9b1c1cb` |
| `crash_oracle` SHA-256 | `76bed4cb52607b663aaf5beab9ed9410cd4e305323df3ebd8109789cd051d086` |
| Runtime SQLite | 3.54.1 (`3054001`), bundled; source id `2026-10-16 14:45:20 555e07ef33f69a0957d24d8e555b702464a131d6f1607f4c3c1e4551e8e6ca76` |

The frozen prerequisite is `sqlite-journal/prereg/baseline-acc-20261208T134429Z.json`
(SHA-256 `0aad92958297fa10ff0928e0acad646140f65c0acb436c9cf3a0cc3f46c5357a`). It records
engineering baseline **execution** approval only: `engineering_approved=true`,
`status=approved`, `type=baseline_pending_post_milestone_review`,
`product_sla_approval=false`, `performance_targets_approved=false`, `m16_reserve_cost_proof=false`.

The `run-sustained.sh` acceptance wrapper refused before any measurement because the binary
requires `REQUIRED_WARMUP_S=60` while the frozen policy and preregistration specify the mandated
30 s warmup. No source, threshold, or preregistration value was changed. The same frozen
configuration was then run with the same bench binary in explicit **non-acceptance** mode
(`status=exploratory`).

## Aborted run

- Command: frozen 1000/s balanced configuration, 8 producers, seed `42`, mix payloads with 20‰
  duplicates, 30 s warmup, 1800 s requested measurement, reclaim enabled, PASSIVE checkpoint
  policy, no readers. Exact command line is preserved in the run `manifest.json`.
- Started `2026-12-08T19:16:44+05:30`; last sample write `2026-12-08T19:37:08+05:30`
  (about 20 min 24 s wall; offered schedule reached 1224.183 s, so about 1194 s of measurement
  after warmup, far below the required 1800 s).
- Termination: external SIGTERM to the wrapper/bench (shell exit 143); the bench did not finish,
  flush, or emit `summary.json` / `gate-report.json`. There is no clean shutdown result.
- Artifacts (preserved untouched, ignored by Git):
  - `sqlite-journal/harness-data/baseline-measured-baseline-acc-20261208T134429Z/`
  - `sqlite-journal/harness-data/evidence-baseline-acc-20261208T134429Z/`
  - `sqlite-journal/harness-data/accept-20261208T134549Z-171042/` (refused wrapper attempt)
  - `sqlite-journal/prereg/baseline-acc-20261208T134429Z.json`

## Completion-file observation

`completion-samples.csv` is 41,942,337 B (mtime 19:24:52) while `samples.csv` reached
169,868,441 B (mtime 19:37:08). `completion-samples.csv` contains 251,960 data rows across phases
2 and 3, ending at `admission_seq=125200` (`eligible_offset_ns=487856727902`). `samples.csv`
contains about 1,224,183 rows: 128,000 accepted, 2,617 duplicates, and 1,093,567 rejected, of which
1,092,039 were rejected for `STORAGE_CAP` (reason 4). Journal files stop at 19:25:05 with
`journal.db` 153,108,480 B and `journal.db-wal` 8,235,974,792 B (1,999,023 frames).

Cause: completion recording did not independently fail early. Admissions stopped making journal
writes at the storage cap; the remaining 1.09 M samples are rejection records, so no further
completion events existed. The completion writer uses a 1 MiB `BufWriter` flushed when full and at
end of run. At about 166.5 B per completion row, the difference between 128,000 accepted and the
last flushed completion sequence (about 2,800 completions × 2 phases ≈ 0.93 MiB) fits inside that
unflushed buffer; the SIGTERM prevented the final flush. The exact tail count cannot be certified
from the CSV. The WAL high-water and storage-cap stall are an observed incomplete-run condition,
not a gate result.

## Usable and invalid partial data

Usable only as diagnostic evidence: immutable provenance and environment capture, fixture digest,
binary/source hashes, SQLite runtime, the first ~128,000 admissions and ~125,200 completions, and
the observed storage-cap rejection transition.

Invalid for milestone conclusions: percentiles, throughput, queue/schedule, checkpoint cohorts,
WAL/CPU/RSS summaries, completion/recovery counts, shutdown, M-12/M-14/M-15 measurement gates, and
any capacity or storage certification. There is no 1800 s window and no final summary.

## Remaining gaps

- M-14 maintenance-interference and M-15 shutdown measurement are not established (the run never
  completed or shut down cleanly).
- M-16 reserve cost proof remains unverified and explicitly false; the 128 MiB completion / 640 MiB
  total reserve is plausible but not proven, and the known fixed-charge undercount remains open.
- M-06 capacity pressure is not certified; no forced-reader, disk, or capacity stress was run.
- Exact crash-boundary hooks are absent; the strong external oracle was not run (no 200-kill
  campaign in this milestone).
- No acceptance measurement, crash result, or production-readiness claim exists.
