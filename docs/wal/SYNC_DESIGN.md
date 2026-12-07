# Sync: guaranteed discoverability, not best-effort catch-up

**Status:** architecture proposal. Nothing here is implemented; this changes no source, schema,
configuration, or Compose file. It supersedes the "client cursor contract" and late-arrival analysis
in `docs/RELIABILITY_FOUNDATIONS.md` §9, which describe current behaviour, not the intended one.

## 1. What the code does today (verified)

- `fetch_messages_after` (`chat-service/src/queries.rs`) runs
  `... AND message_id > ? LIMIT 201`; `split_sync_page` drops the extra row, so at most **200** rows
  plus `has_more`, in timeuuid clustering order.
- The gateway loops at most `SYNC_MAX_PAGES = 10` pages inside one job; a page budget, deadline,
  later-page failure, or non-advancing page returns the rows fetched so far with `has_more = true`.
- The cursor is client-supplied (`last_message_id`, a message id); the gateway takes `project_id`
  and `caller_user_id` from the verified token (`session.rs`) but accepts any timeuuid cursor.
- Writes are claimed first (`message_identity`, LWT, id + timestamp + payload **hash only**), then
  persisted asynchronously. `write_direct_message` is one **logged batch** across three partitions
  at `write_consistency()` (`LocalQuorum` default, `One` in dev); reads set no consistency level.
- `sync_cannot_return_a_message_stored_after_a_later_id` pins the loss: `m0` and `m2` are stored,
  `m1` is still being retried, sync from `m0` returns only `m2`, and `m1` is permanently behind.

## 2. Why no bounded fix exists

The hole is not queueing: a write job's budget starts at submission and includes queue wait, attempts
and backoff. It is that **ids that may still arrive below a cursor are unbounded in time**: a retry
stores an existing older id (an orphan claim may be retried days later); clock rollback mints ids
below an observed cursor; receipt/ack ids are not completeness proofs. A lookback window must exceed
an unbounded horizon, so it bounds nothing, and "advance only if every earlier message is present"
is unverifiable at the client: **the server must issue the cursor**, only after publication.

## 3. Contract: safety and liveness

**Safety (given an intact WAL and published record):** a cursor is issued only at or below the
published prefix, and the prefix cannot advance over an admitted, unresolved entry. No cursor can
skip accepted work, even if that entry stays unresolved forever.

**Liveness (conditional):** an admitted message is eventually discovered only if (a) the WAL survives
until publication, (b) Scylla stays healthy enough for the quorum writes, (c) the sole publisher runs
fairly, (d) quarantined valid work is repaired, and (e) the client is authorized and durably stores
each page before its cursor. Unrepairable failure is not covered: phase 1 chooses safety over
liveness and blocks publication (§10).

- **Two orders.** *Chronological* order is the full timeuuid order; millisecond `created_at` is
  **not** a total order (equal-ms ties need the full timeuuid). *Sync* order is the stable
   **dense per-stream sequence**. History/UI paging keeps chronological order.
- **Acceptance** = a complete ADMIT frame has crossed the kernel-write process-recovery boundary; a claim without payload is not
  acceptance. **No silent skip:** no phase-1 state discards an admitted message.

## 4. Local admission and the two logical sequences

The WAL is a local append-only journal owned by the **single exclusive gateway writer**, on its
dedicated blocking thread. It replaces the Scylla `message_identity` LWT as the live arbiter; no Scylla allocator or
`sync_claim` is on the admission path.

```
ADMIT frame: magic | version | authority_epoch | admission_seq | stream_seq | scope(project, sender, kind, destination,
client_id) | message_id | created_at | fingerprint | payload_len | payload | crc32c
```

- `admission_seq` is the global internal logical order used for recovery and dispatch.
  `stream_seq` is dense `1,2,...` within one typed stream and is the sync coordinate.
  Both are assigned by the same local writer and committed with the entire payload in one frame.
  A stream is `(project, kind, canonical DM participant pair)` or `(project, ROOM, exact room ID)`;
  the versioned canonical encoding prevents delimiter/tenant/kind aliasing. The existing database
  conversation ID is separately resolved and verified by persistence, not fetched to allocate a
  local position. Import retains the historical stream/conversation mapping. The exact framed
  stream key, not a legacy delimiter-derived conversation UUID, is the projection identity.
  Neither sequence is a file offset. The
  physical frame ordinal/LSN and segment-relative byte offset are separate internal coordinates,
  neither of which enters a cursor or a message.
- A frame crosses the process-recovery boundary only when every byte, including its checksum,
  has been written into the kernel. Per-message fsync is not required for this selected failure
  model. Only a provably incomplete final-active EOF suffix may be sealed out of the logical scan;
  the bytes are retained as evidence per the recovery contract. A complete bad-checksum
  frame fails closed. A partial, never-accepted frame consumes no committed logical slot.
- Recovery derives both counters from verified checkpoint state and complete frames, never
  from file length. The writer holds an exclusive lock and a second writer refuses to start.
