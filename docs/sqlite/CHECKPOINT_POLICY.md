# Checkpoint policy and acceptance gates — SQLite WAL, `synchronous=NORMAL`

**Campaign:** `ACC-2026-12-08-001`
**Status:** candidate engineering baseline approved by the lead; **not a production guarantee**.
Numeric performance budgets are **provisional engineering assessments**, reported met/missed; they
are not an owner product guarantee. Owner product approval remains separate. Implementation must
match the frozen artifact before acceptance.
**Decision:** use SQLite in WAL mode with `synchronous=NORMAL`, one writer connection and one
dedicated checkpoint connection. Do **not** develop a custom storage engine. Production
integration is **gated** and remains blocked until every mandatory gate in
`EVALUATION_GATES.json` passes on a frozen configuration.
**Scope:** documentation only. This file changes no source, schema, harness, configuration, or
deployment. It was written before any acceptance measurement for this campaign.

**Revision 2 (2026-12-08, pre-acceptance consistency correction).** Added explicit
completion/reclaim, sustained 1800 s per-checkpoint/per-window measurement with a harness memory
limit, and finite-capacity growth/projection gates; clarified that no mandatory gate requires total
identity DB or total filesystem storage to be bounded forever. No latency or correctness criterion
was loosened. The lead approved this as a **candidate engineering baseline, not a production
guarantee**; implementation must match the frozen artifact before acceptance.

**Revision 3 (2026-12-08, pre-freeze clarification; no numeric change).** Clarified M-04, M-09,
M-11, M-12, P-03, P-04, and P-08 per lead review. All numeric values remain revision 2. No latency
or correctness criterion was loosened. Provisional budgets remain engineering assessments, not
owner product guarantees; mandatory-only pass is not full acceptance; a material P-01/P-02 failure
blocks Phase D even when reported rather than treated as a gate.

**Revision 4 (2026-12-08, pre-acceptance logical safety correction).** Corrected retained-envelope
accounting to include **all** non-NULL envelopes, including quarantined and persisted-not-published;
added M-14 maintenance-interference and M-15 bounded-shutdown measurements; reconciled the SQLite
completion reserve (528 MiB floor retained, 544 MiB preregistered until proof) without importing
custom-format frame constants; marked C1–C21 against the stable core manifest; and separated storage
acceptance from G-AUTHORITY/G-SYNC/G-SECURITY/G-ACTOR. No latency or correctness criterion was
loosened. Numeric changes are only the larger preregistered completion reserve and the new
500 ms shutdown deadline.

**Revision 5 (2026-12-08, post-review provenance wording; no threshold change).** Corrected the
C18 historical wording: the old Stage 0.5 oracle checked fingerprint and exact client/admission
scope only; it ignored ACK UUID, full payload bytes and completion flags, and did **not** check
envelope presence. New strong-oracle claims remain pending fresh independent review and runtime;
code inspection is not certification. Recorded Stage 0.5 provenance limits (dirty old-commit
environment capture, post-diagnostic binaries, no per-cell binary binding) as descriptive evidence.
Revision 4 thresholds (32 MiB completion / 544 MiB total and all-envelope accounting) remain the
approved candidate basis. No campaign measurements have run and no threshold changed.

**Revision 6 (2026-12-08, reserve safety correction pending core cost model).** Resource review
reproduced that one completion batch cannot cover unbounded accepted-but-unsettled work: 50k × 500 B
settle WAL was 34.9 MiB, 5,000 × 16 KiB settle was 78.4 MiB, and the pending cap can be 8 GiB.
Revised the preregistered safety proposal to a bounded outstanding-work charge plus batch budget:
**128 MiB completion + 512 MiB safety = 640 MiB total**, overshoot 64 MiB. Exact cost model is
pending core verification; if it cannot be established, M-16 fails. Added structural query-plan
validation for R1/R2. No acceptance has run; provisional latency budgets are unchanged. R1, R2 and
R3 are active pre-acceptance blockers, not an all-clear.

**Revision 7 (2026-12-08, pre-rerun proven-defect reset correction).** An aborted 1000/s baseline
reached WAL **8,235,974,792 B / 1,999,023 frames in ~8 min** against an 8 GiB cap and produced
**1.09M STORAGE_CAP rejects**: PASSIVE completed but the WAL never reset under continuous writes.
The core now implements a controlled physical-soft RESTART after a complete PASSIVE, a bounded
physical-hard plus reset-starvation TRUNCATE, and a typed retryable WalPressure latch when reset is
impossible. Physical soft/hard are therefore reset/emergency triggers, not alarm-only. Existing
numeric values (logical 8/64/32 MiB, physical 64/256 MiB, latency budgets, 640 MiB reserve
candidate) are unchanged. This is a proven-defect correction before any rerun, not post-result
threshold tuning. The aborted baseline is **not acceptance**; the active core is patched but
post-patch validation is pending. Reset may briefly stall writer/readers and is measured in the
checkpoint p99 cohort, not assumed free.

**Revision 8 (2026-12-08, pre-rerun reset semantics correction; no numeric change).** Revision 7's
file-size trigger caused **2,673 RESTARTs in 120 s, 60 s p50 and 514 s drain**. The core now triggers
RESTART only after a complete PASSIVE when `log_frames * page_size >= physical_soft`, **one per WAL
cycle** using WAL-header salt generation suppression. Physical file high-water is **diagnostic only**
and never triggers. Hard/TRUNCATE and admission `WalPressure` use logical WAL bytes >=
`physical_hard` plus starvation/reset inability. Physical soft/hard are therefore **logical WAL-byte
thresholds**, not file-size triggers. A retained file high-water below logical hard must not reject
admission. No numeric threshold changed; baseline aborted; post-patch validation pending.

**Revision 9 (2026-12-09, reset-progress handoff; no numeric change).** A periodic RESTART now asks
the local writer for one gap between write transactions before attempting the reset
(`ResetHandoff`), and attempts with the busy handler disabled when the writer has parked. Without a
park it falls back to the existing configured busy budget. Both waits are bounded by the writer's
existing `writer_busy_timeout_ms`, condition-variable based (no polling and no fixed sleep), and
closed on shutdown, so the checkpoint thread cannot delay shutdown and the writer cannot be stranded.
An external reader or writer still produces an honest Busy, and settlement/reclaim never wait on the
handoff, so completion and reclamation remain permitted and keep the completion reserve. Reset
bookkeeping now records the frame count the successful RESTART actually covered together with a
generation sampled while the writer is parked; a mark with an unknown or older generation never
suppresses. Same-generation appends rearm the attempt, and TRUNCATE success clears the watermark.
Emergency and pressure decisions use the freshest post-attempt observation rather than the stale
pre-reset PASSIVE sample; PASSIVE accounting is unchanged. Measured focused regression:
`physical_wal_reset_stabilizes_size_under_load` reaches a 6.9–7.3 MB WAL peak with 137/137
successful resets, zero starved attempts, zero TRUNCATE and zero WAL-pressure rejects, where the
same policy previously reached 48.6 MB with 11 starved attempts. This is not acceptance evidence:
no sustained run and no crash campaign were performed, no gate or numeric threshold changed, and
`frames_appended` is observational and a lower bound, not M-18 certification.

**Revision 10 (2026-12-09, pre-run policy consistency correction; no numeric change).** Reconciled
this policy with the implemented reset handoff and suppression semantics, and with the machine
policy in `EVALUATION_GATES.json`. A RESTART is suppressed only when the WAL-header salt generation
is unchanged **and** the live cycle gained no frames; an unknown or older generation never
suppresses, same-generation appends rearm the attempt, and a successful TRUNCATE clears the
watermark. The handoff that precedes an attempt is one bounded writer gap limited by the existing
`writer_busy_timeout_ms`, condition-variable based (no polling, no fixed sleep), closed on shutdown,
falling back to the configured busy budget when the writer does not park, and never waited on by
settlement or reclamation. These semantics were introduced by revision 9 and this revision only
records them; no approved numeric threshold or condition is changed. `frames_appended` is an
observational lower bound only, not a pass criterion and not M-18 certification, and the reset-count
inequality remains unproven until sustained validation establishes it. The canonical warmup remains
**30 s**; a newer preregistration that requires a **longer** warmup is obeyed, and the prior fixed
60 s harness floor was an implementation/policy mismatch, not a policy change. The core
configuration now carries the 128 MiB completion / 640 MiB total reserve, but M-16 remains
**unverified**: no bounded outstanding-work cost model has been computed, configuration is not
proof, and no computed bound is claimed. No gate is passed, and no freeze, campaign approval, or
acceptance is implied.

