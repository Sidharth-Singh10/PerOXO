# Migration: Scylla claims to the local identity authority

**Status:** architecture proposal. No source, schema, Compose, or data change is made here.
**Stage 6 status:** **BLOCKED** on §2c and the listed security/authorization gates; migration is not
approved or complete.
**Failure boundary:** [FAILURE_MODEL.md](FAILURE_MODEL.md) Mode R. `LocallyAccepted` is a complete
kernel-visible append, recoverable after process death on the same kernel; per-message `fsync` is
not required and Durable modes are not selected.
**Verified against:** `feat/custom-wal` @ `4646ed2dcc7996c4233ff38c53b1688552cc5736`.

## 1. Non-negotiables

- **All historical claims or none.** The import covers every `message_identity` row at a stopped
  world. A partial import is not a smaller migration; it is a duplicate-message bug.
- **No unknown-key remote mint fallback by default.** Once import is proven complete, an unknown
  key may be an old retry whose binding is no longer RAM-resident. The approved retention decision
  (`IDENTITY_AND_DEDUPLICATION.md` §9) permits an exact read-only authority lookup on a cold miss,
  but **never** a remote mint or a guess. Until that decision is approved, `local_only` with the
  complete local identity generation remains the default.
- **The WriteRPC claim gate stays mandatory.** `WriteDM`/`WriteRoomMessage` still require the exact
  claim; migration never disables that check to make the cutover easier.
- **Imported ids, times, and fingerprints are immutable.** Existing v1 TimeUUIDs remain the public
   ids, preserving chronological history and read paths. The new sync cursor has a separately
   versioned cutover and cannot reuse a legacy message-ID cursor. There is no TTL; capacity
  exhaustion rejects new keys instead of evicting old bindings.

## 2. Stopped world and inventory

1. Stop every gateway instance, including anything outside Compose, and every application mutation
   path in chat-service. Confirm no application writer or in-flight mutation remains and no client
   can submit a frame. Scylla remains available to the explicitly authorized offline read/export tools.
2. Take and verify a Scylla backup/snapshot before touching the journal. The old deployment must
   remain restartable if migration aborts.
3. Scan the whole `message_identity` table offline. Do not page a live table and call the union
   complete; there must be no producer while the scan runs.
4. Record in the manifest: row count `N`, exact-scope byte total, maximum exact v1 tick (full
   100 ns timestamp, **not** milliseconds), maximum `created_at`, fingerprint count, and the number
   of orphan claims (a claim with no message row).
5. Re-read the count and a digest at the end of the scan. Any change means a producer existed;
   abort and restart from step 1. The stopped-world snapshot is the only accepted coverage proof.

**Replica/source gate:** a repeatable count/digest proves self-consistency, not that the source
contained every committed claim. Do not use the existing migration helper's `CL=One` for this
export. Before scanning, resolve in-flight conditional writes and verify a complete, reconciled
source across the relevant replicas (or a verified complete restored snapshot). Record RF, DC,
explicit scan consistency, replica/repair and snapshot evidence in the manifest. All required
replicas must be available; ambiguous or under-read sources block cutover. The exact supported
full-scan procedure must be validated on the target cluster before Stage 6 approval.

Also compare every imported exact tick to the approved cutover clock sanity bound. A claim far
ahead of cutover time aborts migration for operator investigation: never silently discard it,
advance the global clock into an unwritable future, or weaken the existing future-time write gate.

Orphan claims are expected: the claim commits before the message write, so an imported binding may
have no payload and no message row. A retry can supply the payload only if its fingerprint matches.

### 2a. Bootstrap history proof (separate from the claims scan)

The claims import proves a binding existed; it does **not** prove the message row was written or
published. Run a second stopped-world scan over `direct_messages` and `room_messages` and match each
claim by canonical `(project, kind, destination, sender/parties, message_id)`. Recompute
`payload_fingerprint` from the stored content and require the id, `created_at`, parties/room,
fingerprint, read visibility, and the write path's metadata side effects to match. Coverage must be
complete: every claim matches one row or is left `ImportedBindingOnly`; count and digest the scan.

