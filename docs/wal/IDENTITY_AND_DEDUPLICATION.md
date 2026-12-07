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

- **Exact scope is retained indefinitely by the authority, not necessarily in RAM.** A hash match is
  only a candidate lookup; the authority compares the exact scope before returning or creating. A
  collision therefore cannot alias two scopes. A hash-only record would be a contract change
  requiring explicit approval. Which store holds the binding (local journal or Scylla) is a
  residency decision, settled in §9; the binding itself is never deleted.
- **Payload exact while pending.** Retries compare byte-for-byte against the retained payload. After
  seal, the fingerprint is byte-identical to today's `payload_fingerprint` (same tag, prefixes, kind,
  client id); a fingerprint collision after seal remains the same residual risk as today.
- **Compact means payload-free, not scope-free and not necessarily RAM-resident.** A sealed record
  keeps exact scope, id, time, fingerprint, state, and LSN; only payload bytes are dropped. Size is a
  fixed header plus the scope (three identifiers up to 128 B each, kind, client UUID and canonical
  UUID, plus metadata), measured rather than assumed.
- **LSN is internal.** It orders recovery/checkpoints/export, never a public id, ack field, or cursor.
- **Two retention guarantees, kept distinct.** (a) *Durable*: every admitted exact scope is retained
  for the life of the dataset — no TTL, no deletion, no reassignment. (b) *Resident*: the RAM index
  holds a bounded recent window `R_hot` only. Absence from RAM is not by itself a decision: a miss
  resolves to an exact authority lookup, or — only under the approved Stage 2 sequence — to a
  proven-novelty admit; otherwise the request fails closed (§9.4). Both routes precede any append or
  live frame. §8 sizes the window, §9 is the decision and its approval gates. An unbounded RAM index
  is rejected: it fills in 40.97 min at 1,000 msg/s (§9.1).
- **States:** use the central model exactly ([ARCHITECTURE.md](ARCHITECTURE.md) §3):
  `Prepared` -> `Appended/Pending` -> `Mirrored` -> `Persisted` ->
  `Projection ready` (stream-level `ready_prefix_seq`) -> `Published` (stream-level
  `last_published_seq`) -> `Sealed` -> `IdentityOnly`; `LiveNotified` is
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
2. Look up the hash and compare the exact scope in the hot index. A **resident** key is decided
   here: `HistoricalComplete`/native `Sealed` compare fingerprint (equal -> `Existing`, different ->
   `Conflict`); `Pending` compares the exact payload; `ImportedBindingOnly` on a match appends the
   recovered payload under the same old canonical id/time and epoch, with **both** a new
   `admission_seq` and a new dense `stream_seq` (mismatch -> `Conflict`). A **non-resident** key is
   not a decision: either the authority is consulted (§9.4 Stage 1), or — only under the approved
   Stage 2 sequence — `client_seq > high_water` proves novelty. Both checks precede any append or
   live frame, and an unanswerable authority fails closed. Never mint or overwrite.
3. Only on a proven-absent result — absent from the hot index **and** either proven absent by the
   authority or proven novel by the Stage 2 sequence — allocate a tick, v1 id (§6), global
   `admission_seq`, and dense `stream_seq`; build one frame and `write_all` on an unbuffered file.
   Only `Ok(())` with every byte accepted may produce a `LocallyAccepted` ack or live frame. A partial
   write, `WriteZero`, or non-`Interrupted` error seals the log; nothing is appended after it.
4. Capacity at `N_hot` (§8.1): evict the oldest watermark-covered `Sealed`/`IdentityOnly` entry
   older than `R_hot` first, then admit into the freed slot. Reject the new key only when no such
   entry exists; known keys still resolve. Healing an imported binding needs payload/control
   capacity even though no identity is minted; when unavailable, return typed retryable deferral,
   never `Conflict` or an acceptance from its fingerprint alone. A halted log rejects all admission.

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
id/time/fingerprint; (b) the message batch and metadata are committed at the required quorum; and
(c) this record's `stream_seq` is at or below the stream's durably confirmed
`last_published_seq`, which the ordered publisher advances only after the contiguous projection rows
are acknowledged at the required write quorum and the head CAS (or resolved commit) succeeds. A local
read-back, DB head alone, per-record optional flags, live delivery, or an ack is not publication; no
payload is reclaimed before the stream prefix covers it.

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
identities; no eviction of an un-mirrored, pending, quarantined, imported, or in-window entry
(§8.1, §9.5). `RECORD_FORMAT.md` and `RECOVERY_AND_RECLAMATION.md` are normative for framing,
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
(bindings are retained durably; only local disk growth is affected).

### 8.1 Two capacity tiers, not one

The formula above sizes a store that holds *every* binding. That is only sustainable while the
population is small: `N` grows with uptime, so both the RAM index and the replacement arena grow
without bound (§9.1, §9.6). The capacity model is therefore split in two, and only the first tier is
sized by this journal:

```
TIER A  hot exact index      RAM    N_hot = R_hot * arrival_rate,  IDENTITY_MAX + 64 = 546 B/entry
TIER B  authoritative store   disk   every admitted identity, forever:
                                     Scylla message_identity (mirrored)      -- existing table
                                     or the local identity generation        -- local_only mode
```

- `TIER A` is what §8's `ARENA`/`N_MAX` arithmetic sizes. After the §9 decision `N_MAX` is a
  **hot-window cap**, not a lifetime cap: `N_hot = R_hot * arrival_rate`, with
  `N_hot <= floor(RAM_IDENTITY_BUDGET / 546)`.
