# WAL actor integration: local admission writer

**Last updated:** 2026-12-07
**Status:** architecture proposal for work not yet implemented. This document changes no source,
Compose file, migration, or schema. It is not a durability or latency claim until the checks in §13
are executed.
**Verified against:** `per_oxo-wal` at `4646ed2`. Symbols cited below were read before this design was
written. It is consistent with [ARCHITECTURE.md](ARCHITECTURE.md),
[IDENTITY_AND_DEDUPLICATION.md](IDENTITY_AND_DEDUPLICATION.md), and
[SYNC_DESIGN.md](SYNC_DESIGN.md). SYNC_DESIGN.md is authoritative for the two-sequence admission
and per-stream publication contract; RECORD_FORMAT.md owns the concrete framing, and
RECOVERY_AND_RECLAMATION.md owns descriptor/compaction re-resolution.

## 1. Scope

Today a send is claimed before live in the session (`session.rs`: `context.claim(...)` at the DM and
room branches), then routed, then submitted to the persistence scheduler after live
(`message_router/handlers.rs`: `handle_direct_message` / `handle_room_message`). The claim is the only
durable artefact before delivery, and it stores a payload hash, not the payload. A process crash
between claim and persistence leaves a canonical identity with no message and no replay path.

This design puts one **local admission writer** in front of that path. It owns a write-ahead journal
on a dedicated blocking thread, resolves the canonical identity from a bounded hot index plus the
durable exact authority, assigns the v1 TimeUUID and timestamp once, assigns the global internal
`admission_seq` and the dense per-stream `stream_seq` atomically with the full payload in one ADMIT
frame, and only then
emits `LocallyAccepted` and allows live publication. Neither sequence is a file offset; only
`stream_seq` is a sync coordinate. The existing identity LWT is retained as an
**asynchronous create-or-verify mirror** in a DB worker; it never generates ids. chat-service remains
the system of record. No generic storage tier or second write path is introduced.

## 2. Current ceilings this design must fit

| Concern | Current bound | Source |
| --- | --- | --- |
| Identity claims in flight | 64 | `MAX_INFLIGHT_CLAIMS`, `identity.rs` |
| Outstanding acks per session | 8 | `MAX_PENDING_ACKS_PER_SESSION`, `user_session/handlers.rs` |
| Session outbound / ack channel | 100 / 100 | `session.rs` |
| Router mailbox | 16,384 | `ROUTER_MAILBOX_CAPACITY`, `message_router/router.rs` |
| One room mailbox | 2,048 | `ROOM_MAILBOX_CAPACITY`, `room_actor.rs` |
| Persistence work / RPC, live | 256 / 192 | `SchedulerConfig`, `persistance_actor/scheduler.rs` |
| Persistence work / RPC, query | 64 / 40 | same |
| Content / identifier | 4,000 chars / 128 bytes | `validate.rs` |
| WebSocket message / frame | 64 KiB / 16 KiB | `routes.rs` |
| Session drain + persistence drain | 15 s + 15 s | `startup.rs`, `state.rs` |
| Read-receipt validate / commit job | 6 s / 7 s | `JobPolicy`, `retry.rs` |

These are the pre-WAL bounds. The send-path 64-claim admission is replaced by the local authority;
mirror workers stay within the existing work pools and never spawn unbounded tasks. The journal adds
a bound, not an unbounded queue behind these. Read receipts keep their current validate→commit path
and budgets and are not journaled in this slice; an uncommitted receipt still ends as `Retryable` at
shutdown.

## 3. States and invariants

