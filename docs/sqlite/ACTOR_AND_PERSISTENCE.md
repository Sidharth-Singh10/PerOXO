# Actor integration and persistence

**Status:** the `sqlite-journal` core is evaluated through Phase A-C; **Phase D is
not passed**, no actor is wired, and the crate remains isolated. Production LWT
is still the current authority. **[I]** implemented in the core, **[P]** proposed,
**[A-C]** evaluated by current evidence only.

Source status: reviewed against the uncommitted draft snapshot; the immutable code
freeze is not yet committed. Earlier snapshot references are not HEAD evidence.
Draft evidence: 8 lib + 25 integration tests pass; target clippy; not acceptance.

## 1. Current production path

```text
UserSession -> chat-service LWT claim + read-back -> MessageRouter/live
            -> existing PersistenceScheduler -> chat-service Write -> Scylla
```

The session uses `ClaimKey`/`ChatServiceIdentityClaimer`; the router submits to
the bounded scheduler; `WriteDM`/`WriteRoom` still require the exact claim. That
path is unchanged by this design.

| Existing bound | Value |
| --- | --- |
| In-flight identity claims | 64 |
| Outstanding acks per session | 8 |
| Persistence ack timeout | 20 s |
| Live work / RPC permits | 256 / 192 |
| Query work / RPC permits | 64 / 40 |
| Router mailbox / room mailbox | 16,384 / 2,048 |
| Session outbound / ack channel | 100 / 100 |

## 2. No parallel authority (H1)

No actor integration may mint local canonical ids, acknowledge, or publish live
while LWT is the production authority. There is no shadow mode that mints
divergent IDs. Shadow work may only read/record existing canonical identities or
use offline synthetic data. G-AUTHORITY (verified complete import incl. orphan
bindings, every legacy mint fenced, sole local authority, verify-only mirror)
must pass before any local mint/live path is enabled.

## 3. G-ACTOR ownership rules

- One dedicated OS thread owns the writer `Connection` and `Journal`; one bounded
  command queue; finite per-session waiters; absolute deadlines. A full queue is
  an immediate typed retryable rejection, never an unbounded task queue.
- Direct `rusqlite`; no connection pool, no per-message `spawn_blocking`, and
  never a SQLite call from a Tokio worker. `tokio-rusqlite` is not selected.
- No SQLite transaction may be held across an `.await`, RPC or network call.
  Mirror/persist/publication workers finish network work first, then send a short
  local completion command.
- Shutdown order: stop reads; drain sessions/router into the still-open writer;
  close admission; drain bounded workers; stop checkpoint; close the journal.
  The reviewed code has no router barrier/ordered writer-close primitive; that is
  an implementation blocker, not an assumed property.
- Timeout and cancellation release a waiter/ack slot; they never cancel an
  accepted record or turn a retained record into "not accepted".

## 4. Admission protocol

Actual core calls **[I][A-C]**:

- `Journal::initialize` creates a new authority; `open_existing`/`open` never
  create a missing database;
- `admit(AdmissionRequest) -> Accepted|Duplicate`, or typed conflict/capacity/
  clock/invalid/busy error; duplicate returns the stored canonical pair;
- an ambiguous commit returns retryable uncertainty after exact-key resolution;
  only a successful `COMMIT` authorizes local acceptance;
- `lookup_admission`, `lookup_scope`, `pending_page`, `pending_unsettled_page`
  provide bounded read/discovery;
- `mark_persisted`, `quarantine_batch`, `simulate_publish_streams`,
  `simulate_publish_admissions`, `reclaim`, `maintain`, `diagnostic` and
  `close_with_report` are explicit operations.

The core has no actor, channel, writer-thread wrapper, publisher, network client
or redrive driver. Those are **[P]**.

## 5. Persistence and the mirror obligation (M1)

The existing scheduler keeps its live/query work and RPC permits, retries and
deadlines. The future persistence worker must:

1. verify/mirror the claim through a supplied-canonical, **verify-only**
   operation; never mint a different id;
2. call the existing `WriteDM`/`WriteRoom` claim gate and required side effects;
3. report a verified per-record mirror/persist completion to the writer.

