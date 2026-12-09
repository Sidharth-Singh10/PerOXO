# Engineering program ledger — SQLite admission journal

**Snapshot:** `2026-12-09` (active HEAD `9856062`; requested milestone set through `b969932`; prior
ledger commit `685433a`).
**Program state:** **Phase 1 is active and its gate is OPEN**; Phases 2–7 are planned and gated. No
acceptance result exists. No sustained run has completed and **no Phase 1 pass exists**. Only the
exploratory diagnostic `EXP-2026-12-09-001` is authorized and **RUNNING**; no frozen or acceptance
benchmark is authorized.
**Authority:** the `lead` coordinates. Owner product approval is absent; production integration is
`blocked`; live rollout is **not authorized**.
**Scope of this file:** ledger and references only. It changes no code, schema, configuration,
harness, artifact, deployment, or other document. No experiment was run to produce it.

## Reading rules

- Status vocabulary: `COMPLETE`, `ACTIVE`, `PLANNED`, `GATED`, `BLOCKED`, `NOT AUTHORIZED`, and
  `FAIL` (a recorded failed validation, not a program verdict).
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
| Active SQLite | `feat/sqlite-journal` | `9856062` | `/home/levi/per_oxo-sqlite` | Active; contains the security cherry-pick series ending `eb7c5f7`; advanced through `3be5ef2`, `58ee9a5`, `b969932`, `9856062`. |
| Security source | `fix/conversation-isolation` | `a563bae` | `/home/levi/per_oxo-security` | Preserved as a separate branch/worktree. |
| Security integration | `feat/sqlite-journal` | `eb7c5f7` | `/home/levi/per_oxo-sqlite` | Nine-commit cherry-pick series; ancestor of `762a0f9` and `9856062`. |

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
| **1** | Close R1–R4 and the outstanding-work cost model; qualify the benchmark and crash tooling; cover identity levels 100k/1M/5M/10M; audit capacity; run the final sustained and crash campaign | `lead` coordinates; `core-storage`, `benchmark-qualification`, `crash-tooling`, `identity-tooling`, `capacity-audit` | **ACTIVE** | **P1-GATE / G-STORAGE: OPEN — not passed.** |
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
| State | **OPEN.** Earlier attempts failed or aborted; R1–R4 and the cost model are open; tooling exists but is not qualified. |
| Why open | The 1800 s sustained trial was aborted with an observed storage failure; the bounded WAL validation failed; R1–R4 and the outstanding-work cost model remain open; the crash campaign, identity certification at 100k/1M/5M/10M, and the capacity audit have not run. See §5. |
| Recent evidence | Post-`685433a`: policy revisions 10/11 (`3be5ef2`, `58ee9a5`) with unchanged gate numbers; core shutdown/worker-health reporting (`b969932`); one 16 MiB reserve cell, one 1k identity smoke, one seed-19 seven-fence external crash smoke, and 19 bench tests at `9856062`. The authorized exploratory diagnostic `EXP-2026-12-09-001` is running; no terminal result. None is a Phase 1 pass. See §5.1. |
| Entry criteria | Written lead authorization for a run; frozen artifact and approved preregistration matching the source manifest and binary; quiet host; no threshold change after observation. **Only the exploratory diagnostic `EXP-2026-12-09-001` is authorized; no frozen or acceptance benchmark is authorized.** |
| Exit criteria | R1–R4 closed and the outstanding-work cost model accepted; 1800 one-second windows at the required offered load; all 18 mandatory metrics pass; zero oracle/completion/reclaim violations; zero missing windows; harness RSS ≤ 256 MiB; material P-01/P-02 latency failure resolved (report-only is not a waiver); final sustained and crash campaign with the approved oracle; identity evidence at 100k/1M/5M/10M; executable `sqlite_version()`/`sqlite_source_id()`; backup/restore; restart integrity; bounded WAL/reserve/capacity. |
| Authority | `lead` for engineering sequencing, freeze and run authorization; `owner` for product targets and production approval. Neither approval exists in this snapshot; only `EXP-2026-12-09-001` is authorized, with no prereg and no acceptance claim. |
| Prohibited | Relaxing a threshold, retry-until-clean, treating exploratory output as acceptance, integrating the crate, or reviving the custom engine as a fallback. |

