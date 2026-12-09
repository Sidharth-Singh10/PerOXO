# Engineering program ledger — SQLite admission journal

**Snapshot:** `2026-12-09` at MVP anchor `4416666`; unrelated worktree changes are not assessed.
Prior ledger commit `c76b4f9`.
**Program state:** **Phase 1 is active and its gate is OPEN**; Phases 2–7 are planned and gated. The
lead has narrowed current work to an **implementation-first local MVP**. **MVP is not complete and no
production gate has passed.** No acceptance result exists; the exploratory diagnostic
`EXP-2026-12-09-001` terminated incomplete/fail. **No Phase 1 pass exists.**
**Current scope (lead-narrowed):** implementation-first local MVP; tests/refinement and production
acceptance later; **no test or benchmark over 5 minutes; no TDD; no deployment**.
**Authority:** the `lead` coordinates. Owner product approval is absent; production integration is
`blocked`; live rollout is **not authorized**.
**Scope of this file:** ledger and references only. It changes no code, schema, configuration,
harness, artifact, deployment, or other document. No experiment was run to produce it.

## Reading rules

- Status vocabulary: `COMPLETE`, `ACTIVE`, `PLANNED`, `GATED`, `DEFERRED`, `BLOCKED`,
  `NOT AUTHORIZED`, and `FAIL` (a recorded failed validation, not a program verdict).
- “Modified files” means files changed by the task’s recorded commits. `none uncommitted` means no
  uncommitted file is attributed to that task in this ledger. A path listed for a planned task is a
  reserved scope, not an edit that happened.
- Commit hashes are the task’s latest recorded commit. `none` means no implementation commit exists.
- Evidence is a path or a verification command. No result is inferred from a plan, a smoke run, or a
  document that says “pending”.

## 1. Verified repository state

All refs below were read from the live repository, not from prose. The SQLite line is built on the
preserved custom-WAL line, which is built on the preserved reliability line, which is built on the
original `main` line.

| Line | Ref | Commit | Worktree | Verified state |
| --- | --- | --- | --- | --- |
| Original | `main` | `18c4127` | `/home/levi/per_oxo` | Preserved. Local `main`; `origin/main` is still `36f84a0`. |
| Reliability | `fix/reliability-foundations` | `4646ed2` | `/home/levi/per_oxo-reliability` | Preserved; local and `origin` both `4646ed2`. |
| Custom engine | `feat/custom-wal` | `a257156` | `/home/levi/per_oxo-wal` | Preserved and frozen historical input. |
| Active SQLite | `feat/sqlite-journal` | `4416666` | `/home/levi/per_oxo-sqlite` | Snapshot anchor; contains the security cherry-pick series ending `eb7c5f7`; MVP commits through `3ddf10e`…`4416666`. Worktree changes not assessed. |
| Security source | `fix/conversation-isolation` | `a563bae` | `/home/levi/per_oxo-security` | Preserved as a separate branch/worktree. |
| Security integration | `feat/sqlite-journal` | `eb7c5f7` | `/home/levi/per_oxo-sqlite` | Nine-commit cherry-pick series; ancestor of `762a0f9` and `4416666`. |

Ancestry and identity checks:

```text
git merge-base --is-ancestor 4646ed2 a257156   -> true
git merge-base --is-ancestor a257156 eb7c5f7   -> true
git merge-base --is-ancestor eb7c5f7 762a0f9   -> true
git merge-base --is-ancestor a563bae eb7c5f7   -> false (separate source branch)
git show eb7c5f7 | git patch-id --stable       -> eb4554e55b3aee7c14f5b4982c037b496980b7a3
git show a563bae | git patch-id --stable       -> eb4554e55b3aee7c14f5b4982c037b496980b7a3
```

The equal patch-id confirms the integration endpoint `eb7c5f7` is the same change as the security
source endpoint `a563bae`, despite different commit and tree hashes. The security branch was not
merged wholesale; only its series was cherry-picked onto the custom-WAL line.

Other preserved, unrelated refs: `feature/message-editing` @ `36f84a0` and `docs/rabbit-cleanup` @
`18c4127`. They are not part of this program’s acceptance line and are not touched here.

## 2. Program phases

These are the assignment phases **1–7**, used exactly. Repository subphase labels (`A–C`, `D`) and
`G-*` gate labels are cross-references only; they do not renumber the assignment phases.

| Phase | Scope | Owning role | State | Gate |
| --- | --- | --- | --- | --- |
| **1** | **Implementation-first local MVP:** compile and wire local journal paths; bounded checks only (≤5 minutes). R1–R4, cost model, benchmark, crash campaign, scale and acceptance are deferred to later refinement | `lead` coordinates; `core-storage`, `benchmark-qualification`, `crash-tooling`, `identity-tooling`, `capacity-audit` | **ACTIVE — MVP focus** | **P1-GATE / G-STORAGE: OPEN — not passed; acceptance deferred.** |
| **2** | Integration, authority and ACK: complete import, orphan bindings, authority fence and cutover, bounded writer/actor and acknowledgement path; **pending Phase 1** | `authority`, `actor` | **PLANNED — gated on Phase 1** | G-AUTHORITY, G-ACTOR. |
| **3** | Sync: production cursor/publication and the UUID late-arrival mechanism | `sync` | **PLANNED — gated on Phase 2** | G-SYNC. |
| **4** | Migration: schema/data/cutover migration plan and execution | `migration` | **PLANNED — gated on Phase 3** | Migration acceptance. |
| **5** | End-to-end validation across authority, ACK, sync and migration | `lead` with integration owners | **PLANNED — gated on Phase 4** | End-to-end acceptance. |
| **6** | Deployment readiness: staging, runbooks, rollback and operational checks. **Live rollout is separate and unauthorized.** | `lead` with `operations` | **PLANNED — gated on Phase 5** | Deployment-readiness sign-off. |
| **7** | Final review: independent evidence reconciliation and program sign-off | `lead` with independent reviewers | **PLANNED — gated on Phase 6** | Final review. |