Metadata verification respects monotone activity: an older message need not remain the displayed
last message. Compute expected conversation/room maxima from the frozen history and verify the
corresponding activity and membership/projection invariants; do not require each old row's timestamp
to equal current last-activity metadata.

Use the client UUID from the claim when recomputing its fingerprint. A legacy message row's nullable
`client_message_id` may be absent; absence is unknown, not a mismatch. If present it must match.
Rows without any historical claim remain historical rows to bootstrap, not fabricated bindings.
They receive a stream position but no identity binding. A later resend under a new client id will
allocate a new canonical and duplicate the message; this is a residual risk requiring explicit
approval. Do not fabricate a binding or payload from the historical row.

Only a claim with this proof becomes `HistoricalComplete`; a partial or ambiguous scan promotes
nothing. The claims import alone never marks rows `Sealed`/`Published`: a fingerprint-only binding
has an unknown payload and unproven message side effect, so a duplicate resend cannot be acknowledged
as `Persisted` from the fingerprint alone.

### 2b. Sync bootstrap manifest (normative: `SYNC_DESIGN.md` §10)

Claims are not sync positions. Build one deterministic manifest over all typed streams: order
streams by canonical bytes and each stream's historical messages by **full TimeUUID** (reject
duplicate canonical keys); assign dense `stream_seq = 1..B_stream` and a separate deterministic
global inventory/admission range for recovery accounting. Each entry binds stream, sequence,
canonical id, fingerprint, and source digest. Count `DISTINCT` typed streams; if the count exceeds
the configured `MAX_STREAMS`, refuse migration before any projection or head work. The capacity
gate covers the whole stream table and the pair-guard mapping separately from identities; do not
assume million-pair capacity. Scanning and manifest construction write no Scylla heads; the local
generation is selected only after §5's complete import, and projections/heads follow.

**Local-first order.** Build and verify the local WAL/import manifest including every `STREAM`
next/published counter, and select the complete generation, **before any Scylla head install**.
Only then write projections and conditionally install heads at `B_stream`, set both
`ready_prefix_seq` and `last_published_seq` to `B_stream`, and write the durable
`HEADS_INSTALLED` marker binding the manifest digest/epoch, at the defined same-DC
quorum, never `CL=One`. Startup fails closed if any remote `published_seq` exceeds local
`next_stream_seq - 1`. No admission until the complete bootstrap and claims import are selected
together.

**Crash matrix.** Before local selection, no head may be installed; resume the same candidate or
discard it. After selection but before a projection/head, resume idempotently from the selected
manifest. After a partial projection, the head lags and replay is idempotent. After a head install,
re-read at quorum; it must equal `B_stream` and may not exceed the local next-1. Never renumber by a
new scan after partial publication; empty known streams get explicit zero heads.

Before head install, **backfill missing `conversation_members` for every audited DM** at the
supported write quorum and verify both participant entries at the supported read quorum. The
existing `BACKFILL_CONVERSATION_MEMBERS` path is the precedent; missing membership denies a
legitimate participant after reset. Projection/head writes and verification use the defined
quorum, not `CL=One`.

After the full bootstrap through B, an authorized legacy client receives a typed
`SyncResetRequired` and a scoped new-dataset zero cursor, then replays with message-id
deduplication; a UUID is never interpreted as a stream sequence. Ordinary restart and compaction
preserve the dataset epoch, so restart is the same epoch, not a reset. The projection/head key is
the exact length-framed typed `stream_key` blob, not the legacy delimiter-derived conversation UUID;
the DM request supplies the verified caller and peer, and the legacy conversation UUID is metadata
resolved and verified by persistence. The cursor signing key is persistent, separately protected
server configuration, not per-process or plaintext in WAL; rotation uses a bounded dual-key
verification window and explicit reset policy.