**Correction note (Revision 11).** The `frames_appended` "lower bound" wording in Revisions 9 and
10 is superseded and is retained only as history. Fresh review showed that `frames_appended` is an
observational estimate that may **over- or undercount**: a missing generation can cause repeated
additions, and header sampling races can pair an old frame count with a new salt. It is not a
guaranteed lower bound and cannot certify M-18 by itself; see Revision 11 and CL-10.

**Revision 11 (2026-12-09, pre-run evidence clarification; no numeric change).** Corrects the
`frames_appended` characterization above without deleting it. The reset-count inequality is not
established by the current observation; it requires an **exact producer** of appended
frames/logical WAL bytes or a **separately certified conservative lower bound**. For the physical
ceiling, a sampled peak below `physical_wal_max_bytes_lte` is **insufficient** to certify the peak,
because an unobserved sample could be higher; a sampled value above the ceiling proves a violation.
The fixed ceiling, all policy gates, approved thresholds, prior revisions and prior evidence are
unchanged, and no gate pass, freeze, campaign approval, or acceptance is asserted.

This policy replaces the draft defaults (250 ms PASSIVE, physical soft 16 MiB, physical hard
128 MiB, RESTART at soft). Those defaults were wrong for three reasons: they used **physical WAL
file size** as a backlog signal even though SQLite reuses the file; they issued **RESTART on every
soft crossing**, which blocks writers and readers and adds avoidable tail latency; and they had no
hysteresis, no bounded escalation budget, and no admission backpressure tied to logical backlog.

---

## 1. Decision and contract boundaries

1. **Engine:** SQLite WAL, `synchronous=NORMAL`, exactly one writer connection, exactly one
   checkpoint connection on its own thread.
2. **No custom engine.** Stage 0.5 remains a no-go for custom storage. A configuration-level
   checkpoint problem is not evidence for a new engine.
3. **Durability contract:** `synchronous=NORMAL` is consistent and safe from corruption in WAL
   mode, and a committed transaction survives an application crash. It **may roll back after power
   loss or a hard reset**. No power-loss durability is claimed.
4. **Acceptance is local acceptance.** "Accepted" means the local `COMMIT` returned. It is not
   live delivery, not DB-confirmed `Persisted`, and **not end-to-end latency**. Reports must keep
   local acceptance, `Persisted`, and client-observed ack in separate columns and must never
   relabel one as another.
5. **The two-connection design is precisely the WAL-reset bug pattern.** The version gate in §2 is
   therefore hard, not advisory.
6. **Checkpoint precedence.** Once approved, this file is authoritative for checkpoint modes,
   thresholds, backpressure, and reserve behavior. Sibling design documents that still describe the
   old "PASSIVE/RESTART/TRUNCATE escalation" or physical-size triggers describe the pre-repair draft
   and must be reconciled by their owners; they are not a second policy.

---

## 2. Runtime version gate — the WAL-reset corruption fix

Official facts, checked before writing this policy:

- SQLite's WAL documentation, "The WAL-Reset Bug": the bug is likely present in **all versions
  from 3.7.0 (2010-07-21) through 3.51.2 (2026-01-09)** and is **fixed in 3.51.3 (2026-03-13)**
  and later. Backports exist for 3.44.6 and 3.50.7.
- The bug affects WAL databases with **two or more connections on the same file**, in separate
  threads or processes, **writing or checkpointing at the same instant**. That is this design.
- The mechanism includes a checkpoint racing a WAL reset and a subsequent checkpoint skipping
  frames, which corrupts the database. It is a tight data race and was not reproduced organically.

Mandatory version rules:

| Rule | Requirement |
|---|---|
| V1 | Runtime SQLite from the **bundled** build must be `>= 3.51.3`, checked numerically from the process, not from a host `sqlite3` binary. |
| V2 | Both the writer and the checkpoint connection must come from the same bundled library and report the same `sqlite_version()` / `sqlite_source_id()`. |
| V3 | A backport build (for example 3.44.6 or 3.50.7) does **not** satisfy this order as written, because the numeric gate rejects it. Accepting a backport requires a new owner-approved policy, not a silent exception. |
| V4 | The run manifest records `sqlite_version()`, `sqlite_source_id()`, `PRAGMA compile_options`, the `libsqlite3-sys` version, and the `Cargo.lock` digest. |

**Current evidence (read-only, no benchmark run).** `sqlite-journal/Cargo.lock` pins
`rusqlite 0.41.1` and `libsqlite3-sys 0.39.1`; the built bindings and both release binaries report
**SQLite 3.54.1** (`SQLITE_VERSION_NUMBER = 3054001`, strings in `target/release/bench` and
`target/release/crash_oracle`). 3.54.1 is above the 3.51.3 floor, so the current build satisfies
V1/V2. This is build-artifact evidence, not a host `sqlite3` claim.
`src/config.rs` already enforces `MIN_SQLITE_VERSION = 3_051_003` via
`rusqlite::version_number()`, and `apply_pragmas` verifies `journal_mode=wal` and
`synchronous=1`; keep both checks.

---

## 3. Six quantities that must never be conflated

Every checkpoint decision, metric, and dashboard field is one of these, with its unit:

| ID | Quantity | Definition | Correct use |
|---|---|---|---|
| Q1 | **Physical WAL bytes** | `stat` size of `db-wal` | Diagnostic high-water only. **Not backlog and not a trigger.** SQLite reuses the file after reset; a 128 MiB file can hold zero uncheckpointed frames. |
| Q2 | **Log frames** | second column of `PRAGMA wal_checkpoint(...)` | Frames currently in the WAL log. |
| Q2b | **Logical WAL bytes** | `log_frames * page_size` | The soft/hard reset/truncate threshold. This is **not** the file size. |
| Q3 | **Uncheckpointed / backlog** | `log_frames - checkpointed_frames` from a `PASSIVE` call | The real checkpoint backlog. Convert to bytes as `backlog_frames * page_size`. |
| Q4 | **Reusable space** | `physical_bytes - (log_frames * page_size)` (approximately) | Headroom before the file must grow; it does **not** mean the space is free on disk. |
| Q5 | **Main DB bytes** | `stat` size of the database file | Monotonic identity/DB growth; never reclaimed by checkpointing. |
| Q6 | **Retained envelope bytes** | `SUM(payload_bytes) WHERE envelope IS NOT NULL`; **all** retained states, including admitted, persisted-not-published, published-not-reclaimed, and quarantined | Bounded by the configured storage cap/reclamation; quarantine may be reported separately but is never excluded. |
| Q7 | **Total filesystem bytes** | DB + WAL + SHM (+ directory artifacts) | Capacity cap and free-space checks. |
| Q8 | **Free filesystem bytes** | `statvfs` available bytes | Reserve enforcement. Failure to measure is **fail closed**. |

`journal_size_limit` is **not** an active WAL hard cap. Official semantics: in WAL mode the WAL is
not truncated after a checkpoint; SQLite reuses it. `journal_size_limit` only truncates the file
when a transaction commits or a WAL resets and the file is larger than the limit. A growing,
active WAL can exceed the limit until the next checkpoint/reset. Treat it as a **reclamation hint**,
not a bound.

---

## 4. Checkpoint policy (normal path)

The normal continuous-write path is **PASSIVE plus controlled physical reset**. PASSIVE is driven by
logical backlog (Q3); physical WAL size (Q1) drives reset/truncate, not backlog. Stronger modes are
bounded, observable, and only used when a reset is necessary.

### 4.1 Proposed defaults (frozen per campaign)

These are proposals for campaign `ACC-2026-12-08-001`; they are hashed before the run and are not
edited after observed numbers. Page size is 4096 bytes.