| State | Meaning | Client-visible |
| --- | --- | --- |
| `Prepared` | authorization proof passed, payload queued; ids/sequences assigned at append | none |
| `Appended` | full frame written to the kernel (`write(2)` returned for every byte) | `LocallyAccepted` |
| `Mirrored` | async create-or-verify matched the locally assigned id/time/fingerprint | none |
| `Persisted` | Settle bits 0-1 (`MIRRORED`, `PERSISTED`): matching claim verified, canonical message write plus every required conversation/room/membership side effect durable; discovery may still lag and this state must not wait on per-stream publication or quarantine | `pendingPersisted` |
| Stream projection ready | Stream-level `ready_prefix_seq` covers this record: its projection row is acknowledged at the required write quorum. Not a per-record bit under P2 and not a publication proof | none |
| Stream published | Stream-level `last_published_seq` covers this record after the head CAS or resolved commit; the ordered publisher recorded it | none |
| `LiveNotified` | live fanout attempted; best-effort, never a completion condition | live frame, if it fit |
| `Sealed` / `IdentityOnly` | `Sealed` when bits 0-1 hold and the stream's `last_published_seq` covers the record; a later verified replacement may drop payload and retain only the exact binding (`IdentityOnly`) | completed identity |
| `Rejected` | refused before append; no record exists | `explicitRejected` |
| `Deferred` | scheduler rejection or retry budget exhausted; record stays on disk | still locally accepted |
| `Quarantined` | retained work blocked on a defined failure; an operational write/publication failure blocks only its own typed stream; an identity/mirror conflict is a global integrity event (§7), not routine stream-local quarantine | conflict/blocked event |

Invariants:

1. **Canonical before live.** One exclusive authority, a complete offline historical import, and a
   durable exact identity authority mean the canonical id is resolved (hot index or exact cold
   lookup) before append. A same-scope different-payload conflict is rejected **before** append and
   live, not repaired later.
2. **Accepted implies appended.** `LocallyAccepted` and live publication happen only after the
   complete frame is written and process state is updated. No frame, no acceptance, no live frame.
3. **No fsync is required for process-crash recovery.** "Written" means flushed through `write(2)`
   into the kernel page cache. `SIGKILL` does not discard page cache, so a same-kernel restart
   recovers every appended frame. Host, kernel, power, or disk failure is not covered; a later fsync
   mode is a different promise and benchmark.
4. **Envelopes are immutable.** State transitions live in the in-memory index and append-only
   completion records. An appended frame is never rewritten in place.
5. **Completion is per-record PERSISTED plus a stream-level published prefix.** Reclamation requires
   `MIRRORED` and `PERSISTED` (matching claim; canonical message plus every required
   conversation/room/membership side effect) **and** `stream_seq <= last_published_seq`. The ordered
   publisher proves the published prefix with quorum-acknowledged projection rows and a CAS head;
   per-record `PROJECTION_READY`/`PUBLISHED` bits are optional legacy/observability and are not
   required. `Persisted` (bits 0-1) is not publication, and neither a database row write nor
   `LiveNotified` permits reclaim.
6. **Quarantine is retained until repair; its reach depends on the reason.** A routine permanent
   canonical/publication failure blocks only its own typed stream's prefix; other streams publish and
   reclaim independently. An identity or invariant breach (for example a mirror disagreement that
   proves the local authority was incomplete) is different: it fails new admission closed globally
   until resolved. Neither case is ever retired by an operator shortcut, and global resources can
   still be exhausted first.
7. **No exactly-once delivery.** Retries, coalescing, and recovery can repeat a live frame. The
   journal provides payload durability and replay, not deduplicated WebSocket delivery.
8. **Anonymous or invalid scope is never admitted.** An empty/malformed project, sender, kind, or
   destination is rejected before append and before any identity allocation.
9. **No physical record offset is a public id.** `frame_lsn` and byte offsets are internal recovery
   coordinates only. `admission_seq` is internal recovery/dispatch order and never appears in a
   client token. `stream_seq` is the only sync coordinate and may appear inside an opaque scoped
   cursor; neither sequence substitutes for the canonical message ID.
10. **Two sequences, one append; fixed intra-record order.** The same writer assigns
    `admission_seq` and dense `stream_seq` and commits both with the entire payload in one ADMIT
    frame. Within one record the order is mirror → canonical write and all required
    metadata/membership side effects → sync projection; different records may complete out of
    order. A later READY cannot skip an earlier unresolved entry in its own stream.

## 4. Writer threading and ownership

- One dedicated OS thread owns the open segment, append offset, `frame_lsn`, UUID/tick allocation,
  the global `admission_seq` allocator, the bounded and checkpointed per-stream `next_seq` map, and
  the identity-binding index. It is the only thread that calls `write`, `flush`, `fsync`, `rename`,
  or `unlink` for the journal.
- The writer never reads the payload backlog, waits on the database, or scans recovery work. It
  appends and retires; a separate bounded dispatcher reads descriptors and drives DB workers (§9).