Cross-reference map: `G-STORAGE` belongs to Phase 1; `G-AUTHORITY` and `G-ACTOR` belong to Phase 2;
`G-SYNC` belongs to Phase 3. `G-SECURITY` (full-system) is cross-referenced to the Phase 7 final
review; the reviewed-scope PASS in `SECURITY_RESIDUALS.md` does not satisfy it. The repository’s
Phase A–C / Phase D labels are sub-labels of Phase 1 evidence, not assignment phases.

## 3. Phase 1 gate — explicitly OPEN

> **P1-GATE (G-STORAGE evidence): OPEN.** It is not passed, not waived, and not closed. No acceptance
> run exists. The gate is open for Phase 1 work and closed to acceptance, capacity, durability, or
> production-readiness claims.

| Field | Value |
| --- | --- |
| Gate | P1-GATE, mapping to **G-STORAGE** in `ARCHITECTURE.md` and `EVALUATION_GATES.json`. |
| State | **OPEN.** Current work is the implementation-first local MVP; benchmark, scale, refinement and acceptance are deferred. |
| Why open | The 1800 s sustained trial was aborted with an observed storage failure; the bounded WAL validation failed; the exploratory diagnostic `EXP-2026-12-09-001` terminated incomplete/fail after SIGTERM; R1–R4 and the cost model remain open. No acceptance run exists. See §5. |
| Recent evidence | Post-`685433a`: policy revisions 10/11 (`3be5ef2`, `58ee9a5`) with unchanged gate numbers; core shutdown/worker-health reporting (`b969932`); compile-only MVP commits through `e9cc6fd`. The diagnostic is terminated incomplete/fail; sampled WAL ~98.5 MB and publication ~1.14 s are not scaled or acceptance results. See §5.1–§5.2. |
| Entry criteria | **Deferred for acceptance.** Under the narrowed scope, implementation and bounded checks only; no test/benchmark over 5 minutes, no TDD, no deployment. No frozen or acceptance benchmark is authorized. |
| Exit criteria | **Existing acceptance criteria remain future gates, not active work:** R1–R4 closed and cost model accepted; 1800 one-second windows at the required offered load; all 18 mandatory metrics pass; zero oracle/completion/reclaim violations; zero missing windows; harness RSS ≤ 256 MiB; material P-01/P-02 latency failure resolved (report-only is not a waiver); final sustained and crash campaign; identity evidence at 100k/1M/5M/10M; runtime evidence; backup/restore; bounded WAL/reserve/capacity. |
| Authority | `lead` for sequencing; `owner` for product targets and production approval. No deployment is authorized; no acceptance benchmark is authorized. |
| Prohibited | Relaxing a threshold, retry-until-clean, treating exploratory output as acceptance, tests/benchmarks over 5 minutes, TDD, deployment, integrating the crate into production, or reviving the custom engine as a fallback. |

## 4. Phase 1 task ledger

The benchmark, crash, scale and capacity workstreams below are **deferred** under the narrowed
implementation-first scope. Their historical status and evidence are preserved; they are not current
MVP work. Current implementation progress is recorded in §5.2.

### P1-00 — Coordination, freeze, authorization, and gate decision

| Field | Value |
| --- | --- |
| Status | **ACTIVE — MVP coordination**; benchmark/acceptance work deferred; no deployment. |
| Owning role | `lead`. |
| Dependencies | MVP implementation sequence (§5.2); deferred workstreams P1-01–P1-06. |
| Modified files | Ledger-only scope: `docs/sqlite/ENGINEERING_LEDGER.md`. No other file is owned here. |
| Commit hash | none for coordination; this ledger update is pending lead review. |
| Evidence | `docs/sqlite/MILESTONE_1_STATUS.md`; `docs/sqlite/WAL_RESET_VALIDATION.md`; `EVALUATION_GATES.json`; `EXP-2026-12-09-001` terminated incomplete/fail. |
| Risks | Scope is implementation-first; tests/refinement and production acceptance are later. Any resumed benchmark must stay within the lead’s limits. |
| Blockers | Lead review of the narrowed scope and this pending ledger update; owner product approval absent. |
| Next action | Review the compile-only MVP sequence (§5.2); do not commit or run tests/benchmarks until the lead decides. |

### P1-01 — Benchmark qualification

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — exploratory diagnostic terminated incomplete/fail; no further benchmark under current scope. |
| Owning role | `benchmark-qualification`. |
| Dependencies | Deferred; acceptance work is later refinement. |
| Modified files | `sqlite-journal/src/bin/bench.rs`; `sqlite-journal/scripts/run-sustained.sh`; `sqlite-journal/scripts/freeze.sh`; `sqlite-journal/scripts/preflight.sh`; failure records `docs/sqlite/MILESTONE_1_STATUS.md` and `docs/sqlite/WAL_RESET_VALIDATION.md`. |
| Commit hash | `9856062466207737d22732fc5460eb606200d003`; earlier bench records `0731f27`, `dfa881b`, `640358f`, `202e9ba`. |
| Evidence | Baseline failures F-01/F-02; bench follow-up commit `9856062…`. **Diagnostic:** `EXP-2026-12-09-001` on a detached immutable snapshot of `9856062…`, configured for 30 s warmup + 1800 s at 1000/s, no prereg. It terminated by SIGTERM, exit 143, after about 93 minutes; about 607k of 1.83M offered items processed; sampled WAL about 98.5 MB and publication about 1.14 s; artifacts preserved at `sqlite-journal/harness-data/sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001` and `sqlite-journal/harness-data/evidence-sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001`. Report is **incomplete/fail**; no scaled or acceptance result is inferred. |
| Risks | The diagnostic was terminated before completion; sampled values are not stable scaled results. Prior latency/completion failures remain historical, not fixed by the MVP. |
| Blockers | No acceptance run; diagnostic incomplete/fail; tests/refinement and production acceptance deferred; no frozen artifact. |
| Next action | Preserve the artifacts and record the incomplete/fail disposition. Do not rerun or reopen the benchmark plan under the current scope; acceptance is later. |

