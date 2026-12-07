# Identity and deduplication under a local WAL authority

**Status:** architecture proposal. No production code, schema, or Compose change is made here.
**Phase:** 1, single authority writer, process-only crash scope.
**Verified against:** `feat/custom-wal` @ `4646ed2dcc7996c4233ff38c53b1688552cc5736`.
**Failure boundary:** [FAILURE_MODEL.md](FAILURE_MODEL.md) Mode R: `LocallyAccepted` means one
complete `File::write_all` reached the kernel, recoverable after process death on the same kernel,
not stable storage. Per-message `fsync` is not required; Durable modes (D/D+) are not selected.

## 1. What exists today (verified)

- The claim key is the exact tuple `(project_id, sender_id, kind, destination_id,
  client_message_id)`, the primary key of `message_identity`, deliberately not hashed
  (`chat-service/src/migrations/migration.rs:99-125`).
- The write is `INSERT ... IF NOT EXISTS` with `LocalSerial`, then a typed read-back
  (`chat-service/src/main.rs:54-75`); one caller is `Created`, the rest read the same row.
- There is **no TTL**: expiry while a client can retry would turn a duplicate into a new message
  (`migration.rs:97-101`). Only a 32-byte SHA-256 fingerprint is stored; payload is never journaled
  (`queries.rs:1023-1045`). A claim can exist without a payload: it commits before
  `WriteDM`/`WriteRoomMessage`, so a crash leaves a binding with no message row (`queries.rs:1128-1176`).
- `WriteDM`/`WriteRoomMessage` require a matching claim: same id, timestamp, fingerprint, or the
  write is rejected before any row is touched (`chat_services.rs:161-209`, `:467`, `:725`). The
  public id is a server-minted RFC 4122 v1 TimeUUID; `created_at` is derived from it
  (`queries.rs:1136-1138`; `identity.rs:407-452`).

The current clock is not a stable order: `Uuid::now_v1` uses the shared `ContextV1`, a random-seeded
14-bit counter (`uuid-1.24.0/src/timestamp.rs:514-553`) that orders calls inside one process, not
timestamps across restarts, and does not stop a wall-clock regression.

## 2. Chosen model

Replace the live-path LWT with a **local authority**: the one process that owns the identity journal.
Admission is a complete kernel-visible append. Scylla remains the persistent history and the
independently validated mirror of each claim.

```
live frame -> authority.reserve() -> write_all(frame) Ok -> LocallyAccepted + live delivery
                                            |
                                            +-- async DB worker
                                                  -> MirrorClaimIdentity (trusted internal RPC)
                                                  -> WriteDM / WriteRoomMessage (claim gate stays)
                                                  -> Published -> Sealed -> IdentityOnly
```

Every `ADMIT` commits a global internal `admission_seq` and a dense per-stream `stream_seq`
(`1,2,...`) atomically with the payload; the selected journal generation fixes `dataset_epoch`. `admission_seq`
orders recovery/dispatch; `stream_seq` is the only sync coordinate. The stream identity is the
exact length-framed typed `stream_key`, not the legacy delimiter-derived conversation UUID; that UUID
is persistence metadata only. Neither sequence is the physical frame LSN, a public message id, or a
client cursor. Framing is normative in
`RECORD_FORMAT.md`; publication is normative in `SYNC_DESIGN.md` §§4-6. Bootstrap selects the
complete local manifest/`STREAM` counters before any remote head; startup fails closed if a remote
`published_seq` exceeds local `next_stream_seq - 1`.

Phase 1 has exactly **one authority writer per namespace**, co-located with the single gateway
writer; it is not replicated. Multi-writer requires an established replicated service (§7); no
consensus algorithm is written here. Scylla is authoritative for **mirrored** claims; the journal is
authoritative for **accepted** claims not yet mirrored. The `WriteRPC` gate is never disabled. A
process crash after `write_all` is recoverable on the same kernel; host or power loss is outside the
selected scope and must not be described as covered.

## 3. Binding record

A binding stores the **exact scope**, the canonical identity, and the payload state. The SHA-256
key is a lookup index, not the only representation of the identity:

```
key = SHA-256("peroxo.identity.binding.v1" || LP(project) || LP(sender) || kind
              || LP(destination) || client_message_id[16])
LP(x) = u32_be(len(x)) || x

record = (lsn, key, project, sender, kind, destination, client_message_id,
          message_id, created_at_ms, payload_fingerprint, state, payload?)
```

The binding records the accepted `admission_seq` and its dataset-epoch scope; the ADMIT and
per-stream `STREAM` proof retain `stream_seq`. A duplicate returns the same canonical identity and
consumes no new position. The list above is semantic; concrete encodings are normative in
`RECORD_FORMAT.md`.

