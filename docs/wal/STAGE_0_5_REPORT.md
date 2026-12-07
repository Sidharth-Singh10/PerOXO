# PerOXO Stage 0.5 report — security containment and local journal evaluation

**Date:** 2026-12-07
**Scope:** the two authorised workstreams only — conversation-isolation
remediation and the pre-registered custom-journal versus SQLite-WAL evaluation.
No production WAL integration, no synchronous LWT removal, no production
synchronisation change, no full storage engine, no remote push, no merge.

**Headline result.** The delimiter defect is proven and contained on an isolated
branch. Both storage prototypes pass every crash-correctness test with zero
oracle violations, but the pre-registered selection gate is a **no-go**: SQLite
misses the required-rate p95/p99 latency in its default configuration, and the
custom journal fails the peak-RSS and full-replay clauses. The diagnostic
identifies SQLite's automatic WAL checkpoint as the latency bottleneck. Custom
storage is not justified; SQLite remains the candidate only with an explicit
checkpoint policy and a follow-up gate run. Independent adversarial review of
the security change was **cancelled at the user's request**, so the containment
is not yet independently reviewed and must not be integrated as-is.

---

## 1. Exact branch and commit state

| Worktree | Branch | HEAD | Base | State |
| --- | --- | --- | --- | --- |
| `/home/levi/per_oxo-wal` | `feat/custom-wal` | `26518d0` | `4646ed2` | docs + untracked `wal-experiments/`, `docs/wal/DEVICE_SEQUENCE_CONTRACT.md` |
| `/home/levi/per_oxo-security` | `fix/conversation-isolation` | `4939530` | `4646ed2` | 2 commits ahead of the reliability baseline |
| `/home/levi/per_oxo-reliability` | `fix/reliability-foundations` | `4646ed2` | frozen baseline | untouched |
| `/home/levi/per_oxo` | `main` | `18c4127` | — | untouched |

Verified: `4646ed2..feat/custom-wal` contains four documentation commits only
(`f02b1e2`, `848c4ca`, `66a4f87`, `26518d0`); the production code at the WAL
branch head is byte-identical to the reliability baseline.

Security commits:

- `4ac4249` — `fix(chat-service): contain conversation id alias exposure`
- `4939530` — `fix(chat-service): restrict ambiguous-key inventory to legacy rows`

Nothing was pushed. No history was rewritten. No other worktree was modified.

---

## 2. Security vulnerability verification

Independently reproduced against `4646ed2` by a read-only reviewer and again by
direct execution of `uuid`'s v5 in this work:

| project | pair A | pair B | shared id |
| --- | --- | --- | --- |
| `p` | `a`, `b\|c` | `a\|b`, `c` | `e8bc8410-7a7f-5c9b-bf12-7308b742f568` |
| `p` | `a`, `b\|c\|d` | `a\|b`, `c\|d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |
| `p` | `a\|b`, `c\|d` | `a\|b\|c`, `d` | `84b3b451-193f-543b-a368-dfcad3514a9d` |

**Proven consequences at the baseline:**

- token issuance and chat-service accept any non-empty id ≤128 bytes with no
  charset rule; the gateway's `is_ascii_graphic` includes `|` (0x7C);
- `dm_lookup` keeps pairs apart, but every other table is keyed by the
  conversation id, so a merged id has 3–4 member rows;
- authorization was `conversation_members` membership only, so **every** member
  of a merged id could read all messages, sender/recipient ids, timestamps,
  client idempotency keys, read cursors, and the conversation-list entry;
- no user registry, no pair re-derivation on read, and no cardinality
  constraint exist;
- fixing creation alone does nothing for stored rows: `getsert` returns the
  stored id before it mints.

Severity is deployment-dependent: the code defect is unconditional, exploitation
requires at least one participant id containing `|` (or a boundary relation),
and no production data was read to determine whether such ids exist.

Independent verification also found, outside this defect's fix scope:

- the feature-gated Mongo persistence path concatenates `"{sender}_{receiver}"`
  and parses ids as `i32` with `unwrap_or_default` (same alias class if enabled);
- the room registry key is `"{project}:{room_id}"`, injective only while project
  ids stay delimiter-free;
- `GET /conversations` has no rate limit;
- non-ASCII ids are accepted at token issuance but rejected by the WebSocket
  `validate_id`; no Unicode normalisation is applied.

---

## 3. Containment changes and regression tests

### 3.1 Canonical v2 identity for new conversations

```text
key = 0x02 || u32_be(len(project)) || project
           || u32_be(len(user1))   || user1
           || u32_be(len(user2))   || user2