### P1-02 — Crash tooling and campaign

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — oracle tooling exists; campaign not run; crash work is later refinement. |
| Owning role | `crash-tooling`. |
| Dependencies | Deferred; any future campaign needs the later acceptance scope. |
| Modified files | `sqlite-journal/src/bin/crash_oracle.rs`; `sqlite-journal/scripts/run-crash.sh`; `sqlite-journal/scripts/run-crash-stress.sh`; `run-crash-stage.sh`; `run-crash-wal-seam.sh`; local WAL fixture. |
| Commit hash | `85477a7` (benchmark/crash harness); `ea19741` (cumulative local crash oracle; compile-only, not tested or review-approved). |
| Evidence | `harness-data/crash-ready/crash-summary.json`: `status=exploratory`, 1 run, 2 restarts, `boundary_label=boundary-random`, `exact_boundary_coverage=false`, `hammer=false`, zero violations. This is a smoke run, not the campaign. **Post-`685433a`:** `harness-data/crash-stage-20261209T064836Z-58831/crash-summary.json` (seed 19) records seven external after-return stage fences, 13 ACKs and 0 violations on a dirty source (`status=exploratory_stage_fences`, `boundary_scope=external_after_return_fence_only`). A separate stage-miss run failed with 4 violations and is not success evidence. The cumulative oracle is implemented but not tested and not review-approved; cumulative ACK proof is in flight. No internal exact-boundary claim is made. |
| Risks | Random kills cannot claim exact boundary coverage; `checkpoint_hammer` is required by the gate but absent from the smoke; the oracle has not had a fresh independent runtime certification; the cumulative oracle is untested and not review-approved; no power-loss claim is possible. |
| Blockers | Exact deterministic hooks are absent in the core; `crash_approved` is `false` in the frozen prereg; no fresh independent review; cumulative ACK proof is not established; G-STORAGE is open; **no crash campaign is authorized**. |
| Next action | Remain deferred. Preserve smoke/stage evidence; do not run a campaign under the current scope. Cumulative oracle remains untested and not review-approved. |

### P1-03 — Identity levels and query-plan certification (100k/1M/5M/10M)

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — compile-only identity tooling exists; scale certification is later refinement. |
| Owning role | `identity-tooling`. |
| Dependencies | Deferred; R1/R2/R3 and scale work are later. |
| Modified files | `sqlite-journal/src/journal.rs` (`maintain`, `query_plans`, `EXPLAIN QUERY PLAN`); `sqlite-journal/src/bin/bench.rs` (`--probe`, identity counters); `sqlite-journal/src/workload.rs`; `sqlite-journal/tests/journal.rs`. No uncommitted edits at snapshot. |
| Commit hash | `9ee4f19` (core query plans and identity contract); `85477a7` (identity probe); `b82903c` (bounded identity lookup tooling, compile-only). |
| Evidence | `docs/sqlite/CHECKPOINT_POLICY.md` §R1/R2/R3 and M-09/M-17; `EVALUATION_GATES.json`: `maintain` O(N) scan at 1M observed 700 ms and reclaim at 1M observed 68 ms (descriptive baselines, not pass thresholds). **Identity levels:** 100k for the initial probe; 1M for the M-09/M-17 certification point; 5M and 10M for projection/headroom checks. No level has been run in this snapshot, and 5M/10M are projections until measured. **None of these levels claims M-16.** M-16 is the outstanding-work cost bound and remains unproven pending P1-05. **Post-`685433a`:** a 1k warm-reopen smoke (`/tmp/opencode/identity-slot-20261209T065353Z-66604/measure.json`, temporary; 2 opens, `pass=true`, source `3be5ef2` dirty) completed in review/uncommitted. It is a 1k smoke only: no 100k/1M/5M/10M scale claim and no M-gate pass. |
| Risks | M-17 structural query-plan validation has not been recorded; R1 could make recovery/maintenance scale with identity count; 5M/10M headroom is unmeasured; R3’s 128 MiB completion reserve is not proven; identity retention is indefinite by design and ends in typed rejection, not eviction. |
| Blockers | No scale run; R1/R2/R3 and cost model deferred; **no identity benchmark is authorized**. |
| Next action | Remain deferred. Preserve the 1k smoke as 1k-only evidence; no 100k/1M/5M/10M claim under the current scope. |