- This document uses semantic names `ADMIT` and publication completion; the record-format document
  owns their concrete frame encodings. Replay rebuilds the identity index, bounded stream-counter
  map and publication state. Compaction preserves every stream's next sequence and published proof.

Acceptance and live visibility follow the complete kernel write; asynchronous Scylla work (canonical row, mirror,
projection) follows. The retained local filesystem is the process-recovery boundary until publication; losing it loses
admitted-but-unpublished entries; WAL replication, leadership transfer and a global fence are out of
scope (§13).

## 5. Identity: canonical locally, complete import

- Cutover verifies **every** `message_identity` row into the durable exact authority offline, without
  TTL, sampling or truncation to fit a cap; the local hot index need not hold all history.
  Insufficient provisioned capacity aborts migration. Ordinary startup rebuilds the bounded hot
  window from retained local state and does not repeat the remote import. A cold retry consults the
  exact authority; under the no-client-change fallback (D) this can add a Scylla dependency before
  serving a new key, while the recommended per-device sequence (E) keeps new-message admission
  independent. The bootstrap ordering (§10) makes
  the remote head invariant hold by construction on an intact local journal. Head reconciliation is a
  bounded, asynchronous integrity check for streams with retained publication state, not a mandatory
  scan of every stream before listening; a remote head that exceeds the locally justified
  `next_stream_seq - 1` fails that stream closed for reads and new admission until investigated.
  It must not silently overwrite the bootstrap position.
- Conflict checking is local and **before** the live frame: same scope + fingerprint → duplicate,
  return the canonical pair; different fingerprint → `AlreadyExists`; none → admit.
- `message_identity` becomes an **asynchronous mirror**. The identity worker writes the canonical
  pair (`message_id`, `created_at`) and fingerprint the ADMIT already fixed; a mirror conflict is
  an alarm (import gap or bug), not arbitration: the DB never decides a live id.
- The local index records whether the canonical row was committed. A pre-WAL orphan claim imports
  as a binding with no committed payload; a matching resend is accepted under the **old message id**
   with a **new admission sequence and new stream sequence** and publishes at the tail. Capacity
   or an invalid clock can still defer healing; a fingerprint match alone is not acceptance.
- **The complete durable-pair mapping is part of the local authority.** The legacy conversation UUID
  is derived by joining the project and sorted pair with a delimiter that valid IDs may contain, so
  `(a, b|c)` and `(a|b, c)` produce the same UUID in one project. Admission derives the exact pair
  from the verified caller and peer, checks the audited pair→UUID and UUID→pair maps before append,
  and returns a typed collision rather than ever writing two pairs into one conversation partition.
  Unknown pairs never consult Scylla for identity. Distinct streams and mappings consume provisioned
  identity state; at capacity, new streams are refused, never merged or evicted.

## 6. Projection and publication (Scylla, asynchronous)

`conversation_sync` is the secondary index by dense stream order that sync reads; `sync_state`
holds **one published prefix per typed stream**. Both are driven only from the WAL, never on the live
path. `direct_messages`/`room_messages` keep timeuuid order as the chronological source.

```sql
CREATE TABLE conversation_sync (            -- bounded bucket: no unbounded partition growth
  epoch bigint, project_id text, stream_kind tinyint, stream_key blob, bucket bigint, seq bigint,
  conversation_id text,
  message_id timeuuid, sender_id text, recipient_id text, message_text text,
  created_at timestamp, client_message_id uuid,
  PRIMARY KEY ((epoch, project_id, stream_kind, stream_key, bucket), seq)
) WITH CLUSTERING ORDER BY (seq ASC);
CREATE TABLE sync_state (
  epoch bigint, project_id text, stream_kind tinyint, stream_key blob,
  published_seq bigint,
  PRIMARY KEY ((epoch, project_id, stream_kind, stream_key)));
```

- In the projection `seq` means `stream_seq`, never global `admission_seq`.
  Use a fixed, versioned positive `SEQUENCES_PER_BUCKET = K`, with
  `bucket(s) = floor((s - 1) / K)` for positive sequences. Each conversation partition contains
  at most K message rows. Bucket IDs use a nonnegative 64-bit representation. No mutable conversation-head lookup
  determines scan progress: the stream's head is `sync_state.published_seq`. Because stream
  positions are dense and no deletion/skip is allowed, published buckets have no global-traffic
  gaps. An idle stream poll reads one head, not empty partitions created by other tenants.
  Persist K and encoding version in the dataset manifest; reject mismatched configuration.
  `K`, `stream_key_version`, the bucket derivation and the exact stream-key framing are part of
  the **dataset identity**, not tunable runtime configuration. Changing any of them is a dataset
  replacement, which is forbidden after cutover; a mismatch fails closed at startup.
