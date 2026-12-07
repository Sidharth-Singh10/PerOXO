# WAL recovery, checkpointing, and reclamation

**Status:** proposed recovery contract and storage approval gate. No implementation, dependency,
schema, configuration, or new API is added by this document.
**Failure boundary:** [FAILURE_MODEL.md](FAILURE_MODEL.md) **Mode R**: `write_all` to the kernel is
the acceptance boundary; process death on the same kernel is recoverable. No per-message fsync and
no power-loss claim. Modes D/D+ are opt-in and change the directory/namespace promise.
**Format:** [RECORD_FORMAT.md](RECORD_FORMAT.md). **Identity/publication:** [IDENTITY_AND_DEDUPLICATION.md](IDENTITY_AND_DEDUPLICATION.md),
[SYNC_DESIGN.md](SYNC_DESIGN.md). Public progress is **dense per-stream `stream_seq` only**; global
`admission_seq` is internal recovery/dispatch and is never a cursor. The opaque cursor carries `dataset_epoch`, `stream_kind`, the exact framed stream key, `bucket_encoding_version`, and `stream_seq`; no bucket id is needed.

## 1. Recovery order (must be exact)

1. Open `LOCK` with `O_CLOEXEC`/`O_NOFOLLOW`, verify a regular file, and take `flock(LOCK_EX|LOCK_NB)`.
   A second writer exits visibly. `LOCK` is a stable root: never replace, rename, or unlink it.
2. Verify the operator-provisioned data directory and regular-file paths. Do not create the data
   directory at runtime. A symlink, wrong type, or unexpected link fails closed.
3. **Poison interlock, before listening.** If `POISON` exists, fail readiness and do not listen.
   The marker records the latch reason and CRC; only an explicit operator repair/interlock may clear
   it. A poison marker is never deleted automatically.
4. Read `MANIFEST` at the fixed path. A missing manifest is **`NotInitialized`, not an empty-dir
   reset**: fail readiness and do not listen. Only an explicit offline init/import-complete
   procedure may create the first manifest. Never auto-initialize a new authority on ordinary boot.
5. Validate the manifest: `generation == parent_generation` (rotation revision) or
   `parent_generation + 1` (new snapshot generation); `generation_id=(generation,
   generation_nonce)` stable; snapshot exact bytes/header CRC/trailer CRC; `streams_crc32c`/
   `stream_count`; `sequences_per_bucket` matches the configured/imported K value (mismatch fails closed); every SEALED segment exact `physical_len`, `valid_crc32c`, `tail_crc32c`; every
   ACTIVE descriptor's `first_frame_lsn` and `minimum_valid_end`; segment order, non-overlap, and
   contiguity. A missing/mismatched target digest fails closed; never choose by name, mtime, largest
   ordinal, `MANIFEST.prev`, or "newest".
6. Load the snapshot: validate its file segment header, every `STREAM`/`IDENTITY`/`PENDING`/
   `QUARANTINE`/`QUARANTINE_CLEAR` frame, the trailer, and the running `frames_crc32c`. Build the exact identity map,
   the pending map with durable settle masks, the per-stream counter table, and the quarantine set.
   Counts must equal the header, trailer, manifest, and `streams_crc32c`.
7. Scan segments in manifest order:
   - **SEALED**: verify the exact file size and digests; scan **only** `[first_frame_lsn,
     sealed_valid_end)`. Never interpret bytes after `sealed_valid_end`; verify `physical_len` and
     `tail_crc32c` instead.
   - **ACTIVE**: scan from `minimum_valid_end` to EOF. EOF is scanned monotonically; the manifest is
     a floor, not an exact active length or last LSN.
   - Apply `ADMIT`, `COMPLETE`, `QUARANTINE`, and `QUARANTINE_CLEAR`. Enforce global
     `admission_seq` uniqueness, dense per-stream `stream_seq`, exact stream-key derivation
     (`stream_key_version=1`), and exact identity equality. A `COMPLETE` must match the retained binding's `server_message_id` +
     fingerprint; an unknown target fails closed **at any position**, including below the snapshot
     base. A known pending binding below the base is still updated; it is never blindly ignored.
8. Before any tail seal, re-check `POISON`/incident interlock. Without positive cleanliness evidence
   (clean scan, trusted header, expected tail/digest), fail closed rather than seal an acknowledged-looking
   tail. Only the active segment may have a proven-incomplete EOF
   suffix; seal it at `safe_offset`, record `sealed_valid_end`/`physical_len`/`tail_crc32c`, and
   create a new empty active segment. An interior anomaly, a full-length checksum failure, a bad
   header CRC, or an unknown opcode/version fails closed. Any actual I/O error latches `POISON`.
