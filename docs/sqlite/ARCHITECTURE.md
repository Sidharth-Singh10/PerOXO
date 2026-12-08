# PerOXO SQLite admission journal: architecture

**Status:** SQLite WAL + `synchronous=NORMAL` is the chosen direction. The
isolated `sqlite-journal` core has been evaluated through Phase A-C; **Phase D
(30-minute performance and crash acceptance) is not passed**. The crate remains
isolated: no workspace membership, service feature, actor wiring or deployment
change. This document is design authority for the four SQLite docs; `docs/wal/`
stays frozen historical input.

Source status: reviewed against the uncommitted draft snapshot; the immutable code
freeze is not yet committed. Earlier snapshot references are not HEAD evidence.
**[I]** implemented in the core, **[P]** proposed, **[A-C]** evaluated by the
draft snapshot, not Phase D. Draft evidence reports 8 lib + 25 integration tests
passing and target clippy; this is not acceptance.

## 1. Separate hard gates

Storage acceptance does not authorize authority, actor, sync or security work.

| Gate | Requirement |
| --- | --- |
| **G-AUTHORITY** | Verified **complete** historical import including orphan bindings; fence every legacy mint; one local canonical authority; Scylla mirror verify-only. Hard cutover before any future local mint/live/ack. |
| **G-STORAGE (Phase D)** | Frozen-artifact 30-minute performance + crash acceptance, bounded WAL/reserve (>=528 MiB)/finite cap, backup/restore, executable runtime evidence. |
| **G-ACTOR** | Dedicated bounded writer thread/queue, timeouts, shutdown, no SQLite transaction over network, never SQLite on a Tokio worker. |
| **G-SYNC** | Production cursor/publication mechanism with the UUID late-arrival hole resolved; a storage pass is not a sync pass. |
| **G-SECURITY** | Independent review passes first; cherry-pick only afterwards, never as part of this design. |

## 2. Failure model (H2)

- `synchronous=NORMAL` in WAL is process-crash recovery on a healthy kernel with
  retained files. It is not stable-storage durability.
- A local `COMMIT` outcome is **not unqualifiedly durable**. Power loss, reset,
  filesystem loss or restore of an older storage snapshot can lose the canonical
  binding. A client retry can then create a second canonical identity unless a
  remote reconciliation fences and resolves it.
- This assignment does not authorize changing the failure model. Future recovery
  after suspected authority/file loss must fence and reconcile remote/import
  state; it must not treat a missing local binding as novelty.
- A process-crash test cannot prove power-loss identity. Never claim snapshots
  contain the last acknowledged writes or that a restored copy is a complete
  acknowledgement record.

## 3. Production authority boundary (H1)

Until an explicit later cutover, **production LWT is the current production
authority**. Local SQLite must not mint canonical ids, acknowledge, or publish
live in parallel. There is no shadow mode that mints divergent IDs: shadow work
may read/record existing canonical identities, or use offline synthetic data
only.

A future cutover requires all of G-AUTHORITY: verified complete import including
orphan bindings, every legacy mint fenced, the local journal as sole canonical
authority, and Scylla reduced to verify-only mirror. A different canonical id for
the same fingerprint is an invariant conflict: stop/quarantine before visibility
where possible; never overwrite either binding. Dataset epoch is not an authority
generation or a writer fence.

## 4. Deployment shapes

```text
CURRENT PRODUCTION
UserSession -> chat-service LWT claim -> MessageRouter/live -> persistence -> Scylla
(sqlite-journal is not in this path)

EVALUATION / FUTURE ONLY AFTER G-AUTHORITY
UserSession -> Admission actor [P] -> bounded writer [P] -> rusqlite [I]
             -> local COMMIT -> live + persistence
             -> verify-only mirror [P] -> Scylla
             -> real P2 publication proof [P] -> completion/reclaim
```

No SQLite transaction is held while chat-service/Scylla is called. The current
core owns no actor, channel, network client or publisher; it is called
synchronously by its harness.

## 5. Core status against actual APIs

| Area | Current core | Remaining integration |
| --- | --- | --- |
| Lifecycle | `Journal::initialize`, `open_existing`, safe `open` alias; missing DB fails closed; `application_id`, schema, authority/dataset and clock validation; stable `flock` lock **[I][A-C]** | External authority fencing/generation; import-complete marker |
| Fingerprint | Production-compatible `payload_fingerprint` with vectors **[I][A-C]** | Keep vectors pinned; no production change |
| Admission | Exact scope, duplicate/conflict, global `admission_seq`, dense `stream_seq`, full envelope **[I][A-C]** | No local mint before G-AUTHORITY |
| Clock | `clock_state`, durable high-water, clock sequence/rollover, lead bound **[I][A-C]** | Canonical-cutover approval; import high-water seeding |
| Completion | `mark_persisted`, explicit `quarantine_batch`, monotonic transitions **[I][A-C]** | Real mirror proof; per-record obligation |
| Publication | `simulate_publish_streams`, `simulate_publish_admissions` are **evaluation-only**; `published_through_seq` blocks gaps **[I][A-C]** | Production P2 proof and publisher |
| Reclaim | Envelope removal only after state 3 + contiguous stream watermark **[I][A-C]** | Never authorize production deletion from synthetic marks |
| Discovery | `pending_page`, `pending_unsettled_page` **[I]** | Bounded production redrive driver [P] |
| Orphans | No binding-only representation; identity requires a pending row | G-AUTHORITY import design [P] |
| Authority generation | Absent; `authority_id`/clock node are not a fence | External lease/generation design [P] |
| Validation | `validate_content`: 4,000 chars + 16,000 bytes, trim-empty/control, ASCII-graphic IDs **[I][A-C]** | Gateway parity tested; no H5 code gap |
| Storage caps | `validate_bounded` rejects zero storage/identity caps unless `unsafe_allow_unbounded` is explicitly true **[I][A-C]** | Acceptance uses finite caps and no unsafe flag |
| Backup | SQLite API available in rusqlite; `backup` feature not enabled | Backup/restore + fencing [P] |
| Security | Isolated containment only | G-SECURITY review [P] |

