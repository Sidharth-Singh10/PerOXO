# Reliability Foundations: Identity Claim, Monotonic Metadata, and Cutover

**Last updated:** 2026-12-07
**Status:** design and rollout contract for work still integrating. This is not a completion claim.
No source, configuration, or Compose change is made by this document.

## 1. Deliverable

Four coupled changes:

1. **Identity reservation before live.** chat-service issues the canonical id and timestamp before
   the gateway sends any live frame.
2. **Bounded retry and admission.** Every storage call runs under an explicit policy with a
   deadline, attempt cap, and permit budget; nothing queues unboundedly.
3. **Monotonic activity metadata.** Conversation timestamps cannot regress under replay, without
   rewriting existing data. This does not change the conversation-list sort order.
4. **A single-version cutover.** The wire and stored-shape changes are safe only as one
   stop–drain–start, with no mixed old/new writers or readers.

## 2. What a claim is, mechanically

Scope tuple: `(project_id, sender_id, kind, destination_id, client_message_id)`. It is the primary
key of `message_identity`, deliberately unhashed so two scopes cannot alias through a digest
(`queries.rs`: `ClaimScope`, `create_message_identity_table`).

- `destination_id` is the DM peer or the room id; `kind` in the key keeps the two scopes distinct.
- The gateway rejects a nil client id, empty/over-long ids, and a self-DM before any RPC
  (`ClaimKey::direct` / `ClaimKey::room` / `validate_id`).
- **Server fingerprint.** SHA-256 over a domain tag, length-prefixed scope fields and content, then
  `kind` and the client id (`payload_fingerprint`). The payload is hashed, never stored, so a content
  change is detectable while the payload itself is unrecoverable.
- **Canonical identity.** chat-service mints a v1 TimeUUID and derives the timestamp from it, so the
  two cannot disagree (`claim_message_identity`). The gateway re-validates non-nil, version 1,
  RFC 4122 variant, and `timestamp == id`'s embedded milliseconds, or fails closed
  (`validate_claimed_identity`).
- **LWT.** The insert is `INSERT ... IF NOT EXISTS`, then the authoritative row is read back
  separately, because Scylla and Cassandra return different LWT shapes. One caller gets `Created`;
  every other caller gets `Existing` with the same identity.
- **Fail-closed mapping.** The service maps conflict → `AlreadyExists`, not-yet-readable → `Unavailable`,
  backend errors → status; the gateway maps retryable codes to retryable and violations to hard
  failure (`map_status`, `ClaimError`). The persistence-disabled build wires `UnavailableClaimer` —
  there is no "send anyway" path.

## 3. Guarantees and non-guarantees

| Property | Status |
| --- | --- |
| One canonical identity per exact scope, across retries and concurrency | Guaranteed by LWT + read-back |
| Same key, different content is rejected | Guaranteed (`AlreadyExists` → `ClaimError::Conflict`) |
| Id ↔ timestamp consistency, and the claimed pair on the live frame | Guaranteed on both sides |
| Payload journal | **None.** Only a hash is stored |
| An "Accepted" envelope with a crash guarantee | **None.** A claim is not an acceptance |
| `Persisted` acknowledgement | Sent only after chat-service confirms the message write |
| Failure or timeout acknowledgement | May describe an unknown write outcome; retry the same client key |
| Exactly-once delivery over the WebSocket | **Not guaranteed** (§9) |
| Identity retention / GC | **Undecided.** No TTL, by design |

The claim is an **identity reservation**: an identity exists whether or not the payload is ever
stored, so a crash between claim and persistence leaves an identity with no message and no
reconciliation path — the trade for never minting two ids, not a crash-recovery guarantee.

## 4. Latency and availability shift

- **New live sends now depend on the database.** A Scylla outage makes sends fail retryable
  (`identity_claim_failed`); connections stay open and the client is told rather than dropped. Each
  send also pays an LWT insert plus a read-back at the session's default consistency, before any
  live frame.
- **Claim admission is 64 in flight** (`MAX_INFLIGHT_CLAIMS`, `try_acquire`), separate from
  persistence admission, so identity work never queues behind background persistence. Overload is an
  immediate retryable error.