9. Recompute `next_frame_lsn` (u64), `next_admission_seq` (i64), and each stream's counters as
   `next_stream_seq = max(STREAM.next, max scanned ADMIT.stream_seq + 1)`,
   `ready_prefix_seq = max(STREAM.ready, adopted_published)`, and
   `last_published_seq = max(STREAM.published, scanned contiguous published)`. Under P2 there is no
   per-record projection-ready evidence to scan, so "scanned contiguous ready" is empty; the
   adopted published head raises ready. Bootstrap sets both `ready = B_stream` and
   `published = B_stream`; DB-ahead adoption raises both. Require
   `next_stream_seq > last_published_seq`, `last_published_seq <= ready_prefix_seq`, and
   `ready_prefix_seq < next_stream_seq`; otherwise fail closed. Recompute `next_tick_100ns` (60-bit) and `max_observed_clock_ms` as
   `max(manifest, scanned) + 1` where applicable. Checked overflow fails closed. The manifest is a
   **floor**; scanned state may be ahead, never behind. Cross-check the retained `stream_count`
   against the actual `STREAM` frames and manifest descriptors. If it exceeds the effective
   `MAX_STREAMS`, fail closed and do **not** truncate; no eviction. Raising the cap requires a new
   `FULL_ARENA` proof before admission resumes.
10. Rebuild the complete exact-identity index and per-stream table **before opening the listener**.
    Binding-only and sealed records are included. No hash-only alias is accepted as an identity.
11. Open the listener, then dispatch pending mirror/persistence/publication work asynchronously with
    bounded concurrency. Do not block listen on flushing the entire backlog. Replay is idempotent by
    `(admission_seq, server_message_id, payload_fingerprint)`; inter-record work may finish out of
    order, but one record's mirror -> canonical/effects -> sync projection order is preserved.
12. Resume appends only in a fresh active segment created under §2/§6. Never append after a torn,
    sealed, or poisoned tail.
13. **No rollback by manifest.** Restoring an older `MANIFEST`, selecting `MANIFEST.prev`, or
    bumping the epoch to "roll back" is unsupported and can lose accepted records. `MANIFEST.prev`
    is audit-only. The epoch changes only on an explicit offline re-initialization/import, never as
    a recovery shortcut.

## 2. Immutable vs active descriptors; rotation without a false exact-EOF requirement

The manifest must not require exact bytes/last LSN for the active segment: it is initialized at
64 bytes and grows after the manifest commit. Descriptors are role-tagged:

| Role | Required fields | Recovery rule |
| --- | --- | --- |
| SEALED segment | `first_frame_lsn`, `sealed_valid_end`, `physical_len`, `last_frame_lsn`, `header_crc32c`, `valid_crc32c`, `tail_crc32c` | exact file size + digests; scan only to `sealed_valid_end`; never interpret the retained suffix |
| ACTIVE segment | `first_frame_lsn`, `minimum_valid_end`, `known_physical_len` (advisory) | scan `[minimum_valid_end, EOF)`; advance `safe_offset` monotonically; no exact last LSN/size in the manifest |
| Snapshot | exact bytes, header/trailer CRCs, `streams_crc32c` | immutable; exact scan |
| Manifest | CRC over all preceding bytes, selector, counters, role-tagged descriptors | commit point; never partially applied |

`MANIFEST` is the sole selector name; no secondary selector file exists. `generation_id =
(generation, generation_nonce)`. `authority_epoch` and `dataset_epoch` are separate random u64
values (SQL `BIGINT`), never fixed to 1. Segment filenames include the attempt nonce; temp names
include a nonce and are never reused. Name bounds are explicit (snapshot/segment `<= 64` bytes,
temp `<= 96`). All descriptors are verified **before** `rename`; after `rename` a failure is an
incident with no fallback to the old manifest.

Rotation protocol (at a record boundary, never mid-frame):

1. Seal the old active: `sealed_valid_end` = end of the last complete frame, `physical_len` = file
   size, `valid_crc32c` over the valid prefix, `tail_crc32c` over the retained suffix (empty if
   healthy).
2. Create the new empty active segment with its 64-byte header; `first_frame_lsn =
   next_frame_lsn`, `minimum_valid_end = 64`, `known_physical_len = 64`.
3. Commit a manifest revision that lists the old SEALED descriptor **and** the new ACTIVE
   descriptor; `rename` is the commit point.
4. Only after the manifest commit may the first `ADMIT` be appended to the new active. A manifest
   never references a new active segment after records have been written to it.

Repeated-kill matrix (converges, no duplicate committed admission):

| Kill point | State | Recovery |
| --- | --- | --- |
| before sealing | old manifest; old active intact | scan old active to EOF; seal/rotate again |
| after sealing, before new segment | old manifest still says ACTIVE | scan old file to EOF; re-seal/rotate; no data loss |
| after new empty segment, before manifest | old manifest; unlisted empty segment | old active selected; delete orphan; re-rotate |
| after manifest commit, before first ADMIT | new ACTIVE, zero frames | select new; first append starts at `first_frame_lsn` |
| during first ADMIT | active torn suffix | seal at `safe_offset`; new active again; `stream_seq`/`admission_seq` not consumed |
| during later append | active valid prefix | scan to EOF; seal only a proven-incomplete suffix |