- Inter-record workers may finish out of order. **Within one record** the order is fixed:
  mirror → canonical write and all required metadata/membership side effects → projection.
  Missing evidence means not done, never implicit success. A position enters a publication batch
  only when its durable MIRRORED and PERSISTED bits are set (the same evidence the `Persisted` ack
  and reclamation already require). No per-record publication proof is added.
- **Chosen protocol (P2): one fair ordered publisher per stream.** A single publisher owns all
  stream publication and is the sole writer of `conversation_sync` and `sync_state`. Per stream it
  keeps a cursor at the durable `last_published_seq`; it visits streams with work in a fair ring,
  under a bounded batch (row and byte caps) and the mandatory `PUBLISH_BATCH_INTERVAL`. A bounded
  worker per active stream is the throughput variant, but each stream has exactly one owner and
  follows the same batch/CAS order. For a stream at head `H` the publisher:
  1. selects the maximal contiguous `[H+1, H']` with every position MIRRORED+PERSISTED, no
     `QUARANTINED` member, and `H' <= next_stream_seq-1`;
  2. writes every projection row in the range to its immutable key (concurrently or sequentially;
     positional contiguity is what the CAS proves) and waits until **every** write is acknowledged
     at the required quorum;
  3. only then, after re-checking that no member of the batch became quarantined, conditionally
     advances that stream's head from `H` to `H'`.
  Contiguity is a publisher code invariant: dense iteration from `H+1`, stopping at the first
  incomplete/quarantined position, with all rows acknowledged before the CAS. The CAS prevents
  regression and skip-over; it does not itself prove that the loop had no gap. The reader's
  consecutive-position rule and startup verification are the independent gap detectors. There is no
  per-record `PROJECTION_READY` proof and no cross-worker readiness join: the publisher scans the
  durable effects bits forward from `H` and stops at the first incomplete position. A later
  position cannot be published before an earlier unresolved position in its stream; other streams
  proceed.
- **State:** `STREAM.ready_prefix_seq` remains the publisher's contiguous acknowledged-projection
  cursor; it may lead the remote head by at most the in-flight batch and may lag it by at most the
  checkpoint interval. It is **not** a publication proof. `STREAM.last_published_seq` is the
  contiguous published prefix after the CAS (or its resolved commit) and is the reclamation gate.
  A stream with no work costs one `STREAM` entry and one head row; the publisher holds O(1) state per active
  stream and a bounded active set. A blocked stream leaves that set and consumes only its retained
  records, identity and pending caps, so it cannot consume another stream's publication or capacity
  slot.
- Projection retries write identical values to the same immutable key. Advance the mutable head
  using a conditional update on that exact stream/dataset key from the verified previous `H` to the
  chosen contiguous `H'`:
  `UPDATE sync_state SET published_seq = H' WHERE ... IF published_seq = H`, at the supported
  write quorum with `LOCAL_SERIAL` for the conditional phase. Batching is **mandatory and
  time-bounded**: advance at least every `PUBLISH_BATCH_INTERVAL`, so discovery latency includes
  that interval and a single-message workload does not become one conditional mutation per message.
  This is off the admission/live path.
  Sole application ownership does not by itself make delayed/retried database mutations monotone.
  The CAS is still required: a timed-out or retried mutation from a crashed run can arrive late, and
  an unconditional write could regress the head or jump over unresolved work. A successful CAS is
  linearized and monotone; an old retry with a stale expected value fails and re-reads.
  **Absent and zero are different conditional statements.** Creating a new stream's head and
  advancing a bootstrapped zero head are not interchangeable. After an indeterminate create, an
  absent read is not proof the insert did not commit: retry the same idempotent conditional and use
  the serial read only to interpret an explicit failure result.
  Initial head creation is `INSERT IF NOT EXISTS` with `published_seq = 0` (and
  `ready_prefix_seq = 0`); an existing row is adopted only if it matches the locally justified
  head. `last_published_seq == 0` is the only condition under which absence may be read as zero.
  No `USING TIMESTAMP` is combined
  with this conditional mode. On an indeterminate conditional outcome, resolve the same partition
  with the supported serial `LOCAL_SERIAL` read before advancing again; never infer failure from a
  timeout alone. The serial read interprets an outcome; it does not by itself authorize a head the
  local evidence cannot justify. Benchmark the conditional cost; do not promise a per-message LWT
  throughput.
- **Crash points.**
  - Rows written, head not advanced: rows above `H` are invisible; restart resumes from the durable
    local `last_published_seq`, rewrites the range idempotently and CASes. No skip, no loss.
  - Head advanced, local confirmation not recorded: the remote head can lead the durable local
    head by the checkpoint policy's bounded interval. Rewrite the range from the durable local
    head; if the CAS then fails against the already-advanced head, adopt it only after every
    position in `(local published, remote H]` is verified or rewritten at the quorum, and raise
    `ready_prefix_seq` to the same adopted value. A head beyond the recomputed contiguous
    effects-complete extent or `next_stream_seq-1` fails that stream closed.
  - Duplicate client retry: same fingerprint, no new ADMIT or stream position; idempotent.
  - Quarantine at `S`: a batch ending at or above `S` is refused and the head advances at most to
    `S-1`; the rule is a ceiling, never an assignment that regresses an already-published head.
    `QUARANTINE` is illegal for any position with `stream_seq <= last_published_seq`; a
    post-publication failure is a retry plus an alert, never a quarantine. After MIRRORED+PERSISTED
    the only remaining quarantine source is the publisher's own projection attempt on that stream,
    so it aborts the batch before the CAS. A repair clears the same `S`, restores the prior effects
    bits, and publication resumes; other streams are unaffected.