id  = UUIDv5(NAMESPACE_V2, key)
NAMESPACE_V2 = UUIDv5(NAMESPACE_OID, "peroxo.dm.conversation.v2")
             = 58cf0198-0260-50a6-8b98-5d134753f12b
```

Length framing removes the ambiguity; the namespace is versioned for audit and
the derivation is order-independent (sorted pair) and tenant-bound. Existing
rows keep their stored id because `getsert` selects the exact pair first. The
legacy derivation remains only for classification and is documented as unsafe
to mint with.

### 3.2 Authorization is exact pair ownership, not membership

> A conversation is authorised only when `conversation_members` contains exactly
> two distinct users, the caller is one, and the exact sorted pair
> `(caller, other)` has a `dm_lookup` row whose `conversation_id` equals the id
> presented.

Implemented in `verify_conversation_pair` with two point reads on existing
primary keys; no new table, index, LWT, or `ALLOW FILTERING`. Applied to
history, paginated reads, incremental sync, read-receipt validation, read-cursor
updates, `write_dm`, and the conversation list. A merged 4-member partition is
refused for **all four** participants, including a caller who legitimately owns
one pair, until an approved split.

### 3.3 Failure modes and availability

- Pre-fix merged conversations stop serving; the denial is logged at `warn` with
  `project_id`, `conversation_id`, `caller_user_id`, and the verdict.
- A conversation with no membership rows stays fail-closed (pre-existing
  behaviour) and must be backfilled before use.
- A legitimate legacy random id with two members and a matching pair row still
  verifies.
- `write_dm` now performs the check after resolution; a merged id returns
  `failed_precondition` and writes no message. The identity claim earlier in
  the send path remains, as it always did; the guard is not all-or-nothing.
- No schema change, no rekey, no merge, no delete, no LWT.

### 3.4 Tests

- 16 module unit tests: collision reproduction; v2 separation; order
  independence; tenant binding; length framing; split algebra; derivation
  classification; every containment verdict (exact, 4/3/1/0 members, non-member,
  missing mapping, wrong mapping, duplicate member row); inventory fixtures.
- 48 chat-service unit tests pass in total (`cargo test`).
- 5 `#[ignore]` integration tests run against the disposable Scylla node on
  `127.0.0.1:19043` and pass: distinct ids for colliding pairs, merged legacy
  denied to all four and hidden from lists, legitimate legacy random id still
  verifies, tenant scoping, and the read-only inventory runner.

Commit evidence: `chat-service/src/conversation_isolation.rs`,
`conversation_isolation_tests.rs`, edits in `queries.rs` / `chat_services.rs` /
`main.rs`, and `docs/CONVERSATION_ISOLATION.md`.

---

## 4. Historical inventory and its limits

`audit_inventory` classifies a read-only snapshot and reports:

| Finding | Meaning |
| --- | --- |
| `SharedConversationId` | more than one `dm_lookup` pair shares one id |
| `MembershipCardinality` | a conversation does not have exactly two members |
| `MessagePartyMismatch` | a message's parties are not the single stored pair |
| `AmbiguousLegacyKey` | a row **stored under the v1 derivation** whose legacy pair key has more than one canonical split |