### P1-04 — Capacity audit

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — diagnostic reserve cell exists; capacity/refinement is later. |
| Owning role | `capacity-audit`. |
| Dependencies | Deferred; R3/cost model later. |
| Modified files | `sqlite-journal/scripts/run-capacity.sh`; `sqlite-journal/src/bin/bench.rs` (capacity path and typed rejections). No uncommitted edits at snapshot. |
| Commit hash | `85477a7` (capacity harness); `dfa881b` (pressure metrics); `0e9404e` (bounded reserve cell, compile-only). |
| Evidence | `harness-data/capacity-smoke2/gate-report.json`: `status=exploratory`, storage-cap path exercised pass, but `zero_oracle_and_protocol_violations` actual 1 (fail), schedule-slip p99 `2.056567 ms` against `1 ms`, writer cost `4875 µs` against `300 µs`. The run is diagnostic and does not establish M-06 or M-16. **Post-`685433a`:** a bounded 16 MiB reserve cell at `/tmp/opencode/reserve-evidence-20261209T065527Z/` (temporary; source `3be5ef2` dirty, in review/uncommitted) reports `test result: ok. 5 passed; 0 failed`; an external `DiskFull` window safely recovered (`committed=2`, `failure=DiskFull`, `recovered=2`). It does not close M-16 or authorize a capacity run. |
| Risks | The finite-cap path can pass while the broader capacity projection, reserve, and outstanding-work charge remain unproven; the observed oracle/protocol violation must be understood before any acceptance use; host load can distort results. |
| Blockers | R3 cost model deferred; M-16 unproven; no capacity benchmark authorized. |
| Next action | Remain deferred. Preserve the 5/5 reserve cell and DiskFull recovery as bounded diagnostic evidence; no capacity/M-16 claim. |

### P1-05 — Core residual closure: R1–R4 and outstanding-work cost model

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — R1–R4/cost model belong to later refinement. |
| Owning role | `core-storage`. |
| Dependencies | Deferred; later refinement scope. |
| Modified files | none yet (reserved: `sqlite-journal/src/journal.rs`, `sqlite-journal/src/checkpoint.rs`, `sqlite-journal/tests/journal.rs`). |
| Commit hash | none. |
| Evidence | `EVALUATION_GATES.json` machine revision 11 (`3be5ef2`, `58ee9a5`; numeric gates unchanged): R1 maintain O(N) at 1M, R2 reclaim at 1M, R3 reserve/outstanding-work cost, R4 reset semantics; `must_fix_before_acceptance` includes C11; M-16 remains explicitly false. `b969932` adds final checkpoint/worker-health reporting and focused tests: 5 new checkpoint unit tests plus the retained reset-suppression test (6 checkpoint-focused) and 2 M15 integration tests. SQLite busy-wait is explicitly unmeasured (`None`), and drain plus the 500 ms shutdown-wait evidence remain unresolved. |
| Risks | R1/R2 could require index or query-plan changes; R3’s 128 MiB reserve is unproven; R4 post-patch validation is focused only; any numeric threshold change needs an explicit lead request. |
| Blockers | No structural query-plan validation; no bounded outstanding-work cost model; no M-16 proof; lead has not scoped code changes. |
| Next action | Remain deferred. Do not reopen the benchmark plan or change thresholds under the current scope. |

### P1-06 — Final Phase 1 sustained and crash campaign

| Field | Value |
| --- | --- |
| Status | **DEFERRED** — final campaign belongs to later production acceptance. |
| Owning role | `benchmark-qualification` + `crash-tooling`, authorized by `lead`. |
| Dependencies | Deferred; later acceptance scope and freeze. |
| Modified files | none; no final-campaign output. |
| Commit hash | none. |
| Evidence | `EVALUATION_GATES.json` future acceptance criteria; `EXP-2026-12-09-001` is incomplete/fail and does not satisfy them. |
| Risks | Existing acceptance criteria remain unfulfilled; the incomplete diagnostic cannot substitute. |
| Blockers | Acceptance deferred; R1–R4/cost model open; no freeze; no authorization. |
| Next action | Remain deferred. Do not run the final campaign under the current implementation-first scope. |

## 5. Earlier failure and limitation evidence

These records are inputs to the active tasks, not current task results. None is a pass.

| ID | Date | Record and commit | Observed facts | Standing |
| --- | --- | --- | --- | --- |
| F-01 | 2026-12-08 | `docs/sqlite/MILESTONE_1_STATUS.md` @ `202e9ba` | Baseline stopped after about 20 min 24 s of a requested 1800 s; no `summary.json`/`gate-report.json`; WAL reached `8,235,974,792 B` (1,999,023 frames); 1,092,039 `STORAGE_CAP` rejects; artifacts remain under `harness-data/`. | **Incomplete trial with an observed storage failure. No acceptance verdict.** The storage path failed under the trial: the 8 GiB cap was reached, the WAL grew to about 8.2 GB, and 1.09 M admissions were rejected for storage capacity. This is **not** a neutral or inconclusive storage result, and the incomplete trial cannot be used as a gate result. M-12/M-14/M-15/M-16 remain unestablished. |
| F-02 | 2026-12-08 | `docs/sqlite/WAL_RESET_VALIDATION.md` @ `640358f` | 13 of 120 measurement windows; accepted p50 `14.881 s`; throughput `98.78/s`; 4 completion `Busy` errors and 127 pending at close; WAL bound itself passed (23 successful RESTARTs, no TRUNCATE/WalPressure/storage-cap rejects); host was heavily loaded. | **FAIL for that bounded validation; exploratory, non-acceptance.** Confounded by host load; not repeated. |
| F-03 | 2026-12-08 to 2026-12-09 | `CHECKPOINT_POLICY.md` rev 7/8/9 @ `6b20e32`, `9697480`, `762a0f9` | Rev 7 file-size trigger caused 2,673 RESTARTs in 120 s, 60 s p50, 514 s drain. Rev 8 corrected the trigger; rev 9 added bounded writer/restart handoff. Focused regression: 6.9–7.3 MB WAL peak, 137/137 resets, zero starved attempts. | **Defect corrected in policy/code; focused regression only, not acceptance.** No sustained run and no crash campaign. `frames_appended` is observational, not M-18 certification. |
| F-04 | 2026-12-08 | `harness-data/capacity-smoke2/gate-report.json` @ `85477a7` | Exploratory capacity smoke; storage-cap path exercised; 1 oracle/protocol violation; schedule-slip and writer-cost provisional misses. | **Exploratory diagnostic; no capacity certification.** Must not be cited as M-06/M-16 evidence. |
| F-05 | 2026-12-08 | `docs/sqlite/SECURITY_RESIDUALS.md` @ `c7747ba` for `eb7c5f7`/`a563bae` | Reviewed-scope security recheck PASS; 10 of 49 ignored tests were independently rerun; ten nonblocking residuals and three deployment preconditions recorded. | **Exact-scope PASS only; not a full-system security approval.** No production sign-off. |