- **Reclamation** follows the durable stream head: a payload may be removed once
  `stream_seq <= last_published_seq` and MIRRORED+PERSISTED are set. The identity binding is never
  reclaimed. `last_published_seq` advances only after the CAS succeeds or an indeterminate CAS is
  resolved as committed, so it never leads the remote head.
- Visibility is not proven by a read-back: the projection write is acknowledged at an explicit
  quorum and the head is written only after that acknowledgement; §8 gives the intersection.
- **Startup reconciliation:** compare the local `last_published_seq` with `sync_state`, using a
  durable `HEADS_INSTALLED` marker (or equivalent dataset flag) whose content binds the
  selected manifest digest and dataset epoch; it is written only after every head is verified.
  **Before the flag is set**, DB behind is bootstrap resume: verify or rewrite every position in
  `(remote H, local B]` at the quorum, then reinstall idempotently and raise
  `ready_prefix_seq` with the adopted head. **After the flag is set**, DB behind is an unexplained
  regression: fail the stream closed and alert; do not "repair" a range that is empty.
  DB ahead is legitimate only as a justified batch: verify or rewrite every position in
  `(local published, remote H]` at the quorum, require `remote H <= next_stream_seq-1`, require no
  quarantine in the range, and raise `ready_prefix_seq` to the adopted head. Missing required data,
  unknown epoch, an unverifiable prefix, or a flag/epoch mismatch fails the stream closed. Neither
  value is adopted merely because it is numerically larger.

### 6.1 Record-format alignment and approval gate

P2 retires the per-record `PROJECTION_READY` and `PUBLISHED` settle bits as *publication proofs*.
The stream's conditional head plus the publisher's contiguous batch and local
`ready_prefix_seq`/`last_published_seq` are the proof; `conversation_sync` rows stay immutable and
idempotent.

| Settle bit | P2 treatment |
| --- | --- |
| MIRRORED | Still required before a position may enter a batch. |
| PERSISTED | Still required; it remains the `Persisted` ack boundary. |
| PROJECTION_READY | No per-record bit; the stream-level `ready_prefix_seq` is set after the batch's rows are all acknowledged. |
| PUBLISHED | No per-record bit; `last_published_seq` is set after the CAS or its resolved commit. |

This **semantic** amendment is applied in this package without changing the v1 byte layout:
`RECORD_FORMAT.md` §6.1/§6.2 now define bits 2-3 as optional legacy/observability, and
`RECOVERY_AND_RECLAMATION.md` §7/§9, `ACTOR_INTEGRATION.md`, `ADVERSARIAL_REVIEW.md`,
`MIGRATION.md` and `IMPLEMENTATION_ROADMAP.md` use the stream-level proof. A fresh reviewer must
confirm the amendment; if it is rejected, P1's per-record proof is the fallback, not a half-P2.
The P2 amendment adds no table beyond the `conversation_sync`/`sync_state` projection and head
tables already specified in §6; creating those is a Stage 2/6 production migration and is not done
in this docs branch. This semantic amendment is the residual approval gate.

## 7. Sync read and cursor

1. Derive the DM stream from the verified caller and requested `peer_user_id`, or authorize current
   room membership for a room stream; never accept an arbitrary client-asserted participant pair or
   a legacy `conversation_id` on the new path. There is one stream-key derivation for both kinds:
   `LP(project) || kind || LP(party_a) || LP(party_b)`, parties byte-sorted for DM and `party_b`
   empty for ROOM. A DM pair cannot alias another DM pair, and a room cannot alias a DM even when IDs
   contain delimiters. The legacy UUID is display/routing metadata, never the projection identity.
   Validate the cursor after authorization, so a forged or cross-scope cursor is rejected without
   revealing whether rows exist.
2. Read this stream's `sync_state` for `H = published_seq` and the current dataset epoch;
   H is captured once per call. Absent-head rules consult durable `last_published_seq`:
   `H=0` and an empty page are valid **only** when `last_published_seq == 0` (nothing has ever been
   published, so no cursor can skip) and `cursor.seq == 0`. If `last_published_seq > 0`, or
   `cursor.seq > 0`, an absent remote head fails closed. Do **not** predicate this on
   `next_stream_seq`: it is already >= 2 once the first ADMIT is accepted, which is exactly when the
   first head must be created. First head creation is `INSERT IF NOT EXISTS` with `published_seq = 0`
   (or `ready_prefix_seq = 0`); an existing row is adopted only if it matches the locally justified
   head, never overwritten. Bootstrap installs a zero head for every stream it knows, including
   streams with no messages; a new post-bootstrap stream creates its zero head on first use.