- **Exact scope is retained indefinitely.** A hash match is only a candidate lookup; the authority
  compares the exact scope before returning or creating. A collision therefore cannot alias two
  scopes. A hash-only record would be a contract change requiring explicit approval.
- **Payload exact while pending.** Retries compare byte-for-byte against the retained payload. After
  seal, the fingerprint is byte-identical to today's `payload_fingerprint` (same tag, prefixes, kind,
  client id); a fingerprint collision after seal remains the same residual risk as today.
- **Compact means payload-free, not scope-free.** A sealed record keeps exact scope, id, time,
  fingerprint, state, and LSN; only payload bytes are dropped. Size is a fixed header plus the scope
   (three identifiers up to 128 B each, kind, client UUID and canonical UUID, plus metadata),
   measured rather than assumed.
- **LSN is internal.** It orders recovery/checkpoints/export, never a public id, ack field, or cursor.
- **Retention is indefinite.** No TTL or eviction. When the journal cannot hold another binding, new
  identities are rejected with a typed capacity error; existing bindings still resolve. Expanding
  storage or an explicit migration is the remedy.
- **States:** use the central model exactly ([ARCHITECTURE.md](ARCHITECTURE.md) §3):
  `Prepared` -> `Appended/Pending` -> `Mirrored` -> `Persisted` -> `ProjectionReady` ->
  `Published` (within its typed stream prefix) -> `Sealed` -> `IdentityOnly`; `LiveNotified` is
  orthogonal, and `Deferred`/`Quarantined` annotate retained work. `Quarantined` blocks only that
  stream's prefix; per-stream/project quotas and global caps still apply and can stop new admission.
  Retryable quarantine is cleared only by an approved, verified re-drive preserving payload and
  binding; a mirror conflict follows the separate gate below. No discard, skip, or data-destroying
  tombstone. Retries in either annotation compare retained scope/payload, return the same canonical
  identity, and report status. Imported claims are `ImportedBindingOnly` (payload unknown, DB
  completion unproven) or `HistoricalComplete` only with a proven bootstrap; never silently
  `Sealed`/`Published`.

## 4. Claim protocol

### Local reserve (live path)

1. Validate id/content bounds, `kind` in {DIRECT, ROOM}, non-nil client id, self-DM rejection, and
   (for internal callers) the authority epoch. For DIRECT, derive the exact canonical pair from the
   verified caller and peer and enforce the local pair↔conversation-UUID guard (MIGRATION §2c):
   an imported pair keeps its stored legacy UUID; only an unmapped pair's derived V5 candidate is
   checked, and if its UUID is already bound to another pair it is a typed
   `ConversationIdentityCollision` before append/live; no Scylla lookup and no new-pair DB admission
   before that gate is approved.
2. Look up the hash, compare exact scope. `HistoricalComplete`/native `Sealed`: compare fingerprint;
   equal -> `Existing`, different -> `Conflict`. `ImportedBindingOnly`: on a match append the
   recovered payload under the same old canonical id/time and epoch, with **both** a new
   `admission_seq` and a new dense `stream_seq`; remember both, then proceed; mismatch ->
   `Conflict`. `Pending`: compare exact payload. Never mint or overwrite.
3. If absent, allocate a tick, v1 id (§6), global `admission_seq`, and dense `stream_seq`; build one
   frame and `write_all` on an unbuffered file.
   Only `Ok(())` with every byte accepted may produce a `LocallyAccepted` ack or live frame. A partial
   write, `WriteZero`, or non-`Interrupted` error seals the log; nothing is appended after it.
4. Capacity exhausted -> reject the new key; known keys still resolve. Healing an imported
   binding needs payload/control capacity even though no identity is minted; when unavailable,
   return typed retryable deferral, never `Conflict` or an acceptance from its fingerprint alone.
   A halted log rejects all admission.

`LocallyAccepted` means recoverable after process death on this kernel, not Scylla-stored or stable
across host loss. `Persisted` still means the Scylla write succeeded. There is no `AsyncAccepted`
before the complete append, and no speculative id is remapped later.

### Async mirror (DB worker)

For each pending record, the worker calls an internal, authenticated `MirrorClaimIdentity` RPC:

The RPC requires a separately enrolled authority-specific credential bound to its permitted
namespace and epoch over a confidential authenticated transport. The existing generic shared
bearer secret alone does not grant mirror permission; `ALLOW_INSECURE_GRPC=1` must not enable
this method. Compromise of the authority's credential/process or local directory is outside the
single-trusted-authority threat model, not prevented by a CRC or caller-asserted authority ID.