- `TIER B` is not sized by this formula when it is Scylla: `message_identity` already retains every
  claim indefinitely today (§1), so mirroring adds no new persistent growth. It *is* sized here in
  `local_only` mode, where the complete on-disk index must hold the whole population (option B in
  §9.3).
- The replacement arena, checkpoint and restart scan are `O(N_hot + stream table)`, not
  `O(all history)`. That is the point of the split: an unbounded `N` makes recovery time and the
  compaction pause unbounded (§9.6).
- Admission requires `identity_count < N_hot`. Before rejecting, evict the **oldest** entry that is
  `Sealed`/`IdentityOnly`, older than `R_hot`, and covered by the durable watermark, then admit into
  the freed slot (§9.4). Reject only when no such entry exists: a hot index full of un-mirrored,
  pending, quarantined, imported, or in-window bindings is mirror/backpressure, and returns the
  typed retryable deferral — never an eviction of those, never a mint.
- A Stage 2 deployment adds a third term, `DEVICE_STATE` (§9.4.1), bounded by `MAX_DEVICES`. It is
  **local** journal/snapshot state, advanced by the ADMIT append and read from RAM — not a remote
  lookup. It is outside the current v1 `ARENA` and must be added to it, and to `MIGRATION.md` §3's
  `required`, before E (§9.6).

`R_hot` is a target duration, not a count. `N_hot` is capped by RAM, so the **effective** window is
`N_hot / arrival_rate`, which equals `R_hot` only up to `rate_max = N_hot / R_hot` and shrinks in
proportion above it (with `N_hot = 2,458,049`, `rate_max` is 1,000 msg/s only while `R_hot` is
40.97 min). Above `rate_max` what degrades is **residency** — the cold-lookup rate and latency —
not deduplication: a cold miss still resolves exactly against the authority. State the effective
window per rate; do not claim a load-independent duration. `R_hot`, `N_hot`, and the durable
eviction watermark are specified in §9.5.

## 9. Retention decision: bounded RAM, exact authority

**Status: decision proposed, not approved.** It changes a stated guarantee (§9.5) and, for option E,
requires a client protocol change (§9.8). Nothing in this document implements it. Arithmetic and
source references re-checked on `feat/custom-wal` @ `848c4ca`.

### 9.1 The problem, exactly

The current model keeps every exact scoped identity in a bounded RAM index and rejects new
identities when it fills. `N_MAX = 2,458,049` at 546 B/entry (the §8 worked example) is a
**41-minute** life at 1,000 msg/s:

| Arrival rate | Identities/day | Fill `N_MAX` (546 B) | RAM/day, 546 B exact | RAM/day, 32 B key only | RAM/day, 43 B open-addressed |
| --- | ---: | ---: | ---: | ---: | ---: |
| 100 msg/s | 8,640,000 | 24,580 s = 6.83 h | 4.717 GB | 0.276 GB | 0.372 GB |
| 1,000 msg/s | 86,400,000 | 2,458 s = **40.97 min** | 47.174 GB | 2.765 GB | 3.715 GB |
| 10,000 msg/s | 864,000,000 | 246 s = 4.10 min | 471.744 GB | 27.648 GB | 37.152 GB |

Three consequences, in order of severity:

1. **No window that matters fits.** 24 h at 1,000 msg/s is 86.4M identities: 2.765 GB even as bare
   32-byte keys — larger than the whole 2 GiB process budget, and 2.06× the identity budget of
   `1,342,095,034 B`. That budget holds `1,342,095,034 / 546 = 2,458,049` exact entries (6.83 h at
   100/s, 40.97 min at 1k/s, 4.10 min at 10k/s), or `1,342,095,034 / 43 = 31,211,512`
   open-addressed key entries (**8.67 h** at 1k/s), or `1,342,095,034 / 32 = 41,940,469` bare keys
   (11.65 h). At 546 B/entry the indefinite RAM index supports 24 h only below
   `2,458,049 / 86,400 = 28.45 msg/s`, and 30 days only below `2,458,049 / 2,592,000 = 0.95 msg/s`.
2. **Restart and compaction grow without bound.** The replacement arena is `O(N)` at 518 B/identity;
   the 30-day population at 1,000 msg/s is 2,592,000,000 identities, i.e. **1,054× `N_MAX`**:
   1,342.66 GB of identity records (1,343.64 GB including the fixed non-identity terms), a
   **3.73 h** paused-admission compaction at 100 MB/s (44.8 min at 500 MB/s), and a restart scan of
   the same order. §8 already reports 22.6 s at `N_MAX`; that is
   not a steady state, it is the first hour of one.
3. **The capacity cap becomes an outage.** When the index fills, new identities are rejected. At
   1,000 msg/s that is a total send outage every 41 minutes of uptime unless the cap is raised
   continuously with traffic.

Two arithmetic corrections to keep straight. 518 B is the **frame/disk** figure and 546 B is the
**RAM** figure (`IDENTITY_MAX 482 + 64` map overhead, `RECORD_FORMAT.md` §7); dividing the 2 GiB
process budget by 518 B gives ≈4.15M entries, which is wrong twice over: the identity budget is
`1,342,095,034 B`, not the whole 2 GiB, and the per-entry cost is 546 B, not 518 B. And "32 B per
entry" is only the key payload: an open-addressed table at 0.75 load costs `32 / 0.75 = 42.7` B plus
a control byte (≈44 B; the tables use 43 B); an immutable sorted array costs exactly 32 B but pays
`O(log n)` probes and a full rebuild. The 32 B column is a floor, not a plan.