Validation on the disposable node: the runner identified a seeded merged
conversation with all three structural findings
(`SharedConversationId` + `MembershipCardinality{4}` + `AmbiguousLegacyKey`) and
correctly left healthy v2 pairs with `|` in the ids unflagged. It also reported
`MessagePartyMismatch` for leftover test rows that have no `dm_lookup` mapping.

Limitations, stated so an empty report is not over-read:

- boundary-scoped: only the rows read are classified; run against a stated
  snapshot with the node, time, keyspace and row counts recorded;
- requires `dm_lookup` / `conversation_members` to be present; an id created out
  of band with no mapping is visible only as a message-party mismatch;
- reads no content, receipts or metadata payloads; it proves partition sharing
  and party mismatch, not what was displayed;
- never splits, merges, deletes, rekeys or backfills. Finding disposition is an
  owner decision;
- it has **not** been run against production data. That requires explicit
  authorisation and a snapshot.

---

## 5. Custom journal prototype (A)

`wal-core`-style isolated crate `wal-experiments/`, no workspace membership and
no service dependency.

- Frozen v1 subset: 64-byte segment header, 32-byte frame header + CRC32C
  (`[0,28)`), 4-byte payload CRC, `ADMIT` (122-byte fixed, 126..=16674 payload)
  and `COMPLETE` (60 bytes), every bound checked before allocation, unknown
  version/opcode/flag/reserved fails closed.
- One writer: `&mut self`, `!Sync`, `flock(LOCK_EX|LOCK_NB)` on a stable `LOCK`
  file.
- Append: exactly one unbuffered `write_all` per frame; no `BufWriter`, no
  `flush`, no `fsync`/`fdatasync`. Acceptance means every frame byte reached the
  kernel.
- Recovery: strict scan of every segment in ordinal order; a provably incomplete
  EOF suffix is retained byte-for-byte and appends continue in a new segment;
  full-length bad CRC, interior corruption, and unknown version/opcode fail
  closed.
- Identity: exact length-framed `(project, kind, party_a, party_b)` stream key;
  `admission_seq` and dense `stream_seq` are allocated inside the admitted
  frame; duplicate resolves the same canonical id; a different fingerprint for
  the same key is a typed conflict.
- Completion: one `COMPLETE` frame per target, binding verified against the
  retained admission.
- The identity index is rebuilt from frames on open.

**Prototype deviations, recorded:** segment roll above 64 MiB (append-only new
file, no manifest/seal/rotation protocol); no compaction or reclamation; no
snapshot; no sync publication.

---

## 6. SQLite comparator (B)