- Fields: exact scope, journal-assigned `message_id`, `created_at`, fingerprint, pending content,
  `authority_id`, `namespace`, `epoch`, `lsn`. chat-service **trusts the assignment** (it cannot
  mint a different id) but validates scope/auth, v1 + RFC 4122 variant, `timestamp == id`
  milliseconds, the full current content/identifier validation, existing future-time bound, and
  recomputed fingerprint. Clocks must satisfy the supported skew assumptions; a later regression
  can still block replay and must be repaired without changing canonical identity.
- LWT create-or-verify: an existing row must match id, time, fingerprint; mismatch is a hard
  conflict. LWT never overwrites a claim or substitutes another id. The legacy minting RPC is
  disabled before the final import and throughout local ownership. The worker then calls
  `WriteDM`/`WriteRoomMessage`; the mandatory gate runs again. No bypass flag exists.

**Mirror conflict is an invariant failure, not a normal duplicate.** A mismatch means the
complete-import/exclusive-authority assumption failed. The authority must not silently prefer its
local id or the remote id. The record is quarantined with payload and binding retained, its stream
prefix blocked, and admission fail-closed pending an explicit decision.

- (a) Same exact scope and payload fingerprint under a **different DB canonical id**: the local
  record is the same logical message. It may be resolved only by an approved, client-visible
  alias/tombstone at the retained stream position that points to the authoritative DB canonical id,
  plus reader deduplication. This requires separate approval; it is not a silent skip and not a
  local/remote id preference.
- (b) Fingerprint differs: the records cannot converge. The record stays blocked and admission
  remains fail-closed; only a separately approved product decision may proceed, and it must not
  pretend the disputed data exists.

These are explicit approval gates, not defaults; re-drive alone cannot clear either case. No new
wire field is introduced here; the format owner owns any encoding.

**Reclaim condition.** A pending payload is retained until: (a) the claim is mirrored with identical
id/time/fingerprint; (b) the message batch and metadata are committed at the required quorum; (c) the
sync projection is acknowledged at the required write quorum with a local `ProjectionReady` (READY)
proof, the per-stream conditional CAS advanced the published head, and local `Published` confirmation
was recorded. A local read-back, DB head alone, live delivery, or an ack is not publication; no payload
is reclaimed before `Published`.

**Imported binding-only.** A claims-only import keeps the canonical id/time but has no payload and
no proof of the message row. The first matching resend appends a recovery record with that payload,
the **same old canonical id/time**, the same `dataset_epoch`, and **both** a new global
`admission_seq` and a new dense `stream_seq`, positioned at the stream tail (publication remains
subject to that stream's prefix). Remember both so later duplicates consume no new position. Do not emit `LocallyAccepted` or `Persisted` from the
fingerprint alone. `HistoricalComplete` needs separate bootstrap proof; otherwise the original
payload is unrecoverable and the binding is not `Published`.

## 5. Acknowledgement latency and the write-path trade-off

No benchmark was run for this design. The relevant observed claim figure is an **~11.1 ms steady
mean** from an earlier short snapshot (`sum/count`), with no percentiles and not the current tree; see `BENCHMARK_AND_FAULT_TEST_PLAN.md` §1.3.

| Quantity | What it proves | Status |
| --- | --- | --- |
| `LocallyAccepted` | full kernel-visible append (Mode R) | p50 < 1 ms aspirational; unmeasured |
| live delivery | frame after `LocallyAccepted`, before Scylla | **p50 < 1 ms, p95 < 2 ms, p99 < 5 ms** aspirational, unmeasured |
| `Persisted` | claim LWT + typed lookup + message batch | < 5 ms target **cannot be promised** here |
| mirror cost | one create-or-verify LWT plus read-back | ~11.1 ms observed mean, earlier snapshot |

If the worker always performs per-message LWT plus read-back, a `Persisted` ack under 5 ms is
unlikely even when `LocallyAccepted` is under 1 ms. The live SLO does not imply a `Persisted` SLO; the
~11.1 ms figure is not a distribution and does not establish p99.

### Chosen: asynchronous LWT (correctness-safe)

Keep per-message create-or-verify in the DB worker. The database independently checks an existing
claim and rejects a different id, timestamp, or fingerprint: the strongest guard without a new trust
model. `Persisted` includes LWT + lookup, so **< 5 ms cannot be promised**; meeting it is an explicit
tradeoff, not a unilateral reclassification.

### Alternative (not chosen): trusted `WALWrite` / immutable mirror

A dedicated internal RPC would accept one enrolled authority, validate scope, canonical id,
timestamp, fingerprint, and key, then write the immutable claim with an idempotent UPSERT instead of
an LWT; a DB-first conditional is used only when the key is absent from the index. It must not "just
turn off validation": bad scope, authority, epoch, id, time, or fingerprint is rejected.

LWT can be avoided only if **all** hold: the offline import is proven complete; the authority is the
exclusive, sole enrolled writer; the index holds every retryable key; all scope/auth checks remain.
Residual risk: with a shared secret the backend cannot independently prove a payload conflict if
the authority is compromised; it trusts the assertion. That weaker guard needs **explicit approval
and a separate trust contract**. A later compound batch (claim plus message, no LWT) may be tested
only after approval. If < 5 ms `Persisted` becomes hard, approve the weaker guard or re-scope;
silently dropping the LWT is not an option.

## 6. Logical clock

- The authority allocates **100 ns ticks** from the full v1 timestamp: `next = max(now_tick,
  last_tick + 1)`; `created_at` is the tick floored to ms. No range reservation. Recovery takes
  `last_tick = max(checkpoint.max_tick, maximum exact tick of every retained full ID, imported
  maximum exact tick)`; never milliseconds, and the checkpoint includes sealed identities.
- A fully installed checkpoint uses the same kernel-visible boundary and generation protocol;
  a crash may leave an incomplete candidate, not invalidate the selected complete generation.
  Recovery includes retained full IDs. Host/filesystem loss is outside scope.
- **Fresh authority material is not order.** A new journal gets a random `authority_id`/epoch for
  fencing; the high-water mark is the checkpoint or retained-ID maximum + 1, never a client clock.
- **Future bound.** The candidate's millisecond floor must be `<= now + MAX_EVENT_SKEW` (existing
  5-minute bound). If the retained high-water mark leads local wall time by more, admission fails
  closed and alarms instead of minting an id the server will reject; this catches a *known* lead,
  such as a regression after a forward jump.