## 4. Phase 1 task ledger

The first five entries are the active Phase 1 workstreams; P1-05 and P1-06 are the Phase 1 closure
and exit tasks and remain planned until scoped and authorized.

### P1-00 — Coordination, freeze, authorization, and gate decision

| Field | Value |
| --- | --- |
| Status | **ACTIVE** — coordination; only the exploratory diagnostic is authorized; no acceptance benchmark. |
| Owning role | `lead`. |
| Dependencies | P1-01, P1-02, P1-03, P1-04, P1-05, P1-06; existing policy authority. |
| Modified files | Ledger-only scope: `docs/sqlite/ENGINEERING_LEDGER.md`. No other file is owned here. |
| Commit hash | none for coordination; ledger commit is this change (`docs(sqlite): record phase one verification progress`); program baseline `762a0f9`. |
| Evidence | `docs/sqlite/MILESTONE_1_STATUS.md`; `docs/sqlite/WAL_RESET_VALIDATION.md`; `EVALUATION_GATES.json` revision 8; `EXP-2026-12-09-001` is the only authorized run, with no prereg and no acceptance claim. |
| Risks | The policy mandates a 30 s warmup while the current binary requires `REQUIRED_WARMUP_S=60`; the freeze (`frozen_sha256`) is null; the host is not guaranteed quiet; the diagnostic is exploratory and any acceptance run remains unauthorized. |
| Blockers | Lead must resolve the warmup mismatch, authorize the freeze and run order, and explicitly authorize an acceptance benchmark; owner product approval is absent. |
| Next action | Sequence Phase 1 and wait for the diagnostic’s published evidence without polling. Do not treat exploratory output as acceptance and do not declare the gate passed. |

### P1-01 — Benchmark qualification

| Field | Value |
| --- | --- |
| Status | **ACTIVE** — bench follow-up committed; one authorized exploratory sustained diagnostic is running; no terminal result. |
| Owning role | `benchmark-qualification`. |
| Dependencies | P1-00 freeze and run authorization; stable core and policy; quiet host; R1–R4 closure where it affects measurement validity. |
| Modified files | `sqlite-journal/src/bin/bench.rs`; `sqlite-journal/scripts/run-sustained.sh`; `sqlite-journal/scripts/freeze.sh`; `sqlite-journal/scripts/preflight.sh`; failure records `docs/sqlite/MILESTONE_1_STATUS.md` and `docs/sqlite/WAL_RESET_VALIDATION.md`. No uncommitted edits at snapshot. |
| Commit hash | `9856062466207737d22732fc5460eb606200d003` (bench/freeze/sustained follow-up and fixes); `0731f27` (bench fix); `dfa881b` (reset/pressure metrics); `640358f` (failed validation record); `202e9ba` (aborted baseline record). |
| Evidence | F-01 and F-02 in §5; `harness-data/baseline-measured-baseline-acc-20261208T134429Z/`; `harness-data/validation-walreset2-20261208T145024Z/`; `prereg/baseline-acc-20261208T134429Z.json` (SHA-256 `0aad9295…`). **Post-`685433a`:** the bench changes were committed as `9856062466207737d22732fc5460eb606200d003` after independent follow-up and fixes; the log records 19/19 bench unit tests, the expected/no-typed-rejection tiny cell exits 1, and frozen M18 still needs an actual acceptance run. **Running diagnostic:** `EXP-2026-12-09-001` on a detached immutable snapshot of `9856062…`, 30 s warmup + 1800 s at 1000/s, no prereg and no acceptance; run `sqlite-journal/harness-data/sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001`, evidence `sqlite-journal/harness-data/evidence-sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001`. Not inspected or polled; no terminal result. |
| Risks | The prior acceptance wrapper refused because the binary requires 60 s warmup while policy says 30 s. The failed validation observed p50 14.881 s, 98.78 accepted/s, 4 completion `Busy` errors, and 127 pending completions. Those numbers belong to the pre-fix build. The running diagnostic is exploratory only; its result is unknown and cannot be an acceptance claim. |
| Blockers | No terminal diagnostic result; no prereg and no acceptance run; no frozen artifact (`frozen_sha256` null); no quiet-host guarantee; R1–R4 and the cost model remain open. |
| Next action | Do not poll or inspect the live process. When `EXP-2026-12-09-001` publishes its evidence, record the terminal result and reconcile it with P1-06; keep Phase 1 open. |

