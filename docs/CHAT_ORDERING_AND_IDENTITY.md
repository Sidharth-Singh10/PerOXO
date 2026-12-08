# Chat ordering and message identity

Two storage-level contracts in `chat-service`: how a conversation's last
activity is ordered, and how a retried message is prevented from becoming a
second message. Both are additive and both are deliberately narrow.

---

## 1. `user_conversations` ordering

### Schema

| Column | Written by | Read as |
|---|---|---|
| `last_message timestamp` | **nothing, from this version on** (frozen) | one input to a `max()` |
| `last_message_id timeuuid` | the message write, at the message's own microsecond timestamp | the other input to that `max()` |

`last_message_id` is added with `ALTER TABLE … ADD`, guarded by a
`system_schema.columns` lookup. Adding a column is cheap and idempotent; the
migration re-checks the column type (`timeuuid`) and waits for schema agreement
after any `ALTER`.

### Why the old column is frozen, not migrated

The old write stored `created_at` under a **coordinator-assigned** cell
timestamp. Two writers can therefore store values whose write timestamps and
values disagree: a delayed replay applies with a newer write timestamp and an
older value, and last-write-wins moves the conversation backwards.

No read-time rule can repair that. In particular,
`max(last_message, millis(last_message_id))` is only monotone if
`last_message` never changes. So from this version on:

* the write path writes **only** `last_message_id`;
* `last_message` is read-only, and only as a fallback for rows that predate the
  cutover.

The guarantee is then: `max(frozen constant, non-decreasing sequence)` is
non-decreasing. `last_message_id` is non-decreasing because its cell timestamp
is the message's event time, so an older event always loses.

### Equal timestamps

Two distinct messages can share a cell write timestamp when their timeuuids
fall in the same microsecond (the driver's `USING TIMESTAMP` is microseconds;
timeuuids are 100 ns). That tie is harmless:

* the server's tie-break is deterministic across replicas (required for
  convergence), so readers never disagree;
* both candidates encode the **same millisecond**, and the wire value is
  milliseconds, so the reported value is unchanged whichever id wins.

We deliberately do not depend on *which* id wins.

### Cutover: stop, drain, start

This is a **single-version cutover**, not an expand/contract migration.

* Dual-writing `last_message` would reintroduce the exact regression the change
  removes. It is not done.
* A reader from the **old** version sees `NULL` for rows created after the
  cutover, because the new version never writes `last_message`. That is
  accepted and must not be described as rolling-compatible.
* Operator procedure: stop all chat-service instances, drain, then start the
  new version. Do not run old and new writers against the same keyspace.

### Historical future values

If a pre-cutover row already holds a `last_message` in the future (a bad client
or a hostile write under the old scheme), the fallback is **pinned** to that
value until a real message's event time passes it. The read path does not
invent a newer value. Repair is an explicit data fix (rewrite/clear the frozen
cell); document it in the incident, do not expect it to self-correct.

To stop new poison, the write path rejects any message id whose event time is
more than **5 minutes** ahead of the server clock
(`MAX_EVENT_SKEW_MILLIS`), before the conversation is resolved and before any
row is written. Past event times remain valid: a retry or replay carries the
original time.

### Room messages

`room_messages.message_id` is a `timeuuid` and the same v1 requirement applies.
`project_rooms` now follows the identical pattern: `last_activity` is frozen and
the only write is `UPDATE … USING TIMESTAMP <timeuuid micros> SET
last_activity_id = …`, so a delayed, duplicated or concurrent room message
cannot move a room's activity backwards.

`project_rooms` is currently **write-only metadata**: no RPC reads it, so there
is no reader to update. When a room-list RPC is added it must use
`max(frozen last_activity, millis(last_activity_id))`, exactly like
conversations; reading only the new cell would ignore pre-cutover rows, and
reading only the old cell would miss post-cutover ones.

---

## 2. Message identity claims

### Purpose

A client idempotency key (`client_message_id`) must map to exactly one server
message, across client reconnects and service restarts. The message id is a
server-issued v1 timeuuid, so the claim is also the authority for the event
time.

### Table

```
message_identity (
    project_id        text,
    sender_id         text,
    kind              tinyint,     -- 1 = DIRECT, 2 = ROOM
    destination_id    text,        -- recipient user id, or room id
    client_message_id uuid,
    message_id        timeuuid,    -- canonical, server-generated
    created_at        timestamp,   -- millisecond event time of message_id
    payload_fingerprint blob,      -- SHA-256, 32 bytes
    PRIMARY KEY ((project_id, sender_id, kind, destination_id, client_message_id))
)
```

* The primary key is the **explicit scope tuple**. It is not a hash of the
  scope, so two different scopes cannot collide.
* The payload is **hashed, never stored**. The digest binds the content to the
  identity, so reusing the key with different content is detectable.
* Rows are immutable: written with `INSERT … IF NOT EXISTS`, never updated.
* **No TTL.** Expiring an identity while a client can still retry against it
  would turn a duplicate into a new message. Retention is a separate decision.

### Behaviour

* `INSERT … IF NOT EXISTS` (LWT, serial consistency set explicitly to
  `LocalSerial`) makes at most one caller the creator.
