# Benchmark and Fault-Test Plan: Local Journal and Persistence

**Status:** documentation only. This file changes no source, configuration, binary, harness, schema, or deployment. It is the evaluation document linked from `ARCHITECTURE.md`; the failure model,
record format, identity, and recovery rules live in their own files in this directory.

**Evidence boundary:** §2 copies values from existing `per_oxo-reliability-bench/results/*-full-*.json` files. No benchmark was run while writing this document. §3–§6 are planned and unmeasured.

## 1. Reproducibility audit

### 1.1 What was actually benchmarked

| role | artifact inspected | identity | verdict |
|---|---|---|---|
| original | `original-src/` | manifest SHA-256 `99c27003…738b9`; byte-identical to `git archive 18c4127` (tree `0f1e1907…`) | exact `18c4127` baseline |
| reliability | `reliability-src/` | manifest SHA-256 `a8e379b5…dd85`; **not** the `4646ed2` archive (`dcae32cd…94e8`) | pre-freeze intermediate |
| binaries | `target/*/release/{per_oxo,chat-service}` | built 14:32–14:35; no binary hash recorded | rebuild required |
| full results | `results/*-full-20261207-15*.json` | run 15:15–15:22 | descriptive only |

The reliability snapshot was copied at 13:16, built at 14:32–14:35, and measured at 15:15–15:22. `19750ce`, `cf7a892`, and `4646ed2` were created at 15:32. The snapshot differs from `4646ed2` in 15
files, including later sync-paging work (`has_more`, `SyncMessagesPayload`, `sync_page_budget_exhausted_total`) and `client_message_id` propagation in history reads. The benchmarked binary has the
claim path and bounded persistence scheduler, but not those changes.

The run therefore **cannot claim a `4646ed2` baseline and did not measure the current tree**. The defensible label is “original `18c4127` vs pre-freeze reliability snapshot `a8e379b5…`”. A future
report must put the frozen commit, source manifest hash, binary SHA-256, and harness version in the same artifact as the results. Freeze before build, not after the run.

### 1.2 Host isolation and run order

- Only `results/host-before.json` exists, at 14:36: 16 vCPUs, load average `4.73 7.19 4.75`, two unrelated Scylla containers running. There is no `host-after.json`, no cpuset, no governor record, and
  no per-container CPU inventory for the 15:15 cells.
- The bench Scylla uses one CPU (`--smp 1`), one node, RF=1, consistency `One`. Client, gateway, chat-service, and Scylla share the host.
- Branches ran sequentially, not interleaved or randomized. There are no warmup repetitions, no confidence intervals, and no repeated cells.
- The A/B differences in §2 are **code-effect hypotheses, not controlled estimates**. Host load may explain part of any delta.

### 1.3 What the recorded metrics actually mean

- **Throughput is offered-rate completion, not capacity.** `steady` offers `8 senders × 8 msg/s = 64 msg/s`; achieved was 63.49 (original) and 63.505 (reliability), 99.2 % of offered. There was no
  ramp and no saturation point, so no “max throughput” claim is supported.
- **CPU ticks are not utilization.** `/proc/<pid>/stat` fields 14+15 are clock ticks. With `CLK_TCK=100`, `one-core utilization = ticks / 100 / elapsed_s`: original `8 / 100 / 10.08 = 0.79 %`;
  reliability `13 / 100 / 10.078 = 1.29 %`. These are gateway-only figures and exclude chat-service, Scylla, and the load generator.
- **RSS is recorded in KiB.** Peak values are 10,724 KiB (original) and 11,632 KiB (reliability). They are not MB figures, and no memory ratio is a pass criterion.
- **Claim latency has a mean but no percentiles in JSON.** The harness records `identity_claim_duration_seconds_sum` and `_count`; mean is `sum / count`. Steady reliability:
  `7.031809 / 632 = 11.126 ms`; `claim`: `4.094885 / 400 = 10.237 ms`; `backpressure`: `43.735585 / 632 = 69.202 ms`. Histogram buckets exist in the metric series, but the harness does not extract
  p95/p99 from them. Ack percentiles are end-to-end ack latency, not claim latency.