A healthy rotation has `tail_len = 0` and is not torn evidence. A recovery seal with a suffix is
evidence: it is retained, never interpreted, and counted against a hard quota (§3).

## 3. Tail, `safe_offset`, and bounded evidence

- `frame_lsn` is the u64 physical frame ordinal within the epoch; `byte_offset` is the u64 offset
  inside one segment; a locator is `(generation_id, segment_ordinal, byte_offset)`.
- `admission_seq` is the stable positive i64 global position; `stream_seq` is the stable positive
  i64 per-stream position. Neither is an offset.
- `safe_offset` is the end of the highest **header-trusted complete frame** in the active segment:
  the 32-byte header passed its CRC, the declared `32 + payload_len + 4` lay within EOF, and the
  payload CRC passed. It is a physical EOF bound, **not** a recipient cursor, client ack, or
  durability proof. A recipient cursor can never authorize physical truncation.

Before applying the table, require `POISON`/incident interlock clear and positive cleanliness
evidence; otherwise fail closed rather than seal an acknowledged-looking tail.

| Active-tail condition | Action |
| --- | --- |
| fewer than 32 bytes at EOF, above `safe_offset` | proven-incomplete suffix: seal, retain, new active |
| valid header, declared end > EOF, above `safe_offset` | proven-incomplete suffix: seal, retain, new active |
| valid header CRC, full declared length present, payload CRC bad | **fail closed**; not a torn tail |
| header CRC bad, at least 32 bytes present | **fail closed**; EOF/length not trusted |
| unknown opcode/version/flag, or length > 16674 | **fail closed** at any position |
| valid frame follows an invalid/incomplete region | **fail closed**; I2 violation (second writer/bug) |
| valid frame -> advance `safe_offset` to its end | continue |
| any damage below a manifest `safe_offset` | **fail closed**; preserve |

Sealing is the logical trim; it does not truncate. The incomplete suffix is retained as evidence,
the SEALED descriptor records `sealed_valid_end`, `physical_len`, `valid_crc32c`, and `tail_crc32c`,
and a new active segment starts at `last_valid_frame_lsn + 1`. Recovery never scans the sealed
suffix, so junk cannot be mistaken for frames. Evidence is bounded by `MAX_TORN_EVIDENCE` (16
suffixes) and `MAX_TORN_EVIDENCE_BYTES` (1 MiB). If a new seal would exceed either cap, fail closed
and preserve; never delete evidence without explicit operator approval. Checked arithmetic is
mandatory for every length/counter (`payload_len`, `content_len`, ID lengths, `tick_100ns <=
2^60-1`, `admission_seq`/`stream_seq <= i64::MAX`, `frame_lsn`/`byte_offset` u64 overflow); any
overflow fails closed.

## 4. Stale descriptors and quiesced compaction

**Descriptors never carry offsets.** A dispatcher/publisher/scheduler descriptor is:

```
{ generation_id, admission_seq: i64, stream_key, stream_seq: i64, backend_uuid_guard,
  server_message_id: [16], payload_fingerprint: [32], kind, durable_settle_bits }
```

A locator is resolved only at read time and validated against the frame header, `frame_lsn`,
`admission_seq`, `stream_seq`, `server_message_id`, fingerprint, and payload CRC. If
`generation_id` no longer matches the committed manifest, the descriptor is **stale**: re-resolve
by `(admission_seq, server_message_id, fingerprint)`. If the key is sealed and its payload removed,
do not read; the durable completion is enough. If it is pending, the new snapshot must contain it;
otherwise fail closed. No stale offset is ever dereferenced.

Compaction is **paused-admission generation replacement**, not online copy-on-write:

| State | Action |
| --- | --- |
| `RUNNING` | normal append/completion |
| `FREEZE` | reject new `ADMIT` **and** new completion appends with a retryable maintenance error |
| `QUIESCE` | signal dispatcher, publisher/stream-head writer, scheduler readers, and completion writer; wait bounded for all in-flight reads/appends to release |
| `ABORT` | if quiescence or verification fails/times out: resume, keep the old generation, delete only uncommitted temp files, alert |
| `SNAPSHOT` | write the full replacement arena (§5) with no other reader/writer |
| `VERIFY` | scan the new snapshot and compare exact identities, pending payloads, stream table/backend UUID map, quarantine, counts, clock, and next sequences |
| `INSTALL` | create the new empty active segment, write/rename `MANIFEST` (§6) |
| `REBUILD` | discard all locators; rebuild from the verified snapshot + new active segment |
| `RESUME` | admit again; apply the bounded completion handoff by stable key |