- Async actors communicate through a **bounded mpsc** of admission descriptors. The room actor,
  router, and session loops never block on disk and never hold an actor lock across I/O; a full
  channel is an immediate `explicitRejected` (retryable), never a queued task.
- Capacity is checked in the writer **before `stream_seq` allocation**, so a rejected admission
  never consumes a dense sequence or leaves a hole. The order is: (1) the per-stream cap on
  **unretired work above that stream's `published_seq`** (not all pending work, so healthy lag does
  not throttle); (2) the parent-project aggregate, which prevents many blocked streams from
  consuming the global budget; (3) the global pending cap, which is final. A per-stream cap must be
  at least `MAX_FRAME + one-message headroom`, so at least one message can make progress. Rejection
  is a typed, retryable **`stream pending capacity`** error, distinguishable from generic overload.
  Nothing is evicted, and already-accepted messages still publish after repair. Approval tradeoff:
  a blocked stream refuses its own new sends rather than eventually stopping all tenants.
- Identity assignment, sequence assignment, and append are serial. A duplicate key found in the
  index coalesces onto the existing record; each session may hold at most one waiter for it, total
  waiters are bounded by active sessions and admission quotas, and a duplicate beyond the bound is
  rejected retryable. Cancellation drops a waiter, not the accepted record.
- A session may attach at most one waiter to a given canonical record. Every waiter has an absolute
  monotonic deadline (proposed 15 s, to be approved), including deferred/quarantined work. Expiry
  releases its ack slot and reports retained-pending/quarantined status with the canonical ID;
  it never cancels the record or reports it as not accepted. A legacy client's timeout stays
  retryable under its existing acknowledgement contract. Test that a blocked record cannot occupy
  all eight session slots indefinitely.
- After append the writer stores only a bounded descriptor `{generation_id, admission_seq,
  server_message_id, payload_fingerprint, kind, durable_settle_bits}` where `durable_settle_bits`
  carries the per-record `MIRRORED`/`PERSISTED` facts; publication is tracked by the stream's
  `last_published_seq`, not a per-record bit. It carries no offset.
  Payload bytes are not copied into queues; a reader resolves a locator at read time and validates
  generation, header, `frame_lsn`, `admission_seq`, `server_message_id`, fingerprint, and payload
  CRC. If `generation_id` no longer matches `CURRENT`, the descriptor is stale: re-resolve by
  `(admission_seq, server_message_id, fingerprint)` only after compaction quiescence. The recovery
  worker owns this protocol; no stale offset is dereferenced. Backlog lives on disk.
- Completion notifications are coalesced into batches (at most 256 records or 1 MiB) on a separate
  bounded channel. Router and session loops never walk the backlog. A lost completion may not release
  state or permit reclamation: the record stays unretired and is re-emitted by a bounded rescan until
  acknowledged. Completion pressure backpressures retirement, not the append path.
- The dispatcher performs a bounded rescan of the **durable pending index every turn**, not only of an
  ephemeral retry queue. Retry exhaustion returns the descriptor to that retained backlog. The scan
  budget and per-tenant quantum are bounded; it never runs on the writer thread.

## 5. Envelope

Every appended record is self-describing enough for a recovery worker to re-drive the mirror and
persistence writes without the in-memory router, user registry, session map, or room membership map.

| Field | Why recovery needs it |
| --- | --- |
| `envelope_version`, `frame_lsn`, `authority_id`, `epoch`, `segment_ordinal`, `length`, `crc32c` | RECORD_FORMAT framing, torn-tail detection, physical recovery order; all internal |
| `admission_seq` | global internal recovery/dispatch order; never a cursor or public id |
| `stream_seq` | dense per typed stream `1,2,...`; the only sync coordinate |
| `kind` (`DIRECT` / `ROOM`) | selects the typed stream and `WriteDM` vs `WriteRoomMessage` |
| `project_id`, `sender_id`, `destination_id` (peer) or `room_id` | full claim scope and DB keys |
| `client_message_id` | existing idempotency key and claim lookup |
| `message_id` (v1 TimeUUID), `tick_100ns`, `created_at_ms` | assigned once by the writer; must agree |
| `content`, `payload_fingerprint` | stored payload and fingerprint check |
| `auth_attest` | ≤168 B exact immutable authorization-envelope digest + room proof (incarnation nonce, single-use token id) or DM bounds |
| `delivery_hint`, `received_at_ms` | notification metadata; never a routing dependency |