| Knob | Proposed value | Notes |
|---|---:|---|
| PASSIVE cadence, backlog > 0 | 100 ms | Bounded wake; no busy wait. |
| PASSIVE cadence, idle | 500 ms | Cheap probe; may be 1 s. |
| Soft backlog | 8 MiB (2048 frames) | Triggers an immediate PASSIVE between cadence ticks. |
| Hard backlog | 64 MiB (16 384 frames) | Admission pause begins; not a discard. |
| Resume backlog | 32 MiB | Hysteresis before admissions resume. |
| Logical WAL soft (`physical_soft`) | 64 MiB | `log_frames * page_size`; after a **complete** PASSIVE triggers one RESTART per WAL cycle. File high-water is diagnostic only. |
| Logical WAL hard (`physical_hard`) | 256 MiB | `log_frames * page_size` + reset starvation; one bounded TRUNCATE. File high-water never triggers. |
| `journal_size_limit` | 64 MiB | Requested truncation at commit/reset; still **not** an active cap. |
| Checkpoint busy timeout | 100 ms | Short, bounded. PASSIVE ignores it; FULL/RESTART/TRUNCATE use it. |
| Writer busy timeout | 50 ms | Two attempts maximum, then typed backpressure. |
| FULL escalation | ≤ 1 per 10 s | Only under sustained logical starvation, bounded busy wait. |
| RESTART | 1 per WAL cycle, after complete PASSIVE | Logical-soft reset; suppressed only on an unchanged salt generation with no live-cycle frame growth; same-generation appends rearm; busy retried next cadence. |
| Cadence/event retention | ring of 20 000 events | Prevents unbounded harness memory. |

### 4.2 Rules

- **P1 — PASSIVE is the normal checkpoint path.** It checkpoints as much as it can without waiting
  for readers or writers and never invokes the busy handler. It may leave work behind; that is
  expected.
- **P2 — Backlog, logical WAL bytes, and file size have different jobs.** Soft/hard backlog are
  `(log - done) * page_size` and drive checkpoint work. **Logical WAL bytes** are
  `log_frames * page_size` and drive reset/truncate. Physical file size is diagnostic high-water
  only. A reused large WAL with zero backlog is healthy; a completed PASSIVE does **not** by itself
  reset the WAL.
- **P3 — Logical soft is a controlled reset trigger.** When a PASSIVE is complete (`busy=0`,
  `done>=log`) and `log_frames * page_size >= physical_soft` (64 MiB), issue **one** RESTART with
  the 100 ms checkpoint busy timeout. RESTART is one per WAL cycle; WAL-header salt generation
  suppresses a repeat only when the generation is unchanged **and** the live cycle gained no frames.
  An unknown or older generation never suppresses, and same-generation appends rearm the attempt.
  Before the attempt the checkpoint asks the local writer for one bounded gap (`ResetHandoff`); that
  wait is limited by `writer_busy_timeout_ms`, is condition-variable based (no polling, no fixed
  sleep), is closed on shutdown, and is never waited on by settlement or reclamation. An external
  reader or writer still produces an honest Busy. Do not restart on backlog soft alone or on file
  high-water alone. A busy RESTART increments `reset_busy` and retries on the next
  cadence. Reset may briefly stall the writer/readers; that stall is measured in the checkpoint p99
  cohort, not assumed free.
- **P4 — Logical hard is an emergency truncate trigger.** When
  `log_frames * page_size >= physical_hard` (256 MiB) and reset starvation has persisted for at
  least `full_escalation_starvation` (1 s), attempt **one** bounded TRUNCATE with the 100 ms busy
  timeout. A busy TRUNCATE increments `truncate_busy`; persistent inability latches physical pressure
  and admissions fail with typed retryable `WalPressure` until a reset succeeds and clears it. A
  retained physical file high-water below the logical hard threshold must **not** reject admission.
  There is no retry storm.
- **P5 — TRUNCATE is still not a routine load action.** It blocks readers and truncates the file.
  It is used for the bounded physical-hard emergency above, graceful shutdown, or explicit operator
  action. Never issue it repeatedly while the writer is admitting.
- **P6 — FULL only as a logical starvation escape.** Escalate only when backlog ≥ hard and
  `done < log` persisted for ≥ 1 s, at most once per 10 s, with a 100 ms busy timeout and
  exponential backoff (100 → 200 → 400 → 800 ms, cap 2 s). FULL blocks new writers, so it is rare
  and observable. Admissions are already paused at logical hard; FULL must not be used to "catch up"
  under normal load.
- **P7 — No unconditional stronger checkpoints.** There is no restart on logical soft alone and no
  truncate without physical hard plus reset starvation. The controlled physical triggers above are
  required, counted, and reported per run.
- **P8 — Bound the event stream.** The harness and worker keep a fixed-size ring and aggregate
  counters; a 30-minute run must not grow memory with checkpoint count.
- **P9 — One checkpoint connection.** The checkpoint thread opens its own connection, applies the
  same per-connection pragmas (`journal_mode=WAL`, `synchronous=NORMAL`,
  `wal_autocheckpoint=0`, `journal_size_limit`, `busy_timeout`, `cache_size`, `mmap_size=0`), and
  uses a short busy timeout. It must not become a second writer.
- **P10 — `wal_autocheckpoint=0` on both connections.** SQLite's automatic 1000-page checkpoint is
  disabled because it is unscheduled and was the measured tail-latency source. If the explicit
  policy is abandoned, re-enable it deliberately and re-run the gates; do not mix.

PASSIVE reduces backlog and, when it completes, syncs the DB file in the checkpoint thread. It does
**not** necessarily reset or truncate the WAL under continuous writes: the aborted baseline showed
a completed PASSIVE with the WAL continuing to grow to the 8 GiB cap. The controlled physical
RESTART/TRUNCATE triggers above are therefore required to bound the WAL file; their stalls are part
of the measured checkpoint cost. At `NORMAL`, the writer does not fsync per commit; the checkpoint
thread absorbs the sync.

---

## 5. Reader starvation and admission backpressure

Official behavior: a checkpoint can reset the WAL only if no other connection is using it. A
long-lived read transaction prevents reset. PASSIVE does as much as it can and returns; it does
**not** invoke the busy handler and usually returns `busy = 0` even when it could not finish.

Therefore:

- **S1 — Starvation is `done < log`, not `busy != 0`.** `busy` is typically 0 for PASSIVE. A
  detector that counts only `busy` will report zero starvation while the WAL grows. Count
  consecutive `done < log` passes and the time since the last complete PASSIVE.
- **S2 — Ordinary read transactions are short.** Production readers must finish within **100 ms**,
  must not perform network I/O, and must not hold a snapshot across an await or RPC. Use
  `query_only` where possible.
- **S3 — Deliberate long readers are tests only.** The acceptance campaign includes 5 s and 30 s
  reader holds to exercise starvation. They are labeled test conditions, never a production
  pattern.
- **S4 — Hard backlog or physical-pressure latch pauses admission; it never discards accepted work.**
  Pause new admissions when logical backlog ≥ hard, when the next admission would take
  `free_after_admit` below `reserve + overshoot`, when the configured total-storage cap would be
  crossed, or when storage cannot be measured. A physical file high-water below the logical hard
  threshold must **not** reject admission, even if it is large; the physical-pressure latch applies
  only when logical WAL bytes have crossed hard and bounded reset attempts have failed, and clears
  on reset success. Paused admissions receive a **typed retryable `WalPressure` or backpressure**
  response. Accepted-but-unsettled rows keep their payload and completion path.
- **S5 — Completion has reserved space and is never blocked by admission pause.** The disk reserve
  in §6 covers settlement batches, WAL growth for those commits, and safety headroom.
- **S6 — Writer busy budget is short.** On `SQLITE_BUSY`/`SQLITE_LOCKED`, retry at most twice with
  millisecond-scale backoff, then return typed backpressure. Never sleep for seconds behind a
  reader; never busy-wait in a Tokio worker.
- **S7 — Hard deadlines are admission control, not data loss.** A producer that misses its deadline
  is rejected or retried externally. The journal does not cancel an accepted admission or delete a
  pending payload because a latency deadline expired.
- **S8 — Recovery from starvation is measured.** After the long reader ends, backlog must fall
  below the resume threshold within a preregistered drain window; the drain time and the late
  arrivals are reported, not hidden by ending the measurement at the reader's release.

---

## 6. Disk reserve, overshoot, and fail-closed checks

The reserve exists so accepted work can be completed while admission is stopped. It is **not**
admission space.

Proposed baseline (campaign-frozen, pending core cost-model verification):