If quiescence cannot be reached within the bound, **abort**; pinning an old generation until readers
release is a different, more complex contract and is not v1. During the pause, completion facts may
be buffered in a bounded handoff; if it fills, drop the fact and leave the record pending (replay is
idempotent). No completion is acknowledged from RAM. The snapshot uses the **durable** mask from
`COMPLETE` frames; a bit that exists only in memory is not copied, and the payload is retained.

## 5. The full replacement arena, stream state, and legacy DM mapping

Every checkpoint writes a complete replacement, not a delta:

```
ARENA = all locally retained exact identity records (N_hot; N_MAX is the full-index upper bound)
      + all pending payloads, incl. quarantined       (<= MAX_PENDING_BYTES)
      + all per-stream records                        (MAX_STREAMS * FRAME_STREAM_MAX)
      + exact-pair/backend-UUID mapping/index          (MAX_STREAMS * 464 B)
      + all quarantine/control records
      + snapshot meta (368 framed) + manifest temp/current
      + directory/inode allowance (16 MiB) + evidence allowance (1 MiB)
```

The snapshot contains, deterministically ordered: `STREAM` for every known stream (sorted by
`(kind, project, party_a, party_b)`); `IDENTITY` for every locally retained binding (exact scope, id, tick,
created_at, fingerprint, state); `PENDING` for every message whose durable bits 0-1 are not both set, **or** whose
`stream_seq > last_published_seq`, **or** that is quarantined (full payload, auth attestation, mask); `QUARANTINE` records; up to 3
`QUARANTINE_CLEAR` records per quarantined binding, ordered by `repair_attempt`/`frame_lsn`; the attempt count and prior state are reconstructible from those records;
`SNAPSHOT_HEADER`; `SNAPSHOT_TRAILER`. `Sealed` removes **payload bytes only**; exact identity and stream/clock/sequence
high-water remain. The header/trailer carry `stream_count`, `next_admission_seq`, `max_tick_100ns`,
`max_observed_clock_ms`, `safe_offset`, and all counts even when zero pending records exist.
Snapshot frames receive new `frame_lsn` values; `admission_seq`/`stream_seq` and `STREAM` counters
are copied unchanged. `stream_seq` is carried by retained `ADMIT`/`PENDING` records; an
`IDENTITY`-only record is already fully published and needs no further prefix advance, so its
stream position is not required in the identity frame. The `STREAM` table preserves the dense
counter and published floor.

ROOM streams use the **same four-part key** `(project_id, ROOM, room_id, empty)`; there is no
room-only derivation. `STREAM` retains the audited backend DM `conversation_id` (legacy random or V5) even when the stream
has zero identities. ROOM streams use `backend_uuid_kind=0` and a typed-empty flag. The exact framed
pair is the sync/projection key; the legacy UUID is a compatibility mapping, never the key. Recovery
verifies `exact pair -> UUID` and the reverse guard from the snapshot. `MAX_STREAMS` is independent
of the identity count because an empty `dm_lookup` stream may have no identity.

Bootstrap is explicit and offline: import **all** `dm_lookup` mappings, including empty streams and
streams with no identity; verify `exact pair <-> legacy UUID` is injective per project; assign
deterministic `stream_seq` per stream and deterministic global `admission_seq`s; write the complete
local `STREAM`/`IDENTITY`/`PENDING` snapshot and a selected `MANIFEST` **before** installing any
Scylla `sync_state`. The local selected generation is the bootstrap source of truth. A crash after
the local commit and before/while installing heads is recoverable: the retained READY state is
replayed and the head install is idempotent, with no loss. No partial import; a missing manifest is
never auto-initialized; the import-complete gate is the only path to a first manifest.

Startup gates: a Scylla head **greater than** the locally justified `next_stream_seq - 1` fails
closed. An absent head is **not** automatically new: consult retained local `STREAM` state. If
`last_published_seq > 0`, fail closed; only a stream with `last_published_seq == 0` may use `H=0`.
Do not predicate this on `next_stream_seq`, which is already >= 2 once the first ADMIT exists. A
nonzero cursor with an absent head
fails closed (SYNC lead). Membership backfill/quorum is out of scope for
this document; only the local bootstrap ordering and these head gates are specified here.

| Bootstrap crash point | Local state | Recovery |
| --- | --- | --- |
| before local selected manifest | import incomplete; no listen | rerun offline import; no remote heads installed |
| after local selected, before any head install | local `STREAM`/`MANIFEST` durable; heads old/absent | resume head install idempotently; READY retained; no loss |
| during head install | some heads new, some old | re-run install from local `STREAM`; idempotent; no loss |
| after all heads installed | local + remote agree | normal startup; gate `head <= next-1` |

The pending cap is a **finite configured window** (`MAX_PENDING_BYTES`/`MAX_PENDING_COUNT`), not an
unconditional "entire outage" guarantee. Admission stops when the window is reached; it does not
promise to absorb an unbounded outage. Migration must reserve `FULL_ARENA` on the target volume
before importing; a partial import is refused.