## 6. Admission invariants

1. **Canonical before visibility** only after a successful local `COMMIT`; in
   production, only after G-AUTHORITY.
2. **Exact identity**: the scope primary key decides equality; a hash is only an
   index. A known key resolves before capacity rejection.
3. **No parallel mint**: one authority. Local acceptance cannot coexist with LWT
   acceptance or shadow divergent IDs.
4. **Full envelope** until every obligation is proven; exhaustion, deferral and
   quarantine never discard it.
5. **Dense stream**: duplicate/conflict consumes no sequence; publication is a
   contiguous per-stream watermark, never a bare per-record state.
6. **Reclaim proof**: mirror + persisted obligations and the contiguous published
   prefix, or no payload deletion.
7. **Different-ID same-fingerprint** is an invariant conflict, not a duplicate.
8. **Bounded work**: finite queue, deadlines, finite operator storage cap plus
   reserve; pressure rejects new admissions without evicting accepted work.

## 7. Sync boundary (M6)

`stream_seq` is the local publication coordinate only. Production sync still uses
a message-ID/UUID cursor whose late-arrival hole is unresolved. Stream-local P2
does not by itself close that hole, and no production cursor mechanism is
implemented here. G-SYNC must pass before deployment; storage acceptance is not a
sync claim.

## 8. Validation and finite caps (H5/M5, fixed)

`validate_content` now matches the gateway: at most 4,000 **chars** and 16,000
UTF-8 bytes, trimmed-empty rejected, control characters except CR/LF/tab
rejected; IDs are non-empty ASCII graphic, at most 128 bytes **[I][A-C]**.
`validate_bounded` is called by both `initialize` and `open_existing`: zero
`max_storage_bytes` or `max_identities` is `InvalidConfig` unless
`unsafe_allow_unbounded` is explicitly true (default `false`). Acceptance must
use finite caps and no unsafe flag. These are evaluated, not Phase D acceptance.

## 9. Acceptance and residual gates

Checkpoint policy is authoritative in [`CHECKPOINT_POLICY.md`](CHECKPOINT_POLICY.md) and
[`EVALUATION_GATES.json`](EVALUATION_GATES.json). Phase D must record on a frozen
artifact: 30 minutes at the offered load; bounded
logical backlog/WAL, reserve and explicit finite filesystem cap; SIGKILL at
admission/completion/checkpoint boundaries; acknowledged recovery; backup/restore;
restart integrity; executable `sqlite_version()` and `sqlite_source_id()`.

A crash test does not establish power-loss identity. Backup/restore does not
prove later acknowledged entries survived. G-AUTHORITY, G-ACTOR, G-SYNC and
G-SECURITY remain separate. No actor integration starts before Phase D evidence
and the relevant gate approvals.

## 10. Library/runtime decision

Use direct `rusqlite` on the dedicated bounded writer thread. `tokio-rusqlite` is
not selected. The lockfile pins `rusqlite 0.41.1` / `libsqlite3-sys 0.39.1`, but a
lockfile, generated amalgamation/header or binary-string corroboration is only
preliminary. Acceptance must run the actual executable and record its
`sqlite_version()`/`sqlite_source_id()`; runtime must be `>= 3.51.3`.

`rusqlite::Connection` is `Send` and not `Sync`; one connection per owner thread.
The `backup` feature is not enabled in the reviewed `Cargo.toml`. A pool and
per-message `spawn_blocking` are rejected.

## 11. Roadmap and blockers

| Stage | Work | Gate |
| --- | --- | --- |
| A-C | Core schema/APIs, fingerprint, clock, lock, checkpoint policy, local proofs | evaluated, not Phase D |
| D | Freeze artifact; performance + SIGKILL; runtime evidence | G-STORAGE |
| Authority | Complete import incl orphans; import-complete marker; external generation/fence; cutover | G-AUTHORITY |
| Actor | Bounded writer actor; timeouts/shutdown; no network txn | G-ACTOR after D + authority |
| Sync | Production cursor/publication; late-arrival mechanism | G-SYNC before deployment |
| Security | Independent review, then cherry-pick | G-SECURITY |

Remaining blockers: orphan/import-complete representation; authority generation
and external fencing; real mirror/persist/P2 proof; redrive driver; backup/restore;
production sync mechanism; Phase D evidence; source manifest/commit freeze.
These are pending integration gates, not prerequisites for the already-run A-C
evaluation.

## 12. Sources checked

- rusqlite 0.41.1 `Connection`/`backup`: <https://docs.rs/rusqlite/0.41.1/rusqlite/struct.Connection.html>,
  <https://docs.rs/rusqlite/0.41.1/rusqlite/backup/index.html>.
- SQLite 3.51.3/WAL-reset/WAL/backup: <https://sqlite.org/releaselog/3_51_3.html>,
  <https://sqlite.org/wal.html>, <https://sqlite.org/backup.html>.
- `tokio-rusqlite` 0.10 and current sqlx docs: <https://docs.rs/tokio-rusqlite/latest/tokio_rusqlite/>,
  <https://docs.rs/sqlx/latest/sqlx/struct.SqliteConnection.html>.