### 9.2 Why a finite window cannot be silent

Deduplication is set membership over the exact scope key. A RAM window answers it for keys it holds.
For a key it does not hold, **absence is ambiguous** between:

- *never seen* — safe and correct to admit as a new logical message; and
- *seen, admitted, aged out* — must return the original canonical identity, and `Conflict` if the
  retried payload differs.

Nothing in the absent lookup distinguishes them. So the design never asks "has this expired?" — there
is no timer, and no entry is dropped by age alone. It asks **"is absence proven?"**, which has
exactly three answers: *present* (exact compare, dedup or conflict), *proven absent* — by the
authority, or by the Stage 2 novelty proof — (admit as new), *unproven* (fail closed, typed).
Expiration is therefore an observation about where the answer lives, not a deadline after which a
retry is reinterpreted. The three discriminators below are the
only ways to turn *unproven* into *proven absent*.

| Discriminator | Why absence becomes decidable | Client change | False "expired" (rejects a genuinely new message) | False "new" (admits an expired retry) | Availability effect |
| --- | --- | --- | --- | --- | --- |
| (i) complete store, local or Scylla | absence = never admitted, **only if** the store is proven complete for the dataset epoch (the existing import-completeness argument, MIGRATION §1-§2) **and** the read intersects the mirror write (same-DC `W+R>N`) | none | none | none; a partial, backfilled, or `LOCAL_ONE`-read store reintroduces it, which is why both completeness and read consistency are gates, not details | the miss now depends on that store |
| (ii) per-device monotonic `client_seq` | `seq > high_water` **proves** novelty for a non-resident key; `seq <= high_water` and non-resident must be resolved, never guessed | yes: new field, and the client must bind one `seq` to one `client_message_id` for the message's life, on one stable device | a client that moves a `seq` backwards lands on the authority path and gets a typed result — never an admission, so no duplication | only from a client that raises the `seq` of an already-used `client_message_id`, or retries from a new `device_id`; duplicate, outside `R_hot` only | authority lookup only on `seq <= high_water` misses |
| (iii) time-ordered client id + durable watermark `W` | `cid.time > W` proves novelty; `cid.time <= W` is not new | yes: clients must mint v1/v7/ULID-style ids, or send a timestamp | client clock **behind**: a new message is rejected as expired (liveness loss) | client clock **ahead**: an expired retry is admitted as new — the failure the requirement forbids | same as (ii), on a weaker proof |

Facts that constrain the choice, verified in this tree:

- The live frame carries only `client_message_id` (an opaque `Uuid`; no version check:
  `peroxo/src/chat.rs:16-20`, `peroxo/src/actors/message_router/messages.rs:35`) and content. There
  is **no client timestamp** on `SendDirectMessage`; `WriteDM.timestamp` is the server-assigned
  canonical time (`peroxo/proto/chat_service.proto:68`, validated against the id in
  `peroxo/src/actors/user_session/identity.rs:407-452`). No device identity exists in the scope.
- Therefore **both (ii) and (iii) are protocol changes**, not configuration. (iii) cannot be applied
  retroactively either: existing clients mint random v4 ids that carry no time.
- (iii) fails on the dangerous side. A leading client clock makes a retry look new; `MAX_EVENT_SKEW`
  bounds server-side future timestamps but cannot repair a client time that is *earlier* than
  reality. Rejecting on clock-behind converts that into an availability loss — safe, but still a
  product-visible change.
- Discriminator (i) is only exact if the cold read intersects the write that made the binding
  durable. The mirror writes `message_identity` at the supported same-DC quorum, so the cold lookup
  must read at a quorum with `W + R > N` (at RF=3, `LOCAL_QUORUM` write + `LOCAL_QUORUM` read is
  2 + 2 > 3; `SYNC_DESIGN.md` §8). `LOCAL_ONE` would let a just-mirrored binding read as absent and
  be re-admitted. This is a correctness requirement of the cold path, not a tuning choice.
- A Bloom filter is **not** a fourth discriminator. Over the complete set it costs
  `m = -n ln p / (ln 2)^2` bits for `n` keys (the `K` in the usual statement of the formula is the
  key count): **9.585 bits/key at p=1%** (7 hashes) and **14.378 at p=0.1%** (10 hashes). Sizes are
  `O(n)`, and the totals are already decisive against a RAM-only design:

  | Arrival rate | p | 1 day | 7 days | 30 days |
  | --- | ---: | ---: | ---: | ---: |
  | 100 msg/s | 1% | 0.010 GB | 0.072 GB | 0.311 GB |
  | 100 msg/s | 0.1% | 0.016 GB | 0.109 GB | 0.466 GB |
  | 1,000 msg/s | 1% | 0.104 GB | 0.725 GB | 3.106 GB |
  | 1,000 msg/s | 0.1% | 0.155 GB | 1.087 GB | 4.658 GB |
  | 10,000 msg/s | 1% | 1.035 GB | 7.246 GB | 31.056 GB |
  | 10,000 msg/s | 0.1% | 1.553 GB | 10.869 GB | 46.583 GB |

  A windowed filter proves nothing outside its window; a scalable filter that drops old levels
  turns eviction into false negatives, i.e. silently admits an expired retry. A filter is a latency
  optimization layered on (i), never a capacity substitute.

### 9.3 Options