## 6. Commit protocol and crash matrix

Order, in Mode R (`write_all` = kernel-visible; D/D+ add `fdatasync`/directory `fsync`):

1. Snapshot `.tmp` written completely (segment header, `STREAM`, `IDENTITY`, `PENDING`,
   `QUARANTINE`, `QUARANTINE_CLEAR`, trailer, running CRC).
2. New empty active segment created with its 64-byte header; `first_frame_lsn` =
   snapshot header's `next_frame_lsn` (= trailer `last_frame_lsn + 1`).
3. Manifest `.tmp-<nonce>` written with the selector, snapshot descriptor, **zero SEALED descriptors**
   (complete snapshot replacement), one ACTIVE descriptor, stream counts/digest,
   `bucket_encoding_version`, `sequences_per_bucket`, counters, and CRC.
4. `rename(MANIFEST.tmp-<nonce>, MANIFEST)` — the commit point, same filesystem only.
5. Verify the committed manifest resolves to the verified snapshot/segment set and digest.
6. Rebuild locators and the stream table, resume admission.
7. The install manifest must contain **zero SEALED descriptors**; it is a complete snapshot
   replacement. Unlink old snapshot/segments **only after** step 5 proves the selected new generation contains
   **all** bindings, **all** pending payloads, **all** stream counters and backend UUID mappings,
   **all** quarantine/repair records, and the clock/sequence counters. Never unlink the active
   segment or `LOCK`.

| Crash point | Durable state | Recovery |
| --- | --- | --- |
| before/during snapshot write | old manifest; partial `.tmp` | old generation; delete unreferenced `.tmp` |
| snapshot complete, before manifest write | old manifest; complete orphan snapshot | old generation; delete orphan |
| during manifest `.tmp` | old manifest; partial temp | old generation; delete temp |
| after `rename` before verification/unlink | new manifest; old files still present | select new, verify, unlink old; no fallback |
| during unlink | new manifest; some old files | select new, verify, delete remaining old |
| new active created before manifest | old manifest; empty orphan segment | old generation; delete orphan |
| after manifest before first append | new manifest; zero-frame active | select new; first append starts there |
| during recovery | any of the above | rerun idempotently; no append after torn/poisoned tail |

An orphan is only an **uncommitted** file. A committed, corrupt, or quarantined generation is never
deleted automatically. There is no "pick the newest" recovery path and no cross-filesystem rename
fallback. After `rename`, a verification failure is an incident, not a reason to select the old
manifest.

## 7. Reclamation: per-stream published prefix

A payload may be removed only when both conditions hold:

1. Its durable settle mask has **MIRRORED** (bit 0) and **PERSISTED** (bit 1): the async
   create-or-verify mirror matched the exact id/time/fingerprint, and the canonical row plus all
   conversation/room/membership side effects are durable. This is the `Persisted` ack boundary; it is
   **not** publication.
2. Its `stream_seq` is at or below that stream's durable **`last_published_seq`**.

The publication proof is stream-level under the selected P2 ordered publisher:

- `ready_prefix_seq` is the stream's contiguous projection cursor: every position in the batch has
  its immutable `conversation_sync` row **acknowledged at the required write quorum**. It is not a
  publication proof on its own.
- `last_published_seq` is advanced by a CAS from the verified previous head after the batch's rows
  are all acknowledged. It is the authoritative published prefix and the reclamation gate.
- Per-record **PROJECTION_READY** (bit 2) and **PUBLISHED** (bit 3) are optional legacy/observability
  bits; the ordered publisher does not write them and reclamation does not require them. If present,
  they must remain cumulative and closed.

The publisher is the sole writer of `conversation_sync` and `sync_state`, is fair across streams,
and batches a contiguous `[H+1, H']` under a bounded interval. A later-ready record cannot skip an
earlier unresolved one. A CAS failure re-reads and retries; it never skips a
`stream_seq`. Reclaim waits for the durable `last_published_seq` after the CAS (or its resolved
commit); a database row write or a live notification is not publication. The **identity binding is
never reclaimed**, even when the payload is. `Sealed` permits payload removal only.

Each stream has a contiguous projection-ready prefix. A quarantine blocks **only its own stream's**
prefix; other streams continue. `QUARANTINE` is illegal for any position with
`stream_seq <= last_published_seq`: a post-publication failure is a retry plus an alert, never a
quarantine, and the batch rule may not regress an already-published head. Global disk/index caps and
`MAX_STREAMS` can still stop all
admission. No TTL or time-based dedup expiry exists. Under the proposed tiering, RAM residency of an
already-mirrored sealed binding may be dropped, but the exact authority still answers a cold retry;
un-mirrored, pending, quarantined and imported bindings are never evicted.
A completion fact lost from RAM is replayed; a duplicate database write is idempotent. A completion
is never considered durable from RAM alone. A quarantined record retains its payload and identity
and cannot be skipped by an operator in Phase 1; any repair is an explicit approved procedure that
preserves a copy. A `Persisted` ack is bits 0-1 only and is **not** a discovery/publication signal;
discovery may lag. The projected row is idempotent and immutable.