- **The original gateway exits 15 s after startup.** `18c4127` wraps the whole server future in `timeout(Duration::from_secs(15), server)` (`peroxo/src/startup.rs`). Paired cells stay under ~12 s.
  Long-run behaviour, leaks, and compaction cannot be measured on that binary.

**Owner targets are aspirational, unmeasured approval gates.** The current targets are live/Accepted p50 < 1 ms, live p95 < 2 ms, live p99 < 5 ms, and Persisted p50 < 5 ms. They are not results and
are not derived here. The owner must approve their feasibility and the pass/fail gates; this document has no authority to replace them.

| target | existing snapshot evidence | status |
|---|---|---|
| live/Accepted p50 < 1 ms | reliability live p50 12.15 ms; original live p50 0.412 ms but no claim/Accepted path | not demonstrated for the claim path |
| live p95 < 2 ms | reliability live p95 14.148 ms | not met in the snapshot |
| live p99 < 5 ms | reliability live p99 15.547 ms | not met in the snapshot |
| Persisted p50 < 5 ms | reliability ack p50 14.119 ms; claim mean 11.126 ms | not met; asynchronous claim dominates |

These targets sit in tension with the observed async claim (~11 ms mean) and cannot be assumed feasible. The owner must approve the targets and any relaxation; the benchmark gates below measure
against the approved version.

Future A/B/C must either use a reference variant with the startup fix, tagged separately and never called the baseline, or use fresh short paired trials; long runs belong to the reliability/WAL builds
only.

### 1.4 The comparison is not “Accepted vs Persisted” apples-to-apples

- Original `Persisted` means the persistence RPC returned after a live frame had already been emitted. It has no claim, no idempotent identity, and retries can duplicate. In `outage` it delivered 30
  live frames but persisted 15.
- Reliability `Persisted` means the claim succeeded and the storage write returned; live is gated on the claim, and retries reuse one canonical ID. In the same cell it delivered 15 live frames and
  persisted 15.
- The same label therefore describes different guarantees. Reports must carry separate columns for live-emitted, locally accepted (process-recoverable), persisted (DB-confirmed), and acked. “Accepted”
  must never be silently presented as “Persisted”.
- The journal package defines `LocallyAccepted` as process-crash recoverability only, not kernel/power/disk/host loss. A later fsync mode is a different promise and must be benchmarked as such.
- `Persisted` is a database-confirmation fact, not a property of the local journal engine or its `NORMAL`/`FULL` mode. A `NORMAL` local journal can back local acceptance and a `Persisted` ack after
  the DB confirms; losing local pending state does not retroactively falsify a DB-confirmed `Persisted` ack.

### 1.5 Minimum provenance record

Every future result bundle must include the frozen commit and tree, source manifest digest, SHA-256 of each binary, harness commit/version, host CPU/memory/load before and after, per-container cgroup
CPU for client/gateway/chat/Scylla, raw per-message CSV plus summary JSON, and exact command lines. A result without this bundle is descriptive, not reproducible.

**Re-freeze gate:** this architecture package is still proposed, not a benchmark artifact. Before implementation evaluation, freeze its approved commit/content digests together with the source/binary manifest.
Do not present hashes taken while these documents are being revised as a final specification
freeze. The historical benchmark provenance in §1.1 is unchanged.

## 2. Existing full-profile results (measured, not re-run)

`steady`: 8 senders × 8 msg/s, 4 online recipients, 10 s, 64-byte payloads.

| metric | original `18c4127` | reliability snapshot |
|---|---|---|
| offered / achieved | 64/s / 63.49/s | 64/s / 63.505/s |
| sent / acked / live | 640 / 640 / 640 | 640 / 640 / 640 |
| ack p50 / p95 / p99 / mean (ms) | 2.895 / 3.613 / 4.064 / 2.893 | 14.119 / 16.527 / 18.269 / 13.504 |
| live p50 / p95 / p99 / mean (ms) | 0.412 / 0.911 / 1.033 / 0.502 | 12.15 / 14.148 / 15.547 / 11.499 |
| status | `Persisted` 640 | `Persisted` 640 |
| CPU ticks / one-core / ms per msg | 8 / 0.79 % / 0.125 | 13 / 1.29 % / 0.203 |
| RSS peak (KiB) | 10,724 | 11,632 |
| claim mean (ms) | n/a | 11.126 (632 claims) |