```text
outstanding_charge = outstanding_count * (fixed_metadata + page_amplification)
                     # not raw payload only; quarantine is not free until complete
outstanding_work_reserve_candidate = 64 MiB
completion_batch_budget            = 32 MiB
completion_reserve_slack           = 32 MiB
completion_reserve_prereg          = 128 MiB
safety_reserve                     = max(512 MiB, 1% of provisioned capacity)
reserve                            = 640 MiB preregistered; 528 MiB absolute floor
safety_floor                       = safety_reserve
```

A single completion batch is **not** the bound. The reserve must cover the bounded set of
accepted-but-unsettled work, not one batch. Resource review reproduced why: 50,000 × 500 B settle
WAL was 34.9 MiB; 5,000 × 16 KiB settle was 78.4 MiB; the pending cap can be up to 8 GiB. The
outstanding-work charge includes fixed metadata and page amplification, is charged from acceptance,
is never freed for quarantine until completion, and is retained until proof or reclamation.

The 128 MiB completion reserve is a pre-freeze safety proposal:
`64 MiB outstanding-work candidate + 32 MiB completion batch + 32 MiB slack`. The exact cost model
is **pending core verification**. If the core cannot establish the bound, M-16 fails; the bound is
not hidden or assumed. The 528 MiB total remains an absolute floor.

This is not a claim that completion always succeeds. Other disk consumers, filesystem failure and
power loss are outside the reserve's assumptions. On a typed full condition, accepted work is
retained and retryable after space resumes; it is never discarded.

**Pre-freeze implementation check.** The core config now carries the 128 MiB completion / 640 MiB
total reserve, so it matches the preregistered values. That configuration is **not** proof: the
bounded outstanding-work cost model is still unverified (M-16), no computed bound is claimed, and
the retained-envelope/outstanding-charge coupling must still be validated before acceptance.
Setting the configured values does not establish the model, and a configuration match alone does
not make the run valid. This is an implementation-match check, not a numeric relaxation.

Admission requires:

```text
free_after_admit >= reserve + overshoot
```

`overshoot` is the maximum bytes that can be committed between two storage checks, and it must
include **all** of:

```text
overshoot = (storage_check_interval + 1) * MAX_ADMIT_BYTES
          + writer_queue_depth              * MAX_ADMIT_BYTES
          + in_flight_completion_bytes
          + checkpoint_frames_per_slice      * page_size
          + WAL/SHM metadata slack
```

Concrete constraints for the campaign: `storage_check_interval <= 256`, `writer_queue_depth <=
1024`, and a conservative per-admission bound `MAX_ADMIT_BYTES = 16,710 B` taken from the SQLite
row/content limit plus overhead. This is an **admission** bound, not a custom completion frame; it
must be checked against SQLite page/WAL accounting before freeze. The resulting overshoot must be
**≤ 64 MiB** and is recorded. The existing 8,192-entry bench channel alone allows ~137 MiB of
queued frames and must not be used as the reserve basis.

Rules:

- **D1 — `statvfs` failure is fail closed.** `free_disk_bytes` returning 0 on error must become a
  typed `StorageUnknown` and reject admission (or stop the run), not be treated as "0 means skip
  the check". The current `free != 0 && free < reserve` shape is fail-open and must be corrected.
- **D2 — Measure free space on the database's filesystem**, not blindly on the process CWD; resolve
  the path's actual mount and record it.
- **D3 — `max_storage_bytes` counts DB + WAL + SHM + required directory artifacts.** The WAL
  high-water counts against capacity even when reusable; reusable is not free.
- **D4 — Capacity rejection is documented.** At a fixed disk, monotonically growing identity rows
  make eventual rejection unavoidable. Reject new identities/admissions with a typed capacity
  error before any partial write; never delete accepted data to make room.
- **D5 — No silent discard.** Disk pressure, WAL pressure, backpressure, and busy are distinct
  typed outcomes in metrics.

---

## 7. Identity DB growth versus reclaimable payload

Reclamation removes **published payload bytes only** after publication proof. It does not remove
identity rows, stream counters, or the authority row. Quarantined and persisted-not-published
envelopes remain in the retained-envelope bound.

- **I1 — Retained envelope bytes are bounded** by the configured storage cap and the reclaim batch;
  the definition is `SUM(payload_bytes) WHERE envelope IS NOT NULL`, including quarantined and
  persisted-not-published rows. Failing to reclaim published payload is a defect; excluding
  quarantine from the bound is also a defect.
- **I2 — The identity DB is not bounded at fixed disk.** Each new identity adds a row. The design
  must publish a capacity model (`identities × per-row bytes`, plus indexes and pages) and reject
  at the cap. "The database stays bounded" is not a supported claim.
- **I3 — Balanced reclamation is measured as an equilibrium**: under a steady identity arrival
  rate, retained envelope bytes and WAL backlog stay below thresholds while DB growth tracks the identity
  rate. Total DB size will grow; that is expected.
- **I4 — Known-key admission may continue at the identity cap** if the key resolves exactly and the
  pending/disk budget allows; a **new** identity is rejected with a typed capacity error. Never
  evict an un-mirrored, pending, quarantined, or imported binding.
- **I5 — Growth slope and rejection point are explicit.** Measure main-DB bytes at 100,000 and
  1,000,000 retained identities under steady-state reclaim:

  ```text
  slope = (db_bytes(1_000_000) - db_bytes(100_000)) / (1_000_000 - 100_000)
  N_reject = floor((usable_capacity - reserve - non_identity_bytes) / slope)
  ```

  Report `slope` (provisional target ≤ 2048 B/identity), the provisioned capacity, and
  `N_reject`. A forced-cap cell must reach `N_reject` (or the configured identity cap, whichever is
  lower) and show a typed rejection **before** the reserve is breached.
- **I6 — No total-forever bound.** No mandatory gate requires identities, main-DB bytes, or total
  filesystem bytes to be bounded forever. Indefinite identity retention is allowed; the mandatory
  requirement is that the finite-capacity endpoint is computed, exercised, typed, and preserves
  known-key lookup without eviction.

---

## 8. Acceptance campaign protocol

### 8.1 Rate and duration

- **Required offered rate:** **1000 admissions/s**. This is the user mandate for the campaign; it
  is **not** an owner-approved design target beyond 1000/s. Any higher rate needs separate owner
  approval.
- **Warmup:** 30 s canonical, excluded from percentiles. A newer preregistration may require a
  **longer** warmup, in which case the stricter value is obeyed; the prior fixed 60 s harness floor
  was an implementation/policy mismatch and is not a changed policy value.
- **Measurement:** at least **1800 s** (30 min) in one balanced run at the frozen configuration.
- **Config exploration:** if variants are compared, run **3 short repetitions** (for example
  120–300 s), interleaved and randomized, and use them only to choose the variant. They are
  **diagnostic**, not acceptance. Freeze the chosen configuration, hash it, then run the 1800 s
  acceptance cell.
- **Fresh state:** new database directory per cell; no reuse of a previous cell's WAL/SHM. Record
  host load, CPU governor, filesystem, kernel, and toolchain before and after.

### 8.2 Workload

The acceptance cell must include, in the same run or in preregistered companion cells:

1. ordinary traffic at 1000/s with the frozen payload mix and 2% duplicate retries, plus a separate
   **heavy-duplicate** cell at 20% duplicates (the duplicate path still commits a read transaction);
2. ordinary short readers (≤100 ms), plus deliberate 5 s and 30 s reader holds;
3. completion batches (record batch size and cadence) and a no-reclaim control;
4. backlog injection (reader stall long enough to cross soft and hard) followed by drain;
5. disk-pressure cell (fill to reserve, verify typed rejection and completion survival);
6. recovery cell with **1,000,000 identities**, measuring open/recovery time and RSS, and proving
   that recovery does not build a full in-RAM identity index.

### 8.3 Measurement rules

- **Open loop.** Every send has an absolute intended time. Record `intended → enqueued` (schedule
  slip), `enqueued → start` (queue), and `start → commit` separately. Do not use closed-loop
  "send after ack" pacing.
- **Latency is local admission latency**, `commit_returned - intended`, reported as p50/p95/p99,
  max, and per-1 s window p99/max. Do not call it end-to-end.
- **Checkpoint cohort separation.** Partition admissions by whether their commit interval overlaps
  a non-idle checkpoint event. Report p50/p95/p99/max for **checkpoint-overlap** and **outside**
  cohorts separately, plus per-1 s worst window and the maximum. A checkpoint cohort that is worse
  than the outside cohort by more than the provisional margin fails the latency gate.