`mark_persisted` and the `simulate_publish_*` methods are **synthetic local
obligations** for evaluation. They are not real mirror, database-persist or P2
proofs and cannot authorize production payload deletion. A real per-record
mirror state (unverified/verified/conflict) and production publication proof are
missing gates. Different-id/same-fingerprint is a conflict, never overwrite.

## 6. Redrive and permanent failure (M2)

The core exposes bounded `pending_page`/`pending_unsettled_page` APIs **[I]**, but
there is **no production redrive driver** and no claim that one exists.

Proposed driver **[P]**: a reserved, bounded scheduler lane at startup and on
manual recovery, paging unsettled rows with a fixed budget, re-driving mirror and
persist obligations under the same canonical id, and quarantining permanent
failures. It must not starve live/query work, must be observable, and must retain
the envelope on exhaustion. Startup/manual recovery policy, retry caps and
quarantine transitions remain approval items.

## 7. Maintenance blocks the writer (M7)

`maintain()` performs reclaim, identity-status projection and occasional
`incremental_vacuum` synchronously on the writer **[I]**. It can block admissions
for a measurable cohort. Do not claim a strict admission bound until maintenance
cohort duration, shutdown interaction and worst-case vacuum are measured. The
future adapter must schedule maintenance between admission batches with a budget
and report it separately.

## 8. Checkpoint worker

Checkpoint policy is authoritative in [`CHECKPOINT_POLICY.md`](CHECKPOINT_POLICY.md)
and [`EVALUATION_GATES.json`](EVALUATION_GATES.json). The reviewed core implements
the candidate scheme: PASSIVE-only normal path,
100 ms backlog / 500 ms idle, logical soft/hard/resume 8/64/32 MiB, physical
64/256 MiB alarms (never size-triggered RESTART), controlled idle/maintenance/
emergency FULL/RESTART/TRUNCATE, bounded wait; reserve >=528 MiB plus finite
cap. `wal_autocheckpoint=0`;
`journal_size_limit` is a reset hint, not an active cap. These are an engineering
candidate, not a product SLA; Phase D has not validated them under the acceptance
workload. Acceptance must record the running executable's `sqlite_version()` and
`sqlite_source_id()`; a lockfile or generated header is insufficient.

## 9. Security gate

G-SECURITY is independent: the containment is isolated and pending review;
cherry-pick only after the review passes. It is not a dependency of the journal
core and must not be described as integrated.

## 10. Roadmap and blockers

| Stage | Work | Gate |
| --- | --- | --- |
| A-C | Core APIs/state above | evaluated, not Phase D |
| D | Frozen-artifact performance + SIGKILL; runtime evidence | G-STORAGE |
| Authority | Import/orphan/import-complete; external generation/fence; cutover | G-AUTHORITY |
| Actor | Bounded writer/actor, timeouts, shutdown, no network txn | G-ACTOR after D + authority |
| Sync | Production publication/cursor | G-SYNC before deployment |
| Security | Independent review, then cherry-pick | G-SECURITY |

Blockers: no actor/thread wrapper or router barrier; no real mirror/persist/P2
proof; no redrive driver; no orphan/import-complete; no authority generation;
maintenance bound; Phase D; source manifest/commit freeze. These are integration
gates, not prerequisites for the A-C core or Phase D storage run. No actor
integration before Phase D evidence and gate approval.

## 11. Sources checked

- rusqlite 0.41.1 `Connection`: <https://docs.rs/rusqlite/0.41.1/rusqlite/struct.Connection.html>.
- SQLite WAL/checkpoint: <https://sqlite.org/wal.html>,
  <https://sqlite.org/pragma.html#pragma_wal_checkpoint>.
- `tokio-rusqlite` 0.10 and current sqlx docs: <https://docs.rs/tokio-rusqlite/latest/tokio_rusqlite/>,
  <https://docs.rs/sqlx/latest/sqlx/struct.SqliteConnection.html>.
- Existing bounds/flow: `peroxo/src/actors/persistance_actor/{scheduler,retry,handlers}.rs`,
  `peroxo/src/actors/user_session/identity.rs`, `peroxo/src/actors/message_router/handlers.rs`.