The steady ack delta (+11.2 ms p50) is consistent with claim-before-live plus asynchronous persistence, but it is not isolated: client, router, chat-service, Scylla, and Python scheduling are in the
same path. The `claim` cell and claim histogram are the intended isolation; percentiles still need extraction.

## 3. Performance matrix (planned)

### 3.1 Factors

| factor | values | why |
|---|---|---|
| aggregate rate | 100 / 1,000 / 10,000 msg/s | small-host, mid, stress; 10k/s at max frame is ~167 MB/s and is storage-bound |
| payload | 64 B / 1 KiB / 4 KiB / 16,000 B content | 16,000 B is the verified worst valid UTF-8 content (§5) |
| recipient mode | online 1 / online 4 / online 64 / offline 1 / offline 4 / stalled | separates live fanout from durable write |
| contract | `LocallyAccepted` (process-crash) / `Persisted` (DB-confirmed) | prevents relabelling; each has its own oracle |
| engine mode | SQLite WAL `NORMAL` / `FULL`; redb `Immediate` / batched `None`+`Immediate`; custom `write()` / `fsync` | compares equivalent guarantees, not slogans |
| path | direct message / room | room has broadcast and a different storage shape |
| stream topology | hot tenant; cold/idle; long-tail; one-message streams up to `MAX_STREAMS`; asymmetric traffic | per-stream dense prefix; idle stream = one head read; no global-prefix bucket cost |
| control/repair | no quarantine; hot stream at cap; quarantine + `QUARANTINE_CLEAR`; repeated repair | per-stream isolation, repair recovery, caps without global cliffs |
| senders | 1 / 8 / 64 | per-connection backpressure and fairness |

### 3.2 Run protocol

- Fresh gateway, chat-service, and client per cell; documented database reset; fixed payload; fixed token TTL; no reuse of a prior cell’s queues.
- 30 s warmup (or 2× the window), then 120 s measurement; five repetitions per cell in a balanced randomized order across variants, not sequential A/B/C.
- Host isolation: dedicated cpusets for client, gateway, chat-service, and Scylla; no unrelated containers; `performance` governor; IRQ affinity recorded. Capture `host-before`/`host-after`, `/proc/stat`, and per-container `cpu.stat` for every cell; publish raw CSV, summary JSON, command lines, and an environment file. Repeat or discard a cell if co-tenant load changes.
- Open-loop scheduling: every send has an absolute intended time; record intended-vs-actual slip. Do not use closed-loop “send after ack” pacing, which hides coordinated omission.
- Report p50/p95/p99/p99.9 with bootstrap confidence intervals and `n`. Report per-recipient counts and p99 plus min/median/max fairness; an aggregate total does not prove fairness.
- Service cost: CPU seconds per message for gateway, chat-service, and Scylla separately (cgroup `cpu.stat` deltas), fsyncs and bytes written per message, RSS peak in KiB. Use CPU time, not ticks-as-percent.
- Stream fairness: report idle head reads, bucket scans, empty pages, and p99 discovery per stream; run a hot tenant plus cold/idle and long-tail streams. No global-traffic-proportional empty-bucket scan is acceptable.
- Control/caps: measure per-stream then per-project then global pending-cap rejection (per-stream counts unretired pending above its published prefix); a hot stream must reject its own work without stopping others, and global exhaustion is the backstop. Record `Persisted` versus published/discovery lag separately.
- Repair and CAS: exercise quarantine, offline `QUARANTINE_CLEAR`, repeated repair attempts, and recovery; sweep publisher CAS batch sizes/intervals and record conflicts, retries, and publish lag. Do not promise per-message LWT throughput.

### 3.3 Sustained ramp and owner targets