* The LWT result row shape differs by database (ScyllaDB returns `[applied]`
  plus the row's columns, Cassandra only `[applied]`), so the authoritative row
  is read back with a typed `SELECT` rather than decoded dynamically. That
  costs a second round trip and buys portable correctness.
* `created` is true only for the winner. A loser still receives the canonical
  id and timestamp, so a client can retry an unfinished write.
* Errors: `AlreadyExists` (same scope, different fingerprint),
  `InvalidArgument` (bad input), `Unavailable` (claim written but not readable
  yet; retry converges on the same identity), `Internal` (backend fault).

### Write enforcement

`WriteDM` and `WriteRoomMessage` carry the `client_message_id` field (8). It is
**mandatory**: every business write goes through a claim.

* An empty/absent field is rejected with `InvalidArgument`; whitespace-only,
  malformed and nil keys are rejected the same way, before any database access.
* A `DIRECT` claim with `sender_id == destination_id` is rejected before the
  LWT, so a self-conversation cannot mint an orphan identity row.
* The server looks up the claim and requires: the message id equals the claimed
  id, the timestamp equals the claimed timestamp, and the payload fingerprint
  equals the claim's.
* Mismatches fail with `InvalidArgument` (id or timestamp) or `AlreadyExists`
  (content) **before** the conversation is resolved, so a rejected request has
  no side effects.
* There is no opt-out flag. A write without a claim has no identity to enforce
  and would be a path that can mutate an existing row's payload — the exact
  duplicate this design removes.

This is a **breaking change for internal gRPC callers**: the gateway must claim
before writing. It is rolled out with the same mandatory stop/drain/start
cutover as the schema change; there is no mixed-version window. The browser
client is unaffected — it already sends `client_message_id`.

---

## 3. Error contract on message RPCs

Successful calls keep their `success: true` envelope; the protobuf surface is
unchanged. Failures are returned as gRPC statuses so a caller can classify
them:

| Status | Meaning | Retry? |
|---|---|---|
| `InvalidArgument`, `PermissionDenied`, `FailedPrecondition`, `AlreadyExists` | permanent for this request | no |
| `Unavailable` | transient backend condition | yes, with backoff |
| `Internal` | permanent backend/schema/configuration fault | no |

Deterministic database faults (syntax, invalid query, schema type) are
**never** reported as `Unavailable`; doing so would turn a fixed bug into
unbounded retry amplification. The business session is built with
`FallthroughRetryPolicy`, so the driver does not retry underneath the caller:
the gateway's bounded loop is the only retry decision point. The migration
session keeps the driver default (`DefaultRetryPolicy`), which only runs
idempotent DDL at startup.

Notes for the gateway:

* An old gateway retries every `Status` (up to 4 attempts). Invalid requests
  are rejected before any database access, so that amplification is cheap but
  pointless; the new gateway should classify by code.
* `ValidateReadReceipt` / `MarkConversationRead` intentionally keep their
  in-band `retryable` flag contract (see `docs/READ_RECEIPTS.md`); they are not
  converted to statuses.
* `GetSertConversation` keeps its envelope because a REST handler maps gRPC
  errors to HTTP 500; converting its validation errors needs a gateway-side
  code mapping first.

---

## 4. Known gaps (reported, not fixed here)

* **No legacy write path.** Claim-first is enforced; there is no branch that
  accepts a business write without a claim, and no opt-out flag. This is the
  required breaking internal semantic (see §2) and the reason there is no
  supported duplicate-primary-mutation path.
* **Late-arrival cursor.** `SyncMessages` resumes from `message_id > cursor`
  using timeuuid order. A message whose event time is older than the client's
  cursor is never returned. Clock skew between gateway instances, or a delayed
  replay, makes this reachable. Without a monotone server sequence there is no
  exact fix; the options are a bounded lookback overlap plus client dedup, or
  documented at-least-once semantics. `has_more` and the stored
  `client_message_id` make truncation visible and duplicates reconcilable, but
  neither closes this hole; the regression is pinned in the real-DB suite by
  `sync_cannot_return_a_message_stored_after_a_later_id`.
* `FetchConversationHistory` returns the oldest 100 rows (no `ORDER BY`), not
  the newest.
* `SyncMessages` returns at most 200 rows per call. Truncation is reported
  (`has_more`), so it is no longer silent, but a client must page again and
  advance its cursor deliberately: see `docs/RELIABILITY_FOUNDATIONS.md` §9 for
  the cursor contract, including why a later store of an older id stays
  invisible.
* **Room authorization is intentionally tenant-open.** Any member of the tenant
  may claim a room message, join a room, and (once wired) read room history;
  there is no per-room ACL. This predates and is out of scope for this change;
  per-room authorization is a separate project, not a widened surface.

---

## 5. Verification

Unit tests (no database):

```
cargo test
```

Integration tests require the disposable node explicitly; there is no default
so a shared cluster can never be touched:

```
SCYLLA_TEST_HOST=127.0.0.1:19043 \
SCYLLA_CONSISTENCY=One \
SCYLLA_REPLICATION_FACTOR=1 \
CARGO_TARGET_DIR=/tmp/opencode/peroxo-reliability-target \
    cargo test --locked --offline -- --ignored --test-threads=4
```

Covered against a real node: newest-wins and replay, frozen legacy fallback,
equal-millisecond writes, same-microsecond distinct ids, concurrent writes,
exact `writetime(last_message_id) == message_write_timestamp(id)` (and
`writetime(last_message) IS NULL`), future-id rejection before any effect,
history/paging/sync typing, read-cursor typing, room-message typing, room
activity monotonicity and its exact writetime/legacy freeze, and the six
claim/identity cases.

Claim-first enforcement is also covered end to end: a claimed DM and a claimed
room message cannot be overwritten by a request with no client id, altered
content/id/timestamp are rejected with zero effects, a valid replay leaves
exactly one row, a `DIRECT` claim to self creates no identity, and two
concurrent conflicting claims produce exactly one winner and one
`AlreadyExists`. Read receipts cover the pending/denied lifecycle: a
receipt before the membership index exists is `Retryable` and notifies nobody,
member rows without an exact `dm_lookup` pair are permanently denied, and the
same receipt succeeds once the exact pair mapping and membership exist. A
non-participant of an existing conversation is permanently rejected.