- **No total prevention of a faulty wall clock.** Without trusted external time, a large forward
  jump looks real and can pass; a later regression surfaces as the known lead. A local monotonic
  clock detects relative jumps within one process life, not across reboots. Startup needs an
  operator-configured sanity bound (absolute date and/or maximum skew); exceeding it refuses start.
- **Compatibility.** New ids remain server v1 TimeUUIDs with millisecond `created_at`; history,
  sync cursors, Scylla `timeuuid` ordering, and gateway validation remain valid.

## 7. Authority, namespace, and epoch fence

The journal header carries `authority_id`, `namespace`, `epoch`, `writer_id`, and version; records
and mirror RPCs carry the epoch. The authority locks its directory exclusively, so a second process
fails visibly.

This is a **logical fence, not a distributed lease**. Server enrolment is explicit config
`(authority_id, namespace, epoch, credential)`; a caller cannot assert a higher epoch and be
accepted. Advancing epoch needs old-producer freeze plus operator enrolment. `namespace` + `epoch`
reject a stale authority, but do not stop a second directory: **a separate WAL directory does not
enforce global authority**, and two directories can mint different ids for one scope. Phase 1 relies
on the operational single-writer rule; no lease, Raft, or Paxos is implemented.

The narrow API (`reserve`, `lookup`, `checkpoint`, `drain`) lets a later phase bind to an
established replicated log or linearizable store with fencing tokens; no custom consensus.

## 8. Capacity, compaction, and maintenance

Required capacity is computed, not assumed:

```
required = N * fixed_record_bytes + total_exact_scope_bytes
         + pending_reserve            # peak in-flight * (scope + max content)
         + stream_table + guard_mapping + quarantine_metadata
         + segment_headers + index + checkpoint + 2 * max_record + headroom
```

`N` and encoded size come from the actual inventory, not an average. Quarantine metadata is sized
for the whole admitted population, not a small operational subset; exhausting an attempt or
metadata budget requires an approved extension, never discard. If `required > provisioned`,
migration does not proceed ([MIGRATION.md](MIGRATION.md)). Runtime crossing rejects only new
identities; no eviction. `RECORD_FORMAT.md` and `RECOVERY_AND_RECLAMATION.md` are normative for framing,
arena/RAM budget, and reclamation; the formula here is a cross-check.

This is only the retained-state term. Provisioning must additionally reserve a full replacement
generation, append/control/recovery space, filesystem metadata/inodes and bounded queues/index RAM
as specified in `RECOVERY_AND_RECLAMATION.md`. Pending bytes mean the entire journal-resident outage
backlog, not merely the number of concurrently executing scheduler jobs.