Consequences for the active tasks:

- A failed or aborted run may be used to diagnose mechanics, never to satisfy a gate.
- An aborted trial with an observed storage failure is not a neutral result, even when it is
  incomplete as a measurement.
- Fixes after F-02 (`0731f27`, `9697480`, `762a0f9`) are committed, but no post-fix sustained or crash
  result exists. Their current behaviour is **unknown**, not “fixed and passing”.
- The Phase 1 gate stays open until the §3 exit criteria are met on a frozen artifact.

## 5.1 Milestones since `685433a`

These are verified commits, tests, or exploratory cells. None is a gate pass or a Phase 1 pass. The
exploratory diagnostic is terminated incomplete/fail. Temporary `/tmp/opencode` evidence is not
repo-owned and may be removed; repository artifacts remain under
`sqlite-journal/harness-data/`.

| ID | Milestone | Source | Evidence | Status and limits |
| --- | --- | --- | --- | --- |
| H-01 | Policy reconciliation and evidence clarification | `3be5ef2`, `58ee9a5` | `docs/sqlite/CHECKPOINT_POLICY.md`; `docs/sqlite/EVALUATION_GATES.json` machine revisions 10→11 | Numeric gates and approved thresholds unchanged (`numeric_changes: []`); `gates_passed: []`, `freeze_authorized: false`, `campaign_approved: false`. Pre-run consistency only. |
| H-02 | Core shutdown / worker-health reporting | `b969932` | `src/checkpoint.rs`, `src/journal.rs`, `tests/journal.rs` | Adds 5 new checkpoint unit tests plus the retained reset-suppression test (6 checkpoint-focused) and 2 M15 integration tests. SQLite busy-wait is reported as `None` (unmeasured); drain and the 500 ms shutdown-wait evidence remain unresolved. |
| H-03 | Pre-MVP bounded 16 MiB reserve smoke | temp evidence from source `3be5ef2`; tooling later in `0e9404e` | `/tmp/opencode/reserve-evidence-20261209T065527Z/` (temporary) | 5/5 cell tests passed; external `DiskFull` safely recovered (`committed=2`, `failure=DiskFull`, `recovered=2`). Pre-MVP smoke; does not close M-16 or authorize a capacity run. |
| H-04 | Pre-MVP 1k warm-reopen identity smoke | temp evidence from source `3be5ef2`; tooling later in `b82903c` | `/tmp/opencode/identity-slot-20261209T065353Z-66604/measure.json` (temporary) | 1,000 identities, 2 warm opens, `pass=true`. Pre-MVP smoke only: no 100k/1M/5M/10M scale claim and no M-gate pass. |
| H-05 | Pre-MVP seven external after-return crash stage fences | dirty source; harness `sqlite-journal-crash-oracle/4`; seed 19 | `sqlite-journal/harness-data/crash-stage-20261209T064836Z-58831/crash-summary.json` | `status=exploratory_stage_fences`, 7/7 external stages, 13 ACKs, 0 violations; `exact_boundary_coverage=false`. The cumulative oracle is implemented but not tested and not review-approved; cumulative ACK proof is in flight. No internal SQLite-commit/WAL/checkpoint claim. A separate stage-miss run failed with 4 violations; the older seed-17 raw artifact is separate. |
| H-06 | Bench follow-up and fixes | `9856062466207737d22732fc5460eb606200d003`; `58ee9a5` policy | `/tmp/opencode/bench-test5.log` (temporary); committed `bench.rs`/scripts | Committed after independent follow-up and fixes; 19/19 bench unit tests. The expected/no-typed-rejection tiny cell exits 1, and frozen M18 still needs an actual acceptance run. Not a review-approved or acceptance result. |
| H-07 | Exploratory sustained diagnostic | `EXP-2026-12-09-001` on a detached immutable snapshot of `9856062…` | `sqlite-journal/harness-data/sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001`; `sqlite-journal/harness-data/evidence-sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001` | **TERMINATED — incomplete/fail.** Configured 30 s warmup + 1800 s at 1000/s; SIGTERM, exit 143, after about 93 minutes; about 607k of 1.83M offered items processed; sampled WAL about 98.5 MB and publication about 1.14 s. Artifacts preserved; no prereg and no acceptance. Do not infer fixed scaled results. Historical: predates the narrowed ≤5-minute scope. |
| H-08 | Phase 1 disposition | MVP anchor `4416666` | §3 gate | No sustained run completed; no Phase 1 pass. MVP is not complete; production gate not passed. Current work is implementation-first MVP; benchmark/acceptance deferred. No deployment. |

## 5.2 Implementation-first local MVP — compile-only commits

These commits are present on `feat/sqlite-journal`. They are **compile-only** for this ledger: no
runtime deployment, no integration run, no acceptance run, no TDD, and no test/benchmark over 5
minutes. Old smoke/exploratory cells in §5.1 predate the MVP and are not deployment evidence.