### 2c. Conversation identity audit and local pair guard (Stage 6 gate)

**Existing baseline vulnerability, not fixed here.** The independent assessment is
[CONVERSATION_IDENTITY_DEFECT.md](CONVERSATION_IDENTITY_DEFECT.md). `deterministic_conversation_id`
joins `project|sorted_users` with `|` (`chat-service/src/queries.rs:960-962`), and ID validation
permits `|` (`peroxo/src/validate.rs:67-78`). For project `p`, pair `(a, b|c)` and pair `(a|b, c)`
both produce `p|a|b|c` and therefore the same legacy UUID. `dm_lookup` keeps distinct primary keys,
but their message partitions and `conversation_members` collide. This is a pre-existing security and
data-integrity defect discovered during this design; this migration is not authorization to fix it
in production.

At the stopped world, audit **all** `dm_lookup` rows, including pairs with no messages or empty
conversations, and **all** historical direct-message canonical-pair → conversation-UUID evidence,
not only claims. Canonicalize each pair by exact bytes,
reject self-pairs and duplicates, and build both directions. Block bootstrap/cutover if any
`(project, conversation_id)` maps to more than one exact pair, any pair maps to multiple conversation
UUIDs, a `dm_lookup` row disagrees with message rows/membership, or a legacy random UUID cannot be
uniquely attributed. There is no silent rekey, merge, or new UUID.

**Local guard required before new-pair DB admission.** Import every audited legacy mapping into
bounded local pair→UUID and UUID→pair tables; record a new pair before its admission is
acknowledged, either journal-backed or deterministically reconstructible from the exact pair.
On DM admission, derive the exact pair from the verified caller and peer, never trust a request
`conversation_id`. An existing pair uses its imported UUID (legacy random or derived) and verifies
the reverse UUID is not bound to another pair. For a new pair, compute the legacy V5 UUID only as a
compatibility candidate; if the reverse UUID is already bound to a different pair, reject with a
typed `ConversationIdentityCollision` **before append and live**; otherwise bind both directions.
No Scylla lookup for an unknown pair. Mapping RAM/disk cap exhaustion rejects the new pair; it never
evicts or degrades the guard.

**Stage 6 is BLOCKED** until security review validates this guard, it is approved, implemented, and
verified, and every existing ambiguity is resolved by an explicit operator/data decision. Do not claim migration
completion or admit a new DM pair to the DB before that. The baseline collision remains a shipped
risk until then.

## 3. Capacity gate: fit or do not migrate

The journal must hold the entire import plus live headroom. Compute from the measured inventory:

```
required = N * fixed_record_bytes + total_exact_scope_bytes
         + pending_reserve         # full journal-resident pending-byte budget, not worker concurrency
         + stream_table            # MAX_STREAMS * per-stream counter/head entry
         + guard_mapping           # exact pair <-> backend UUID, RAM/disk separately
         + quarantine_metadata     # whole admitted population, not a small subset
         + segment_headers + index + checkpoint
         + 2 * max_record          # torn-tail margin
         + replacement_arena       # complete simultaneous new generation, including pending payloads
         + emergency_reserve       # completion/recovery/selector/metadata budget, not admission
         + headroom                # explicit operator percentage
```

`N`, total exact scope bytes, and encoded size are measured or encoded, never averaged. Compare `required`
with provisioned bytes and the filesystem's reserved space.

Budget future lifetime bindings separately from the current imported N and charge them before
admission. Under the proposed tiered retention (`IDENTITY_AND_DEDUPLICATION.md` §9), the local
journal need not hold every historical binding: imported claims live in the exact authority and
only the hot window is resident. The gate is then `N_hot` plus the authority's own provisioning,
not `N` for all history; this restatement is an approval gate, not an editorial change.