### P1-02 — Crash tooling and campaign

| Field | Value |
| --- | --- |
| Status | **ACTIVE** — oracle tooling exists; the approved campaign has not run; no run authorized. |
| Owning role | `crash-tooling`. |
| Dependencies | Core deterministic boundary hooks (not present); lead-approved core change if hooks are added; P1-00 freeze and authorization; approved preregistration with `crash_approved: true`. |
| Modified files | `sqlite-journal/src/bin/crash_oracle.rs`; `sqlite-journal/scripts/run-crash.sh`; `sqlite-journal/scripts/run-crash-stress.sh`. No uncommitted edits at snapshot. |
| Commit hash | `85477a7` — benchmark and crash harness. No later crash-oracle commit exists. |
| Evidence | `harness-data/crash-ready/crash-summary.json`: `status=exploratory`, 1 run, 2 restarts, `boundary_label=boundary-random`, `exact_boundary_coverage=false`, `hammer=false`, zero violations. This is a smoke run, not the campaign. **Post-`685433a`:** `harness-data/crash-stage-20261209T064836Z-58831/crash-summary.json` (seed 19) records seven external after-return stage fences, 13 ACKs and 0 violations on a dirty source (`status=exploratory_stage_fences`, `boundary_scope=external_after_return_fence_only`). A separate stage-miss run failed with 4 violations and is not success evidence. The cumulative oracle is implemented but not tested and not review-approved; cumulative ACK proof is in flight. No internal exact-boundary claim is made. |
| Risks | Random kills cannot claim exact boundary coverage; `checkpoint_hammer` is required by the gate but absent from the smoke; the oracle has not had a fresh independent runtime certification; the cumulative oracle is untested and not review-approved; no power-loss claim is possible. |
| Blockers | Exact deterministic hooks are absent in the core; `crash_approved` is `false` in the frozen prereg; no fresh independent review; cumulative ACK proof is not established; G-STORAGE is open; **no crash campaign is authorized**. |
| Next action | Add or expose deterministic kill hooks under a lead-approved core change, prepare the approved campaign configuration, and request written authorization. Then run the repeated-SIGKILL campaign with the required checkpoint hammer and oracle audit. Do not label smoke output as campaign evidence. |

### P1-03 — Identity levels and query-plan certification (100k/1M/5M/10M)

| Field | Value |
| --- | --- |
| Status | **ACTIVE** — probe and query-plan tooling exist; no identity level is certified. |
| Owning role | `identity-tooling`. |
| Dependencies | Core R1/R2/R3 work; stable schema; capacity owner’s finite-cap model; P1-00 scope and authorization. |
| Modified files | `sqlite-journal/src/journal.rs` (`maintain`, `query_plans`, `EXPLAIN QUERY PLAN`); `sqlite-journal/src/bin/bench.rs` (`--probe`, identity counters); `sqlite-journal/src/workload.rs`; `sqlite-journal/tests/journal.rs`. No uncommitted edits at snapshot. |
| Commit hash | `9ee4f19` (core query plans and identity contract); `85477a7` (identity probe). |
| Evidence | `docs/sqlite/CHECKPOINT_POLICY.md` §R1/R2/R3 and M-09/M-17; `EVALUATION_GATES.json`: `maintain` O(N) scan at 1M observed 700 ms and reclaim at 1M observed 68 ms (descriptive baselines, not pass thresholds). **Identity levels:** 100k for the initial probe; 1M for the M-09/M-17 certification point; 5M and 10M for projection/headroom checks. No level has been run in this snapshot, and 5M/10M are projections until measured. **None of these levels claims M-16.** M-16 is the outstanding-work cost bound and remains unproven pending P1-05. **Post-`685433a`:** a 1k warm-reopen smoke (`/tmp/opencode/identity-slot-20261209T065353Z-66604/measure.json`, temporary; 2 opens, `pass=true`, source `3be5ef2` dirty) completed in review/uncommitted. It is a 1k smoke only: no 100k/1M/5M/10M scale claim and no M-gate pass. |
| Risks | M-17 structural query-plan validation has not been recorded; R1 could make recovery/maintenance scale with identity count; 5M/10M headroom is unmeasured; R3’s 128 MiB completion reserve is not proven; identity retention is indefinite by design and ends in typed rejection, not eviction. |
| Blockers | No identity-level run in this snapshot; R1/R2/R3 remain active; no outstanding-work cost model; **no identity benchmark is authorized**. |
| Next action | Prepare fixtures and probes for 100k, 1M, 5M and 10M, and define the `EXPLAIN QUERY PLAN` record for maintain, reclaim and transitional status updates. Request written authorization before running. Report measurements without changing thresholds and without claiming M-16. |