### 7.1 Quarantine clear (writer-appended repair, no skip)

`QUARANTINE_CLEAR` is appended by the **same single owned writer** under explicit operator
authorization; it is not an external journal editor and not a second process. It reopens the
**same** `admission_seq` and `stream_seq`; it allocates no new slot and creates no hole. The writer
revalidates payload CRC, exact scope, `server_message_id`, `created_at`, fingerprint,
`stream_key_version`, and the derived stream key, then restores the `prior_settle_bits` recorded in
`QUARANTINE` (never an assumed mask). Per reason: a publication fault clears and redrives; a
mirror/fingerprint conflict clears **only after** the DB canonical binding is verified to match,
otherwise it stays blocked and never prefers the local id. Attempts are bounded and each requires
one operator gate; replay is last-state-wins by `frame_lsn`; repair emits no PUBLISHED/head/
client-delivered event; repeated failure re-quarantines with the payload/identity retained. When
`MAX_REPAIR_ATTEMPTS` is exhausted the standard path stops: the record stays retained and
client-visible blocked; only an explicitly approved operator config increase, after a fresh
capacity recheck, may permit further bounded attempts. Never discard, skip, or renumber. Crash
tests must cover before and after the repair append. A clear record that mismatches the prior
reason, prior mask, detail hash, id, or fingerprint fails closed.

## 8. Capacity, reserve, and I/O failure

```
ARENA   = N_MAX*FRAME_IDENTITY_MAX + MAX_PENDING_BYTES   # N_hot under tiering
        + MAX_STREAMS*FRAME_STREAM_MAX
        + MAX_STREAMS*464                         # exact-pair/backend-UUID index allowance
        + MAX_QUARANTINE_COUNT*FRAME_QUARANTINE_MAX
        + MAX_QUARANTINE_COUNT*MAX_REPAIR_ATTEMPTS*FRAME_REPAIR_MAX   # all bounded repair attempts
        + SNAPSHOT_META (368) + 2*MANIFEST_MAX
        + DIRECTORY_ALLOWANCE (16 MiB) + EVIDENCE_ALLOWANCE (1 MiB)
RESERVE = 4*MAX_PENDING_COUNT*FRAME_COMPLETE (96)   # upper bound; P2 writes MIRRORED+PERSISTED only
        + MAX_FRAME_RESERVE (32 KiB) + FRAME_QUARANTINE_MAX + FRAME_REPAIR_MAX
        + EMERGENCY (64 MiB) + SAFETY (1% of quota)
FULL_ARENA = ARENA + RESERVE
```

`MAX_PENDING_COUNT = 262,144`; `MAX_QUARANTINE_COUNT = MAX_PENDING_COUNT = 262,144` because every
admitted record can fail and must have quarantine capacity. It is an **alert threshold, not an
independent admission rejection**. At that size the completion reserve is 100.7 MB, the quarantine
state is 80.2 MB, and the retained repair records are 508.0 MB for all three bounded attempts. The byte window is `MAX_PENDING_BYTES=256 MiB`, independent of the scheduler's 256
in-flight jobs. Completion writes are coalesced and redundant duplicate bits are suppressed; the
four finite stages per record are the only reserved control growth, so no unbounded control reserve
is required.

Admission runs **per-stream, then per-project, then global, all before `stream_seq` allocation**.
Each level has a configured pending byte/count cap; the per-stream cap counts **unretired pending
above that stream's published prefix** and must reserve at least `MAX_FRAME + FRAME_ADMIT_MAX` headroom.
A blocked stream returns a **typed stream-blocked** rejection, distinct from generic overload; a
blocked project returns a typed project rejection. Existing accepted records still publish after
repair; no eviction. Global caps remain and can stop all admission.

Admission also requires `free >= RESERVE + MAX_FRAME` after a clean preflight check, `identity_count
< N_hot` (with `N_MAX` the full-index upper bound), `stream_count < S_MAX`, and `pending_bytes + frame <= MAX_PENDING_BYTES`/count. No
admission may consume `RESERVE`; it exists so completion frames and manifest updates still fit when
message admission is stopped. Compaction is triggered at `used >= 0.40 * quota`; require
`FULL_ARENA <= 0.50 * quota`, so the peak `0.40Q + FULL_ARENA <= 0.90Q`.