`respond_to`, sender channels, and membership maps are deliberately absent: they are process-local
ephemeral state. `frame_lsn`, segment ordinals, and offsets are never public ids. The envelope and
directory layout are immutable within a format version. A future retention/GC refactor will need an
explicit `list_segments` API; it is not designed or added here.

RECORD_FORMAT v1 is the concrete authority for `MAX_CONTENT_BYTES`, `ADMIT_MAX`,
`FRAME_ADMIT_MAX`, `MAX_FRAME`, the identifier bound, and the `auth_attest` bound. ACTOR references
those constants by name and does not restate their values; the capacity discussion below is generic
over them and must follow any final adjustment. The sequence semantics above remain SYNC_DESIGN's
contract.

## 6. Room membership and authorization attestation

`RoomActor` remains the single live-membership owner (`room_actor.rs`: `handle_send_message`
checks `self.members` before reserving persistence). The journal adds no second authorizer and the
router does not authorize. The existing membership map is process-local and is **not** a durable
room ACL; no persistent authorization is claimed.

1. On a send, the actor checks live membership and mints a private internal **admission proof**
   (not a client-supplied token). It binds the SHA-256 of the exact immutable authorization
   envelope the actor prepared (scope, kind, client message id, payload, delivery hint, and
   membership snapshot) plus a `RoomActor` process-incarnation nonce and a single-use token id with
   a bounded expiry. The writer verifies that digest first and only then inserts the canonical
   id/time and sequence locators it alone controls; any covered-field change fails closed.
2. The proof id is registered in a bounded single-use table owned by the actor and consumed at
   handoff. The writer accepts a room record only with a live proof object for that room and
   recomputes the authorization-envelope digest; a missing, expired, reused, wrong-incarnation, or
   digest-mismatched proof fails closed before append.
3. The handoff is bounded (bounded mpsc). A full handoff is an explicit, retryable rejection, not a
   block on the actor loop.
4. After append, the actor is notified and performs the best-effort live fanout.
5. `RemoveMember` after step 1 does **not** revoke an already-prepared send. The admission decision is
   a semantic snapshot of the members observed for that proof. A send prepared after the leave
   observes the new membership and is rejected. There is no TOCTOU window in which an authorized
   sender is retroactively invalidated, and none in which a non-member is admitted.

Every new payload, DM included, carries an authorization attestation with its bounds. For a DM that
is the tenant and self/recipient checks already performed before `ClaimKey`; for a room it is the
proof above. The attestation is evidence of the decision, not a re-evaluated credential. After a
process restart the old incarnation nonce and token table are gone, so an old proof can never admit a
new live send. Replay and recovery use the auth snapshot stored in the accepted journal record; they
never re-authorize and never mint a live admission. Live fanout still uses the current member map, so
a member who left between append and fanout may miss the frame; only best-effort delivery is affected,
because the payload is already durable. Room sync membership is a separate blocking gate and is not
granted by this proof.

## 7. Identity: local authority and async create-or-verify mirror

The writer does **not** ask the database for an identity on the hot path; a cold hot-index miss
consults the durable exact authority, and the worker does **not** generate an identity.

- **Durable exact authority, bounded hot index.** One exclusive process owns the journal and a
  complete offline import of every historical claim. Exact bindings are retained indefinitely in
  Scylla (or the local identity generation in `local_only` mode); the RAM index is a bounded hot
  window. On reserve it checks the hot index, then the exact authority on a cold miss, before
  appending:
  - binding exists and the payload fingerprint matches → return the existing canonical id/time,
    coalesce pending work, or journal the first supplied payload for an imported binding-only claim;
  - binding exists with a different payload → `Conflict` **before append and before live**;
  - proven absent → allocate a 100 ns tick and v1 TimeUUID, derive `created_at`, append, then emit
    `LocallyAccepted` and publish live;
  - authority unreachable on a cold miss → typed retryable, **never mint**.