### P1-04 — Capacity audit

| Field | Value |
| --- | --- |
| Status | **ACTIVE** — diagnostic capacity cell exists; M-06/M-16 are not certified; no run authorized. |
| Owning role | `capacity-audit`. |
| Dependencies | P1-01 bench build; disk/environment model; R3 outstanding-work model; lead-approved finite caps and authorization. |
| Modified files | `sqlite-journal/scripts/run-capacity.sh`; `sqlite-journal/src/bin/bench.rs` (capacity path and typed rejections). No uncommitted edits at snapshot. |
| Commit hash | `85477a7` (capacity harness); `dfa881b` (pressure metrics). |
| Evidence | `harness-data/capacity-smoke2/gate-report.json`: `status=exploratory`, storage-cap path exercised pass, but `zero_oracle_and_protocol_violations` actual 1 (fail), schedule-slip p99 `2.056567 ms` against `1 ms`, writer cost `4875 µs` against `300 µs`. The run is diagnostic and does not establish M-06 or M-16. **Post-`685433a`:** a bounded 16 MiB reserve cell at `/tmp/opencode/reserve-evidence-20261209T065527Z/` (temporary; source `3be5ef2` dirty, in review/uncommitted) reports `test result: ok. 5 passed; 0 failed`; an external `DiskFull` window safely recovered (`committed=2`, `failure=DiskFull`, `recovered=2`). It does not close M-16 or authorize a capacity run. |
| Risks | The finite-cap path can pass while the broader capacity projection, reserve, and outstanding-work charge remain unproven; the observed oracle/protocol violation must be understood before any acceptance use; host load can distort results. |
| Blockers | R3 cost model; no forced-reader/disk/capacity stress under an approved plan; M-16 reserve proof is explicitly false; no quiet-host audit; **no capacity benchmark is authorized**. |
| Next action | Audit the disk and outstanding-work model first, resolve or explain the exploratory violation, and define the pressure audit with forced readers and disk limits. Request written authorization before running; record it as diagnostic unless the lead freezes it as acceptance. |

### P1-05 — Core residual closure: R1–R4 and outstanding-work cost model

| Field | Value |
| --- | --- |
| Status | **PLANNED — Phase 1 scope; not started.** |
| Owning role | `core-storage`. |
| Dependencies | P1-03 and P1-04 findings; lead scope approval; stable schema and policy. |
| Modified files | none yet (reserved: `sqlite-journal/src/journal.rs`, `sqlite-journal/src/checkpoint.rs`, `sqlite-journal/tests/journal.rs`). |
| Commit hash | none. |
| Evidence | `EVALUATION_GATES.json` machine revision 11 (`3be5ef2`, `58ee9a5`; numeric gates unchanged): R1 maintain O(N) at 1M, R2 reclaim at 1M, R3 reserve/outstanding-work cost, R4 reset semantics; `must_fix_before_acceptance` includes C11; M-16 remains explicitly false. `b969932` adds final checkpoint/worker-health reporting and focused tests: 5 new checkpoint unit tests plus the retained reset-suppression test (6 checkpoint-focused) and 2 M15 integration tests. SQLite busy-wait is explicitly unmeasured (`None`), and drain plus the 500 ms shutdown-wait evidence remain unresolved. |
| Risks | R1/R2 could require index or query-plan changes; R3’s 128 MiB reserve is unproven; R4 post-patch validation is focused only; any numeric threshold change needs an explicit lead request. |
| Blockers | No structural query-plan validation; no bounded outstanding-work cost model; no M-16 proof; lead has not scoped code changes. |
| Next action | Lead decides scope, then design the index/query-plan fix and a bounded outstanding-work charge with fixed metadata and page amplification. Validate before any final sustained run. |