- **Persistence is still asynchronous.** After a claim the router delivers live and submits the write
  to the scheduler; the ack reports the storage outcome when it arrives. The live path never waits on
  the message write.

## 5. Retry and admission contracts as implemented

Gateway-side claim is a **single attempt per inbound frame**: one 5 s RPC deadline
(`CLAIM_TIMEOUT`) plus the admission check. The client retries the same `clientMessageId` and
converges on the same identity; there is no gateway-internal claim retry loop.

Persistence jobs share one path (`spawn_bounded` → `run_with_retry`) with these policies
(`retry.rs`: `JobPolicy`):

| Job | Class | Budget | Attempt timeout | Attempts | Backoff (base → cap) |
| --- | --- | --- | --- | --- | --- |
| `write_dm` | live | 10 s | 3 s | 3 | 100 → 500 ms |
| `write_room_message` | live | 10 s | 3 s | 3 | 100 → 500 ms |
| `validate_read_receipt` | query | 6 s | 2 s | 2 | 50 → 250 ms |
| `mark_conversation_read` | live | 7 s | 2 s | 2 | 100 → 300 ms |
| `get_paginated_messages` | query | 6 s | 2 s | 2 | 50 → 250 ms |
| `get_paginated_room_messages` | query | 6 s | 2 s | 2 | 50 → 250 ms |
| `sync_messages` | query | 6 s | 2 s | 2 | 50 → 250 ms |

Admission (`scheduler.rs`: `SchedulerConfig`): live 256 work / 192 RPC permits; query 64 / 40. A work
permit is held for the job's life; an RPC permit only while a call is in flight, released before
backoff so sleeping retries do not consume storage capacity. Exhausted admission is a typed
rejection (`JobError`), not a silent drop. Cancellation during drain completes the job as retryable.

## 6. Monotonic conversation metadata

The regression: `user_conversations.last_message` was written with coordinator-assigned timestamps,
so a delayed replay could move ordering backwards undetectably.

- **New cell.** `last_message_id` (timeuuid) is added by migration; the write path writes only that
  cell, with `USING TIMESTAMP` set to the message's own timeuuid, so last-write-wins is monotonic in
  event time (`write_direct_message`; `migration.rs`: `add_last_message_id_column`).
- **Frozen legacy.** `last_message` is never written again. `effective_last_message` returns
  `max(frozen legacy value, id-derived value)`; the max of a constant and a non-decreasing sequence
  is non-decreasing, and a same-millisecond tie cannot change the visible millisecond.
- **Display only.** That value is the conversation-list timestamp (`fetch_user_conversations`). It is
   **not** a new global cursor: `sync_messages` still takes the client's `last_message_id`.
- **Rooms use the same rule.** `project_rooms.last_activity` is frozen and `last_activity_id` is
   written using event-time microseconds. No room-list RPC currently reads this table; any future
   reader must combine the legacy value and new ID-derived milliseconds rather than reading only
   the frozen column.
- **Legacy value in the future pins display.** A frozen value ahead of real time keeps winning the
  max, so ordering stays pinned to it until the data is repaired. There is no repair tool; that is a
  known display artifact, not a silent regression.

## 7. Wire additions and breaking internal semantics

| Change | Where | Compatibility |
| --- | --- | --- |
| `ClaimMessageIdentity` RPC, request/response, `MessageKind` | `chat_service.proto` | New RPC; old gateways never call it |
| `client_message_id` (field 8) on `WriteDMRequest`, `WriteRoomMessageRequest` | `chat_service.proto` | Unknown to old chat-service; ignored |
| Outbound `RoomMessage` timestamp, inbound `client_message_id` | gateway frame (`peroxo/src/chat.rs`) | Serde defaults: absent → `None` / `0` |
| `has_more` (field 5) on `SyncMessagesResponse` | `chat_service.proto` | Additive; old readers ignore it |
| `client_message_id` on `DirectMessage` (7), `RoomMessage` (6), `ConversationMessage` (6) | `chat_service.proto` | Additive; empty string when the row has none |
| `has_more` on the client `SyncMessagesResponse` frame | gateway frame (`peroxo/src/chat.rs`) | Additive; `#[serde(default)]`, absent → `false` |
| `client_message_id uuid` (nullable) on `direct_messages`, `room_messages` | startup migration | Guarded `ADD`; old rows read as absent, no backfill |