- **Per-checkpoint distribution.** For every checkpoint event in the 1800 s cell, report mode,
  duration p50/p95/p99/max, `busy`, `log`, `done`, backlog bytes after the call, and physical bytes.
  Report aggregate distributions, not only the worst event.
- **Reset stalls are measured, not assumed free.** RESTART/TRUNCATE events can briefly stall the
  writer and readers. They must appear in the checkpoint-overlap cohort and the per-checkpoint p99,
  with `reset_attempts`, `reset_ok`, `reset_busy`, `truncate_attempts`, `truncate_ok`,
  `truncate_busy` and `physical_pressure_passes` reported. Event fields must expose
  `reset_attempted`, `reset_ok`, `reset_busy`, `truncate_attempted`, `truncate_ok`,
  `truncate_busy` and `physical_pressure`; the worker exposes `physical_pressure` and `is_alive`.
  Report total resets and require **reset count ≤ ceil(logical WAL bytes written / 64 MiB) + 2**,
  with no repeated reset on an unchanged WAL salt generation. Reset is not a per-pass action.
  Do not exclude reset events from the latency distribution as "not admission work".
- **Per-window completeness.** The sustained cell must contain exactly one 1 s window for every
  second of the 1800 s measurement (1800 windows). Missing or empty windows invalidate the
  measurement; do not drop a window because it is slow.
- **Harness memory limit.** The harness must stream raw samples and use bounded histograms or
  sketches; it must not retain every sample in multiple `Vec`s or scan all checkpoint events per
  sample. Harness peak RSS is reported separately and must be **≤ 262,144 KiB**. The journal's RSS
  gate is meaningless if the harness itself is the memory consumer.
- **Maintenance interference cohort.** Reclaim, identity-status projection and incremental vacuum
  are measured as separate writer-side cohorts, not hidden in aggregate admission latency. Report
  each operation's duration p50/p95/p99/max, admission latency during it, incremental-vacuum pages,
  and a maintenance-disabled control. No maintenance work may run inside an admission transaction.
- **Shutdown wait.** Measure admission drain, checkpoint busy wait, worker join and total shutdown
  wait against the documented 500 ms deadline. A docs claim of bounded shutdown without this
  measurement is not evidence; any measured overrun fails M-15.
- **Late drain.** After the measurement window, stop offering and drain the queue. Record drain
  duration, the number of late completions, and their latency; do not end the clock at the last
  send and hide backlog.
- **Throughput** is accepted/offered over the measured window, with typed rejections broken out by
  reason (busy, backpressure, capacity, invalid). It is not "capacity".
- **CPU** is CPU seconds per second and microseconds per accepted admission, from cgroup/`/proc`,
  not ticks-as-percent. **RSS** is peak `VmHWM` in KiB, sampled at 1 Hz, with the harness's own
  memory reported separately. **Storage** is per-file before/after plus WAL high-water, disposable
  WAL/SHM bytes, and retained envelope bytes.
- **Recovery** reports time-to-open, time-to-first-admission, and full-count completion
  separately; a fast listener is not a full replay.

---

## 9. Gates

`EVALUATION_GATES.json` is authoritative for the machine-readable list. Summary:

**Mandatory (any failure stops the campaign; no integration):**

- M-01 bundled runtime `>= 3.51.3`, both connections, same source id.
- M-02 zero crash-oracle violations, with the strong oracle in §10.
- M-03 zero second canonical identities for one client key; zero torn-record exposures.
- M-04 zero accepted admissions without a durable `COMMIT`; zero `Persisted` without DB proof.
  Only a **successful `COMMIT`** is a new acceptance. An ambiguous commit error read back through a
  successful read transaction may resolve to a duplicate; that retry resolution is not a
  failed-commit acceptance and must not be counted as one.
- M-05 zero untyped rejections; every rejection is one of the documented typed reasons.
- M-06 reserve never breached beyond the preregistered overshoot; `statvfs` failure fails closed.
- M-07 WAL backlog bounded (`max <= hard + overshoot`); no RESTART on **logical** soft alone; no
  TRUNCATE without physical hard plus reset starvation; FULL escalations within the frequency
  budget; reset stalls reported in the checkpoint p99 cohort. Permitted physical-soft RESTARTs and
  bounded physical-hard TRUNCATEs are not violations.
- M-08 long-reader drain completes within the preregistered window; no accepted data discarded.
- M-09 1M-identity recovery does not build an O(N) in-RAM identity index or materialized identity
  table; bounded cache warming and normal page-cache growth are permitted. The numeric RSS budget is
  P-05, not this structural gate.
- M-10 retained envelope accounting: `SUM(payload_bytes) WHERE envelope IS NOT NULL` for all
  retained states, including quarantined and persisted-not-published; quarantine may be reported
  separately but is never excluded. All non-NULL bytes are included and the bound is transactional;
  the capacity model and typed identity-cap rejection are documented and exercised. No mandatory
  gate requires the total identity DB to be bounded forever.
- M-11 completion and reclaim correctness: zero missing completion proofs, zero reclaims before
  published proof, zero **unproven or still-needed** payload bytes lost after reclaim, zero identity
  rows removed by reclaim, zero duplicate-resettle conflicts, zero crash failures during
  completion/reclaim, zero discarded quarantined payloads. Intentional deletion of payload that is
  proven reclaimable/published is not a violation.
- M-12 sustained measurement integrity: 1800 s, 1 s windows, 1800 windows, zero missing, per-
  checkpoint distribution/backlog/busy reported, late drain measured, harness RSS ≤262,144 KiB,
  streamed samples, O(n+m) event handling. The checkpoint cohort target is ≥1000 samples, but an
  ultra-fast checkpoint that cannot reach it is marked **incomplete measurement**, never forced to
  1000 with artificial stalls; a preregistered duration-independent supplemental count may be used.
  Do not change the 1000 threshold after observing the run.
- M-13 finite-capacity projection: growth slope measured 100k→1M identities, `N_reject` computed
  from the measured slope and provisioned capacity, typed rejection before reserve breach, known
  keys resolve at cap, no eviction, and no total-forever bound.
- M-14 maintenance interference cohort: reclaim, identity-status projection and incremental vacuum
  are measured as **separate** writer-side cohorts, with admission latency during each operation,
  operation p50/p95/p99/max, incremental-vacuum pages, a maintenance-disabled control, and no
  maintenance work hidden inside an admission transaction or inside ordinary admission latency.
- M-15 bounded shutdown: admission drain, checkpoint busy wait, worker join and total shutdown wait
  are reported and compared against the documented bound. The preregistered shutdown deadline is
  500 ms; exceeding it, or finding a docs assertion that does not match the measurement, fails the
  gate.
- M-16 outstanding-work cost bound: the reserve covers a bounded accepted-unsettled set, not one
  completion batch. The charge includes fixed metadata and page amplification (not raw payload),
  quarantine is not free until complete, and charges are retained until proof/reclamation. The
  128 MiB completion proposal is `64 MiB outstanding + 32 MiB batch + 32 MiB slack`; exact model is
  pending core verification. If the bound cannot be established, **M-16 fails**. Config must
  validate the retained-envelope/outstanding-charge coupling; candidate finite caps are 8 GiB and
  3M identities.
- M-17 structural query-plan validation: inspect `EXPLAIN QUERY PLAN` for maintain, reclaim and
  transitional status updates at 1M identities; require no full scan and the status/stream-watermark
  indexes before the 30-minute run. Observed 700 ms maintain and 68 ms reclaim are descriptive
  baselines, not pass thresholds.