Also verify index and pair↔UUID guard RAM/allocator bounds independently of disk: both are finite
phase-1 tables, not unbounded caches. Quarantine metadata is sized for the whole admitted population;
attempt-cap or metadata exhaustion stops admission/repair and requires an approved budget extension,
never discard. Pair-map exhaustion rejects new pairs and never evicts. Use the precise capacity
accounting in `RECOVERY_AND_RECLAMATION.md`; do not double-count pending bytes already included in a
selected generation, or substitute a percentage for its required replacement arena.

**If `required > provisioned`, migration does not proceed.** There is no partial cutover and no
"import what fits". An unimported claim plus a client retry would mint a second canonical id and
duplicate the message. The correct outcomes are: expand storage, reduce another consumer, or keep
the old deployment. Record the numbers and the decision in the manifest.

## 4. Export: exact scope, canonical bytes, privacy

The claims export carries both the exact scope and the canonical identity.
It contains **no payload** (`message_identity` never stored one; historical message tables do),
but it does contain tenant/user ids, client
ids, timestamps, and fingerprints; treat it as sensitive.

The migration export is a migration artifact, not the WAL `ADMIT` encoding; normative journal
framing is `RECORD_FORMAT.md`. Canonical record (versioned, length-prefixed, big-endian):

```
header  = magic | version | authority_id | namespace | epoch | record_count | max_tick
record  = LP(project_id) | LP(sender_id) | kind
        | LP(destination_id) | client_message_id[16]
        | message_id[16] | created_at_ms | payload_fingerprint[32] | flags
trailer = SHA-256(all preceding canonical bytes)
```

Validation is fail-closed, not best-effort:

- `project_id`, `sender_id`, `destination_id`: 1..128 ASCII graphic bytes, matching current bounds.
- `kind`: 1 (DIRECT) or 2 (ROOM) only.
- `client_message_id`: non-nil UUID; `message_id`: non-nil RFC 4122 v1 TimeUUID.
- `created_at_ms` must equal the id's embedded milliseconds; `message_id` tick is the exact
  high-water input.
- `payload_fingerprint`: exactly 32 bytes.
- Any invalid row stops the export for operator review. Do not guess, repair, or skip it silently.

Each record gets a SHA-256; the manifest carries the sorted record digests, count, max tick, and a
whole-file digest. Checksums detect truncation and corruption, not authenticity; add an HMAC or
offline signature if the transfer crosses a trust boundary. The `mapping bytes` (exact scope ↔
id/time/fingerprint) are the import input and are as sensitive as the scope itself.

Privacy rules: operator-only directory, mode `0600`, encrypted at rest and in transit, no row dumps
in logs or telemetry, and an explicit retention/destruction decision for the export and manifest.
The journal itself retains exact scope indefinitely, so it inherits the same access controls.

## 5. Import into a fresh journal

1. Create an empty journal. Generate a random `authority_id`; set `namespace` from the deployment
   and `authority_epoch` to the approved enrolment value (strictly newer than any prior authority).
   This is distinct from the new sync dataset epoch established by historical bootstrap.
   Never reuse an abandoned directory/enrolment. Ordinary process restart is recovery of the same
   journal and epoch, not this migration procedure; post-WAL dataset replacement is forbidden.
2. Verify every record into the durable exact authority with its state: `HistoricalComplete` where
   §2a proved the row, otherwise `ImportedBindingOnly`. Store exact scope, canonical id,
   `created_at`, fingerprint; no payload is invented and DB completion is not assumed. A local hot
   index is optional and bounded; it need not hold all history. Compute the exact tick from each
   full id; set `max_tick` from the import and checkpoint. Native rows are minted after cutover,
   never imported.
3. Build the authority mapping keyed by the SHA-256 of the exact scope. The record still stores
   exact scope, so a key collision is detected by exact comparison and aborts the import; it never
   aliases two identities. A local hot index, if built, is a bounded cache over that mapping.
4. Verify coverage before serving: imported count equals manifest `N`; every scope appears exactly
   once; the recomputed digest matches; imported max tick equals the manifest; every record decodes
   and checksums. Install `import_complete` plus the manifest digest and the selected sync bootstrap
   through the verified generation completion/atomic selector protocol, together. Never rewrite an
   already-written segment header in place.