| Option | Exact scope + conflict-before-live | RAM | Durable growth per identity | Live-path cost | Availability dependency | Client change | Verdict |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **A** indefinite in-memory exact index | yes | 546 B × all history; 40.97 min at 1k/s | 0 | ~0 | none | none | **Rejected** — unusable at any real rate (§9.1) |
| **B** disk-backed exact index, bounded RAM cache | yes | bounded (`N_hot`) | 300 B planning, 518 B worst, **local** (88 B only as a hash-only contract change) | 1-2 local reads on miss | local disk | none | Viable only while the whole population fits the volume for the dataset's life: 9.46 TB/yr at 300 B (1k/s) |
| **C** bounded retention + explicit retry contract | **only with (ii) or (iii)** | bounded | ~0 | ~0 | none | **yes**, or the guarantee silently weakens | **Rejected alone** — it is the retention policy of E, not a standalone option |
| **D** exact authority, local lookup on miss (Scylla `message_identity`, or the local generation in `local_only`) | yes | bounded (`N_hot`) | 0 new for Scylla; B-sized for `local_only` | **1 exact PK read on every new identity** | the authority, on the admission path | none | **Fallback** if the protocol cannot change |
| **E** D + per-device monotonic sequence | yes, conditional on §9.5 | bounded (`N_hot`) | 0 new + 32-152 B/device | **0 authority lookups** on the new-message path (resident exact compare only); authority only on non-resident, non-novel keys | authority for cold retries only | **yes** (approval gate) | **Recommended** |

What decides B versus D/E:

- Exactness has a floor, and 88 B is only its **hash-only** form. Distinguishing "seen" from "never
  seen" for a 256-bit key requires storing the key: **32 B per identity, forever**. Answering with
  the canonical identity adds the id and time, and detecting a payload conflict adds the
  fingerprint: 32 + 16 + 8 + 32 = **88 B**. That is a **lower bound, valid only if the store may
  trust a hash match** — which §3 forbids: a hash match is a candidate and the exact scope must be
  compared, costing up to `3 × 128` B of identifiers plus `kind` and the 16-byte client id, about
  **472 B** (the existing `IDENTITY_MAX = 482`, before map overhead). A store that keeps 88 B is
  hash-only and is a contract change requiring explicit approval. At 1,000 msg/s the hash-only floor
  is 7.60 GB/day and 2.78 TB/yr; the exact-scope form is 5.4× larger, which is why 300 B/identity is
  the planning figure and 518 B the worst-case frame.
- D's cost is real: a *new* message is a miss, so the common case takes the remote read. If the
  owner requires live routing to remain independent of ScyllaDB stalls, **D cannot satisfy that gate**
  for new messages; E is then required, not optional. The only
  measured claim figure here is the **11.126 ms mean** LWT + read-back
  (`BENCHMARK_AND_FAULT_TEST_PLAN.md` §1.3); a single-partition `SELECT` at `LOCAL_QUORUM` is a
  different, cheaper operation and is **not measured in this package** — no latency number is
  asserted for it. It also makes Scylla availability admission-critical: an unanswerable read must
  produce a typed retryable error, never a mint.
- E removes exactly that. `seq > high_water` is a proof of novelty, so the new-message path performs
  no **authority** lookup — only the in-memory exact compare — and the device high-water it reads is
  local RAM state (§9.4.1), not a remote row. This is the point of E: zero remote dependency on the
  new-message path. Per-device state is small: `16 B` device id + `8 B` high-water + a `W`-bit out-of-order
  window is 32 B at `W=64`, 56 B at `W=256` and 152 B at `W=1024`; for 1M devices that is 32 MB,
  56 MB (~78 MB with map overhead) and 152 MB (~213 MB) — an order of magnitude or more below one
  hour of exact identity entries at 1k/s (1.97 GB).
- C alone must be named for what it is: a **guarantee downgrade**. A day-8 retry against a 7-day
  window is indistinguishable from a new message, so the server mints a second canonical id and
  writes a second message row — the outcome §9.5's invariant exists to prevent. C is admissible only
  with (ii) or (iii) attached, at which point it *is* E.

### 9.4 Recommendation

**Adopt E, staged, with D as the no-client-change fallback.** For the same client binding, both
return the original canonical identity at any age **while the complete authority is reachable**; they
differ in where that answer comes from and what it costs. If it is not reachable, the result is a
typed retryable failure, never a new identity. If the authority is proven incomplete, or the client
binding has changed (§9.5), the canonical-before-live precondition is not met and the system must not
mint.

Stage 1 — no protocol change (D):

1. Bound the RAM index to `N_hot = min(R_hot × arrival_rate, floor(RAM_IDENTITY_BUDGET/546))`.
   With the identity budget of `1,342,095,034 B` that is 2,458,049 exact entries — **40.97 min at
   1k/s**, 6.83 h at 100/s. A longer hot window requires either more RAM or the
   key-only/disk tier (option B), not a different formula. For reference, a 512 MiB exact cache holds
   983,280 entries (16.4 min at 1k/s); the earlier 12.49M/3.47 h figure was for a 43 B key-only table
   and is not this tier.
2. On a RAM miss, read the exact scope by primary key through a new read-only
   `LookupClaimIdentity` method — **no schema change**, no LWT, no `sync_claim`. The source is mode
   dependent and the two are not interchangeable: Scylla `message_identity` in mode D, the local
   identity generation in `local_only` mode (§8.1). The Scylla read must use the same-DC consistency
   that intersects the mirror write (`W + R > N`, §9.2). Present → compare fingerprint exactly, then
   `Existing` or `Conflict`. Proven absent → admit as new.