Old gateways are tolerated only while stopped for the cutover (§8): they never claim and would write
live frames with wall-clock timestamps. Both message-write RPCs now require `client_message_id`
and a matching claim; there is no legacy bypass or opt-out. Missing keys return `InvalidArgument`,
missing claims return `FailedPrecondition`, and mismatched content returns `AlreadyExists`.
This is a breaking internal gRPC semantic even though the protobuf fields are additive.

## 8. Cutover: one version, stop–drain–start

Rolling deployment is **not supported.** No interval may have old and new chat-service writers, and
none may have an old reader over new rows. The new writer can omit the legacy cell entirely, and
pre-change readers decoded `last_message` as non-`Option`, so they fail on exactly those rows.

1. **Freeze.** Stop every gateway instance, including anything outside Compose. No claims or sends
   enter.
2. **Drain.** Each gateway gets two sequential 15 s budgets: axum drains WebSocket sessions, then
   `state.shutdown_persistence` gets its own 15 s for admitted jobs — 30 s worst case. Confirm the
   in-flight and pending gauges are zero with no `Exhausted` outcomes.
3. **Stop chat-service.** One instance only; confirm nothing else holds the keyspace.
4. **Start the new chat-service.** Startup runs the idempotent migrations (add
   `last_message_id` and `last_activity_id`, create `message_identity`); check the log and probe the claim RPC.
5. **Start the new gateway**, which must be the claim-before-live build. The persistence-disabled
   build wires `UnavailableClaimer` and cannot send.
6. **Verify.** Ack id is a v1 TimeUUID whose timestamp equals its embedded milliseconds; the live
   frame carries the same pair; the conversation list does not regress; same key with different
   content is rejected as a conflict.
7. **Rollback is not symmetric.** Rows written by the new writer may lack `last_message` and will
   fail the old reader. Do not restart old readers until a tested data-compatibility repair or
   restore has completed. A restore may discard post-backup messages; decide and test the rollback
   procedure before cutover. This change does not ship an automatic rollback migration.

Deploy order: **chat-service first, with old gateways stopped; then the gateway.**

### Shutdown budget

| Stage | Budget | Symbol |
| --- | --- | --- |
| WebSocket session drain | 15 s | `SHUTDOWN_GRACE`, `await_shutdown` |
| Admitted persistence completion | 15 s, separate | `PerOxoState::shutdown_persistence` |
| Worst-case process stop | 30 s | — |
| Compose kill deadline | 35 s | `per-oxo.stop_grace_period` |

- Sequential, not shared: a server hitting its session limit still yields the full persistence
  budget. The drain is **process-local, not crash recovery**.
- Docker's default stop timeout is 10 s, which would kill the process mid-drain. Both Compose
  variants set `stop_grace_period: 35s` on `per-oxo`, leaving 5 s of margin.
- `stop_grace_period` takes a duration per the Compose specification; that definition is what the
  value was chosen against. It has not been validated by a Compose binary here (§10).
- The only Compose change in this work is two lines per file — a comment and the duration — in both
  variants. No volume, network, port, or service is added, so there is no unused volume.

## 9. Deferred, unmeasured, and out of scope

- **No WAL, no new volumes, no new storage services.** Identity reservation is one table in the
  existing keyspace; nothing is mounted. Persistent-directory questions are not part of this work —
  see [STORAGE_READINESS.md](STORAGE_READINESS.md).