- **Worker mirrors asynchronously.** After append the DB worker calls a **new**
  `MirrorClaimIdentity` create-or-verify RPC carrying the supplied canonical id/time. The existing
  `ClaimMessageIdentity` RPC mints its own id and cannot accept a supplied one, so this is a
  protocol change that must be coordinated with the identity worker; it need not change the Scylla
  schema. chat-service independently validates scope, v1 layout, `timestamp == id` milliseconds,
  content bounds, and the recomputed fingerprint, then performs the existing LWT create-or-verify:
  an existing row must match id, time, and fingerprint.
- **Existing trust guard stays.** `validate_claimed_identity` and `enforce_claimed_identity` remain;
  `WriteDM`/`WriteRoomMessage` still require a matching claim and have no bypass.
- **Mismatch is an integrity event, not routine quarantine.** Under one authority plus a complete
  import there is no legitimate cross-authority conflict. If the mirror nevertheless finds a
  different canonical id or fingerprint, admission fails closed **globally**: alert and retain the
  record, but never silently prefer the local or the remote id. Resolution requires the explicitly
  approved same-payload alias procedure; otherwise the record stays blocked. This is not normal
  provisional convergence and not the ordinary stream-local quarantine path. Conflict-before-live is
  conditional on the verified complete import and exclusion of every other claim producer; if either
  precondition was violated, a later mirror alarm cannot retract a live frame already sent.

An existing sealed/orphan binding may append a payload-bearing record for the same id to heal it,
but it never allocates a new id and never publishes a conflicting one.

No latency achievement is claimed. The earlier pre-freeze benchmark observed a claim mean of
11.126 ms; the proposed supplied-identity mirror has not been measured. This document does not claim
a sub-5-ms `Persisted`; any such target is a separate feasibility/approval gate. `LocallyAccepted`
is process-recoverability; `Persisted` is later.

## 8. Persistence dispatch, publication, and reclamation

The journal record stays authoritative until the per-stream completion set exists. The existing
scheduler is still the dispatch mechanism (`submit_persist_direct_message` /
`submit_persist_room_message` → `spawn_bounded` → `run_with_retry`), but it is a consumer of retained
records, not the durability boundary.

- **Intra-record order is fixed; inter-record order is not.** For one record: mirror →
  canonical write and all required metadata/membership side effects → sync projection. Workers may
  finish different records out of order.
- **Scheduler rejection after live is acceptable.** The record is `Appended` and retained.
  `AdmissionError::Overloaded` or `ShuttingDown` moves it to `Deferred`; a background dispatcher
  submits it later. Publishing live before persistence remains allowed.
- **Retry exhaustion is scheduling state.** When `run_with_retry` exhausts its attempt or time
  budget, the record remains `Deferred` on disk. The journal, not the 10 s job budget, decides
  retention.
- **Permanent invalid is quarantined until repaired.** A non-retryable canonical/publication error
  moves the record to `Quarantined`: payload and exact binding retained, **only its own typed
  stream's prefix blocked**, alerts raised. Other streams publish and reclaim independently. An
  identity/mirror conflict is not this routine path: it is the global integrity event in §7. Repair
  is writer-appended under operator authorization at the **same admission/stream position**; it never
  skips, allocates a new id, discards the record, or consumes a new sequence. If the repair attempt
  budget is exhausted, the record remains retained; recovery requires an approved budget extension
  with a capacity recheck, never discard or skip. The concrete repair control-frame encoding belongs
  to RECORD_FORMAT, not this document. An irreparable record stays blocked.
- **Completion is two-staged per record and prefix-based per stream.** After the mirror and the
  canonical message write plus all required conversation/room/membership side effects are confirmed,
  the record has bits 0-1 (`MIRRORED`, `PERSISTED`) and may acknowledge `pendingPersisted`; discovery
  may still lag, and this milestone must not wait on per-stream publication or quarantine. The sole
  fair publisher then writes the stream's projection rows in dense `stream_seq` order, waits for all
  rows in the contiguous batch to be acknowledged at the required write quorum, and CASes
  `ready_prefix`/`last_published` from the verified previous head. No per-record READY or PUBLISHED
  bit is required or written. Payload reclamation requires bits 0-1 **and**
  `stream_seq <= last_published_seq`. A later-ready record cannot skip an earlier unresolved entry
  in the same stream. `Persisted` (bits 0-1) and `LiveNotified` without the stream prefix never
  permit reclaim.
- **Acks stay honest.** `pendingPersisted` means the claim mirror and required database effects are
  durable; the sync projection is not yet published. Do not couple the ack to any stream watermark.
  A stuck entry delays discovery only for its own stream; other streams continue.