### P1-06 — Final Phase 1 sustained and crash campaign

| Field | Value |
| --- | --- |
| Status | **PLANNED — gated; no final campaign authorized.** |
| Owning role | `benchmark-qualification` + `crash-tooling`, authorized by `lead`. |
| Dependencies | P1-01 through P1-05 complete; frozen artifact; quiet host; written lead authorization; approved preregistration. |
| Modified files | none yet; outputs are ignored artifacts under `sqlite-journal/harness-data/`. |
| Commit hash | none. |
| Evidence | `EVALUATION_GATES.json` campaign pass conditions: 1800 windows, 18 mandatory metrics, zero violations, RSS bound; existing prereg is baseline-only and `crash_approved=false`. `EXP-2026-12-09-001` is exploratory, has no prereg, and does not satisfy this task. |
| Risks | One-shot protocol; no tuning after results; no retry-until-clean; a material P-01/P-02 failure blocks the gate and is not a waiver; the running diagnostic cannot substitute for the final campaign. |
| Blockers | Phase 1 gate open; R1–R4/cost model incomplete; `frozen_sha256` null; no final-campaign authorization; exact crash hooks absent. |
| Next action | After P1-05 and the freeze, obtain written authorization and run the final sustained and crash campaign once. Record artifacts and report the gate result without renumbering the phases. |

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

These are verified commits, tests, exploratory cells, or one running diagnostic. None is a gate pass
or a Phase 1 pass; the running diagnostic has no terminal result. Temporary `/tmp/opencode` evidence
is not repo-owned and may be removed; repository artifacts remain under
`sqlite-journal/harness-data/`.

| ID | Milestone | Source | Evidence | Status and limits |
| --- | --- | --- | --- | --- |
| H-01 | Policy reconciliation and evidence clarification | `3be5ef2`, `58ee9a5` | `docs/sqlite/CHECKPOINT_POLICY.md`; `docs/sqlite/EVALUATION_GATES.json` machine revisions 10→11 | Numeric gates and approved thresholds unchanged (`numeric_changes: []`); `gates_passed: []`, `freeze_authorized: false`, `campaign_approved: false`. Pre-run consistency only. |
| H-02 | Core shutdown / worker-health reporting | `b969932` | `src/checkpoint.rs`, `src/journal.rs`, `tests/journal.rs` | Adds 5 new checkpoint unit tests plus the retained reset-suppression test (6 checkpoint-focused) and 2 M15 integration tests. SQLite busy-wait is reported as `None` (unmeasured); drain and the 500 ms shutdown-wait evidence remain unresolved. |
| H-03 | Bounded 16 MiB reserve cell | uncommitted pending review; source `3be5ef2` dirty | `/tmp/opencode/reserve-evidence-20261209T065527Z/` (temporary) | 5/5 cell tests passed; external `DiskFull` safely recovered (`committed=2`, `failure=DiskFull`, `recovered=2`). In review/uncommitted; does not close M-16 or authorize a capacity run. |
| H-04 | 1k warm-reopen identity smoke | uncommitted pending review; source `3be5ef2` dirty | `/tmp/opencode/identity-slot-20261209T065353Z-66604/measure.json` (temporary) | 1,000 identities, 2 warm opens, `pass=true`; in review/uncommitted. No 100k/1M/5M/10M scale claim and no M-gate pass. |
| H-05 | Seven external after-return crash stage fences | dirty source; harness `sqlite-journal-crash-oracle/4`; seed 19 | `sqlite-journal/harness-data/crash-stage-20261209T064836Z-58831/crash-summary.json` | `status=exploratory_stage_fences`, 7/7 external stages, 13 ACKs, 0 violations; `exact_boundary_coverage=false`. The cumulative oracle is implemented but not tested and not review-approved; cumulative ACK proof is in flight. No internal SQLite-commit/WAL/checkpoint claim. A separate stage-miss run failed with 4 violations; the older seed-17 raw artifact is separate. |
| H-06 | Bench follow-up and fixes | `9856062466207737d22732fc5460eb606200d003`; `58ee9a5` policy | `/tmp/opencode/bench-test5.log` (temporary); committed `bench.rs`/scripts | Committed after independent follow-up and fixes; 19/19 bench unit tests. The expected/no-typed-rejection tiny cell exits 1, and frozen M18 still needs an actual acceptance run. Not a review-approved or acceptance result. |
| H-07 | Authorized exploratory sustained diagnostic | `EXP-2026-12-09-001` on a detached immutable snapshot of `9856062…` | `sqlite-journal/harness-data/sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001`; `sqlite-journal/harness-data/evidence-sustained-exploratory-20261209T1247Z-EXP-2026-12-09-001` | **RUNNING.** 30 s warmup + 1800 s at 1000/s; no prereg and no acceptance. No terminal result; not inspected or polled. The snapshot is unaffected by the active-branch doc commit. |
| H-08 | Phase 1 disposition | active HEAD `9856062` | §3 gate | No sustained run has completed; no Phase 1 pass exists. Only `EXP-2026-12-09-001` is authorized; no frozen/acceptance benchmark is authorized. |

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
| B-08 | Record post-`685433a` verified milestones | **COMPLETE — this commit** | `lead` | B-07 | `docs/sqlite/ENGINEERING_LEDGER.md` | This commit (`docs(sqlite): record phase one verification progress`) | §5.1 | Only the ledger is staged; other agents’ files remain unstaged. | none | None; the ledger update is committed by this change. |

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
| `/home/levi/per_oxo-sqlite` | **Active** SQLite worktree; program baseline `762a0f9`, active HEAD `9856062`; this ledger lives here. |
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
  — the running exploratory diagnostic; no terminal result has been recorded.