- **Benchmark not measured.** No bench harness exists; added round trips are a design cost, not a figure.
- **Sync is best-effort catch-up, not a guaranteed catch-up.** `sync_messages` reads `message_id > cursor`
  over a timeuuid clustering column. A message whose id sorts below the reader's cursor but reaches
  storage later is invisible to every subsequent sync. This needs no client misbehaviour: while the
  write for `M1` is being retried, `M2` (higher id) is stored; the reader syncs, correctly receives
  `M2`, and advances past `M1`. Idempotent retries reuse the same id, so they do not create older
  ids — they create *late stores of existing older ids*. Client-chosen cursors compound it: the
  sender never receives its own live frame, so a client that adopts its own ack id as the cursor
  skips peer messages it never saw.
  - Not fixed by "persist before live": two independent write jobs can still finish out of order.
  - Not fixed by a lookback window alone: the window must exceed scheduler queue wait, which is
    unbounded under load. A window bounds exposure; it does not bound loss.
  - A real fix needs a store-order ordinal per conversation (assigned atomically at persistence) or
    an ordered log. Both require a new ordering column or table, a backfill, and a cursor migration.
  - The follow-up slice named in the previous draft of this document is now implemented, and it
    narrows the damage without closing the hole:
    - **`has_more` on `SyncMessagesResponse` (field 5).** chat-service fetches `LIMIT + 1` rows and
      drops the extra one, so the visible page is still 200 rows but truncation is reported. The
      gateway loops pages internally — bounded by 10 pages and by its own 6 s job slice — and still
      emits exactly one client frame. If a page budget, the time slice, or a later-page failure
      stops it early, the frame keeps every row already fetched and reports `has_more = true`
      (`sync_page_budget_exhausted_total`). This bounds **truncation**, not the hole: `has_more`
      means rows existed above the page at query time, never that every older id has arrived.
    - **`client_message_id` on stored rows.** `direct_messages.client_message_id` and
      `room_messages.client_message_id` are nullable columns added by the same guarded `ADD` as the
      ordering cells, and the three message read paths carry them out. Writes made through the
      claim path always store the key; rows written before the cutover have none and are reported
      as an empty string. Duplicates are now *reconcilable* for new rows; exactly-once delivery is
      still not claimed.
    - **A documented client cursor rule**, below.

### Client cursor contract for sync

Sync is **at-least-once and best-effort catch-up**. A client must treat its cursor as a lower bound
it advances deliberately, never as "the last row the server happened to send".

- **Advance only past an id for which every earlier message is present.** Sync returns
  `message_id > cursor` in ascending order, and a row whose id sorts below an already-advanced
  cursor is invisible to every later sync (the hole above). Advancing across a gap makes that gap
  permanent for that client.
- **Never advance to your own ack id.** The sender does not receive its own live frame, so an ack
  proves nothing about the peer's messages below it. Advance to ids taken from a sync response (or
  from a read receipt), not from your `MessageAck`.
- **`has_more = true` means page again before advancing.** One call returns at most one bounded
  page; a frame with `has_more = true` is an incomplete catch-up.
- **Never compare or choose ids as strings.** Message ids are v1 timeuuids: the leading `time_low`
  field is the low 32 bits of the timestamp and wraps roughly every 429.5 s, so a later id can sort
  *below* an earlier one as text. Compare parsed timestamps (every message carries millisecond
  `created_at`) or the timeuuid's embedded timestamp, never the string.
- **Dedupe locally pending sends by `client_message_id`.** A retry reuses the same key, so a client
  can match a stored row to its own pending send instead of showing it twice. Rows written before
  the column existed have no key and cannot be matched this way.
- **Stored duplicate idempotence, not exactly-once WebSocket.** A retry converges on one row and one
  identity, but `is_new_identity` is ignored on the router path, so a retry can deliver a second live
  frame to the peer.
- **Pre-upgrade retries cannot be retroactively deduplicated.** Old deployments never stored the
   client-key mapping. New claim guarantees apply to messages first claimed through the new path,
   not to unknown outcomes from an old gateway.
- **No identity GC or reconciliation.** No TTL on claims; nothing reconciles claims to stored rows.

## 10. Verification status

Executed on 2026-12-07, in this worktree, against a disposable single-node Scylla container
(no auth, tablets disabled for new keyspaces, `127.0.0.1:19043`) and a local Rust toolchain.

| Gate | Command | Result |
| --- | --- | --- |
| Gateway unit/integration | `cargo test` (`peroxo`) | **76 passed, 0 failed** |
| Gateway Clippy | `--all-targets -- -D warnings -A clippy::result_large_err` | clean |
| Gateway Clippy (`mongo_db`) | same, `--features mongo_db` | clean |
| All-features type check | `cargo check --all-features` (both crates) | clean |
| chat-service unit | `cargo test` (ignored excluded) | **33 passed, 0 failed, 31 ignored** |
| chat-service real DB | `-- --ignored --test-threads=1` | **31 passed, 0 failed** |
| auth-service | `cargo test` | **8 passed, 0 failed** |
| Formatting | `cargo fmt --check` (both crates) | clean |