Phase 1 compaction is **paused-admission, single-pass**, not online paging. It drops payloads only
for `Sealed` records and preserves every exact scope and full ID (the checkpoint records the sealed
maximum tick). A pause has a configured work/time budget and is reported; an over-budget candidate
is aborted without switching generations. Before shipping, benchmark pause p50/p99/max and
throughput against a SQLite baseline on the same host/disk; if unacceptable, leave compaction off
(bindings are retained indefinitely; only disk growth is affected).

## 9. Invariants and required tests

| # | Invariant | Test |
| --- | --- | --- |
| I1 | Same scope + payload -> one id; same scope + different payload -> `Conflict` | concurrent reserve, replay |
| I2 | No ack or live frame before a complete `write_all`; partial append seals the log | injected short write / `EIO` |
| I3 | Process crash after append, before mirror, replays the same id; client retry converges | SIGKILL before mirror |
| I4 | Exact scope always compared; hash collision cannot alias; sealed fingerprint equals today's | injected collision, golden vectors |
| I5 | Imported binding keeps the old canonical id; matching retry uses both new sequences, mismatch conflicts | synthetic orphan rows |
| I6 | Recovery uses full-ID ticks (sealed included), never milliseconds; candidate beyond `now + MAX_EVENT_SKEW` fails closed | restart after compaction, fake clock |
| I7 | Capacity full rejects only new keys; no eviction | fill journal to limit |
| I8 | Unknown key after complete import never calls Scylla without explicit fallback | mocked DB counter |
| I9 | Stale/unenrolled epoch rejected; claim-less Write RPC still `FailedPrecondition`; bad manifest aborts | epoch tests, real-DB suite, corrupt manifest |
| I10 | `ImportedBindingOnly` appends a recovered payload before any accepted ack | resend matrix |
| I11 | One ADMIT commits both `admission_seq` and dense `stream_seq`; a duplicate consumes neither | duplicate/replay |
| I12 | Reclaim only after local READY -> per-stream CAS head -> local PUBLISHED | crash at each step |
| I13 | Quarantine blocks only its stream prefix; per-stream/project quotas and global caps apply | multi-stream quarantine |
| I14 | Bootstrap verifies per-row digest/dense `1..B`, selects local manifest before heads; old cursor resets | corrupt/partial manifest |
| I15 | Derived legacy conversation UUID bound to another exact pair is rejected before append/live | ambiguous-pair vectors |
| I16 | Pair-map cap rejects a new pair; no eviction or Scylla unknown lookup | fill mapping table |
| I17 | Remote head above local `next_stream_seq - 1` fails closed; local manifest selected first | restart/crash matrix |
| I18 | Retryable quarantine cleared only by approved verified re-drive; payload/binding retained | repair workflow |
| I19 | Mirror conflict never prefers local/remote id; case (a) alias/tombstone only with approval, case (b) stays blocked | conflict matrix |
| I20 | Quarantine metadata sized to admitted population; attempt-cap exhaustion extends budget, never discards | capacity/retry tests |

## 10. Non-goals

No TTL or size-based expiry; no orphan-payload recovery; no multi-writer, distributed lease, or
consensus; no host/power-loss claim; no change to the public id format or claim gate.

## 11. Sources verified

| Concern | Source |
| --- | --- |
| Exact PK, no TTL | `chat-service/src/migrations/migration.rs:99-125` |
| LWT + read-back, claim minting | `chat-service/src/main.rs:54-75`; `queries.rs:1128-1176` |
| Fingerprint framing | `chat-service/src/queries.rs:1017-1045` |
| Mandatory write gate | `chat-service/src/chat_services.rs:161-209`, `:467`, `:725` |
| v1 bounds / gateway validation | `queries.rs:491-535`; `peroxo/src/actors/user_session/identity.rs:407-452` |
| v1 counter semantics | `uuid-1.24.0/src/timestamp.rs:514-553` (`uuid = "1"`, `chat-service/Cargo.toml:11`) |
| Acceptance and ack classes | `docs/wal/FAILURE_MODEL.md` §0, §2, §3 |
| Observed claim mean | `docs/wal/BENCHMARK_AND_FAULT_TEST_PLAN.md` §1.3 |
| ADMIT/control framing, sequences | `docs/wal/RECORD_FORMAT.md` §§5-6 |
| Publication, cursor, bootstrap | `docs/wal/SYNC_DESIGN.md` §§4-7, §10 |
| Arena, RAM, reclamation | `docs/wal/RECOVERY_AND_RECLAMATION.md` §§5, 7-8 |
| Pair/UUID collision risk | `chat-service/src/queries.rs:960-962`; `peroxo/src/validate.rs:67-78` |