Ramp in held steps: 100, 250, 500, 1,000, 2,000, 5,000, 10,000 msg/s; 30 s warmup and 120 s hold per step. Continue until a pre-registered typed-error threshold or owner-approved target is exceeded; record the knee three times. Drive the ramp with an asymmetric tenant mix, not uniform traffic across streams. Report the highest rate that held all approved targets for the full hold, never a one-second peak.

Targets are inputs: use the owner-approved live/Accepted and Persisted targets from §1.3, plus the observed knee, and report the fraction of requests meeting each target. Do not invent a substitute
threshold.

## 4. Fault-test plan (planned)

### 4.1 External oracle

An observer process independent of gateway and storage writes an append-only, fsync’d log of every send (client key, intended time), acceptance event (when emitted), live frame, and ack. After recovery, an auditor reads the durable
store/journal and compares sets:

- `L` = live-frame IDs; `A` = `Persisted` ack IDs; `D` = DB rows proven durable (the `Persisted` confirmation); `R` = IDs whose **full payload** is still recoverable in the local journal; `C` = IDs with a proven fully completed DB row plus dense **per-stream** publication; `Q` = `LocallyAccepted` IDs.
- `C` uses `stream_seq`, the dense public per-stream coordinate. `admission_seq` is the global internal order and is never a sync cursor; `D` (DB durable) alone is not `C` (published). Results must label `admission_seq`, `stream_seq`, and physical LSN separately.
- Every live frame must satisfy `L ⊆ R ∪ C`: either its full payload is still recoverable locally, or it is proven fully completed in the DB and publication. A claim alone is not a message and does
  not satisfy this invariant.
- `LocallyAccepted` must satisfy `Q ⊆ R ∪ C`: the journal may already have reclaimed the payload, in which case the completed DB/publication proof carries the guarantee.
- Durable contract: `A ⊆ D`; a `Persisted` ack absent from proven DB durability is a release blocker. `Persisted` is database confirmation, not local journal fsync.
- One client key maps to one canonical ID. The baseline is at-least-once, so a duplicate live frame is allowed; a **second canonical ID** for the same key is not.
- A torn tail is never exposed as a message; only a provably incomplete EOF suffix in the final active segment may be truncated. A complete bad-checksum frame, interior corruption, or unknown version fails closed.
- Reclaimed space/generation is never reused while an acked record may still be referenced.

### 4.2 Kill points

SIGKILL the gateway (separately the chat-service) at each boundary:

Phase 1 is the process-crash contract (`LocallyAccepted`); fsync/power-cut kill points are not required for it and belong to a separately benchmarked durable mode.

| injection point | oracle check | pass condition |
|---|---|---|
| legacy/orphan claim exists before first local payload append | claim exists, no local acceptance | no `Persisted` without `D`; claim is not a message; the new path itself mirrors only after append |
| mid-append at header / length / payload / checksum | tail incomplete | prefix recovery or fail closed; no torn record visible |
| after complete append, before `LocallyAccepted`/live | process crash | `Q ⊆ R ∪ C`; no acceptance without recoverable payload or completed proof |
| after `LocallyAccepted`, before live | process crash | accepted ID is in `R` or `C`; duplicate live is allowed |
| after live, before DB completion | DB write pending | `L ⊆ R ∪ C`; retry reuses the same canonical ID |
| after DB completion, before ack | DB durable, ack lost | `D\A` allowed; retry converges on the same canonical ID |
| after `Persisted` ack, before reclamation | DB confirmed | `A ⊆ D`; local payload may be reclaimed only after proof |
| during compaction / index rewrite | index and payload generation | no lost or duplicated canonical ID; rebuild is idempotent |
| during segment rotation | old and new segment | exactly one valid record; no gap at the boundary |
| during reclamation / generation advance | referenced segment | payload removal only with proof of `C`; every retained reference resolves within the selected complete generation |
| during recovery / tail truncation | partial tail | fail closed or recover prefix; no silent skip |
| during disk-reserve allocation | free-space threshold | typed rejection before partial write |

Simulated failpoints are allowed for repeatability, but every simulated crash mode must be validated against a real SIGKILL. SIGKILL does not clear the page cache: it tests process-crash semantics,
not power loss. A host/VM power-cut test is required before claiming fsync durability. Record which mode was tested; do not infer one from the other.