| Commit(s) | Area | State |
| --- | --- | --- |
| `3ddf10e`, `c6ce692` | Commit-time IOERR ambiguity; publish only the newly covered stream interval | Compiled; not runtime-verified |
| `b82903c` | Bounded identity lookup tooling | Compiled; no scale run |
| `ea19741` | Cumulative local crash evidence | Compiled; oracle not tested/review-approved |
| `0e9404e` | Bounded reserve fault cell | Compiled; bounded cell only |
| `2671890` | Bounded local journal gateway adapter | Compiled; not deployed |
| `8788999`, `57f64be` | Canonical identity mirror and local mirror readiness | Compiled; unrun |
| `3f6650c` | Verified journal administration | Compiled; unrun |
| `fa5fda6` | Local direct messages routed through the journal | Compiled; integration unrun |
| `393915e` | Local room messages routed through the journal | Compiled; integration unrun |
| `9ced12f` | Package the local SQLite MVP | Build artifact only; not deployed |
| `e9cc6fd` | Publish and read contiguous direct sync | Compiled; service unrun |
| `495fe7b` | Versioned web client `LocallyAccepted` and direct catch-up read | Compiled; unrun |
| `bc7bdc6` | Exact next remotely verified row confirmation | Core and peroxo compile evidence; unrun |
| `579882b` | Direct publisher: persisted DIRECT rows to `PublishDirectSync`, exact local confirmation | Compiled; not run |
| `2490bf0` | Offline historical identity claim staging (`IMPT`) | Staging only; not activation; not run |
| `6978b58` | Offline direct-sync bootstrap under inactive-epoch contract | Compiled; not invoked; not in MVP image |
| `dafda67` | Default-run and local message/migration tool docs | Packaged config/docs; no runtime |
| `4c71517` | `PublishRoomSync` / `ReadRoomSync` contiguous room sync service | Compiled; service unrun |
| `8f7dad5` | `RoomSyncV1` live-member WebSocket catch-up | Compiled; unrun |
| `4416666` | Persisted ROOM publisher and bounded counters | Compiled; not run |

**Integration status.** Direct/room routing and direct/room publication are **compiled but unrun**.
The direct sync service and `RoomSyncV1` room catch-up are **compiled**. Offline direct-sync
bootstrap and offline claim staging are **separate, inactive-only tracks**: bootstrap does not install
imported bindings, claim staging does not activate the journal, and no old cursor is migrated.
Gateway publisher/catch-up is compiled for direct and room; historical import remains staging-only.
Publication retains the exact state-2 payload/envelope and does **not** claim lost-history or
remote-repair. No runtime has been deployed and no path has been run end-to-end. **The MVP is not
complete.**

`RoomSyncV1` request wire: `{"RoomSyncV1":{"room_id":"room","cursor":[],"limit":200}}`;
response `RoomSyncV1Response` carries `messages`, `next_cursor`, `has_more`, and optional
`error`. The gateway checks **current live open-channel membership** before the read; there is
**no durable ACL**. Cursor is opaque/≤1024 bytes and limit is capped at 200.

Local setup and commands are in [`LOCAL_MVP.md`](LOCAL_MVP.md) §4–§5 (documented, not executed):
`docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml build per-oxo`;
`--profile init run --rm per-oxo-init`; then `up -d scylladb redis auth-service chat-service per-oxo`.

## 6. Baseline preservation and pre-phase records

These records are **not** an assignment phase. They preserve the repository lines and the SQLite
baseline that Phase 1 consumes.

| ID | Task | Status | Owner | Dependencies | Modified files | Commit | Evidence | Risks | Blockers | Next action |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| B-01 | Preserve original `main` line | **COMPLETE** | `lead` | none | none | `18c4127` | `git worktree list`; `main` ref | Local `main` is ahead of `origin/main` (`36f84a0`), so preservation is local only. | none | Keep untouched; do not rewrite history. |
| B-02 | Preserve reliability line | **COMPLETE** | `lead` | B-01 | `peroxo/*`, `chat-service/*`, `docs/RELIABILITY_FOUNDATIONS.md`, `docs/STORAGE_READINESS.md`, `docs/CHAT_ORDERING_AND_IDENTITY.md`, `docs/READ_RECEIPTS.md` (historical) | `4646ed2` | Branch `fix/reliability-foundations`; both local and `origin` at `4646ed2` | Reliability docs describe cutover guarantees, not live deployment or crash durability. | none | Keep as source through Phase 2 integration. |
| B-03 | Preserve custom-engine/WAL line | **COMPLETE** | `lead` | B-02 | `wal-experiments/*`, `docs/wal/*` | `a257156` | `feat/custom-wal`; `docs/wal/` frozen historical input | Reviving it as a production fallback is prohibited; Stage 0.5 is not current SQLite evidence. | none | Keep frozen; never use as a fallback. |
| B-04 | Preserve security source branch | **COMPLETE** | `security-review` | B-02 | `chat-service/src/conversation_isolation*.rs`, `chat-service/src/queries.rs`, `chat-service/src/chat_services.rs`, protos, `docs/CONVERSATION_ISOLATION.md`, `docs/SECURITY.md` | `a563bae` | Separate worktree `/home/levi/per_oxo-security`; nine-commit series | Ten nonblocking residuals; three deployment preconditions; not a full-system approval. | none | Keep separate; do not merge wholesale. |
| B-05 | Integrate security series into SQLite line | **COMPLETE (reviewed scope)** | `security-integration` | B-03, B-04 | Same security files as B-04 | `eb7c5f7` | Patch-id match with `a563bae`; `docs/sqlite/SECURITY_RESIDUALS.md` | Exact-scope PASS does not certify the wider system; only 10/49 ignored tests independently rerun. | Full-system G-SECURITY remains unstarted (Phase 7 cross-reference). | No further merge; retain `a563bae` as source. |
| B-06 | Establish SQLite policy, core, and harness baseline | **COMPLETE** | `core-storage` | B-01, B-02 | `docs/sqlite/*`; `sqlite-journal/src/*`; `sqlite-journal/src/bin/*`; `sqlite-journal/tests/journal.rs`; `sqlite-journal/scripts/*` | `2d27ac7`, `9ee4f19`, `85477a7` | `docs/sqlite/ARCHITECTURE.md`; `EVALUATION_GATES.json`; baseline at snapshot | Crate is isolated: no workspace membership, service feature, actor wiring, or deployment change. | none | Phase 1 builds on this baseline. |
| B-07 | Add persistent program ledger | **COMPLETE — `685433a`** | `lead` | all above | `docs/sqlite/ENGINEERING_LEDGER.md` | `685433a` (`docs(sqlite): track gated engineering milestones`) | This file | Only this file was staged for that commit. | none | None; baseline ledger exists. |
| B-08 | Record post-`685433a` verified milestones | **COMPLETE — `c76b4f9`** | `lead` | B-07 | `docs/sqlite/ENGINEERING_LEDGER.md` | `c76b4f9` (`docs(sqlite): record phase one verification progress`) | §5.1 | Only the ledger was staged for that commit. | none | None; prior ledger update exists. |
| B-09 | Record narrowed MVP scope and compile-only commits | **COMPLETE (uncommitted; pending lead)** | `lead` | B-08 | `docs/sqlite/ENGINEERING_LEDGER.md` | none; awaiting lead review | §5.2 | Only the ledger was edited; other agents’ files were left untouched. | no commit until the lead sees it | Lead reviews; do not commit, test, or run benchmarks before that. |