3. Query deterministic buckets in increasing order, starting with the bucket containing
   `cursor.seq + 1`, with `seq > cursor.seq AND seq <= H`, under bounded row and bucket budgets.
   A bucket is exhausted only after a successful query proves there are no remaining qualifying
   rows in it; a timeout or partial page does not prove absence. Under this dense no-deletion
   contract, returned positions must be consecutive. A missing expected position at or below H
   is an invariant failure: do not turn corruption/under-read into a "caught up" cursor. The
   publisher's chosen protocol does not change the reader: H remains the only publication proof
   and no record-level READY bit is consulted. Keep backend/network `Unavailable`/timeout distinct
   from a successful quorum query whose expected position is absent. Only the latter is an
   invariant failure; the former is retryable and never advances a cursor or authorizes a head
   mutation.
4. If the row budget is hit mid-bucket, return the last delivered row's sequence and `has_more`.
   After fully exhausting a bucket that intersects `[1, H]`, the safe scanned position may advance
   to its numeric upper boundary, capped at H. Because positions are dense and no deletion is
   allowed, an empty in-range bucket is already an invariant failure, not scan progress; an empty
   bucket is valid only when its entire range is above H. If the bucket budget expires, return the
   proven scan position and `has_more`, including on an empty page.
   Return H with `has_more = false` only after exhausting the entire remaining interval through H.
   A short page alone does not prove that later buckets are empty. A page containing exactly the
   row limit may conservatively return `has_more` even if the following call proves exhaustion.
   `has_more = false` means "no later **published** position"; it does not promise that retained
   unpublished or quarantined work will never appear. Expose that stream's pending/quarantine
   state explicitly so a client is not told it is globally caught up during a blocked stream.
   A cursor at `0` against a bootstrapped head `B > 0` is valid and pages from 1; the server must
   accept zero rather than treating it as below any legitimate floor.

An idle stream requires one head read; a backlog costs O(its own published rows/page size), not
O(global traffic/K). H may conservatively lag actual readiness; that delays discovery without
skipping. `H` is re-read across calls/restarts. The
cursor is opaque, signed (HMAC, server-only key), and carries
a token version plus `dataset_epoch, stream_kind, exact_stream_key, bucket_encoding_version, stream_seq`; the exact stream key already contains the project;
it is validated against the verified tenant, authorized exact stream, current dataset epoch and
encoding version, and
`0 <= seq <= H`, with any mismatch a `FailedPrecondition` rather than an empty page. It is **not** a
physical LSN, a message id, an ack, or a receipt.

**`dataset_epoch` identifies the dataset, not the process.** Restarts and compaction do not change
it, so cursors remain valid; only the cached watermark is re-read. A different dataset epoch implies
a deliberate dataset replacement, which is **forbidden after cutover** here: it loses accepted work
and forks the sequence, and bumping it alone repairs nothing. The separately enrolled
**authority epoch** is not a cursor field and must not be used as a reset token. A cursor from
another dataset epoch or encoding version is rejected: a fail-closed guard, not an operating path.

The client must durably store the page **before** the cursor. Storing the cursor first and crashing
means the server published but the client lost the messages: discoverability is conditional on this
order, not on the server alone.

**Initial legacy cutover is explicit.** Legacy message-ID cursors are not cursors in this new
dataset. After the complete stopped-world historical bootstrap through B, an authorized legacy
client receives a typed `SyncResetRequired` response and a scoped new-dataset zero cursor, then
replays history with message-ID deduplication. The cursor protocol/version is capability-negotiated;
silently interpreting an old UUID as a sequence is forbidden. Ordinary restart and compaction
preserve this dataset epoch. The separately enrolled **authority epoch** is not a sync reset token.
The signing key is persistent, separately protected server configuration, not random per process
or embedded as plaintext in WAL records; key rotation requires a bounded dual-key verification
window and explicit reset policy.

All sequence and bucket arithmetic is checked: positive logical sequences stop at signed 64-bit
maximum, and `cursor == H` returns an empty completed interval without adding one at overflow.
Bucket endpoint arithmetic caps at H without overflowing multiplication. No counter wrap or new
dataset epoch may be used to evade exhausted capacity.

## 8. Consistency

- Supported production RF is 3 (or 5) in one DC. The canonical-row write, the `conversation_sync`
  write, the `sync_state` write, and both reads use the **same explicit, same-DC quorum**.
- With RF=3 and `LOCAL_QUORUM` (2) for W and R, `W + R = 4 > 3`: a sync read at that quorum
  intersects the publication write. That is the proof; no post-write read-back is required.