3. Unanswerable → typed retryable `IdentityAuthorityUnavailable`. **Never mint on ambiguity.**
4. Before rejecting for capacity, evict the **oldest** `Sealed`/`IdentityOnly` entry that is older
   than `R_hot` and covered by the durable watermark, and admit into the freed slot. Reject only when
   no such entry exists. Never evict `Pending`, quarantined, `ImportedBindingOnly`, or an in-window
   entry (§9.5).

Stage 2 — gated on §9.8 (E). The ordering is fixed and must not be collapsed:

1. **Hot index first, exactly as Stage 1.** Look up the exact scope and compare it. A **resident**
   key returns `Existing` or `Conflict` from the binding; the sequence is never consulted.
2. **Only if absent**, compare `client_seq` against the device high-water **held locally in RAM**
   (an index over the journal and snapshot; §9.4.1). `seq > high_water` proves novelty and admits
   with **zero authority lookups and no remote read**. A device in the `unknown`/evicted state has
   no usable high-water and falls through to step 3.
3. **Otherwise** (`seq <= high_water`, key non-resident) take the Stage 1 authority path. A key absent
   from both is resolved by the authority, never by the sequence.

The sequence is a novelty proof for non-resident keys only; it can never override a resident
binding, so a client that reuses a `client_seq` for a *different* `client_message_id` still meets the
exact compare while the key is hot. `device_id` is a **fixed 16-byte UUID** (not length-prefixed)
and `client_seq` an 8-byte unsigned integer: **+24 B** on the ADMIT frame, `ADMIT_FIXED` 122 → 146,
`ADMIT_MAX` 16,674 → 16,698, `FRAME_ADMIT_MAX`/`MAX_FRAME` 16,710 → 16,734 — still far inside
`MAX_FRAME_RESERVE` 32,768. Neither field enters the exact scope. Device state is specified in
§9.4.1.

`device_id` must be stable for the installation: a reinstall that resets the sequence without
retaining the device id starts a new namespace and can re-admit an old key. That residual is
documented in §9.5, not hidden.

#### 9.4.1 Device sequence state (Stage 2 only)

Device high-water is **local state, and it is never a remote lookup**. E's value is that a new
message costs zero authority lookups; a per-message device read from Scylla would falsify exactly
that. The design is therefore:

```
hot path:   RAM high_water -> seq compare -> ADMIT append (carries seq) -> ack
recovery:   max(snapshot DEVICE high, retained-journal max)            [local only]
```

- The hot path holds `(device_id → high_water, window)` in a bounded RAM table (`MAX_DEVICES`).
- The ADMIT frame already carries `device_id` and `client_seq`. **That append is the durable write.**
  The high-water advance is committed by the same kernel-visible `write_all` that admits the message,
  before the ack (Mode R, §2). No extra write, no remote round trip, no quorum read.
- The checkpoint writes each device's high-water as a bounded `DEVICE` section of the snapshot, so
  the value survives compaction — which drops the sealed ADMITs it could otherwise be derived from.
  Without that section, every device would degrade to `unknown` after the first compaction, so the
  section is **mandatory**, not an optimization.
- Recovery is `high = max(snapshot.DEVICE.high, maximum retained-journal high-water for that
  device)`. Both terms are local. Listen, admission and rebuild never wait on a remote read.

Rules:

- **Advance:** `high_water = max(high_water, seq)` for an admitted novelty, durable before the ack
  because the ADMIT frame carries it. Gaps are legal and represented in the window; a regression is
  not, and a replay of an older record cannot lower the value.
- **Scylla is not on this path.** `message_identity` is consulted only for a cold *identity* miss
  (Stage 1). A device-state mirror in Scylla is permitted for backup, audit, or a future
  cross-process authority, but it is a **mirror/backup and cold-recovery** surface only: no message
  admission may read it, and no ack may wait on it. If a deployment needs another process to take
  over device state, that handover is a cold recovery step with its own approval, not a hot-path
  read.
- **A missing local state is `unknown`, not zero.** If a device has no RAM entry and no
  snapshot/journal high-water — a process restored without its journal, an entry evicted from the
  local table, or a v2 downgrade — the state is the explicit sentinel **`unknown`**. Every message
  from that device then takes the Stage 1 authority path until the local state is re-established.
  That is a degraded per-message-cold mode with a visible cost; it is never the steady state and
  never a silent `0`, because `0` would re-admit every old key.
- **Cap:** the device table is bounded per sender and globally (`MAX_DEVICES`). Exceeding it rejects
  the *new device* with a typed error; an existing device's high-water is never evicted to `unknown`
  merely to make room.

Format impact: v1 reserves **no opcode and no snapshot field** for this, so the ADMIT fields (§9.4)
and the `DEVICE` snapshot section together constitute a **v2 format change**. That is a format cost, not a latency
cost: the hot path adds no I/O, only the 24 bytes already charged in `ADMIT_FIXED`, and the device
state must be in the provisioned budget before E (§9.6).

If neither stage is acceptable because Scylla must stay off the admission path and the protocol is
frozen, B is the remaining exact answer; it is honest about its growth and must be provisioned for
the dataset's expected life, not for a 30-day window.

### 9.5 Guarantee changes (indefinite → what, exactly)