## 7. Later phases — planned and gated, no results

| ID | Task | Status | Owner | Dependencies | Modified files | Commit | Evidence | Risks | Blockers | Next action |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| P2-01 | **Integration / G-AUTHORITY:** complete import, orphan bindings, import-complete marker, authority fence and cutover | **PLANNED — gated on Phase 1** | `authority` | P1-GATE pass; owner approval | none yet | none | `EVALUATION_GATES.integration_gates.G-AUTHORITY = not_started` | Orphan/binding representation absent; no authority generation; parallel local mint prohibited. | Phase 1 not passed; owner approval absent. | Design and implement after Phase 1; no production mint before approval. |
| P2-02 | **Integration / G-ACTOR and ACK:** bounded writer thread/queue, timeouts, shutdown, no network transaction, acknowledgement path | **PLANNED — gated on Phase 1** | `actor` | P1-GATE pass; G-AUTHORITY sequence | none yet | none | `G-ACTOR = not_started`; `ARCHITECTURE.md` §4 | SQLite must never run on a Tokio worker; current crate has no actor/channel; ACK path is not integrated. | Phase 1 not passed; G-AUTHORITY sequence not met. | Implement only after storage evidence and authority sequencing. |
| P2-03 | **Integration boundary and cutover rehearsal:** service wiring without a parallel live authority | **PLANNED — gated on Phase 1** | `lead` with `authority` + `actor` | P1-GATE pass; P2-01/P2-02 | none yet | none | `ARCHITECTURE.md` deployment shapes: SQLite is not in the production path | Any shadow path must not mint divergent IDs; production LWT remains authority. | Phase 1 not passed; no service feature or actor wiring exists. | Rehearse only after P2-01/P2-02; keep the live path unchanged. |
| P3-01 | **G-SYNC:** production cursor/publication and UUID late-arrival mechanism | **PLANNED — gated on Phase 2** | `sync` | Phase 2 pass | none yet | none | `G-SYNC = not_started`; `ARCHITECTURE.md` §7; `SYNC_AND_MIGRATION.md` | UUID late-arrival hole unresolved; `stream_seq` is only a local coordinate; a storage pass is not a sync pass. | Phase 2 not passed. | Design after Phase 2; do not deploy a sync claim from local stream order. |
| P4-01 | **Migration:** schema/data/cutover migration plan, ordering, rollback and execution | **PLANNED — gated on Phase 3** | `migration` | Phase 3 pass | none yet | none | `SYNC_AND_MIGRATION.md` migration boundary; no migration run exists | Migration ordering and rollback are unproven; no production data; authority cutover remains separate. | Phase 3 not passed. | Draft the migration plan and rollback after sync; no production data before approval. |
| P5-01 | **End-to-end validation:** authority, ACK, sync and migration exercised together | **PLANNED — gated on Phase 4** | `lead` with integration owners | Phase 4 pass | none yet | none | No integrated end-to-end run exists | Integration can expose ordering, duplicate, ACK and recovery defects not visible in isolated runs. | Phase 4 not passed; no integrated system. | Define and run the end-to-end validation only after migration evidence; record it separately from Phase 1. |
| P6-01 | **Deployment readiness:** staging, runbooks, rollback and operational checks. **Live rollout is separately unauthorized.** | **PLANNED — gated on Phase 5** | `lead` with `operations` | Phase 5 pass | none yet (reserved: staging manifests, runbooks) | none | No staging deployment or runbook exists | Staging is not production; readiness does not authorize live traffic; rollback must be rehearsed. | Phase 5 not passed; no staging environment. | Draft staging and runbooks after Phase 5; keep live rollout blocked. |
| P7-01 | **Final review:** independent evidence reconciliation, full-system G-SECURITY review, owner sign-off | **PLANNED — gated on Phase 6** | `lead` with independent reviewers and `owner` | Phase 6 pass; full-system G-SECURITY | none yet | none | `G-SECURITY = not_started`; F-05 reviewed-scope PASS only; `approvals.production_integration = blocked` | Ten security residuals; 39/49 ignored tests not independently rerun in scope; no owner product approval or SLA. | Phase 6 not passed; no independent full-system review. | Commission the final review after Phase 6; sign-off does not itself authorize live rollout. |