5. An interrupted import is not resumable-by-assumption. Mark the journal incomplete, discard it if
   the format cannot prove a clean prefix, and redo the import. Never start a writer on an
   incomplete journal. If the failure is after `import_complete`, recovery may resume normally.

## 6. Cutover sequence

**Do not execute while Stage 6 is blocked (§2c); this sequence is not an approval.** Keep all
producers stopped through export and import.
1. Start the compatible chat-service artifact implementing the new supplied-canonical mirror RPC,
   explicit authority enrolment, sync projections and consistency contract. "Unchanged
   chat-service" is not compatible with this design. Then start exactly **one** new gateway.
   It must refuse to start if `import_complete` is absent or the authority epoch is stale.
2. Verify before opening traffic:
   - a known imported key resolves to its original id, timestamp, and fingerprint;
   - an `ImportedBindingOnly` resend is not accepted/persisted until it appends a real payload under
     the **same canonical id**, with **both** a new global `admission_seq` and a new dense
     `stream_seq`, or is covered by the bootstrap proof; a mismatch returns `Conflict`;
   - the server config explicitly enrols `(authority_id, namespace, epoch, credential)`; it never
      accepts the highest epoch merely asserted by a caller;
   - the old minting `ClaimMessageIdentity` method is disabled on **every** reachable service
     instance and cannot be re-enabled while the journal owns admission; probe that it rejects;
   - the supplied-identity mirror requires an authority-specific credential and refuses insecure
     mode; the generic shared bearer secret alone cannot invoke it;
   - a previously unknown key is allocated locally without a remote **mint**; under E the new
     path has zero authority lookups, under D it performs one exact read-only PK lookup;
   - a WriteRPC without a claim still returns `FailedPrecondition`;
   - a legacy UUID cursor returns typed `SyncResetRequired` plus a zero new-dataset cursor; a
     restart reports the same dataset epoch and does not reset again;
   - no old gateway is running, and the journal lock is held by the new process alone.
3. Admit traffic. The single-writer rule and the epoch fence are operational, not distributed: a
   second journal directory does not enforce global authority.
4. Rollback before this point is "restart the old deployment"; after traffic, use §8.

The minting-method disablement and removal of every legacy producer must precede the final claims
snapshot. A newly created remote claim after that snapshot invalidates local authority, even if
its asynchronous mirror would eventually detect the conflict.

## 7. Steady state: async create-or-verify

The DB worker mirrors each pending binding with a trusted internal RPC; it does not move the claim
onto the live path. Every native `ADMIT` commits a global internal `admission_seq` and a dense
per-stream `stream_seq` in one frame; the generation fixes `dataset_epoch`, and retries reuse the
accepted position without consuming another.

- The RPC carries exact scope, journal-assigned `message_id`, `created_at`, fingerprint, pending
  content, `authority_id`, `namespace`, `epoch`, and `lsn`.
- chat-service trusts the assignment but validates scope/auth, v1 + RFC 4122 variant, timestamp
  equality, content bounds, and the recomputed fingerprint. It never calls `Uuid::now_v1`.
- It uses the existing LWT create-or-verify: an existing row must match id/time/fingerprint; a
  mismatch is a hard conflict. It never overwrites an old claim and never substitutes an id.
- The worker then calls `WriteDM`/`WriteRoomMessage`; the mandatory gate runs again. A missing claim
  is `FailedPrecondition`, not a bypass.
- The per-message LWT is kept for correctness. It means `Persisted` includes LWT + lookup; a < 5 ms
  `Persisted` target cannot be promised on this path and is an explicit tradeoff decision, not a
  silent reclassification. The alternative immutable-UPSERT path and its trust weakening are in
  `IDENTITY_AND_DEDUPLICATION.md` §5.