| Before | After |
| --- | --- |
| every exact scope resident in RAM indefinitely | every exact scope **durably** retained indefinitely (journal until mirrored, then Scylla; or the local index in `local_only` mode), RAM residency bounded to `R_hot` |
| a retry resolves from RAM at any age | a retry resolves from RAM inside `R_hot`, from the authority outside it |
| no store participates in a cold lookup | one exact-PK read per RAM miss; none on the new-message path once E ships (resident compare, or `seq > high_water` for a non-resident key) |
| ambiguity never arises | ambiguity is **classified, never guessed**: present → exact compare; proven absent → new; unanswerable → typed retryable, no mint |
| capacity full rejects at `N_MAX` | capacity full evicts the oldest watermark-covered `Sealed`/`IdentityOnly` entry older than `R_hot` first; it rejects at `N_hot` only when no such entry exists |
| no eviction | eviction is oldest-first and only of entries that are `Sealed`/`IdentityOnly`, older than `R_hot`, and watermark-covered; age comes from the durable admission/commit clock, not wall time |
| client identity is bound to one message | the client must bind each `client_message_id` to exactly one `(device_id, client_seq)` and persist both; the server cannot verify that binding outside `R_hot` |

The invariant is **conditional**, and the conditions are part of it:

> For a scope key `k` admitted under client binding `b`, a retry of `k` under the same `b` never
> creates a second canonical identity — **provided** that (1) the authority for `k` is complete for
> the dataset epoch, (2) it is exclusive (no other producer minted or may mint), and (3) it is
> reachable, and, in mode E, (4) `b` is unchanged.

It is discharged by exactly one of: `k` is resident (exact compare); `k` is proven absent from a
complete authority read at intersecting consistency (admit); or Stage 2 proves novelty by sequence
for a **non-resident** `k` (admit). Unreachable authority, unproven completeness, and a changed
client binding fail closed. There is no branch in which a RAM miss alone is novelty.

The conditions are not always met. These residual cases can each produce a second canonical identity
and must not be described as covered:

| Residual | Why the proof fails | Status / mitigation |
| --- | --- | --- |
| retry from a **different `device_id`** — second device, reinstall, restore to new hardware | the new device has its own high-water, so `seq > high_water` looks novel, and the binding differs | client must persist `device_id` with the pending message; the server cannot detect this outside `R_hot` |
| **pre-v2 client id** — a `client_message_id` minted before device fields existed | no `device_id`/`client_seq`, so there is no novelty proof | allowed, but every retry takes the Stage 1 authority path; never admitted by sequence |
| **import gap** — the authority is incomplete for the dataset epoch | absence no longer means "never admitted" | migration gate: complete, exclusive import; a mirror disagreement fails closed (MIGRATION §1-§2) |
| **authority outage** during a cold retry | absence cannot be proven | typed retryable `IdentityAuthorityUnavailable`; no mint; an availability loss, not a duplication |
| **re-sequenced `client_message_id`** — the same key sent under a higher `client_seq` | `seq > high_water` proves novelty for a non-resident key | client-contract violation, detectable inside `R_hot`; documented, not a server-side novelty rule |

The last row is the only residual that is a client-contract violation rather than an environmental
condition; the first four are environmental or historical and are why the invariant is stated with
its conditions instead of unconditionally.

### 9.6 Capacity and recovery implications

Durable volume, decimal GB. The **88 B** row is a **hash-only lower bound** (key + id + time +
fingerprint) and is valid only if a store may trust a hash match, which §3 forbids; the exact-scope
form is ≈472 B (§9.3). It is a floor, not a provisioned frame or index size: use 300 B for planning
and 518 B for the worst-case frame. Provisioning from 88 B would understate the local store by
roughly 3-6×.

| Bytes/identity | 100 msg/s: 1d / 7d / 30d | 1,000 msg/s: 1d / 7d / 30d | 10,000 msg/s: 1d / 7d / 30d |
| --- | --- | --- | --- |
| 518 worst (frame) | 4.48 / 31.33 / 134.27 | 44.76 / 313.29 / 1,342.66 | 447.55 / 3,132.86 / 13,426.56 |
| 300 planning | 2.59 / 18.14 / 77.76 | 25.92 / 181.44 / 777.60 | 259.20 / 1,814.40 / 7,776.00 |
| 88 hash-only floor | 0.76 / 5.32 / 22.81 | 7.60 / 53.22 / 228.10 | 76.03 / 532.22 / 2,280.96 |

- In D the authoritative term is `message_identity`, which the deployment already provisions
  (2.592 billion rows per 30 days at 1k/s, unchanged). In `local_only` mode the authority is the
  local generation, so the full table above applies locally; D and `local_only` are different
  provisioning cases, not synonyms. The **new** requirement in D/E is only `N_hot × 546 B` of RAM,
  with `N_hot` capped by the identity budget of `1,342,095,034 B` at 2,458,049 entries (40.97 min at
  1k/s) — not by all history.
- In B the whole table above lands on the local volume, plus the index and a full replacement
  generation: provision twice the 30-day figure and re-check yearly.
- Recovery: the startup index build and the compaction pause become `O(N_hot + streams)` instead of
  `O(all history)`. Holding the §8 non-identity snapshot terms (982,778,224 B) constant, the identity
  term is `N_hot × 518`; at `N_hot = 2,458,049` the base is **2.256 GB** (the current §8 example),
  and the 1/7/30-day figures above describe the `local_only`/no-tiering alternative, not the
  recommended arena. Under this decision the 30-day case is not copied into the arena because those
  entries are not resident.