`rusqlite 0.41.1`, bundled SQLite 3.54.1, one connection, one writer thread:

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
```

One admission = one transaction covering identity lookup, duplicate check,
dense stream counter, global admission counter and payload insert. One
completion = one transaction that verifies the binding and ORs the settle mask.
Dedup is `UNIQUE(stream_key, client_message_id)`. Recovery is WAL replay plus a
full message-table scan forced before the first admission. No `synchronous=FULL`,
no second writer, no schema change for the benchmark.

---

## 7. Equivalent-guarantee justification

| Axis | A: custom | B: SQLite WAL/NORMAL |
| --- | --- | --- |
| Acceptance boundary | one complete `write_all` returned | `COMMIT` returned |
| Process crash | strict scan | WAL replay |
| Power loss | not claimed | not claimed |
| fsync before accept | none | none per commit; WAL checkpoint syncs later |
| Conflict decision | exact-scope map + fingerprint | `UNIQUE` + fingerprint |
| Canonical assignment | inside ADMIT frame | inside transaction |
| Completion boundary | one frame per target | one transaction per target |
| Recovery | scan + index rebuild | replay + table scan |
| Feed for both | identical seeded fixture and six-step pipeline | identical |

Deliberate asymmetries are measured, not normalised:

1. **SQLite reclaims WAL pages during the run** (automatic checkpoint) and
   therefore does periodic fsync work; the custom prototype has no reclamation,
   so its steady-state cost is lower **by construction**. This is the single
   most important fairness caveat in the comparison.
2. **Index location**: A keeps the exact-scope index in RAM and rebuilds it;
   B uses its persistent index. This is the plan's §3.4 pairing and drives the
   RSS and recovery results.
3. **Batch atomicity**: B could commit a completion batch atomically; it is
   deliberately run one target per transaction to match A's per-frame boundary.

A durability comparison would require `synchronous=FULL` on B **and** an
`fdatasync` variant of A; neither was run and neither may be substituted after
the fact.

---

## 8. Actual fault-injection results

All tests pass (`cargo test --release`: 14 lib unit, 1 cross-engine equivalence,
5 fault-injection integration).

| Test | Result |
| --- | --- |
| Golden `ADMIT` 163-byte fixture (independently computed) | exact byte equality both ways |
| Golden `COMPLETE` 96-byte fixture | exact byte equality |
| Max-size `ADMIT` (16,710-byte frame) roundtrip | pass |
| Every decode rejection class (magic, version, opcode, flags, reserved, length, overflow, header/payload CRC, UTF-8, timestamp relation) | distinct typed error, fail closed |
| Truncation sweep at every prefix of a segment | 0 complete frames claimed; `torn_tail = cut-64`; prior `safe_offset` preserved |
| Torn suffix appended after valid frames | 3 admissions recovered, 50 suffix bytes retained byte-identically, appends continue in a new segment |
| Interior corruption (payload byte flip) | `Corrupt`, refuses to open |
| One-byte-cap `write_all` / `WriteZero` | whole record completes / typed error, writer latches |
| Second writer, lock, release on drop | `LockHeld`, then acquire |
| Unknown/mismatched completion | typed `UnknownCompletion`, writer still usable |
| Cross-engine equivalence (240 sends incl. 2% retries) | identical ids, sequences, duplicates, conflicts, completions, recovered flags |

**External SIGKILL campaigns** (separate parent process writes an fsync'd oracle
log; child killed 2–122 ms after its first acknowledgement at maximum rate;
200 runs per engine; completion every fourth admission):

| Engine | Runs | Acknowledged | Recovered but unacknowledged | Oracle violations |
| --- | ---: | ---: | ---: | ---: |
| custom | 200 | 316,418 | 191 | **0** |
| SQLite | 200 | 107,046 | 102 | **0** |

Every acknowledged admission was recoverable with the same canonical binding
and payload fingerprint; recovered-but-unacknowledged is allowed. Kill points
covered admission and completion phases; the exhaustive truncation sweep covers
every single write boundary separately.

**fsync check.** `strace` is unavailable on this host, so a small `LD_PRELOAD`
counter (`tools/sync-count.c`) was used:

| Engine | 10 messages | 1,000 messages |
| --- | ---: | ---: |
| custom | 0 fsync / 0 fdatasync | 0 / 0 |
| SQLite | 8 fsync / 0 fdatasync | 29 / 0 |

SQLite's count is setup plus WAL checkpoints, not one sync per commit; it grows
much slower than the message count. The custom append path is genuinely
sync-free. This also confirms the fairness caveat: SQLite is doing periodic
durability work that A does not do at all.

---

## 9. Actual benchmark results

Open-loop producers (8), one writer, 2 s warmup + 10 s measurement, 3
interleaved repetitions, seed 42. Latency is **isolated admission latency**,
measured from intended send time, not live delivery. Percentiles are per-rep
bootstrap 95% quantiles aggregated by the median across repetitions; RSS and
throughput are medians. Raw per-message CSV exists for every cell.

**Environment:** i7-12650H, 16 hardware threads, 15.3 GiB, ext4 on NVMe,
kernel 7.3.7, rustc 1.98.1, SQLite 3.54.1, load average 2.3–2.6. Binary SHA-256
`5e423eb1…` (bench) and `f69b2508…` (crash oracle); the run's source was
uncommitted at the time and the artefact directory records the hashes and the
post-run source manifest.

| rate | engine | n | p50 | p95 | p99 | throughput/s | peak RSS KiB | data B |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | custom | 1,884 | 0.142 ms | 0.277 ms | 0.330 ms | 62.8 | 5,716 | 1.4 MB |
| 64 | SQLite | 1,884 | 0.235 ms | 0.393 ms | 0.509 ms | 62.8 | 9,048 | 5.4 MB |
| 100 | custom | 2,940 | 0.143 ms | 0.276 ms | 0.337 ms | 98.0 | 5,944 | 2.0 MB |
| 100 | SQLite | 2,940 | 0.238 ms | 0.391 ms | 1.184 ms | 98.0 | 9,616 | 6.3 MB |
| 1,000 | custom | 29,400 | 0.079 ms | 0.236 ms | 0.295 ms | 980.0 | 9,940 | 20.7 MB |
| 1,000 | SQLite | 29,400 | 0.117 ms | 3.903 ms | 9.494 ms | 980.0 | 9,952 | 26.0 MB |
| 10,000 | custom | 294,000 | 0.004 ms | 0.015 ms | 0.059 ms | 9,800 | 80,696 | 209.7 MB |
| 10,000 | SQLite | 283,039 | 4.387 ms | 231.3 ms | 273.8 ms | 9,537 | 14,528 | 227.4 MB |
| 20,000 | custom | 588,000 | 0.004 ms | 0.014 ms | 0.140 ms | 19,600 | 156,796 | 421.1 MB |
| 20,000 | SQLite | 190,542 | 2,770 ms | 5,983 ms | 6,749 ms | 7,166 | 26,316 | 452.5 MB |

Completion-heavy cells (completion batch = 1) do not move the tail: custom p99
0.25–0.31 ms; SQLite p95 3.4–3.9 ms, p99 9.0–9.6 ms.

**Recovery (median, fresh process):**

| preloaded messages | custom recovered | SQLite recovered | ratio | custom first admit | SQLite first admit |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 16.8 ms | 4.0 ms | 4.2× | 7 µs | 0.82 ms |
| 100,000 | 173 ms | 38 ms | 4.5× | 15 µs | 0.89 ms |
| 250,000 | 494 ms | 88 ms | 5.6× | 12 µs | 3.7 ms |

Custom wins time-to-first-admission but loses full replay because it must decode
and rebuild the entire identity index.

**Variability and exclusions.**

- SQLite at 20,000 offered is highly variable: 1,039 / 10,849 / 7,166 msg/s
  across the three reps. Its saturation capacity on this host is roughly
  7–11k msg/s. The median is used; the ratio is above 1.30 in every pairing.
- Custom rep 1 at 20,000 suffered a host stall (p95 35 ms, p99 285 ms) while
  throughput stayed 19,600/s and p50 stayed 5 µs. The other two reps are clean
  (p99 88–140 µs); the median is reported and the raw rep is retained.
- One earlier matrix run (contended by review agents and with a flawed
  throughput denominator) is retained on disk but is **not** cited.

---

## 10. Raw artifacts and reproducibility

```
wal-experiments/evidence/stage-0.5/
  env.txt                  commit/tree, compiler, CPU, kernel, filesystem, load, binary hashes
  decision-rule.json       frozen thresholds + required/saturation rates, SHA-256 recorded
  workload.json            fixture digest and size/stream counts
  summary.md, gate.json    computed tables and clause result
  cells/                   every per-rep summary JSON
  recovery/                preload and recovery JSON
  crash/                   external-oracle campaign JSON
  diag/                    checkpoint diagnostics
  raw-manifest.txt         SHA-256 + size of every raw CSV
  source-sha256.txt        post-run source digest