The 31 database tests are the ones that matter for the guarantees above: concurrent identical claims,
concurrent *conflicting* claims (one winner, one `AlreadyExists`, only the winner's fingerprint
stored), restart durability, tenant/sender/destination scoping, self-claim rejection, immutable
claimed payloads for DM and room, replay ordering, equal-microsecond ties, exact `writetime` of the
new metadata cells, frozen legacy cells, read-receipt membership races, history/sync paging, and
room round-trips. The sync additions are covered too: `sync_reports_has_more_when_the_page_limit_is_hit`
writes one row beyond a page and checks `has_more` plus the exact leftover page,
`stored_client_message_id_round_trips_through_direct_and_room_reads` checks the claim key on
history/paging/sync/room reads (and `NULL` for a legacy row), and
`sync_cannot_return_a_message_stored_after_a_later_id` pins the late-arrival hole by asserting the
current, known-wrong behaviour rather than treating it as acceptable.

Not executed, and deliberately so:

- **No Compose validation.** No `docker` binary; `podman compose` fails with "looking up compose
  provider failed". The `stop_grace_period` change is a two-line edit, not a validated config.
- **No load or latency benchmark.** No harness exists; the added claim round trips are a design
  cost, not a measured figure.
- **No multi-node cluster test.** Equal-timestamp convergence, `LocalQuorum` visibility, and claim
  read-back under replication were reasoned from Scylla's documented semantics, not observed on a
  multi-node deployment.

Remaining known gaps (not regressions introduced here):

- History and sync waiters are not admission-gated. Their storage work is bounded by the Query
  class, and each waiter is bounded by its own timeout, but the response types carry no error or
  retryable field, so an overload rejection cannot be distinguished from "no rows". Adding the gate
  needs a protocol field first.
- **Work still in the router mailbox at shutdown is rejected, not persisted.** The drain closes
  persistence admission after the WebSocket server stops; the router has no idle barrier, so a
  message queued but not yet processed at that instant gets a terminal rejection. It was already
  best-effort before this change, and this is not crash recovery.
- `sync_messages` still has the late-arrival hole described in §9. `has_more` and the stored
  `client_message_id` make the failure visible and its duplicates reconcilable; neither closes it.
- `dm_lookup.created_at` can be reset by concurrent first messages and `created_new` is advisory
  under that race. Neither value is read by the gateway.


## 11. Where each piece lives

| Concern | Symbol |
| --- | --- |
| Claim scope, storage, RPC contract | `queries.rs`: `ClaimScope`, `payload_fingerprint`, `claim_message_identity`; `chat_service.proto` |
| Gateway claim contract, validation | `identity.rs`: `ClaimKey`, `ChatServiceIdentityClaimer`, `validate_claimed_identity` |
| Claim-before-live call sites | `session.rs` (DM and room send paths) |
| Ack and live-frame identity | `handlers.rs`: `handle_direct_message`; `room_actor.rs` fan-out |
| Retry and admission | `retry.rs` (`JobPolicy`, `spawn_bounded`), `scheduler.rs` |
| Monotonic write / read | `write_direct_message`, `fetch_user_conversations`, `effective_last_message` |
| Shutdown drain and schema | `startup.rs` (`SHUTDOWN_GRACE`, `await_shutdown`), `state.rs` (`shutdown_persistence`), `migrations/migration.rs` |
| Gateway wire types | `peroxo/src/chat.rs` |
| Sync paging and cursor ordering | `queries.rs`: `SYNC_PAGE_LIMIT`, `split_sync_page`, `SyncPage`; `handlers.rs`: `fetch_all_sync_pages`, `advance_sync_cursor`, `SYNC_MAX_PAGES` |
| Stored claim key | `migration.rs`: `add_client_message_id_columns`, `add_column`; `write_direct_message` / `write_room_message` |
| Client cursor contract | §9, "Client cursor contract for sync" |