**Mirror conflict is an invariant failure.** A create-or-verify mismatch means the
complete-import/exclusive-authority invariant failed; do not silently prefer the local or remote id. Quarantine
the record, retain payload and binding, block that stream prefix, and fail admission closed until
an explicit decision:

- (a) Same exact scope and payload fingerprint under a **different DB canonical id**: it is the same
  logical message. Resolve only through an approved, client-visible alias/tombstone at the retained
  stream position pointing to the authoritative DB canonical id, plus reader deduplication. This
  needs separate approval; it is neither a silent skip nor an id preference.
- (b) Fingerprint differs: convergence is impossible. The record stays blocked and admission
  remains fail-closed; only a separately approved product decision may proceed, and it must not
  pretend the disputed data exists.

These are explicit approval gates, not defaults; re-drive alone clears neither case. No new wire
field is introduced here; the format owner owns any alias/tombstone encoding.

**Imported-binding recovery.** On the first matching resend of an `ImportedBindingOnly` binding,
append a new local record with the recovered payload, the **same old canonical id/time** and
`dataset_epoch`, and **both** a new global `admission_seq` and a new dense `stream_seq`; position it
at the stream tail (publication remains subject to that stream's prefix) and remember both so later
duplicates consume no position. The LWT and WriteRPC are idempotent on the same `message_id` even
when the historical row already exists. Do not emit `LocallyAccepted` or `Persisted` from the
fingerprint alone; the payload append (or the offline
`HistoricalComplete` proof) is required first.

Admission and publication enforce per-stream and per-project quotas in addition to global byte/count
caps; a noisy stream or project cannot consume another's share, while global exhaustion still stops
admission.

Unknown-key policy is explicit. Default until the retention decision is approved: `local_only`,
valid only with `import_complete` and a complete local identity generation. Under the recommended
tiered retention, a local-cache miss performs an exact read-only authority lookup (no LWT, no mint);
present → compare fingerprint, proven absent → mint, unanswerable → typed retryable and no mint.
A remote mint is never permitted. With an incomplete import, the authority must not mint new ids at
all. See `IDENTITY_AND_DEDUPLICATION.md` §9.8.

A pending payload is retained until the claim is mirrored; the message batch and metadata are
committed at the required quorum; the stream's ordered projection batch is acknowledged at the
required quorum; and the conditional head CAS (or resolved commit) makes
`stream_seq <= last_published_seq`. Then the payload may be sealed, never the binding. A DB head
alone is not publication. `LocallyAccepted` is emitted only after the complete kernel-visible
append, never before.

## 8. Rollback: drain before reverting

An old gateway cannot read the new journal, so every locally accepted identity must be in Scylla
before rollback. State names follow `ARCHITECTURE.md` §3; `Published` means the per-stream
publication proof, not a DB row or an ack.

1. **Freeze admissions.** Stop accepting frames/reservations; keep the process alive for drain.
2. **Drain every pending record.** Mirror the claim with identical id/time/fingerprint, run the
   message write and required metadata, write the stream's projection rows in order, wait for
   quorum acknowledgements, advance the head, and confirm `last_published_seq`; then seal. Do not
   skip, sample, or drop a record.
3. **Prove inventory, not a pending counter.** Check that the global admitted range is accounted
   for and that every record accepted in this epoch is terminal: newly minted bindings are mirrored
   and reach `Published`; imported bindings which received a new local payload must also reach `Published` and
   remain mirrored. Untouched `ImportedBindingOnly` claims are non-blocking: no new payload was
   accepted for them, and their unchanged database bindings remain protected by the old service.
   Every `Published` identity is visible. `pending == 0` alone is insufficient. Any accepted record
   without a proven terminal state blocks rollback.
4. **Preserve incomplete DB claims.** Do not delete or truncate `message_identity` rows whose
   message side effects are incomplete. They are valid claims; the old gateway enforces them and a
   matching retry can finish the write. Never "clean up" claims as part of rollback.
5. **Stop and revert.** Only after the inventory proof, stop the new gateway and start the previous
   artifact. Archive the journal and manifest; do not reuse them.
6. **DB down means no rollback.** If Scylla is unavailable, pending identities cannot be published;
   keep the new gateway or halt. Restoring the old artifact in that state can duplicate messages.
   A process crash is recoverable from the journal; host or power loss is outside the selected
   scope and is not a rollback path.

An accepted quarantined payload blocks **only its own stream's** publication prefix. Per-stream and
per-project quotas still apply in addition to global caps, and enough quarantines can stop new
admission. It blocks rollback until repaired and drained. Clear retryable quarantine only by an
approved, verified re-drive preserving payload and binding; a **mirror conflict follows the §7 gate
and re-drive alone cannot clear it**. There is no discard, skip, or data-destroying tombstone; the
approved client-visible alias in §7(a) is not a skip and keeps the payload until the decision.
Archiving accepted work and starting an old binary that cannot consume it is not delivery-preserving
rollback. This needs explicit approval; prefer rolling back a compatible worker/service artifact
while keeping the journal authority and pending-work reader available. A breaking database/schema
rollback that prevents retained work from completing is not authorized.

**Client and archive contract.** New-protocol clients must not silently downgrade to legacy
message-ID cursors or old acknowledgement semantics; capability negotiation returns a typed
incompatibility, and release notes state the rollback contract explicitly. Once the old minting RPC
is re-enabled, the archived journal is **not resumable**: a later attempt requires a new full fresh
import and a new authority enrolment, never reuse of the archive or its epoch.

## 9. Alternatives and approval

| Option | Trade | Verdict |
| --- | --- | --- |
| Full offline import, stopped world | Downtime; exact coverage; no runtime DB dependency | **Chosen** |
| Remote historical lookup on unknown keys | No import; every unknown key needs Scylla; cannot prove completeness; duplicates if DB is unavailable | Rejected; only as explicit `db_fallback` |
| Identity epoch guarantee (pre-epoch claims non-dedupable) | Fast switch; silently weakens retry dedup across the boundary | Requires explicit approval; not chosen |
| Partial import | Avoids capacity work; unimported retries duplicate | Rejected, always |

The identity-epoch option is a product/security decision, not an implementation detail. If it is
ever approved, the epoch boundary, client-visible behaviour, and rollback must be re-documented
before use. Do not infer approval from a capacity shortfall.

## 10. Invariants, failure matrix, tests

| # | Invariant / failure | Required behaviour |
| --- | --- | --- |
| M1 | Source changes during scan | Abort; no journal is served |
| M2 | `required > provisioned` | Abort; old deployment stays intact |
| M3 | Record fails canonical validation | Halt import for operator decision |
| M4 | Hash collision, different exact scopes | Abort import; never alias |
| M5 | Interrupted import | Incomplete; no serving; redo |
| M6 | Unknown key after complete import | Local allocation on the E fast path; under D one exact PK read on a cold miss; never a remote mint |
| M7 | Unknown key without completeness proof | Refuse to mint (or explicit `db_fallback`) |
| M8 | Write RPC without claim | `FailedPrecondition`; no row mutation |
| M9 | DB down during drain | Rollback blocked; keep new gateway or halt |
| M10 | Rollback with pending records | Drain, seal, prove inventory, then revert |
| M11 | Stale/unenrolled authority or epoch | Mirror RPC rejected; operator enrolment only |
| M12 | Process crash after append | Replay same id; client retry converges |
| M13 | `ImportedBindingOnly` resend | Append payload (same old id and epoch, new `admission_seq` + `stream_seq`) before any accepted ack |
| M14 | Claims import without bootstrap proof | No claim is promoted to `HistoricalComplete` |
| M15 | Sync bootstrap manifest | Full-TimeUUID sort, dense `1..B`, per-row digest; local generation selected before heads |
| M16 | Legacy UUID cursor | Typed `SyncResetRequired` + zero cursor after complete bootstrap; restart same epoch |
| M17 | Publication order | ordered projection batch quorum-acked, then per-stream head CAS; `last_published_seq` before any reclaim |
| M18 | Quarantine | Blocks only its stream prefix; global caps/quotas still apply |
| M19 | dm_lookup/history pair↔UUID audit | Any ambiguity blocks bootstrap/cutover; no silent rekey |
| M20 | Derived legacy UUID already bound to another pair | Typed `ConversationIdentityCollision` before append/live |
| M21 | Pair-map RAM/disk cap | Reject new pair; no eviction, no Scylla unknown lookup |
| M22 | Old mint RPC re-enabled after rollback | Archived journal non-resumable; new full import required |
| M23 | `DISTINCT` typed streams > `MAX_STREAMS` | Refuse migration before projection/head work |
| M24 | Remote head > local `next_stream_seq - 1` at startup | Fail closed; never adopt the larger value |
| M25 | Missing DM `conversation_members` | Backfill at write quorum, verify both at read quorum, before head install |
| M26 | Pre-claim-era historical row | Stream position only; no binding/payload fabricated; duplicate residual needs approval |
| M27 | Quarantine repair | Approved verified re-drive only; payload/binding preserved; no discard/skip |
| M28 | Per-stream/project quotas | Enforced with global caps; quarantine consumes them |
| M29 | Cursor signing key | Persistent protected config; not per-process or plaintext WAL; dual-key rotation |
| M30 | Mirror conflict | No local/remote preference; (a) approved alias/tombstone + reader dedup, (b) blocked/approval |
| M31 | Quarantine metadata/attempt budget | Sized to whole admitted population; exhaustion extends budget, never discards |

Tests must cover: full-scan count/digest equality; orphan healing with both new sequences and the
old canonical id; mismatched retry conflict; capacity shortfall abort; interrupted import refusal;
exact-scope collision abort; max tick from full ids (not milliseconds); sealed checkpoint after
compaction; zero unknown-key DB lookups after completeness; claim-less WriteRPC rejection; sync
manifest dense/digest/head-install and cursor reset; per-stream quarantine with global caps;
DM pair/UUID audit ambiguity and derived-UUID collision rejection; pair-map cap rejection; stream
cap refusal; local-manifest-before-head ordering and crash matrix; remote-head fail-closed;
membership backfill quorum; pre-claim duplicate residual; retryable repair-only re-drive; mirror
conflict cases (a)/(b) and approval gate; quarantine metadata/attempt-budget extension; per-stream/
project quotas; client downgrade refusal and archive non-resumability; rollback drain and DB-down
refusal. Fault tests use the Mode R boundary, not an `fsync` oracle.

## 11. Sources verified

| Concern | Source |
| --- | --- |
| Exact claim PK, no TTL | `chat-service/src/migrations/migration.rs:99-125` |
| LWT and read-back | `chat-service/src/main.rs:54-75` |
| Fingerprint and claim contract | `chat-service/src/queries.rs:1017-1176` |
| Mandatory claim gate | `chat-service/src/chat_services.rs:161-209`, `:467`, `:725` |
| v1 bounds and skew | `chat-service/src/queries.rs:491-535` |
| Acceptance boundary | `docs/wal/FAILURE_MODEL.md` §0, §2, §3 |
| Current orphan/no-GC contract | `docs/RELIABILITY_FOUNDATIONS.md` §2-3, §9 |
| `dm_lookup` exact-pair PK | `chat-service/src/migrations/migration.rs:372-379` |
| Pair/UUID collision risk | `chat-service/src/queries.rs:960-962`; `peroxo/src/validate.rs:67-78` |
| ADMIT sequences/control framing | `docs/wal/RECORD_FORMAT.md` §§5-6 |
| Publication, cursor, bootstrap | `docs/wal/SYNC_DESIGN.md` §§4-7, §10 |
| Arena/RAM/reclamation | `docs/wal/RECOVERY_AND_RECLAMATION.md` §§5, 7-8 |