```

Raw per-message CSV (46 MB total) remains in
`wal-experiments/results/stage-0.5-final2/` and is listed by
`raw-manifest.txt`; it is not committed.

Reproduce: `cargo test --release && cargo build --release`, then
`REPS=3 DURATION=10 WARMUP=2 CRASH_RUNS=200 ./scripts/run_matrix.sh <out>`, then
`python3 scripts/summarize.py <out>`. The runner freezes the fixture digest and
decision rule before the timed cells and interleaves A/B. The diagnostic knob
`--sqlite-autocheckpoint` was added **after** the matrix and is used only in
§11; the matrix binary is pinned by hash.

---

## 11. Pre-registered selection gate

Thresholds were fixed before the run (required rate 1,000 msg/s, saturation step
20,000; 1.5× latency margin; 1.30× throughput; 1.25× RSS; recovery ≤ 1.00×;
zero oracle violations) and were not revised.

| Clause | Result | Value |
| --- | --- | --- |
| Zero oracle violations, both | pass | 0 / 0 |
| Custom meets latency at required rate | pass | 0.079 / 0.236 / 0.295 ms |
| SQLite misses a target by ≥1.5× with CI lower bound above margin | pass | p95 3.90 ms (CI low 3.29 > 3.00); p99 9.49 ms (CI low 9.24 > 7.50) |
| Custom throughput ≥1.30× at saturation | pass | 19,600 vs 7,166 = **2.74×** |
| Custom peak RSS ≤1.25× SQLite at saturation | **fail** | 156,796 vs 26,316 KiB = **5.96×** |
| Custom full replay ≤ SQLite | **fail** | 494 ms vs 88 ms = **5.62×** |
| Both absolute latency targets met | **fail (SQLite)** | p95 3.90 ms > 2 ms; p99 9.49 ms > 5 ms |

**Formal result: `no-go`.** `custom_proceed` is false (RSS and recovery), and
SQLite does not meet the absolute latency requirement in its default
configuration. At the required rate the RSS ratio is 1.00×, so the RSS failure is
specific to the saturation step; the recovery failure is independent of that
choice.

### Bottleneck investigation (SQLite WAL checkpoint)

Same cell, same binary, only `wal_autocheckpoint` changed, 3 reps:

| configuration | p95 | p99 | data after 10 s |
| --- | ---: | ---: | ---: |
| default (1,000 pages ≈ 4 MiB) | 3.90 ms | 9.49 ms | 26 MB |
| 4,000 pages ≈ 16 MiB | 0.33 ms | 9.5 ms | 38 MB |
| 0 (no automatic checkpoint) | 0.30 ms | 0.37 ms | **389 MB** |

The tail spikes are automatic WAL checkpoints. Deferring them meets every
latency target (p95 0.30 ms, p99 0.37 ms) but the WAL grows to ~389 MB in 10 s,
which is not deployable unscheduled. A production policy must checkpoint during
idle/low-traffic windows and bound the WAL; that configuration has not been
tested under load yet. This is a configuration and operational problem, not
evidence for a custom engine — and it is exactly the reclamation work the custom
prototype omitted.

---

## 12. Implementation complexity

| | custom A | SQLite B |
| --- | --- | --- |
| engine source | ~1,720 LOC (`format.rs` 930 incl. unit tests, `journal.rs` 792) | ~390 LOC |
| harness/oracle | ~1,130 LOC | shared |
| tests | 414 LOC integration + in-module unit tests | shared |
| dependencies | 5 (`crc32c`, `libc`, `rusqlite`, `sha2`, `uuid`) | same crate, SQLite bundled |
| `unsafe` in our code | 1 FFI call (`flock`) | 0 |
| unique failure surface | framing, scan, torn-tail policy, roll, index rebuild, append latch | checkpoint policy, WAL growth, transaction/durability tuning |
| reclamation | **absent in the prototype** | built in, and it is the measured bottleneck |

The custom advantage is produced by a smaller contract and by omitting
reclamation. Matching SQLite's long-run operational behaviour would add exactly
the components the prototype left out.

---

## 13. Device sequence contract (Option E)

Design review only; no v2 protocol is implemented. Summary of
`docs/wal/DEVICE_SEQUENCE_CONTRACT.md`:

- A monotonic `client_seq > high_water` proves novelty **for that authenticated
  device**, not novelty of an arbitrary historical `client_message_id`. The
  message key and the sequence are different values.
- Conditional uniqueness only: the server can enforce it while the
  `client_message_id ↔ (device_id, client_seq)` binding is stored or resident.
  Outside the hot window, replaying a historical id with a higher sequence is a
  client-contract violation the server cannot detect.
- The smallest enforceable contract is: authenticated, registered device; one
  sequence bound to one client message for that message's life; a durable device
  binding or a derivation such as `client_message_id = UUIDv5(NS, device‖seq)`
  that makes the binding structural; unknown device state is a typed retryable
  error, never treated as `high_water = 0`.
- Reinstall/lost state, cross-device retries, same-device concurrent sessions,
  out-of-order submission, gaps and sequence reuse are analysed with
  server-enforced checks separated from client promises. Do not describe the
  guarantee as global uniqueness or exactly-once.

---

## 14. Independent review findings

Completed before the work:

- independent verification of the delimiter defect against `4646ed2` — proven,
  with the additional findings listed in §2;
- independent byte-layout extraction used as the golden test vectors — it also
  flagged documentation inconsistencies: `MAX_AUTH_ATTEST` is not a named
  constant in §7, the 122-byte fixed size counts 12 length-prefix bytes, `STREAM`
  key lengths lack explicit bounds, and the tick lower bound conflicts with
  pre-1970 historical records;
- an independent Option E design review (§13).

**Cancelled:** the two fresh adversarial reviews of (a) the security fix and
(b) the journal prototypes/benchmark fairness were cancelled at the user's
request before reporting. Consequences:

- the containment is **not independently reviewed**, and per the assignment it
  must not be integrated into `feat/custom-wal` until it is;
- the benchmark claims are backed by the reproducibility artefacts and the
  author's own cross-checks (golden vectors, equivalence tests, external oracle),
  but not by a fresh reviewer's counterexample attempt;
- nothing here should be read as “review complete”.

---

## 15. Remaining blockers

1. **Security review gate.** Re-run the independent adversarial review, then
   decide whether any pre-fix merged conversation needs an approved split.
2. **Historical data.** Run the inventory against an authorised snapshot; every
   finding needs a written disposition. Until then, WAL import is blocked for
   any affected project.
3. **Phase 3 reverse map.** Stored `(project, conversation, pair)` invariant with
   `IF NOT EXISTS`, backfill, and a measured LWT decision. The current check
   recomputes the pair per call.
4. **Phase 4 split runbook.** Quiesce, copy, verify, delete, notify; no silent
   rekey.
5. **Storage gate.** Re-run SQLite with an explicit checkpoint policy and a
   bounded-WAL requirement; the custom path also needs a fair reclamation
   comparison and a bounded identity-retention design before any re-evaluation.
6. **Protocol.** v2 device identity is design-only and must not be scheduled off
   this report.

---

## 16. Final recommendation

**Do not build the custom storage engine.** It passes correctness and admission
latency, but fails the pre-registered peak-RSS clause by 5.96× at saturation and
the full-replay clause by 5.62×, and its apparent performance advantage is partly
the absence of the reclamation work SQLite performs every few seconds.

**Use SQLite, conditional on an explicit checkpoint policy.** The frozen gate
returns no-go, but the bottleneck is identified and is configuration-level:
with checkpoints deferred, SQLite meets every required-rate latency target
(p95 0.30 ms, p99 0.37 ms). Before adoption, pre-register a checkpoint schedule
that bounds the WAL (the test that deferred checkpoints produced 389 MB in 10 s),
re-run the gate with that configuration, and verify the policy under sustained
load and process-kill recovery. If that rerun fails, the result is a genuine
no-go and the bottleneck must be addressed in the persistence design — not by
falling back to the custom journal.

**Security remains a separate gate.** The containment is correct on the evidence
here and passes unit and disposable-node tests, but it is unreviewed after the
cancelled adversarial review and must not be merged or deployed as final until
that review is completed.