- **Read receipts** are not journaled here. Their validate/commit jobs keep `WorkClass::Query` /
  `WorkClass::Live`; shutdown cancellation completes them as retryable.

## 9. Startup, recovery, and fairness

1. Take an exclusive lock on the journal directory. A second writer fails fast rather than
   corrupting the log.
2. A startup scanner (not the admission writer) validates segments. It seals **only** a
   provably incomplete EOF tail in the final segment (a length prefix that runs past EOF, or a
   partial frame ending exactly at EOF). A complete frame with a bad CRC, any invalid frame in a
   non-final segment, an interior gap, or an unknown format fails closed: refuse to serve and alert,
   rather than guessing or sealing.
3. Rebuild the complete local identity-binding index, both sequence counters (global
   `next_admission_seq` and the bounded per-stream `next_seq` map), per-stream publication state,
   and per-stream quarantine state from the verified snapshot/checkpoint and complete frames. A
   fully written frame killed before the in-memory `Appended` update is still recovered: recovery
   may persist a message whose sender never saw `LocallyAccepted` (at-least-once).
4. Start serving once the index and counters are rebuilt. A separate bounded dispatcher drains the
   disk backlog by **rescanning the durable pending index every turn**, not only an ephemeral retry
   queue; it never shares the writer's thread or makes the writer wait on the database. Descriptors
   are generation-qualified and carry no offsets; readers validate on read, and re-resolve by
   `(admission_seq, server_message_id, fingerprint)` after compaction quiescence. The recovery worker
   owns this protocol.
5. The dispatcher uses bounded per-tenant turns (round-robin by tenant and stream, with a quantum
   and batch cap), so one tenant's backlog cannot starve another tenant or new admissions. No generic
   lanes are added; the existing live/query pools bound DB workers.

## 10. Shutdown and SIGKILL

1. **Stop WebSocket reads.** Stop accepting new frames/upgrades and stop the read side of existing
   sessions. The writer is still accepting admissions at this point.
2. **Drain sessions and router into the still-open writer.** Bounded drain: each session finishes
   frames it has already read, and the router forwards the admissions it already owns. The writer
   remains accepting until this drain reaches its barrier.
3. **Close admission.** The writer stops accepting and answers queued-but-unappended descriptors
   with `explicitRejected` (retryable). No half-prepared record survives.
4. **Drain workers.** Give admitted DB jobs the existing separate 15 s
   (`state.rs`: `shutdown_persistence`); cancellation leaves unpersisted records on disk. Drain
   completions and re-emit unacknowledged ones from the index; do not release or reclaim state just
   because a notification was lost.
5. **Close the journal and retain state.** Close segments and retain every non-sealed and every
   quarantined record. Clean shutdown may perform additional sync operations as hardening; a
   host-restart guarantee would require a separately specified namespace and file durability
   protocol. It is not implied by this process-crash invariant.

**The current code has no router barrier or ordered writer-close primitive.** Step 2 is a future
primitive that must be implemented and tested before this shutdown order is claimed; today's
`startup.rs` drain does not provide it, and the old "router barrier" wording was an assumption.

**SIGKILL invariant:** every `LocallyAccepted` record is fully in the kernel, and the restart scan
recovers every complete frame. If live publication failed (mailbox full, session gone), only the
in-memory notification is lost; payload and completion path remain.

## 11. Wire events and compatibility

New server-to-client events, gated by a versioned capability (`wal_events_v1`) negotiated before any
change to acknowledgement meaning:

- `explicitRejected { client_message_id, reason, retryable }` — refused before append.
- `LocallyAccepted { client_message_id, message_id, timestamp }` — appended with the canonical id;
  process recoverable, not yet mirrored.
- `pendingPersisted { client_message_id, message_id, timestamp }` — claim mirror and required
  database effects durable (settle bits 0-1); the sync projection is not yet published.
- `identityConflict { client_message_id, message_id }` — integrity event: admission fails closed
  globally, neither id is silently preferred, and the record stays blocked unless the explicitly
  approved same-payload alias procedure resolves it. Not a normal outcome.