- Watermark conditional writes/read-back also use the explicitly supported same-DC serial
  consistency contract. Serialize one mutation mode for this partition; no unconditional bypass
  or wall-clock-based update may regress publication. Validate timeout resolution on the real
  replicated cluster before approval.
- Do not mix `LOCAL_QUORUM` writes with `LOCAL_ONE` reads; set the read CL explicitly (today none is
  set). The disposable dev node is RF=1, `CL=One`: intersection is trivial and only single-node
  behaviour has been exercised; the multi-node argument is documented semantics until a replicated
  test exists.
- Include authorization state in that contract. The existing DM membership insertion is an
  unlogged batch and membership reads have no explicit CL; future completion must require both
  participant entries confirmed at the supported write quorum and authorization reads at the
  supported read quorum. Retry partial membership writes idempotently; do not publish a message
  that one legitimate participant is permanently unable to read.

### 8.1 Replicated guarantees, timeout resolution, and required tests

- Projection row writes, the head CAS, head reads and projection reads use the same explicit
  same-DC `LOCAL_QUORUM` (RF=3 or 5), with `W + R > RF` (2+2>3, 3+3>5); the CAS conditional phase
  uses `LOCAL_SERIAL`. A sync read that returns `H` must therefore see every projection row <= `H`.
- The head read (`sync_state`) and the page read (`conversation_sync`) are **two separate quorum
  reads**, not a snapshot. That is safe because rows are immutable and `H` is monotone: an older
  `H` with newer rows only under-reports, and a newer `H` always intersects the rows it claims.
- "Authorization reads at the supported read quorum" refers to history/`conversation_members` and
  the room assertion path; DM sync derives its stream from the verified token and the peer and does
  not perform a separate membership read.
- A CAS timeout is not a failure. Resolve the same partition with a serial read: committed -> adopt
  the returned `H`; not committed -> retry the same conditional; a value the prepared batch cannot
  justify -> fail that stream closed. Never fall back to an unconditional or timestamp-ordered
  write.
- A projection-write timeout does not advance the head. Retry the idempotent write; only a quorum
  acknowledgement admits a position to the batch CAS.
- Required replicated tests at RF=3 and RF=5 in one DC, recorded as a Stage 2 exit checklist with
  runs/seeds: kill a non-coordinator **and** the coordinator during a batch and during the CAS;
  kill a replica during a head read and assert the head never regresses across coordinators;
  inject a CAS timeout before and after its commit point; inject a projection-write timeout;
  exercise create (absent→0) and advance (0→H) as distinct conditionals; verify (a) no sync read
  sees `H` without its rows, (b) no delayed retry regresses or skips `H`, (c) recovery from a
  DB-ahead `H` is bounded by the recomputed contiguous effects extent (not an in-memory prepared
  batch) and fails closed beyond it, and (d) the reader reports a missing dense position as an
  invariant failure.
- The RF=1, `CL=One` dev result exercises one node only. It is not evidence for intersection,
  timeout resolution, or multi-node recovery, and must not be cited as approval.

## 9. Publication-protocol options

The structural choice is unchanged and not reopened: local WAL, dense per-stream sequence,
per-stream head, no global prefix, no physical offsets. The persisting-order public cursor remains
unsafe (assigned is not completed) and the global-prefix variant remains rejected for cross-tenant
coupling and sparse idle scanning; the post-persistence sequence with replay-safe mapping remains a
viable comparator. This section compares only how a stream's contiguous prefix is proven.

**P1 (baseline): per-record READY + CAS + PUBLISHED.** Each record logs `PROJECTION_READY` after its
projection write; the publisher joins READY positions across out-of-order workers to find the
contiguous prefix, CASes the head, then logs `PUBLISHED`. Correct, but two extra per-record control
appends, a cross-worker join, and more recovery states.

**P2 (chosen): ordered per-stream publisher.** The publisher writes dense contiguous batches itself,
waits for all acknowledgements, then CASes the head; contiguity is the batch boundary, not a join.
Recovery rewrites from the durable head. Fewer appends, fewer states, same safety; per-stream
serialization is the cost.

**P3 (rejected): hybrid batched CAS with READY retained.** Batching the CAS removes mutation churn
but keeps the per-record READY join and its recovery states, so it is not a coherent simplification.
If P2's record-format amendment is not approved, P1 remains the correct fallback; do not ship a
half-P2.