- A Stage 2 deployment must add
  `DEVICE_STATE = active_devices × (16 + 8 + window_bytes)` — 32 B/device at `W=64`, 56 B at
  `W=256`, 152 B at `W=1024` (1M devices: 32 MB / 56 MB / 152 MB raw, ≈1.4× with map overhead) — to
  the checkpoint, the arena and the admission caps, together with a global `MAX_DEVICES` bound. It is
  **local** checkpoint state (§9.4.1): it must be added to `MIGRATION.md` §3's `required` and to
  `RECOVERY_AND_RECLAMATION.md` §8's `ARENA` **before** E is approved. It is not a Scylla read path;
  a mirror, if any, is backup only. Until then it is outside the provisioned budget, and approving E
  without it would understate both.
- The eviction watermark is recovered like `next_admission_seq`. A crash must not resurrect an
  evicted key as new (it is still in the authority) and must not evict a key the authority has not
  confirmed. It advances only after the mirror confirmation that makes the authority answerable.
- Migration: the `N_MAX` gate becomes an `N_hot` gate, plus `DEVICE_STATE` in Stage 2. Imported
  claims already live in the table that is now the authority, so they need not be RAM- or
  arena-resident. `MIGRATION.md` §3's "if
  `required > provisioned`, migration does not proceed" must be restated in those terms — an approval
  gate, not an editorial change.
- Rollback is unchanged: the drain still proves every locally accepted identity is mirrored before
  the old gateway starts. Tiering does not weaken it; it makes the local copy the only copy for
  un-mirrored work, which is already true.

### 9.7 Required tests

| # | Test | Expectation |
| --- | --- | --- |
| R1 | fill `N_hot` with a mix of sealed-old, sealed-recent and pending entries | the **oldest** sealed entry older than `R_hot` is evicted and the admission succeeds; eviction order asserted; zero mints |
| R1b | fill `N_hot` with pending / quarantined / imported / in-window entries only | typed retryable deferral; zero evictions; zero mints |
| R2 | cold retry, same payload, authority present | same canonical id and time; no new `admission_seq`/`stream_seq` |
| R3 | cold retry, different payload, authority present | `Conflict` **before** any live frame |
| R4 | cold retry, authority unreachable | typed retryable; mint counter stays 0; no ack |
| R5 | key absent from RAM **and** from the complete authority | admitted as new, exactly once |
| R6 | eviction candidate is pending / quarantined / `ImportedBindingOnly` / younger than `R_hot` | not evicted; asserted per state and per age |
| R7 | crash between mirror confirmation and watermark advance | restart neither resurrects nor double-evicts; retry still resolves |
| R8 | compaction and restart | index build is `O(N_hot)`; watermark, clock and `DEVICE` high-water survive compaction |
| R9 | (E) **non-resident** key with `seq > high_water` | hot-index compare performed first (instrumented); zero authority lookups and zero device-state reads from Scylla |
| R9b | (E) **resident** key, `seq` arbitrary or re-used | resident exact compare decides (`Existing`/`Conflict`); sequence not consulted; zero lookups |
| R10 | (E) `seq <= high_water`, key non-resident | resolved by the authority, not by novelty |
| R11 | (E) sequence gap, then a late retry of the gap | correct classification; no duplicate |
| R12 | (E) device-id flood | `MAX_DEVICES`/per-sender cap; typed rejection; no unbounded state |
| R13 | Bloom (if ever added) | optimization only: no path where a filter negative admits a key absent from the authority |
| R14 | (E) restart with a snapshot device high-water behind the journal | recovered `high = max(snapshot, journal)` from local state only; no regression; an old `seq` resolves via the authority, not by novelty |
| R15 | cold-path cutover probe: evict a known sealed key, then retry | identical id/time/fingerprint returned; the read is served at `W+R>N`, not `LOCAL_ONE` |
| R16 | (D, `local_only`) cold miss | resolved from the local identity generation; zero Scylla calls counted |

### 9.8 Approval gates

1. **Client protocol change (Stage 2 / option E).** New `device_id` (**fixed 16-byte UUID**) +
   `client_seq` (8-byte unsigned) on the send frame, capability negotiation, and a client contract
   that persists both per message, keeps `device_id` stable across restarts/reinstalls, and never
   raises a sequence for an already-used `client_message_id`. This requires a **v2 ADMIT layout**:
   `ADMIT_FIXED` 122 → 146, `ADMIT_MAX` 16,674 → 16,698, `MAX_FRAME` 16,710 → 16,734 (inside the
   unchanged 32 KiB reserve); v1 stays frozen for the isolated first slice.
   **And a durable *local* device surface**: a v2 `DEVICE` snapshot section (mandatory — without it
   compaction loses the high-water and every device degrades to `unknown`) plus the ADMIT fields.
   v1 reserves neither an opcode nor a snapshot field (§9.4.1). The high-water is advanced by the
   ADMIT append and read from RAM; an optional Scylla mirror is backup/audit only and must never be
   read on the admission path. Production-client source is absent from this repository, so
   compatibility is not assumed. Not approved by this document.
2. **Unknown-key policy (Stage 1 / option D).** `db_fallback` becomes the default for misses. That
   contradicts `MIGRATION.md` §1 ("no unknown-key remote fallback by default") and §7's `local_only`
   default, and needs invariant I8 restated. It requires explicit approval and those documents'
   amendment; it is not a silent reclassification.
3. **Retention and state values.** `R_hot`, the durable volume, the local index budget (B), and
   `DEVICE_STATE` + `MAX_DEVICES` (E), with §9.6 as the provisioning input.
4. **Migration gate restatement.** `N_MAX` → `N_hot` in `MIGRATION.md` §3 and
   `RECOVERY_AND_RECLAMATION.md` §8.