Legacy clients keep today's `MessageAck` contract: `Persisted` still means chat-service confirmed the
write (`chat.rs`: `MessageAck`). A server must not report `LocallyAccepted` as
`MessageAck::Persisted`; until the client negotiates `wal_events_v1`, it receives legacy acks only.
New fields are additive and serde-defaulted; no existing frame is reinterpreted.

## 12. Proposed capacities (not implemented, not hard numbers)

These are sizing inputs and review proposals, not measured facts and not code. ACTOR references
RECORD_FORMAT/RECOVERY constants by name; their values and any final byte counts are owned by those
documents. Enforcement is before `stream_seq` allocation and before `LocallyAccepted`.

| Bound | Value | Basis |
| --- | --- | --- |
| Max frame / content | `FRAME_ADMIT_MAX` / `MAX_FRAME`, `MAX_CONTENT_BYTES` | RECORD_FORMAT owns the values |
| Pending payload | `MAX_PENDING_COUNT` / `MAX_PENDING_BYTES` | RECOVERY §8 |
| Quarantine | `MAX_QUARANTINE_COUNT` × `FRAME_QUARANTINE_MAX` | RECOVERY §8; current sizing tracks the pending population, not a stale fixed cap |
| Per-stream pending | unretired records/bytes above that stream's `published_seq`; cap `>= MAX_FRAME + one-message headroom` | progress guarantee; checked first |
| Per-project aggregate | sum of its streams' pending caps; below global | prevents many blocked streams |
| Global pending | `MAX_PENDING_COUNT` / `MAX_PENDING_BYTES`; checked last | final bound |
| Identity bindings | durable exact authority + bounded RAM hot window `N_hot` | IDENTITY §9; cold miss resolved exactly, never guessed |
| Journal quota | deployment `Q`; `ARENA` / `RESERVE` / `FULL_ARENA` and peak are authoritative in RECOVERY §8, not duplicated here | RECOVERY §8 |
| Waiters | 1 per record per session; finite absolute deadline (15 s proposed) | adversarial review; ack slot released on expiry, record unchanged |
| Completion batch | 256 records / 1 MiB; 1,024 descriptors | proposal to keep completions off live loops |
| Recovery quantum | 64 records or 4 MiB per tenant turn | fairness proposal; not a new lane |

The per-stream `next_seq` map is bounded by the number of typed streams in the selected dataset and
is checkpointed with the manifest/snapshot; its exact count and bytes are an inventory/snapshot
budget, not a guessed constant. The map and checkpoint must fit the reserved control space.

Concrete checks:

- `floor(MAX_PENDING_BYTES / FRAME_ADMIT_MAX)` maximum-size pending frames; for smaller frames
  `MAX_PENDING_COUNT` binds first. Admission requires `free >= RESERVE + FRAME_ADMIT_MAX`,
  `identity_count < N_hot`, and all three pending caps; no admission may consume `RESERVE`.
- `SEGMENT_TARGET / FRAME_ADMIT_MAX` is the maximum frames per segment; both constants are owned by
  RECORD_FORMAT. The journal quota `Q` is a deployment input; `ARENA`, `RESERVE`, `FULL_ARENA`, the
  compaction policy, and their peak are authoritative in RECOVERY §8, not restated here. These are
  not outage capacities.
- Quarantine metadata is bounded by the admitted population, not an independently smaller cap. A
  routine canonical/publication quarantine blocks only its own stream's publication, but remains a
  global resource; an identity/invariant conflict is the separate global fail-closed case. Per-project
  pending-byte, lifetime-binding, and
  queued-byte quotas are required, and the enforcement order is per-stream, then per-project, then
  global, always before `stream_seq` allocation. Quotas limit one tenant's consumption; they do not
  replicate or fence.
- Identity memory includes every exact scoped hot key: three 128-B scope fields alone are 384 B per
  binding, before UUIDs and index overhead. RECOVERY §8's worked example is the conservative full
  index bound; the retention decision (IDENTITY §9) makes the hot cap `N_hot` and the durable exact
  authority the cold path. At the hot cap, new work is deferred or new keys are rejected; nothing is
  evicted while young/pending. A cold duplicate resolves via the authority, never by minting.
- Required size is computed from the actual imported inventory (IDENTITY_AND_DEDUPLICATION.md §8);
  migration does not proceed if the identity memory, stream-counter map, or journal cannot hold it.