**Live rollout is not an assignment phase.** It remains **NOT AUTHORIZED** and requires explicit
written owner/lead authorization after Phase 7. No phase above authorizes it.

## 8. Worktree layout and artifact storage

| Location | Role |
| --- | --- |
| `/home/levi/per_oxo` | Original `main` @ `18c4127`. |
| `/home/levi/per_oxo-reliability` | Reliability line @ `4646ed2`. |
| `/home/levi/per_oxo-wal` | Custom-WAL line @ `a257156`; frozen historical input. |
| `/home/levi/per_oxo-security` | Security source line @ `a563bae`. |
| `/home/levi/per_oxo-sqlite` | **Active** SQLite worktree; program baseline `762a0f9`, MVP snapshot anchor `4416666`; this ledger lives here. |
| `/home/levi/per_oxo-message-editing` | Unrelated preserved worktree @ `36f84a0`. |
| `/home/levi/.local/share/opencode/worktree/5545e9/rabbit-cleanup` | Unrelated preserved worktree @ `18c4127`. |

Raw evidence stays in the active worktree and is never committed:

- `sqlite-journal/harness-data/<run-id>/` — raw samples, `summary.json`, `gate-report.json`,
  `manifest.json`, checkpoint/latency files.
- `sqlite-journal/harness-data/evidence-<run-id>/` — pre/post binary hashes, provenance,
  environment, logs, exit code, artifact hashes.
- `sqlite-journal/prereg/baseline-acc-20261208T134429Z.json` — approved baseline preregistration
  (SHA-256 `0aad92958297fa10ff0928e0acad646140f65c0acb436c9cf3a0cc3f46c5357a`).
- `sqlite-journal/crash-smoke/`, `sqlite-journal/target/`, `sqlite-journal/journal-data/`, and the
  `d-*`/`out-*` scratch directories — ignored local run output.
- `sqlite-journal/harness-data/sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001/` and
  `sqlite-journal/harness-data/evidence-sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001/`
  — the terminated exploratory diagnostic; artifacts preserved, report incomplete/fail.
- `/tmp/opencode/reserve-evidence-20261209T065527Z/`,
  `/tmp/opencode/identity-slot-20261209T065353Z-66604/`, and `/tmp/opencode/bench-test5.log` —
  **temporary** evidence outside the repository; not repo-owned and may be removed.

`sqlite-journal/.gitignore` excludes `harness-data/`, `journal-data/`, crash output, scratch output,
database sidecars, and generated preregistration files. The 8.1 GB aborted-baseline artifact set and
the 66 MB failed-validation artifact set are therefore on disk only. Per that file’s note, an
approved immutable campaign artifact is copied by the lead to a separate reviewed location; it is not
staged from `prereg/`.

The repository artifacts above include historical failures and the post-`685433a` exploratory
cells. `EXP-2026-12-09-001` was the only authorized diagnostic and terminated incomplete/fail; no
frozen/acceptance benchmark is authorized. No new run was made for this ledger update, and this
ledger creates or modifies no artifact.

## 9. Verification performed

Read-only checks only; no build, test, benchmark, or crash run was executed for this ledger.

```text
git rev-parse --short HEAD                 -> 4416666 at snapshot; program baseline 762a0f9
git log --oneline 685433a..4416666         -> 3be5ef2, 58ee9a5, b969932, 9856062, 3ddf10e…4416666
git worktree list --porcelain              -> 7 worktrees as listed in §8
git merge-base --is-ancestor ...           -> ancestry results in §1
git patch-id --stable (both endpoints)     -> identical: eb4554e5…
sha256sum prereg/baseline-...json          -> 0aad92958297fa10ff0928e0acad646140f65c0acb436c9cf3a0cc3f46c5357a
sha256sum validation-.../summary.json      -> 133201057b2afb0e4139fc1206cae569916814c7d28aab2e4895a1e33fce831a
sha256sum validation-.../manifest.json     -> 497d00a19f78ddd09edd744e6b0fc41eb658ef1a108b567c22b994cbce0d4a74
```

The active branch contains the security series **ending at `eb7c5f7`**; the separate security source
branch is **`a563bae`**; `main`, reliability, and custom-WAL refs are preserved as verified above.
The earlier failure records are present at the commits cited in §5. No result in this document was
invented. The terminated diagnostic `EXP-2026-12-09-001` was not rerun; its artifacts were preserved.
The repository advanced during preparation; later commits are outside this snapshot and are not
assessed.

**Snapshot-only statement.** The prior ledger commit is `c76b4f9`. This update is scoped to the
ledger, is **uncommitted pending lead review**, and does not assert the current worktree or index
state beyond the ledger edit. Only `docs/sqlite/ENGINEERING_LEDGER.md` was edited; other agents’
files and index entries were left untouched, and no staging or commit was performed. No build, test,
sustained run, or crash campaign was performed for this update; the terminated diagnostic was not
rerun.

## 10. Non-claims

This ledger is **not** acceptance, performance, capacity, durability, security, production-readiness,
or rollout authorization. It does not change a threshold, gate, policy revision, source tree, or
artifact. Current work is an implementation-first local MVP; tests/refinement and production
acceptance are later. No test/benchmark over 5 minutes, no TDD, and no deployment is authorized.
Phase 1 remains open; Phases 2–7 have no results. No sustained run completed and no Phase 1 pass
exists. The post-`685433a` reserve, identity, stage-fence, and bench-test milestones are exploratory
or pending review, not gate results. `EXP-2026-12-09-001` was the only authorized diagnostic and
terminated incomplete/fail; no frozen/acceptance benchmark is authorized. Phase 7 final review does
not itself authorize live rollout. Live rollout remains **NOT AUTHORIZED** and requires explicit
written owner/lead authorization.