- M-18 logical WAL reset bound: sustained validation must prove max **physical file** WAL
  ≤ `physical_hard` (256 MiB) + 8 MiB margin = **276,824,064 B** as a diagnostic ceiling, while the
  **triggers** use logical WAL bytes (`log_frames * page_size`): logical soft 64 MiB for one RESTART
  per WAL cycle, logical hard 256 MiB plus starvation for one bounded TRUNCATE. Require
  `reset_ok > 0`; zero STORAGE_CAP and zero WalPressure rejects in the healthy balanced workload;
  physical-pressure passes only when live reset was impossible; a retained file high-water below
  logical hard must not reject admission; reset count ≤ `ceil(logical WAL bytes written / 64 MiB) +
  2`; no repeated reset on an unchanged WAL salt generation **with no live-cycle frame growth**
  (same-generation appends rearm; an unknown or older generation never suppresses); a RESTART is
  preceded by one bounded `ResetHandoff` gap limited by `writer_busy_timeout_ms`, and settlement or
  reclamation never waits on it; reset throughput is not per-pass; `reset_attempts/ok/busy`,
  `truncate_attempts/ok/busy`, and `physical_pressure_passes` reported; reset stalls in checkpoint
  p99. `frames_appended` is an observational estimate that may over- or undercount (a missing
  generation can cause repeated additions, and header sampling races can pair an old frame count
  with a new salt), so it is not a guaranteed lower bound, is not a pass criterion, and cannot
  certify this gate. The reset-count inequality can be established only by an exact producer or a
  separately certified conservative lower bound. For the physical ceiling, a sampled peak below
  `physical_wal_max_bytes_lte` is insufficient to certify the peak, while a sampled value above it
  proves a violation. The reset-count inequality remains a **requirement whose proof is still
  missing**; no sustained run has established it. `journal_size_limit` remains a hint. Post-patch
  validation is pending; the aborted baseline is not acceptance and no gate is passed.

**Provisional (engineering assessments; report met/missed; not owner product guarantees):**

- P-01 admission p50 < 0.5 ms, p95 < 1 ms, p99 < 2 ms at 1000/s.
- P-02 checkpoint cohort: overlap p99 ≤ outside p99 + 1 ms; every 1 s window p99 ≤ 2 ms; max
  sample ≤ 20 ms; per-checkpoint distribution reported over 1800 s.
- P-03 throughput: **successful resolve** (novel accepted plus duplicate resolves) ≥ 99.5% of
  offered. Duplicates count as successes and are reported separately from novel throughput: with
  the fixture's 2% retries, 980 novel/s is not a 99.5% failure.
- P-04 CPU ≤ 0.5 core and ≤ 300 µs per accepted admission, with bounded scaling. Writer-only CPU,
  producer-harness CPU, and oracle CPU are reported separately; no subtraction or adjustment may
  hide harness/oracle overhead.
- P-05 RSS ≤ 160 MiB at 1M identities; growth from 10k to 1M ≤ 64 MiB.
- P-06 storage: identity DB growth slope ≤ 2 KiB/identity (measured 100k→1M); WAL high-water
  ≤ 256 MiB; **retained envelope bytes** ≤ 64 MiB using `SUM(payload_bytes) WHERE envelope IS NOT
  NULL` (quarantined and persisted-not-published included; quarantine may be reported separately); total
  filesystem ≤ provisioned; `N_reject` reported.
- P-07 1M-identity recovery ≤ 30 s (time-to-open and first admit reported separately).
- P-08 late drain ≤ 5 s and schedule-slip p99 ≤ 1 ms. Per-1 s bounds are strict: any host-noise
  miss is retained and reported, never trimmed, reclassified, or replaced by a better window.

A provisional result is reported **met/missed** as an engineering assessment. It is not an owner
product guarantee, cannot be recast as full acceptance, and mandatory-only pass is not full
acceptance. Owner product approval remains separate. A failure is still reported; it is not
silently relaxed.

**Campaign pass condition.** **Mandatory acceptance** requires all of M-01…M-18 on the frozen
artifact: M-02 has zero UUID mismatches, zero payload-byte mismatches, and zero missing completion
proofs; M-10/P-06 use the all-envelope retained-bytes definition; M-11 has zero completion/reclaim
violations; M-12 has 1800 present 1 s windows, the checkpoint cohort either ≥1000 samples or
explicitly marked incomplete (never forced with stalls), and harness RSS ≤262,144 KiB; M-14 reports
separate maintenance cohorts; M-15 shutdown is within 500 ms; M-16 establishes the bounded
outstanding-work cost model or fails; M-17 validates the maintain/reclaim query plans before the
30-minute run; M-18 proves the physical WAL bound and reset success after the patch; and
implementation matches the frozen artifact. **Full acceptance is not implied by mandatory-only.**
P-01…P-08 are reported **met/missed** as provisional engineering assessments, not as owner product
guarantees. A material P-01/P-02 latency failure blocks Phase D even if the metric is reported
rather than treated as a pass/fail gate; report-only is not a waiver. Storage acceptance is not
integrated production readiness (see §16). Any mandatory failure stops the campaign and triggers
investigation, not integration.

---

## 10. Strong crash oracle

The oracle runs in a separate parent process and records, for every acknowledged admission:

- the exact client key and the canonical `server_message_id` (UUID bytes);
- the **full payload** (bytes, length, and SHA-256) or a digest that is verified by re-reading the
  stored bytes;
- the completion state (`ADMITTED`/`PERSISTED`/`PUBLISHED`) and whether publication proof exists.

The audit must compare the recovered row's **full payload bytes** (not only a fingerprint), the
canonical UUID, the exact scope identity, and the completion state. Every violation invalidates the
gate; violations are not averaged away or retried until clean.

Kill coverage:

- deterministic boundary kills are labeled `boundary-exact`;
- random-time/random-offset kills are labeled `boundary-random` and must not be described as
  covering every boundary;
- both are required, but only `boundary-exact` may claim exact boundary coverage;
- the campaign includes checkpoint-hammer runs (a second connection forcing TRUNCATE) to exercise
  WAL reset/reuse, labeled as a stress condition, not the production policy.

The new oracle implementation is designed to record the canonical UUID, full stored payload bytes,
exact scope, stream sequence, canonical timestamp and completion milestones, and to compare them on
reopen. Those strong-oracle claims are **pending fresh independent review and runtime evidence**;
code inspection alone is not certification. The remaining requirement is campaign evidence: run the
strong oracle and retain zero UUID mismatches, zero payload-byte mismatches and zero missing
completion proofs. A fingerprint-only comparison is not sufficient evidence and must not be
described as one.

---

## 11. Provenance, freezing, and immutability

Before the first acceptance measurement, produce and hash a manifest containing:

1. **Configuration bundle** — every policy value in §4, §6, §8, canonical JSON, SHA-256.
2. **Source manifest** — SHA-256 over the actual source tree used to build, **including untracked
   files**. `sqlite-journal/` is untracked in this repository; a Git commit hash of the surrounding
   tree is **not** a source identity for it and must not be used as one.
3. **Binary SHA-256** for the bench, crash oracle, and any harness helper actually executed.
4. **Dependency artifacts** — `Cargo.lock` SHA-256, `rusqlite`/`libsqlite3-sys` versions, bundled
   SQLite `sqlite_source_id()`, and the `sqlite3.c` amalgamation or crate archive digest.
5. **Fixture** — seed, count, payload-size histogram, stream counts, content digest.
6. **Command lines**, toolchain (`rustc -Vv`), target triple, kernel, filesystem, mount, host
   CPU/memory/load before and after, and cgroup CPU for each process.

**Stage 0.5 provenance confidence.** The old source files hash-match the preserved/current files,
but the environment was captured on an old commit with a dirty worktree; binaries were built after
diagnostics and differ, and there is no per-cell binary binding. Stage 0.5 is therefore
**descriptive evidence with limited confidence**, not reproducible acceptance evidence. This does
not reopen the SQLite decision, and no campaign measurements have run.

Freeze the manifest and the gate file before the run. **Do not revise the policy or targets after
observing numbers.** Revision 4 remains the approved candidate threshold basis; revisions 5–10
changed no approved numeric threshold, and no further threshold change is permitted without a lead
request. A failed campaign opens a new campaign with a new ID, a
new frozen hash, and a written rationale; the old result stays as recorded.

---

## 12. Stop rules

- A mandatory gate failure → **stop**. Report the failure, the evidence, and the smallest proposed
  fix. Do **not** auto-integrate, do not relax the gate, and do not switch back to a custom engine.
- A provisional result is reported **met/missed** as an engineering assessment; it is not an owner
  product guarantee and mandatory-only pass is not full acceptance.
- A material P-01/P-02 latency failure blocks Phase D even when the metric is report-only. Report-only
  is not a waiver; a written lead/owner non-materiality decision is required to proceed.
- Missing or non-reproducible provenance → the cell is invalid; re-run it, do not cite it.
- No "production-quality Phase D" until every mandatory gate passes on the frozen configuration and
  no material provisional latency failure stands. A passing prototype or a short diagnostic cell is
  not a production gate.

---

## 13. Read-only review findings and status