```
M_stream_reserved = RAM_STREAM_BUDGET              # conservative reservation, 512 MiB
RAM_SCAN_BUDGET = MAX_FRAME + 64 KiB               # 82,246 B
N_MAX = floor((RAM_TOTAL - M_stream_reserved - RAM_PENDING_BUDGET - RAM_SCAN_BUDGET)
              / (IDENTITY_MAX + 64))
FULL_IDENTITY = N_MAX * FRAME_IDENTITY_MAX        # identity term in ARENA
S_MAX = min(MAX_STREAMS_CONFIG,
            floor(RAM_STREAM_BUDGET / (FRAME_STREAM_MAX + 464)),
            floor((0.50Q - RESERVE - MAX_PENDING_BYTES - QUARANTINE_BYTES - REPAIR_BYTES
                   - FULL_IDENTITY - SNAPSHOT_META - 2*MANIFEST_MAX
                   - DIRECTORY_ALLOWANCE - EVIDENCE_ALLOWANCE)
                  / (FRAME_STREAM_MAX + 464)))
M_stream = S_MAX * (FRAME_STREAM_MAX + 464)          # actual state, 247,726,080 B
```

`N_MAX` is the **full local identity index** bound and the conservative upper bound. Under the
proposed tiered retention (`IDENTITY_AND_DEDUPLICATION.md` §9), the arena identity term becomes a
bounded hot window `N_hot`, with exact historical bindings in Scylla (or a local generation in
`local_only` mode). `N_hot` remains capped by `(RAM_TOTAL - stream - pending - scan)/546`, so the
worked example below is still valid; the retention decision must restate the formula and the cold
lookup path before Stage 4.

`QUARANTINE_BYTES = MAX_QUARANTINE_COUNT*FRAME_QUARANTINE_MAX`; `REPAIR_BYTES =
MAX_QUARANTINE_COUNT*MAX_REPAIR_ATTEMPTS*FRAME_REPAIR_MAX` (all three bounded attempts retained).
`MAX_STREAMS_CONFIG` is the configured cap (262,144 in the
example); `S_MAX` is the effective cap after RAM/disk fit. `MANIFEST_MAX=454,915`;
`SNAPSHOT_META=368`. The RAM stream reservation is the full
512 MiB budget, not the smaller actual 247,726,080 B state; the difference is headroom, not
overcommit. The `ARENA` formula above uses the configured
`MAX_STREAMS` as a hard upper bound; a lower effective `S_MAX` only reduces it. A
bootstrap import whose stream count exceeds `S_MAX` fails closed before the first manifest; it never
truncates. `stream_count` is cross-checked against the actual `STREAM` frames/manifest descriptors;
raising the cap re-runs the `FULL_ARENA` proof first. When the identity or stream cap is reached,
reject **new** identities/streams before claim/append; known keys still resolve through the hot
index or exact cold authority; never evict un-mirrored/pending/quarantined/imported bindings.

Worked example: `Q=8 GiB`; `RAM_TOTAL=2,147,483,648 B` (2 GiB); `RAM_STREAM_BUDGET=536,870,912 B`
(512 MiB); `RAM_PENDING_BUDGET=268,435,456 B` (256 MiB); `RAM_SCAN_BUDGET=82,246 B`. The identity
budget is `1,342,095,034 B`; `N_MAX=2,458,049` (remainder 280 B), so `N_MAX*518 =
1,273,269,382 B`. `ARENA = 2,396,418,044 B` (27.90% of Q); `RESERVE = 253,705,225 B` (2.95%);
`FULL_ARENA = 2,650,123,269 B` (30.85%); `FULL_ARENA <= 0.50Q`; peak = `6,086,097,105 B` (70.85%).
The exact-pair/backend-UUID index is 121,634,816 B; actual stream state + index is 247,726,080 B
(the 512 MiB budget leaves headroom); retained repair records are 508,035,072 B for all three bounded attempts.

Pause byte bases, explicitly: `base = N*518 + MAX_PENDING_BYTES + S_MAX*481 +
MAX_QUARANTINE_COUNT*306 + 3*MAX_QUARANTINE_COUNT*646 + 368` (framed snapshot meta;
manifest/directory/evidence and the 464 B/stream RAM index are excluded). At `N=1,000,000`,
`base=1,500,778,224 B`; at `N_MAX=2,458,049`, `base=2,256,047,606 B`. Using decimal MB/s:

| base | 100 MB/s | 500 MB/s | 2000 MB/s |
| --- | ---: | ---: | ---: |
| 1M identities, 1,500,778,224 B | 15.008 s | 3.002 s | 0.750 s |
| `N_MAX`, 2,256,047,606 B | 22.560 s | 4.512 s | 1.128 s |

Under `FULL_ARENA <= 0.50Q` with `SAFETY = 1% of Q`, the equality point solves
`0.98Q = 2*(ARENA + RESERVE - floor(1%*8GiB))`, giving `Qmin = 5,233,110,049 B = 4.874 GiB`.
A rounded-up provisioning minimum of `5,300,026,878 B = 4.936 GiB` is conservative but not the
equality point. Dividing the full `FULL_ARENA` measured at `Q=8 GiB` by the smaller `Qmin` mixes two
budgets and produces a false violation; at its own quota the exact `Qmin` satisfies the bound.