### 4.3 Additional required cases

- **Corrupt tail mid-record:** overwrite length, payload, and checksum independently; truncate at every record-boundary class. Recovery must not emit a partial message. If it fails closed, writes stop
  and the operator sees why.
- **Completion and reclamation generations:** crash after “complete” before “reclaim”, and after “reclaim” before “advance”. Restart must not free live data or reuse a generation; recovery must be
  idempotent across two crashes.
- **Repair, caps, bootstrap:** crash before/after a `QUARANTINE_CLEAR` append and on repeated repair; hit per-stream, per-project, and global caps with typed rejection and no eviction; crash a partial bootstrap before manifest selection and before `stream_head` install, including empty streams; local-before-remote and remote-ahead must fail closed.
- **Duplicate after payload compaction:** compact a record, then retry the same client key. The index/identity must survive compaction; the retry resolves the same canonical ID. A repeated live frame
  is allowed by the at-least-once baseline; a second canonical ID is not.
- **Disk full:** consume to the reserve threshold, exhaust the reserve, and attempt writes during recovery/compaction. New writes get a typed, retryable rejection; acked data is not truncated; nothing
  is silently dropped; an alert fires. The reserve is not a licence to overrun the filesystem.

## 5. Capacity: current v1 constants, finite window, full arena

**Version/assumption.** Current `RECORD_FORMAT.md` v1 (`frame_version`/`payload_version` 1) includes `stream_key_version` (+1 B), `stream_seq` (+8 B), the `COMPLETE` binding, `STREAM` mapping, and `QUARANTINE_CLEAR` repair. These are normative field sums awaiting approved freeze, not a size measurement or a content digest; use the §1.5 re-freeze gate before provisioning.

| constant | value | derivation |
|---|---|---|
| `ADMIT_FIXED` / `ADMIT_MAX` / `FRAME_ADMIT_MAX` | 122 / 16,674 / 16,710 B | v1 fields, `3*128` scope, 168 attest, 16,000 content, 36 framing |
| `IDENTITY_FIXED` / `IDENTITY_MAX` / `FRAME_IDENTITY_MAX` | 98 / 482 / 518 B | exact scope `3*128`; compact identity |
| `FRAME_COMPLETE` / `FRAME_QUARANTINE_MAX` / `FRAME_REPAIR_MAX` / `FRAME_STREAM_MAX` | 96 / 306 / 646 / 481 B | current v1; `MAX_REPAIR_ATTEMPTS=3` |
| `DM_MAPPING_ALLOWANCE` | 464 B/stream | allowance, not a measured frame |
| `SNAPSHOT_META` / `MANIFEST_FIXED` / `MANIFEST_MAX` / `MAX_STREAMS` | 368 / 195 / 454,915 B / 262,144 | `368=64+(160+36)+(72+36)`; stream cap proposal, `S_MAX` may lower |
| `MAX_FRAME_RESERVE` | 32 KiB | actual `MAX_FRAME` 16,710 B, 16,058 B headroom |

`B(rate,outage) = rate*outage*FRAME_ADMIT_MAX` is demand, **not** a promise to absorb the outage or the scheduler's 256 in-flight jobs. The pending cap is a finite configured window; admission stops at the window.

| rate | 1 h demand | 256 MiB window covers | `Q_min` at 256 MiB | `Q_min` if 1 h byte cap (count 262,144) |
|---|---|---|---|---|
| 100/s | 5.602 GiB | 160.6 s | 4.874 GiB | 15.797 GiB |
| 1,000/s | 56.025 GiB | 16.1 s | 4.874 GiB | 118.700 GiB |
| 10,000/s | 560.246 GiB | 1.6 s | 4.874 GiB | 1,147.724 GiB |