These are findings from the earlier read-only review. They are counterexamples to the draft
defaults, not style notes; the status column records what the stable core snapshot has corrected.

**Status basis.** Status is read-only against core source manifest
`e2e47403fc75647975d2af0b5084d2d98ee6810b365e9e9afbf3017fea89a837` (2026-12-08). No tests were run. `corrected` means the cited defect is not present in
that snapshot; `corrected_policy` means the definition/metric is fixed and enforcement is measured
by M-10; `implemented_pending_certification` means code appears to implement the fix but fresh
independent review and runtime evidence are still required; `active` means still requires
implementation or measurement. If the manifest changes,
re-review before citing a status. Corrected rows retain the original defect text as history; the
status column, not the present-tense wording, is authoritative.

**Active pre-acceptance blockers.** These are not closed by the corrected C list:

| ID | Status | Finding | Required |
|---|---|---|---|
| R1 | active | `maintain` performs an O(N) scan at 1M identities; observed 700 ms | Add/verify index plan and transitional status update; structural query-plan validation before 30 min |
| R2 | active | Reclaim at 1M identities; observed 68 ms | Verify index plan; no full scan |
| R3 | active | One completion batch cannot cover unbounded accepted-unsettled work: 50k × 500 B settle WAL 34.9 MiB; 5,000 × 16 KiB settle 78.4 MiB; pending cap up to 8 GiB | Bounded outstanding-work charge/count including fixed metadata and page amplification; 128 MiB completion reserve pending core cost model |
| R4 | active; core patched, post-patch validation pending | Rev7 file-size trigger caused 2,673 RESTARTs/120 s, 60 s p50, 514 s drain; aborted baseline reached 8,235,974,792 B / 1,999,023 frames and 1.09M STORAGE_CAP rejects | Logical-WAL-byte soft/hard triggers, one RESTART per WAL cycle via salt generation, physical high-water diagnostic only, retained high-water below logical hard not rejecting, bounded reset count; validate WAL max and reset_ok |

The corrected C statuses describe the earlier snapshot; they are **not an all-clear**. R1–R4 and
the core cost model remain open before final freeze. The aborted baseline is not acceptance
evidence.

| # | Status | Where | Finding | Required disposition |
|---|---|---|---|
| C1 | corrected | `checkpoint.rs` `run_loop` | Mode is chosen from `stat` WAL bytes: `>= soft` ⇒ RESTART, `>= hard` ⇒ TRUNCATE. After WAL reuse the file stays at high-water, so RESTART/TRUNCATE fire forever with zero backlog. | Drive modes from `log - done`; treat physical size as capacity only. |
| C2 | corrected | `checkpoint.rs` | RESTART on every soft crossing blocks new writers and waits for readers; with a 100 ms busy timeout it returns busy, then repeats every 250 ms. | Remove RESTART from the soft path; require a complete checkpoint + idle/quiesce + ≤1/5 s. |
| C3 | corrected | `checkpoint.rs` | TRUNCATE is issued automatically at 128 MiB, even under load, and blocks readers. | TRUNCATE only on shutdown/operator/idle capacity recovery; pause admissions instead. |
| C4 | corrected | `checkpoint.rs` | Starvation uses `busy != 0 || done < log` for escalation, but `stats.starved` only increments when `busy != 0`. PASSIVE usually returns busy 0, so starvation is undercounted. | Count `done < log` and time-since-complete-PASSIVE in stats and gates. |
| C5 | corrected | `checkpoint.rs` | `stats.resets` is inferred from `wal_bytes_after < 64 KiB` after RESTART/TRUNCATE. RESTART does not truncate, so a normal reset is missed; a TRUNCATE always counts. | Detect reset by WAL header salt/`done == log` + restart, or count only TRUNCATE; do not infer from size. |
| C6 | corrected | `checkpoint.rs` events | `wal_bytes_after` and `max_wal_bytes` are physical high-water, not backlog. Dashboards will show a "full WAL" while `log - done == 0`. | Record `log_frames`, `done`, backlog bytes, and physical bytes as separate fields. |
| C7 | corrected | `checkpoint.rs` | Events are an unbounded `Vec`; `events()` clones the whole vector. At a fast cadence a 30-minute run grows memory and the final clone spikes RSS. | Fixed ring + aggregates; report percentiles from bounded histograms or streamed samples. |
| C8 | corrected | `journal.rs` `check_storage` | `free != 0 && free < reserve` treats `statvfs` failure (0) as "no pressure". | Fail closed with a typed `StorageUnknown`; never skip the check. |
| C9 | corrected | `journal.rs` | Storage is checked every 1024 admissions; the producer channel is 8192 entries (~137 MiB at max frame). Overshoot can blow the reserve. | Bound queue to ≤1024, check every ≤256, include queue/completion/checkpoint terms in the overshoot formula. |
| C10 | corrected | `journal.rs` | `wal_backpressure_bytes` compares the **physical** WAL to 256 MiB. Because the file never shrinks on reuse, once crossed, admission can be rejected forever with zero backlog. | Compare logical backlog (and separately physical capacity), with hysteresis and a resume path. |
| C11 | active | `journal.rs` `maintain` | `incremental_vacuum(128)` and identity-status sync run synchronously on the writer between batches; a 100k-reclaim threshold can create a p99 spike. | Budget maintenance as a measured cohort; move/limit vacuum work, and never let it run inside an admission transaction. |
| C12 | corrected | `journal.rs` `open` | Four `COUNT(*)` scans run before the first admission, including a full scan of `identities` (`WITHOUT ROWID`). At 1M identities this is an O(N) startup cost. | Measure and bound it; consider a maintained counter or `sqlite_stat`-style metadata, but do not claim recovery is constant. |
| C13 | corrected_policy | `journal.rs` | Reclaim only touches `state = 3`; rows stuck in `state = 2` retain payload indefinitely by design. Retained-envelope capacity must include stuck-persisted rows. | Include state 2 in the retained-envelope bound and alert; do not call the payload "bounded" without it. |
| C14 | corrected | `bench.rs` | Samples are accumulated in multiple `Vec`s (samples, latency, queue, during, outside); 1.8M rows at 1000/s × 1800 s is well over 100 MB in the harness. `write_samples` scans every event per sample (O(n·m)). | Stream raw CSV, use histogram/quantile sketches, and pre-sort/merge checkpoint intervals; report harness RSS separately. |
| C15 | corrected | `bench.rs` | Only `enqueued → dequeued` queue time is recorded; `intended → enqueued` schedule slip is not a separate field, so open-loop slip is hidden inside total latency. | Record slip explicitly; report it as a cohort. |
| C16 | corrected | `bench.rs` | `admit_with_retry` sleeps up to 100+200+400+800 µs (plus jitter) inside the measured path and does not separate busy-retry latency. | Record retries and busy time as cohorts; apply the writer busy budget. |
| C17 | corrected | `bench.rs` | `--max-storage-mb` defaults to 0 (no cap), so the capacity-cap path is never exercised. | Add a mandatory disk-pressure cell that crosses reserve and the cap. |
| C18 | implemented_pending_certification | `crash_oracle.rs` | The old Stage 0.5 oracle audited a fingerprint plus exact client/admission scope only; it ignored ACK UUID, full payload bytes and completion flags, and did not check envelope presence. | The new strong oracle claims full UUID/payload/completion/envelope checks, but certification is pending fresh independent review and runtime; retain zero mismatches. |
| C19 | corrected | `crash_oracle.rs` | `disk_reserve_bytes = 0` and the hammer uses unconditional TRUNCATE every 2 ms; that is a WAL-reset stress test, not the production policy. | Keep it as a labeled stress cell; do not cite it as evidence the normal policy is safe. |
| C20 | corrected | `config.rs` / metrics | `journal_size_limit` is set, but no metric separates truncation-at-reset from active growth; the physical thresholds can be mistaken for an active cap. | Record truncation events and active-WAL bytes separately; state and test that `journal_size_limit` is a post-reset hint, not an active cap. |
| C21 | corrected | Version evidence | The runtime was checked from build artifacts (3.54.1), not from a host `sqlite3`; the repository's `sqlite-journal/` is untracked. | Record `sqlite_source_id()` and a source manifest; do not use a commit hash as the source identity. |

### Decision advice