P2's safety is the batch invariant: the publisher enumerates every position in `[H+1, H']` densely
and stops at the first incomplete/quarantined position; a successful CAS records that enumeration
and prevents regression. It does not, by itself, prove the loop had no gap; the reader's
consecutive-position check and startup verification detect one. Every position in `[H+1, H']`
was MIRRORED+PERSISTED before the batch, every projection row was written and quorum-acknowledged
before the CAS, and `H'` is contiguous from the previous head. A reader never sees `H` without the
rows, a hole is detectable, and no path advances past an unresolved position. Liveness is the same
conditional contract as §3; per-stream serialization is a throughput cost, not a safety one.

**Trade-offs.** P2 removes two per-record appends and the readiness join, and recovery reduces to
rewriting a bounded batch. It serializes publication within a stream: a hot stream's discovery rate
is batch size per `PUBLISH_BATCH_INTERVAL`, and one publisher's I/O concurrency bounds aggregate
throughput; bounded per-stream workers restore parallelism at the cost of more workers. State stays
O(1) per stream (the existing `STREAM` entry plus head), with a bounded active set; a blocked
stream cannot consume another stream's slot. It is safe because the head can only advance over a
batch whose rows were all acknowledged and whose positions are contiguous and effects-complete.

## 10. Failure, quarantine, bootstrap

- A permanent failure is `QUARANTINED`: payload retained, that stream's prefix blocked,
  publish-lag alert. Safety still holds; liveness does not for that stream until repair.
  A routine canonical/publication failure is isolated to its stream. An identity/invariant breach
  (mirror disagreement proving an incomplete authority) is not routine: §5 fails new admission
  closed globally until investigated.
  Under P2 the publisher keeps that stream out of its active set while the block exists and refuses
  any batch at or past the quarantined position, so the head stays at `S-1` and other streams
  publish normally.
  Other streams can publish and reclaim independently for **discovery**. Retention is what must be
  bounded: per-stream, then per-project, then global unretired-pending byte/count caps are enforced
  in the writer **before** allocating a stream position, so a blocked stream rejects its own new
  work instead of consuming the global outage budget and stopping every tenant. A per-stream cap
  must be at least one maximum frame plus headroom, so a stream can always make progress after
  repair. Exceeding a cap is a distinguishable typed retryable rejection, never eviction of accepted
  work. Global caps remain the final backstop; if they are exhausted, admission stops. This is an
  explicit availability/product decision.
- **`Persisted` and discovery are different promises.** `Persisted` means the canonical message row
  and all required conversation/room/membership effects are confirmed and the claim matched. It does
  not mean this stream's head covers the message. A blocked stream can therefore withhold discovery
  of later fully stored messages without falsifying their `Persisted` acknowledgment. Clients get
  an explicit per-stream pending/blocked signal rather than a false "globally caught up".
- **Phase 1 has no skip.** No operator `RELEASED` state; no silent abandonment. Payload and record
  are retained indefinitely until repair. An approved, versioned repair operation may clear a
  quarantine only after the underlying failure is actually corrected and the work is re-driven
  under the same canonical identity and stream position. Repair is not release: it does not discard
  the payload, skip delivery, mint a new identity, or move the position. An irreparable record stays
  blocked. Any future terminal skip is a separate product contract and must be client-visible
  (a readable tombstone), not an operator-only note.
- Bootstrap runs offline against the verified stopped-world source. Persist a deterministic
  manifest ordering typed streams by canonical bytes and each stream's historical messages by
  full TimeUUID (reject duplicate canonical keys). Assign dense `stream_seq = 1..B_stream`,
  and a separate deterministic global inventory/admission range for recovery accounting.
  Manifest entries bind stream, sequence, canonical ID, fingerprint and source digest.
  Count the **distinct typed streams** including streams with no messages, and refuse migration if
  it exceeds the retained-stream capacity. Write projections idempotently from that manifest, verify
  every expected row/count/digest and dense range at the supported quorum, then conditionally
  install each head at B_stream and set the local `last_published_seq = B_stream` **and**
  `ready_prefix_seq = B_stream`, and then write the durable `HEADS_INSTALLED` marker binding the
  manifest digest/epoch, before the listener opens; the verified
  manifest and dense range are the proof, not per-record READY bits. Count/max alone are
  insufficient.
  **Ordering is load-bearing:** the final local dataset manifest, import-complete state and all
  `STREAM` counters must be selected and process-recoverable **before** any remote head is
  installed. Otherwise a crash can leave a remote head at `B` while the local counter still says
  `1`, and the next admission overwrites bootstrapped history at the same dense key.
  Startup fails closed if a remote head exceeds the locally justified `next_stream_seq - 1`.
  Crash resumes the same manifest or discards the unselected candidate; never renumber by a new
  scan after partial publication. No admission until the complete bootstrap and claims import
  are selected together. Empty known streams have explicit zero heads, and all membership rows
  needed to authorize them are backfilled and verified at the supported quorum before installation.
- A pre-WAL orphan claim keeps its binding and is accepted on a matching resend with the old message
   id and new admission/stream sequences (§5); it is not fabricated as a historical message and
   does not consume a historical position.

## 11. Rooms, receipts, history

- **Rooms** use the same ADMIT frame, projection and prefix, but need a distinct typed room-sync
  request: arbitrary room IDs must not pass through the existing UUID-only DM conversation field.
  Partition keys and signed cursors include `stream_kind`, so a room named like a DM UUID cannot
  alias it. `project_rooms` activity stays display metadata.
- **Room authorization is a blocking integration gate, not supplied by the cursor.** The current
  backend has no persistent room-membership source and the room-history RPC lacks a caller field.
  Under the proposed current-membership policy, every room-sync call must first pass the gateway
  RoomActor's live membership check; after restart the caller must rejoin before reading.
  A narrowly authenticated backend method accepts only a fresh request-bound authorization
  assertion from that enrolled gateway, binding caller, project, room, membership snapshot and
  request. A cursor alone or the generic internal bearer secret cannot authorize room access.
  Removal prevents new assertions; an already-authorized in-flight call uses its snapshot.
  This preserves the existing join/membership model, not a new private-room ACL product.
  The exact assertion/revocation protocol and tests require approval before enabling room sync.
  Until then refuse room-sync requests explicitly; do not advertise guaranteed room catch-up.
- **Read receipts** stay a separate, display-only cursor. `ValidateReadReceipt` only accepts a
  stored message, so it cannot reference an unpublished row, yet it proves nothing about older
  unpublished messages: never seed a sync cursor from it; receipt lag must not block sync.
- **v1 chronological pagination** (`GetPaginatedMessages`, history) stays on timeuuid order and is
  UI-only. Do not mix its `next_cursor` with the sync cursor; epochs and meanings differ.
- The demo client presents its user id as the WS token (`peroxo/client.html`); identity is
  client-asserted in dev, and `client_message_id` is returned to the peer. Neither is an authority:
  cursor signatures are server-keyed and scoped to the verified token.

## 12. Counterexamples

| Scenario | Failure mode | This design |
|---|---|---|
| Older id stored after a later id was synced | Old cursor skips it forever | Slot allocated at ADMIT; prefix waits; delivered |
| Retry of a days-old orphan claim | Older id, invisible | Keeps binding: old id, **new admission seq**; delivered at tail |
| Clock rollback mints an older id | Sorts below cursor | Sync order is admission seq, not clock |
| Client uses an ack or receipt as cursor | Skips peer/unpublished rows | Neither is a cursor; only the server issues one |
| One message fails permanently | Lost | Quarantine blocks only that stream; retained; no liveness promise |
| Full page but cursor set to H | Rows between are skipped | Last delivered/proven-scanned position until the full interval is exhausted |
| Crash after rows written, before head CAS | Rows visible without a head? | Invisible above `H`; resume from durable head and rewrite idempotently |
| Head CAS committed, local confirmation lost | Local/remote disagree | Bounded verify/rewrite of the gap; adopt only if justified, else fail closed |
| Missing dense position at or below `H` | Reader reports "caught up" | Invariant failure; fail that stream closed, never advance |
| Snapshot restore / dataset replacement | Can drop accepted work and fork the sequence | Forbidden; fail closed, not repaired by an epoch bump |
| Tampered cursor (other conversation) | n/a | Signature + scope check → `FailedPrecondition` |

## 13. Gates, costs, assumptions, out of scope

**Gates:** P2 record-format/recovery amendment approval (§6.1); room authorization/typed-stream
protocol approval; legacy typed reset and complete history bootstrap; fault injection at every
append/projection/head-CAS crash point; torn-tail recovery; duplicate/orphan resend; clock rollback;
sparse/full-page paging; tampered, cross-conversation, and stale-epoch cursors; quarantine blocking
and approved repair; bootstrap local-before-remote ordering and remote-ahead fail-closed; per-stream
pending caps; startup reconciliation; replicated RF=3/5 CL and CAS-timeout tests (§8.1); hot-stream
fairness/throughput benchmark; durable-store-before-cursor client test.

**Costs:** a complete kernel-visible append per admit and a retained WAL directory (see
`../STORAGE_READINESS.md`); a projection row per message; bounded per-stream counters/heads and one
conditional head mutation per stream batch (P2 removes two per-record control appends, at the cost
of per-stream publication serialization and hot-stream throughput); a distinct-stream and
pending-byte capacity budget; up to two message-text copies; stream-local HOL for discovery; a
breaking wire/cursor cutover with a full-history replay for legacy clients.

**Assumptions:** one exclusive local writer and publisher; retained recoverable local filesystem; RF/CL as in §8; no
message deletion; no snapshot restore or dataset replacement; `created_at` is display-only; losing
the local disk before publication is a separate durability gap. **Out of scope:** WAL replication,
global fence/leadership transfer, multi-region placement, room ACLs, receipts, source/schema change.

## 14. Sources

ScyllaDB manual (2026.4): [LWT](https://docs.scylladb.com/manual/stable/features/lwt.html) (Paxos,
per-partition conditional batches, timeouts may still commit), [BATCH](https://docs.scylladb.com/manual/stable/cql/dml/batch.html)
(logged atomicity, isolation only within one partition), [Consistency Levels](https://docs.scylladb.com/manual/stable/cql/consistency.html)
(`LOCAL_QUORUM`, `LOCAL_SERIAL`, `SERIAL` reads), [DML ordering](https://docs.scylladb.com/manual/stable/cql/dml.html).