These are arithmetic inputs, not measured results. The earlier 518,000,000 B / 12.27 s pairing was
wrong: 518,000,000 B at 100 MB/s is 5.18 s, and it omitted pending/stream/meta terms.

**I/O errors are not preflight rejections.** A clean preflight capacity check may reject before any
byte is written (`Rejected`, no mutation). Any actual `write`/`fsync`/`close` error — zero-byte,
short, or partial — latches `POISON` and halts per FAILURE_MODEL: no further append, no success ack,
no trim/delete, preserve all files. A zero-byte error at the syscall is not treated as a clean
preflight result. A compaction write failure before `rename` aborts the attempt and keeps the old
generation; it never installs a partial snapshot. Completion/manifest space is reserved, so a full
log can still record completions and install a checkpoint; this is the deadlock avoidance.

## 9. Out-of-order completions: per-stream safety

Global `ADMIT` 1..5 with completions for 1,2,4,5 and 3 pending is **not** globally reclaimable:

- **Different streams:** 1,2,4,5 may each publish on their own contiguous stream prefixes and be
  reclaimed; 3 blocks only its own stream. This is the safe case.
- **Same stream:** 4 and 5 are at most PERSISTED (bits 0-1); the ordered publisher cannot publish
  or reclaim them while 3 is pending, because the stream prefix is contiguous. Their payloads remain
  until 3 completes and the head advances. Treating 4/5 as published would create a prefix gap.

A `COMPLETE` is always matched to the retained binding by `admission_seq` and must match
`server_message_id` + fingerprint. A duplicate below the snapshot base is a no-op only when the exact
binding is retained and already fully settled; a known pending binding below the base is updated. An
unknown target fails closed at any position. `HistoricalComplete` (8) and `IdentityOnly` (9) are
distinct states and must not be collapsed into `BindingOnly`. An imported `BindingOnly` identity
(`admission_seq=0`, old `server_message_id`) accepts a matching resend as a **new ADMIT** with the old id, a new positive
global `admission_seq`, and the next `stream_seq` at that stream's tail; a fingerprint mismatch is a
conflict before append.

## 10. Startup time, recovery memory, and benchmark gate

`T_scan = (snapshot_bytes + active_bytes) / read_rate + CRC cost`; `T_listen = T_scan +
identity_load + stream_load`; backlog replay is asynchronous. `T_checkpoint = (identity_bytes +
pending_bytes + stream_bytes + mapping_bytes) / write_rate + verify + rename`. Memory is
`M_id = N*(IDENTITY_MAX+map_overhead)`, `M_stream = S_MAX*(FRAME_STREAM_MAX + 464)`,
`M_pending = pending_bytes + descriptor_overhead`, plus one frame buffer. At the worked example,
identity memory is `1,342,094,754 B` (budget `1,342,095,034 B`), the actual stream state + index is
`247,726,080 B` against a 512 MiB reservation, pending is ≤256 MiB, and scan is 82,246 B; the total
budgeted 2 GiB is fully accounted for. Before shipping, benchmark pause p50/p99/max, recovery time, and throughput against SQLite
WAL/NORMAL on the same host and volume, with equivalent process-crash semantics. SQLite's checkpoint
transfers WAL pages and auto-checkpoints at 1000 pages; it is a comparator, not a correctness
oracle. If the pause is unacceptable, reduce `N_MAX`/`MAX_STREAMS`/caps or shard; do not invent
online COW.

## 11. References

| Concern | Source |
| --- | --- |
| Acceptance, tail, poison, safe offset | [FAILURE_MODEL.md](FAILURE_MODEL.md) §0–§6 |
| Exact identity, ticks, states | [IDENTITY_AND_DEDUPLICATION.md](IDENTITY_AND_DEDUPLICATION.md) §3, §6, §8 |
| Per-stream publication, quarantine, cursor | [SYNC_DESIGN.md](SYNC_DESIGN.md) §3–§7, §10 |
| Legacy DM UUID mapping | MIGRATION §2c: all `dm_lookup`; injective exact pair <-> legacy UUID per project; reverse guard |
| Envelope/auth attestation | [ACTOR_INTEGRATION.md](ACTOR_INTEGRATION.md) §5–§7 |
| Frame sizes/opcodes/CRC | [RECORD_FORMAT.md](RECORD_FORMAT.md) §5–§7 |
| `rename` atomic replace, same fs | Linux `rename(2)`; `EXDEV` |
| `flock` advisory, process lifetime | Linux `flock(2)` |
| `fsync`/`fdatasync`/directory entry | Linux `fsync(2)`, `fdatasync(2)` |
| CRC32C | RFC 3720 App. B; `crc32c` 0.6.9 / `crc` 3.4 `CRC_32_ISCSI` |
| SQLite checkpoint comparator | `sqlite.org/wal.html` §2.1, §3.1 |