The 32 KiB hard bound is 10.986 / 109.863 / 1,098.633 GiB/h. A one-hour byte cap is a product decision requiring 15.797 / 118.700 / 1,147.724 GiB usable, conditional on a provisioned disk; the 256 MiB proposal covers only 160.6 s at 100/s. Per-stream then per-project then global caps are admission policy; a per-stream cap must reserve at least `MAX_FRAME + FRAME_ADMIT_MAX` headroom, and a hot stream must reject only its own work. `MAX_STREAMS` is the proposed upper bound; RECOVERY's `S_MAX` may lower it, so ARENA can overcount but not undercount. One-message worst case: `MAX_STREAMS*(481+464)=247,726,080 B` of stream/map state; 256 MiB holds 16,064 max frames, so cycle distinct streams rather than assuming one pending message per stream.

Disk and RAM are separate formulas. Disk replacement capacity:

```text
ARENA   = N_MAX*518 + MAX_PENDING_BYTES + MAX_STREAMS*481 + MAX_STREAMS*464
        + MAX_QUARANTINE_COUNT*306 + MAX_QUARANTINE_COUNT*3*646
        + 368 + 2*454,915 + 16 MiB + 1 MiB
RESERVE = 4*MAX_PENDING_COUNT*96 + 32,768 + 306 + 646 + 64 MiB + floor(0.01*Q)
FULL_ARENA = ARENA + RESERVE
Q >= 2*FULL_ARENA; with SAFETY=0.01Q and R0=RESERVE-SAFETY, Q_min = 2*(ARENA+R0)/0.98
FILESYSTEM_PROVISION = Q + reserved_blocks
```

At `Q=8 GiB`, 256 MiB pending and 262,144 pending/quarantine caps: `ARENA=2,396,418,044` (27.90%), `RESERVE=253,705,225` (2.95%), `FULL_ARENA=2,650,123,269` (30.85%), peak `6,086,097,105` (70.85%). Exact `Q_min=5,233,110,049 B=4.874 GiB`; rounded `5,300,026,878 B=4.936 GiB` is conservative, not an equality or violation. `RESERVE` is completion/emergency space, not admission; admission needs `RESERVE+MAX_FRAME` free. Filesystem reserved blocks/host headroom are outside `Q`; snapshots/manifests are inside `ARENA` and not double-counted.

**Resolved/unresolved.** Quarantine/repair are fully reserved: `MAX_QUARANTINE_COUNT=MAX_PENDING_COUNT=262,144` (no independent quarantine admission cap), state `262,144*306=80,216,064 B`, and all three repair attempts `262,144*3*646=508,035,072 B`. Remaining allowances: `DM_MAPPING_ALLOWANCE` is 464 B/stream, not a measured frame, so it may under/overcount; `MANIFEST_MAX` is now the exact 454,915 B bound; `MAX_STREAMS` is a proposal and `S_MAX` may lower it, so ARENA overcounts but does not undercount. Exact Qmin is 5,233,110,049 B; the rounded 5,300,026,878 B is conservative, not a violation.

RAM: `M_id=N*(482+64)`, `M_stream=S_MAX*(481+464)`, `M_pending=MAX_PENDING_BYTES`. `RAM_TOTAL=2 GiB`, stream budget 512 MiB, pending 256 MiB, scan 82,246 B; identity budget `1,342,095,034 B`, `N_MAX=2,458,049` (`N_MAX*518=1,273,269,382 B`); `S_MAX=262,144` (RAM allows 568,117, disk 3,350,094; proposed cap binds). Pause base `N*518 + 256 MiB + S_MAX*481 + 262,144*306 + 3*262,144*646 + 368` is 1,500,778,224 B at 1M (15.008/3.002/0.750 s) and 2,256,047,606 B at N_MAX (22.560/4.512/1.128 s) at 100/500/2000 MB/s; mapping and manifest/dir/evidence are excluded. Arithmetic, not measured.

## 6. Alternatives: conceptual comparison

Official semantics, not benchmarks:

| option | process crash | power loss | fsync per commit | relation to contracts |
|---|---|---|---|---|
| SQLite WAL `NORMAL` | full transaction commit recoverable after process crash | **may lose durability** | no (checkpoint only) | equal failure model to a complete custom `write()`; can back local acceptance and a DB-confirmed `Persisted` ack |
| SQLite WAL `FULL` | commit recoverable/durable | durable | yes | stronger local recovery; does not redefine `Persisted` |
| redb `Durability::Immediate` | durable on return | durable | yes | candidate; verify process-crash and power-loss behaviour |
| redb `None` + later `Immediate` | **unverified** | depends on later commit | batched | exclude as comparator until docs/tests prove process-crash recovery; do not assume it |
| custom append + complete `write()`, no fsync | recoverable if implementation is correct | **not durable** | no | must match SQLite `NORMAL`; same failure model |
| custom append + fsync | depends on implementation | depends on implementation | yes/group commit | must match SQLite `FULL`; highest code risk |

SQLite documents that WAL at `synchronous=NORMAL` is consistent and safe from corruption, and a committed transaction is recoverable after an application crash, but it may roll back after power loss;
`FULL` adds a WAL sync after each commit. redb documents `Immediate` as durable when `commit` returns, with `None` requiring a later `Immediate` commit. The redb `None` process-crash row is
deliberately marked unverified: the docs do not establish it, so it must not be used as a comparator until a test proves it.

The argument against a custom engine is maintenance risk, not impossibility. Framing, checksums, torn-tail recovery, directory fsync on create/rotate, group commit, compaction, reclamation
generations, and disk-full behaviour all have to be built and fault-tested. SQLite and redb already ship those mechanisms with documented failure modes.

Compare like with like: SQLite `NORMAL` (full transaction commit recovery, no power-loss durability) against a custom complete `write()`; SQLite `FULL` against a custom fsync path. `Persisted` is DB
confirmation in every case; the local journal mode affects recovery of pending local work, not the meaning of the ack. A custom fsync path is justified only if a pre-registered benchmark shows an
existing engine cannot meet the required p99/throughput/space at the required rate, and the §4 oracle still passes. “SQL `FULL`” and “custom fsync” can both be durable; the custom path has no inherent
durability advantage and must fsync the directory as well as the file.

## 7. Conditional go/no-go gates

No alternative is selected here. The decision is conditional on all of:

0. The owner approves the §1.3 targets and records the feasibility decision; no gate is silently relaxed.
1. Provenance frozen before build: commit, source manifest, binary SHA-256, harness version, and raw artifacts recorded together.
2. Fault matrix passes with zero durable-ack violations, zero second canonical IDs, `L ⊆ R ∪ C`, `Q ⊆ R ∪ C`, and no torn-record exposure.
3. Required rate holds the owner-approved live/Accepted and Persisted targets after warmup, with confidence intervals and per-recipient fairness.
4. Sustained ramp knee is above the required rate, measured at least three times.
5. Recovery time, WAL growth, and disk reserve stay within the stated capacity budget, including the disk-full test.
6. CPU seconds per message and fsyncs per message are acceptable for gateway, chat-service, and Scylla separately.
7. Compaction preserves identity/index and survives a crash during reclamation.

Failure of any gate means no-go for that option, not a reason to relax the gate. If SQLite or redb passes, prefer it over a new engine.

## Sources

- Existing artifacts: `per_oxo-reliability-bench/README.md`, `REPORT_TEMPLATE.md`, `harness/bench.py`, `harness/matrix.py`, `scripts/{10-build,50-run}.sh`, `results/*-full-*.json`,
  `results/host-before.json`, `original-src/peroxo/src/startup.rs`, `chat-service/src/chat_services.rs`.
- Git identities: `18c4127` tree `0f1e19075e487c170a805f816f4e899377b04200`; `4646ed2` tree `91d113cca1c0aaa88d3490bef579b869bde996b7`.
- SQLite WAL and `synchronous`: <https://www.sqlite.org/wal.html>, <https://www.sqlite.org/pragma.html> (Context7 `/websites/sqlite_docs`).
- redb durability: <https://github.com/cberner/redb> (Context7 `/cberner/redb`).
- Rusqlite API: <https://docs.rs/rusqlite> (Context7 `/rusqlite/rusqlite`).
- Linux CPU tick fields: `proc(5)`, `/proc/<pid>/stat`; `CLK_TCK` via `getconf CLK_TCK` (100 on this host).