- `/tmp/opencode/reserve-evidence-20261209T065527Z/`,
  `/tmp/opencode/identity-slot-20261209T065353Z-66604/`, and `/tmp/opencode/bench-test5.log` —
  **temporary** evidence outside the repository; not repo-owned and may be removed.

`sqlite-journal/.gitignore` excludes `harness-data/`, `journal-data/`, crash output, scratch output,
database sidecars, and generated preregistration files. The 8.1 GB aborted-baseline artifact set and
the 66 MB failed-validation artifact set are therefore on disk only. Per that file’s note, an
approved immutable campaign artifact is copied by the lead to a separate reviewed location; it is not
staged from `prereg/`.

The repository artifacts above include historical failures and the post-`685433a` exploratory
cells. Only `EXP-2026-12-09-001` is authorized and running; no frozen/acceptance benchmark is
authorized. No new run was made for this ledger update, and this ledger creates or modifies no
artifact.

## 9. Verification performed

Read-only checks only; no build, test, benchmark, or crash run was executed for this ledger.

```text
git rev-parse --short HEAD                 -> 9856062 (active); program baseline 762a0f9
git log --oneline 685433a..HEAD            -> 3be5ef2, 58ee9a5, b969932, 9856062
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
invented. The running diagnostic `EXP-2026-12-09-001` was not inspected or polled.

**Snapshot-only statement.** The prior ledger commit is `685433a`. This update is scoped to the
ledger and does not assert the current worktree or index state beyond the ledger edit. Only
`docs/sqlite/ENGINEERING_LEDGER.md` was edited; other agents’ uncommitted files were left untouched.
No build, test, sustained run, or crash campaign was performed for this update; the running
diagnostic was not inspected or polled.

## 10. Non-claims

This ledger is **not** acceptance, performance, capacity, durability, security, production-readiness,
or rollout authorization. It does not change a threshold, gate, policy revision, source tree, or
artifact. Phase 1 remains open; Phases 2–7 have no results. No sustained run has completed and no
Phase 1 pass exists. The post-`685433a` reserve, identity, stage-fence, and bench-test milestones are
exploratory or pending review, not gate results. Only `EXP-2026-12-09-001` is authorized and running;
no frozen/acceptance benchmark is authorized. Phase 7 final review does not itself authorize live
rollout. Live rollout remains **NOT AUTHORIZED** and requires explicit written owner/lead
authorization.