- Quarantine and capacity are separate: quarantine blocks its own stream's publication, while a
  global first-exhausted resource (identity, pending bytes/count, quarantine count, reserve) can
  still stop new admission. A blocked stream never blocks another stream's discovery or reclamation.
  The explicit approval tradeoff is that the blocked stream refuses its own new sends; this is
  preferred over eventually stopping admission for all tenants. Already-accepted messages still
  publish after repair, and nothing is evicted.
- Disk is a new operational requirement. A local writable directory is required; current Compose
  files are not edited here. A container writable layer survives a process restart on the same host
  but not container recreation, so a persistent mount is an operator prerequisite.

## 13. Verification required before this is claimed

Not executed. The design is not proven until at least: `SIGKILL` after `LocallyAccepted` recovers
the exact payload; `admission_seq` and dense per-stream `stream_seq` are committed atomically with
the full frame and survive restart; duplicate submissions coalesce with one waiter per session and a
finite deadline; cancellation/expiry of one waiter does not abort the record; a same-scope
different-payload conflict is rejected before append and live; `RemoveMember` racing a prepared proof
preserves the snapshot decision; a mirror/identity conflict fails admission closed globally without
silently preferring either the local or remote id, and only an approved same-payload alias resolves
it; repair attempt-cap exhaustion remains retained and needs an approved budget extension with a
capacity recheck; an old room proof after restart cannot admit a new live send;
replay uses the stored auth snapshot without re-authorizing; an anonymous/invalid scope is rejected
with no identity allocated; scheduler overload produces `Deferred` and later persistence; permanent
invalid is quarantined forever and blocks only its own stream while another stream publishes and
reclaims; `PERSISTED` (bits 0-1) without the stream published prefix blocks reclamation and
survives restart; a lost completion does not reclaim and is re-emitted by a durable-index rescan;
a generation-stale descriptor is not dereferenced and is re-resolved by stable keys after compaction
quiescence; a bad-CRC complete frame fails closed instead of truncating; full identity/pending/
quarantine capacity rejects new keys while existing keys resolve; shutdown follows stop-reads →
drain sessions/router into the still-open writer → close admission → drain workers → close, and the
missing router barrier is explicitly marked unimplemented; and startup fairness holds between a large
recovery backlog and new tenant traffic. No benchmark or latency target—including the unproven
`Persisted < 5 ms`—is claimed until measured.

## 14. Where each piece lives (current symbols)

| Concern | Symbol |
| --- | --- |
| Claim-before-live today | `session.rs`: `context.claim`, DM/room branches |
| Existing claim contract | `identity.rs`: `ClaimKey`, `IdentityClaimer`; chat-service `claim_message_identity` |
| Existing trust guard | `identity.rs`: `validate_claimed_identity`; `chat_services.rs`: `enforce_claimed_identity` |
| Async mirror (new protocol) | `MirrorClaimIdentity` supplied-canonical create-or-verify; coordinate identity worker |
| Sequence/publication contract | `SYNC_DESIGN.md` §4/§6: `admission_seq` + `stream_seq`; dense ordered projection batch all quorum-acknowledged, then one per-stream head CAS; no per-record READY/PUBLISHED |
| Frame bounds | `RECORD_FORMAT.md`: `FRAME_ADMIT_MAX`, `MAX_FRAME`, and related constants; values owned there |
| Descriptor/compaction | `RECOVERY_AND_RECLAMATION.md` §4: generation-qualified descriptor, stable-key re-resolution |
| Current live-before-persist | `message_router/handlers.rs`: `handle_direct_message`, `handle_room_message` |
| Room membership / proof | `room_actor.rs`: `handle_send_message`, `members`; new private `RoomAdmissionProof` (envelope digest + incarnation nonce + single-use token) |
| Bounded retry / admission | `retry.rs`: `JobPolicy`, `spawn_bounded`; `scheduler.rs`: `SchedulerConfig` |
| Persistence submission | `persistance_actor/handlers.rs`: `submit_persist_direct_message`, `submit_persist_room_message` |
| Shutdown budgets | `startup.rs`: `SHUTDOWN_GRACE`; `state.rs`: `shutdown_persistence`; no router barrier exists today |
| Wire ack surface | `chat.rs`: `MessageAck`, `MessageStatus`, `MessageAckResponse` |