Proceed with **SQLite WAL `NORMAL`** and the PASSIVE-first policy above. The policy is
configuration-level and does not justify custom development. C1–C10, C12 and C14–C21 are marked
corrected against the stable core manifest; C11 remains active and is measured by M-14. Do not
accept benchmarks if the manifest has changed without re-review, and do not accept a run whose
implementation does not match the frozen reserve/configuration. If the corrected campaign fails a
mandatory gate, stop and investigate; do not relax the gate and do not auto-integrate.

---

## 14. Stable conceptual limitations (L-xx)

These IDs are stable across revisions and are the canonical limitation text to use in an
approval or reconciliation record. They are not pass criteria and they do not relax any gate.

- **L-01** — synchronous=NORMAL survives an application crash and is corruption-safe in WAL mode; it may lose committed transactions after power loss or a hard reset. No power-loss durability is claimed.
- **L-02** — Accepted means the local COMMIT returned. It is not live delivery, not DB-confirmed Persisted, and not end-to-end latency.
- **L-03** — Identity retention may be indefinite; no mandatory gate requires total identities, total main-DB bytes, or total filesystem storage to be bounded forever. Growth is linear in new identities and ends in typed capacity rejection at finite provisioned capacity.
- **L-04** — Reclamation removes published payload bytes only. It never removes identity rows, stream counters, or the authority row; quarantined and persisted-not-published envelopes remain in the retained-envelope bound.
- **L-05** — Physical WAL bytes are reusable capacity and high-water, not backlog. A large WAL file with zero uncheckpointed frames is healthy.
- **L-06** — journal_size_limit is a truncation-at-commit/reset hint, not an active WAL hard cap.
- **L-07** — PASSIVE is best-effort. done<log is starvation even when busy=0; a long reader can pause admission, but accepted work is never discarded.
- **L-08** — Admission latency targets are provisional engineering assessments. They are reported met/missed, not as owner product guarantees; the 1000/s rate is a user mandate, not owner product approval.
- **L-09** — The crash oracle covers process crash and WAL-reset stress, not power loss. Random-time or random-offset kills are labeled boundary-random and do not claim exact boundary coverage.
- **L-10** — No production integration or production-quality Phase D is authorized until every mandatory gate passes on the frozen artifact. A failed gate stops and investigates; it does not relax the gate and does not revive the custom engine.
- **L-11** — CPU, RSS, storage, and recovery results are host- and filesystem-dependent. They are reported with provenance and are not generalized to other hardware.
- **L-12** — A provisional miss is reported even without owner approval; it is never silently relaxed or recast as a pass.
- **L-13** — Retained envelope bytes include every non-NULL envelope in every state, including quarantined and persisted-not-published rows. Quarantine bytes may be reported separately but are never excluded from the bound.
- **L-14** — The completion reserve is SQLite-specific page/WAL/sync amplification over a bounded accepted-unsettled set, not a custom-frame or one-batch constant. The absolute reserve floor is 528 MiB; the preregistered total is 640 MiB (128 MiB completion + 512 MiB safety) pending the core cost model, and it may rise but never shrink the completion batch after results.
- **L-15** — Storage acceptance is not integrated production readiness. G-AUTHORITY, G-SYNC, G-SECURITY and G-ACTOR remain separate integration gates; they do not require implementation during Phase A-C, but no storage pass authorizes integrated production.
- **L-16** — The reserve covers a bounded accepted-unsettled set, not one completion batch, and is not proof that completion always succeeds. External disk consumers, filesystem failure and power loss are outside its assumptions. On a typed full condition, accepted work is retained and retryable after space resumes; it is never discarded.
- **L-17** — Physical WAL reset by RESTART or TRUNCATE may briefly stall the writer and readers. That stall is measured in the checkpoint p99 cohort, not assumed free. A completed PASSIVE does not by itself bound the WAL under continuous writes; the reset trigger and post-patch validation are required. The aborted baseline is not acceptance evidence.
- **L-18** — Physical WAL soft/hard are logical WAL-byte thresholds (log_frames times page_size), not physical file-size triggers. The retained file high-water is diagnostic; below the logical hard threshold it must not reject admission. RESTART is one per WAL cycle, suppressed only by an unchanged WAL-header salt generation with no live-cycle frame growth, not one per checkpoint pass; same-generation appends rearm, and unknown or older generations never suppress.
- **L-19** — Reset suppression is a trigger-deduplication rule, not a proof of a reset bound. The bounded `ResetHandoff` before an attempt (limited by writer_busy_timeout_ms, condition-variable based, closed on shutdown, never waited on by settlement/reclamation) does not by itself bound the reset count either. `frames_appended` is an observational estimate that may over- or undercount: a missing generation can cause repeated additions, and header sampling races can pair an old frame count with a new salt. It is not a guaranteed lower bound, not a pass criterion and not M-18 certification. The reset-count inequality requires an exact producer or a separately certified conservative lower bound. For the physical ceiling, a sampled peak below the ceiling is insufficient to certify the peak, while a sampled value above it proves a violation.

---

## 15. Pre-freeze clarifications (CL-xx, no numeric change)

These IDs are stable across revisions. They clarify wording only; every numeric value
remains revision 2. They do not loosen latency or correctness criteria.

- **CL-01** (M-11) — M-11 payload_bytes_lost_after_reclaim=0 counts only unproven or still-needed payload bytes. Intentional deletion of payload that is proven reclaimable/published is not a violation; reclaim still requires published proof and identity retention.
- **CL-02** (M-09) — M-09 rss_scales_with_identity_count=false means recovery does not build an O(N) in-RAM identity index or materialized identity table. Bounded cache warming and normal page-cache growth are permitted; the numeric RSS budget is P-05.
- **CL-03** (M-04) — M-04 accepts only a successful COMMIT for a new acceptance. An ambiguous commit error read back through a successful read transaction may resolve to a duplicate and be returned to the client; that retry resolution is not counted as a successful failed-commit acceptance.
- **CL-04** (M-12) — M-12's 1000-sample checkpoint-cohort target is a measurement-completeness check. If checkpoints are so fast that the target is not reached, mark the cohort incomplete; never add artificial checkpoint stalls to reach the count. A preregistered duration-independent supplemental count may be used. Do not change the 1000 target after observing the run.
- **CL-05** (P-03) — P-03 success is a successful resolve: duplicates count as successes, separately from novel throughput. With the fixture's 2% retries, 980 novel/s is not a 99.5% failure; report novel and duplicate/resolve rates separately.
- **CL-06** (P-04) — P-04 reports writer-only CPU, producer-harness CPU, and oracle CPU separately. No subtraction or adjustment may hide harness/oracle overhead; the writer number is the engine result and the others are reported alongside it.
- **CL-07** (P-08) — P-08 per-1 s bounds are strict. Any host-noise miss in a 1 s window is retained and reported; it is not trimmed, reclassified, or replaced by a better window.
- **CL-08** (Warmup) — The canonical warmup is 30 s. A newer preregistration that requires a longer warmup is obeyed. The prior harness's fixed 60 s floor coerced the canonical value and was an implementation/policy mismatch; it is neither a policy change nor an approved threshold change.
- **CL-09** (Reserve) — The configured 128 MiB completion / 640 MiB total reserve is a configuration match, not M-16 proof. The bounded outstanding-work cost model is unverified; no computed bound is claimed, and no gate passes on configuration alone.
- **CL-10** (M-18, evidence) — `frames_appended` is an observational estimate, not a guaranteed lower bound: a missing generation can cause repeated additions and header sampling races can pair an old frame count with a new salt, so it may over- or undercount and cannot certify M-18. An exact producer or a separately certified conservative lower bound is sufficient for the reset-count inequality. A sampled physical peak below `physical_wal_max_bytes_lte` is insufficient to certify the ceiling; a sampled value above it proves a violation. No numeric ceiling or gate changes.

---

## 16. Storage acceptance versus integration gates

Storage acceptance is **not** integrated production readiness. These gates are separate and
do not require implementation during Phase A–C:

| Gate | Scope | Storage pass satisfies it? |
|---|---|---|
| `G-AUTHORITY` | Complete historical import plus exclusive fence | **No** |
| `G-SYNC` | Late-hole sync correctness | **No** |
| `G-SECURITY` | Independent security review | **No** |
| `G-ACTOR` | Actor thread, queue, timeout and shutdown integration | **No** |

A storage pass authorizes the storage candidate only. No integrated production readiness may be
claimed until the separate gates pass; conversely, passing storage never waives them.