5. **If C is chosen instead of E.** A user-visible retry deadline and an "expired, outcome unknown"
   client UX are product decisions, and the guarantee change must be written down before use. Do not
   infer this approval from a capacity shortfall.

Not gates: no new storage engine; no schema change for D (it reads the existing `message_identity`
by primary key); no LWT removal; no change to the exact scope, the fingerprint, the canonical id
format, or the mandatory claim gate. E's device surface *is* a schema/format addition and is
gated above, not waved through here.

## 10. Invariants and required tests

| # | Invariant | Test |
| --- | --- | --- |
| I1 | Same scope + payload -> one id; same scope + different payload -> `Conflict` | concurrent reserve, replay |
| I2 | No ack or live frame before a complete `write_all`; partial append seals the log | injected short write / `EIO` |
| I3 | Process crash after append, before mirror, replays the same id; client retry converges | SIGKILL before mirror |
| I4 | Exact scope always compared; hash collision cannot alias; sealed fingerprint equals today's | injected collision, golden vectors |
| I5 | Imported binding keeps the old canonical id; matching retry uses both new sequences, mismatch conflicts | synthetic orphan rows |
| I6 | Recovery uses full-ID ticks (sealed included), never milliseconds; candidate beyond `now + MAX_EVENT_SKEW` fails closed | restart after compaction, fake clock |
| I7 | Capacity full rejects only new keys; no eviction of un-mirrored, pending, quarantined, imported, or in-window entries | fill journal to limit |
| I8 | Unknown key never calls Scylla without the explicit fallback approved in §9.8; with the fallback enabled, the call is a read-only exact-PK lookup, never a mint | mocked DB counter |
| I9 | Stale/unenrolled epoch rejected; claim-less Write RPC still `FailedPrecondition`; bad manifest aborts | epoch tests, real-DB suite, corrupt manifest |
| I10 | `ImportedBindingOnly` appends a recovered payload before any accepted ack | resend matrix |
| I11 | One ADMIT commits both `admission_seq` and dense `stream_seq`; a duplicate consumes neither | duplicate/replay |
| I12 | Reclaim only after bits 0-1 and `stream_seq <= last_published_seq` (ordered batch + CAS) | crash at each step |
| I13 | Quarantine blocks only its stream prefix; per-stream/project quotas and global caps apply | multi-stream quarantine |
| I14 | Bootstrap verifies per-row digest/dense `1..B`, selects local manifest before heads; old cursor resets | corrupt/partial manifest |
| I15 | Derived legacy conversation UUID bound to another exact pair is rejected before append/live | ambiguous-pair vectors |
| I16 | Pair-map cap rejects a new pair; no eviction or Scylla unknown lookup | fill mapping table |
| I17 | Remote head above local `next_stream_seq - 1` fails closed; local manifest selected first | restart/crash matrix |
| I18 | Retryable quarantine cleared only by approved verified re-drive; payload/binding retained | repair workflow |
| I19 | Mirror conflict never prefers local/remote id; case (a) alias/tombstone only with approval, case (b) stays blocked | conflict matrix |
| I20 | Quarantine metadata sized to admitted population; attempt-cap exhaustion extends budget, never discards | capacity/retry tests |
| I21 | RAM hot index is bounded to `N_hot`; a miss resolves against the authority before any live frame, or is proven novel by §9.4 Stage 2; unanswerable -> typed retryable, never mint | R1-R5, R9, R10 |
| I22 | Eviction is oldest-first over `Sealed`/`IdentityOnly`, older than `R_hot`, watermark-covered; watermark durable and monotone; pending/quarantined/imported/in-window never evicted | R1, R1b, R6-R8 |
| I23 | RAM absence alone is never novelty; a retry under the same client binding and a complete, reachable authority never creates a second canonical id (§9.5 residuals are explicit) | R2-R5, cold-retry matrix |
| I24 | (E, gated) resident exact compare happens before any sequence check; only a non-resident key may be admitted by `seq > high_water`; `seq <= high_water` is resolved, not guessed | R9, R9b, R10-R12 |
| I25 | (E, gated) device high-water is durable, recovered as `max(snapshot, journal)`, never regresses, and evicts to `unknown`, never `0` | R14 |
| I26 | Recovery and compaction cost is `O(N_hot + streams + devices)`, not `O(all history)` | R8, restart/pause benchmark |

## 11. Non-goals

No TTL or deletion of the authoritative identity record; no size-based eviction of an un-mirrored,
pending, quarantined, or imported binding; the RAM hot index is bounded under §9 and its eviction is
a residency decision, never a deduplication decision. No new storage engine, no orphan-payload
recovery, no multi-writer, distributed lease, or consensus, no host/power-loss claim, and no change
to the public id format or the mandatory claim gate.

## 12. Sources verified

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
| Live frame carries no client timestamp or device id | `peroxo/src/chat.rs:16-20`; `peroxo/src/actors/message_router/messages.rs:35`; `peroxo/proto/chat_service.proto:68` |
| `client_message_id` is opaque, unversioned | `peroxo/src/chat.rs:16-20`; `peroxo/src/validate.rs:67-78` (no version check on the client id) |
| Identity RAM/disk constants (482 / 518 / 546) | `docs/wal/RECORD_FORMAT.md` §7; `docs/wal/RECOVERY_AND_RECLAMATION.md` §8 |
| `message_identity` retains every claim indefinitely | `chat-service/src/migrations/migration.rs:99-125` |
