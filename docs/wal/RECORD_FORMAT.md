# WAL record format v1

**Status:** proposed format contract. No code, dependency, schema, configuration, or Compose change
is made here. This revision is an approval gate for the storage/security review; it adds no
production fix and no new API.
**Failure boundary:** [FAILURE_MODEL.md](FAILURE_MODEL.md) **Mode R**. A record is accepted when one
unbuffered `File::write_all(frame)` returns `Ok(())`; it is recoverable after process death on the
same kernel. There is **no per-message fsync** in the baseline and no power-loss claim. Modes D/D+
are opt-in, separately benchmarked promises.
**Verified against:** `feat/custom-wal` @ `4646ed2`; sources in §9.

## 1. Scope

This is the byte format of one local, single-writer journal. It is not a database, a replication
log, or a second history store. Scylla remains the system of record; the journal keeps the complete
canonical payload and exact identity binding recoverable until every mirror, database side effect,
and sync publication obligation is complete. Physical positions and the global admission position
are never public ids.

**Freeze status.** v1 is the format used by the isolated first slice. Its byte layout and constants
are reconciled in this package and must be frozen only after the independent review passes. The
identity per-device sequence (E) requires a **v2** ADMIT layout with auxiliary `device_id`/
`client_seq` fields; it is not part of v1 and must not be added in place.

## 2. Sequences, stream key, and locators

| Name | Width | Assigned | Stable across checkpoint | Public | Purpose |
| --- | --- | --- | --- | --- | --- |
| `frame_lsn` | u64 | per physical frame, including control frames | **no**; snapshot frames get new values | no | scan order, torn-tail boundary, contiguity |
| `byte_offset` | u64 | offset within one segment file | no | no | I/O only |
| `locator` | `(generation_id, segment_ordinal, byte_offset)` | when a frame is appended | no | no | read address; revalidated on every use |
| `admission_seq` | **i64**, positive | **inside a complete ADMIT frame** | **yes**, copied exactly | **no** | global recovery/dispatch order only |
| `stream_seq` | **i64**, positive | **inside the same ADMIT frame** | **yes**, copied exactly | **yes**, scoped cursor | dense per-stream prefix; sole public position |

- `generation_id = (generation, generation_nonce)`. `authority_epoch` (u64) and `dataset_epoch`
  (u64) are **separate** values, both random 64-bit IDs assigned at explicit initialization and
  never fixed to 1. The lead should use SQL `BIGINT` for both. `authority_epoch` fences the journal;
  `dataset_epoch` identifies the sync dataset. Neither is a public cursor.
- `stream_key = (project_id, kind, party_a, party_b)` is derived from the exact scope; it is never a
  hash-only alias, a legacy conversation UUID, or a new table. `stream_key_version = 1`:
  - DIRECT: `party_a = min(sender_id, destination_id)`, `party_b = max(...)`, compared as unsigned
    byte-lexicographic ASCII after the existing id validation.
  - ROOM: the **same four-part form** `(project_id, ROOM, destination_id, empty)`; there is no alternate room-only derivation.
  - Each component is length-prefixed logically, so `("ab","c")` cannot alias `("a","bc")`.
- `stream_seq` is **dense per stream**: the first accepted ADMIT for a stream is 1, the next is 2,
  and so on. A torn ADMIT consumes no slot. A retry of an existing binding consumes no new slot. An
  imported `BindingOnly` resend gets the next `stream_seq` at that stream's tail and a new global
  `admission_seq`; it keeps the old `server_message_id`.
- `admission_seq` is a property of a complete frame, not a pre-write allocation. It is checked `> 0
  && <= i64::MAX`; increment overflow fails closed. Recovery resumes at
  `max(manifest.next_admission_seq, max valid ADMIT + 1)`. It is **never** a public cursor.
- `stream_seq` is checked `> 0 && <= i64::MAX`; per-stream increment overflow fails closed. The
  writer's bounded `stream_key -> stream counter` map is recovered from `STREAM` frames and ADMITs,
  preserved across every checkpoint, and capped by `MAX_STREAMS`. `MAX_STREAMS` is independent of
  the identity count because an empty `dm_lookup` stream has no identity.
- `frame_lsn` is monotonic within `(authority_id, namespace, authority_epoch)` and is never reused
  for a **valid** frame. A torn frame consumes no committed LSN. `u64` overflow fails closed.
- A completion frame has its own physical `frame_lsn`; its payload names the `admission_seq` it
  settles and the exact `server_message_id` + fingerprint it claims. It is never keyed by an offset.
- Checkpoint rewrite copies `admission_seq`, `stream_seq`, and the `STREAM` counters; it **never**
  copies an old `frame_lsn` or `byte_offset`. Descriptors carry `(generation_id, admission_seq,
  stream_key, stream_seq, server_message_id, payload_digest)`, never offsets. A locator is resolved
  and validated at read time (RECOVERY §4).
- The public sync cursor is an opaque signed token scoped to one stream; its payload fields are
  `dataset_epoch`, `stream_kind`, the exact framed stream key, `bucket_encoding_version`, and
  `stream_seq`, plus token version/signature framing. No bucket id is needed. It never carries
  `admission_seq`, a physical LSN, a message id, or an ack. **No separate public ingestion ordinal
  is added.**

## 3. Directory, manifest, and active/closed descriptors

```text
<data-dir>/LOCK                                  stable flock root; never replaced or unlinked
<data-dir>/MANIFEST                              committed manifest; fixed path
<data-dir>/MANIFEST.tmp-<nonce>                   uncommitted; never selected
<data-dir>/POISON                                 durable latch marker; startup interlock
<data-dir>/snap-<gen16>-<nonce22>.wal              immutable snapshot
<data-dir>/seg-<gen16>-<nonce22>-<ord16>.wal      append/sealed segment
```

`MANIFEST` is the only selector name; no secondary selector file exists. `generation_nonce` is 128 random
bits, unique per snapshot-generation attempt; segment filenames include the attempt nonce and are
never reused. Name lengths are bounded (snapshot/segment name `<= 64` bytes, `MANIFEST.tmp-<nonce>`
`<= 96`). Recovery verifies **all** descriptors and digests before `rename`; after `rename` a failure
is an incident with no fallback to the old manifest.

A generation is committed **only** by a valid `MANIFEST` at the fixed path; the snapshot is
selectable only through that manifest. `MANIFEST` is replaced only by `rename(2)` within the same
filesystem; `EXDEV` fails closed and must not fall back to copy+delete. The `LOCK` inode is a stable
root: open with `O_CLOEXEC`, verify a regular file with `O_NOFOLLOW`, never replace or unlink it.
Recovery never chooses a file by name, mtime, largest ordinal, `MANIFEST.prev`, or "newest". An
unlisted file is an orphan; an orphan may be deleted only after a valid manifest exists and the file
is proven unreferenced. A listed but mismatched file fails closed.

There is **one active append file at a time**. The manifest describes **immutable** files (snapshot,
sealed segments) with exact length and digest, and the **active** segment with only a known-minimum
valid end and first LSN. The active file grows after the manifest commit, so the manifest is a
**floor**, never an exact active EOF or last LSN.

### 3.1 Manifest layout (v1, little-endian, 195 fixed bytes plus variable names/segments)

```text
magic 4 "POXM" | version u16 | reserved u16 | authority_id [16] | namespace u32 | writer_id u32
authority_epoch u64 | dataset_epoch u64 | generation u64 | generation_nonce [16]
parent_generation u64 | parent_manifest_crc32c u32
next_frame_lsn u64 | next_admission_seq i64 | max_tick_100ns u64 | max_observed_clock_ms i64
identity_count u64 | pending_count u64 | pending_bytes u64 | quarantine_count u64
safe_offset u64 | snapshot_name_len u16 + name | snapshot_bytes u64
snapshot_header_crc32c u32 | snapshot_trailer_crc32c u32 | segment_count u32
stream_count u32 | streams_crc32c u32 | bucket_encoding_version u8 | sequences_per_bucket u32
segments[]:
  role u8 (0 = SEALED, 1 = ACTIVE) | name_len u16 + name | first_frame_lsn u64 | header_crc32c u32
  SEALED: sealed_valid_end u64 | physical_len u64 | last_frame_lsn u64
          | valid_crc32c u32 | tail_crc32c u32
  ACTIVE: minimum_valid_end u64 | known_physical_len u64   (advisory floor; never exact)
manifest_crc32c u32 over all preceding manifest bytes
```

`sequences_per_bucket` (K) is the sync bucket span; a mismatch at open/import fails closed. The
manifest is the **only** generation selector. Its CRC, the snapshot header/trailer CRCs, the
`streams_crc32c`, and every immutable-file digest are checked before any file is selected. A missing
or mismatched target digest fails closed; no fallback to mtime or name. `MANIFEST.prev` is an
optional audit copy, never selected and never a rollback source. A missing `MANIFEST` is **not**
initialized automatically: an empty directory at ordinary boot is `NotInitialized`, and only an
explicit offline init/import-complete procedure may create the first manifest.

## 4. Segment header (64 bytes, file offset 0)

| Off | Size | Field | Rule |
| --- | --- | --- | --- |
| 0 | 4 | magic | `50 4F 58 47` (`POXG`) |
| 4 | 2 | version | `1`, LE |
| 6 | 2 | reserved | zero |
| 8 | 16 | `authority_id` | random, stable for the authority |
| 24 | 4 | `namespace` | LE; one writable namespace per directory |
| 28 | 4 | `writer_id` | LE; diagnostic/fence aid, not a distributed lease |
| 32 | 8 | `authority_epoch` | LE; must equal the manifest value |
| 40 | 8 | `segment_ordinal` | LE; unique within the generation |
| 48 | 8 | `first_frame_lsn` | LE; first physical frame in this file |
| 56 | 4 | `header_crc32c` | CRC32C over bytes 0..55 |
| 60 | 4 | reserved | zero |

Snapshot and segment files both start with this header. The manifest repeats the selector fields and
each file's header CRC; a mismatch is not repaired.

## 5. Frame header and trailer

Every frame is exactly `32 + payload_len + 4` bytes. Fields are little-endian.

| Off | Size | Field | Rule |
| --- | --- | --- | --- |
| 0 | 4 | magic | `50 4F 58 57` (`POXW`) |
| 4 | 2 | `frame_version` | `1` |
| 6 | 1 | `type` (opcode) | §6; unknown opcode fails closed |
| 7 | 1 | `flags` | type-specific; unknown bits fail closed |
| 8 | 4 | `payload_len` | `<= 16674`, checked before allocation |
| 12 | 8 | `authority_epoch` | must equal the manifest/segment value |
| 20 | 8 | `frame_lsn` | strictly increasing within the epoch |
| 28 | 4 | `header_crc32c` | CRC32C over bytes 0..27 |
| 32 | N | payload | §6 |
| 32+N | 4 | `payload_crc32c` | CRC32C over the payload bytes only |

A valid header is not a complete frame. Completeness requires the declared payload, its checksum,
and the trailer. The 4-byte trailer is part of the frame but not included in `payload_crc32c`.

## 6. Frame types and payloads

| Type | Name | Payload |
| --- | --- | --- |
| `0x01` | `ADMIT` | §6.1: full canonical payload, identity, global + stream positions |
| `0x02` | `COMPLETE` | §6.2: settle bits + target binding |
| `0x03` | `IDENTITY` | §6.3: exact binding, no payload |
| `0x04` | `PENDING` | §6.1 payload; snapshot only; the **1-byte frame-header `flags`** carries mask bits 0..3 and PENDING marker bit 4 |
| `0x05` | `QUARANTINE` | §6.4: retained, own-stream-prefix-blocking failure |
| `0x06` | `SNAPSHOT_HEADER` | §6.5: counters/clock/next sequence |
| `0x07` | `SNAPSHOT_TRAILER` | §6.6: counts and running frame checksum |
| `0x08` | `STREAM` | §6.7: exact key, backend UUID, next/ready/published counters |
| `0x09` | `QUARANTINE_CLEAR` | §6.8: offline/owned-writer repair; never discard/release |
| `0x0A..0x7F` | reserved | fail closed in v1 |
| `0x80..0xFF` | extension | fail closed in v1 |

### 6.1 `ADMIT` / `PENDING` payload (v1)

| Field | Size | Rule |
| --- | --- | --- |
| `payload_version` | 1 | `1` |
| `kind` | 1 | `1` DIRECT, `2` ROOM |
| `stream_key_version` | 1 | `1`; pins the §2 derivation |
| `flags` | 2 | zero in `ADMIT`; reserved in `PENDING` |
| `admission_seq` | 8 | i64, `> 0`; global internal |
| `stream_seq` | 8 | i64, `> 0`; dense within the derived stream |
| `tick_100ns` | 8 | UUIDv1 60-bit timestamp (100 ns since 1582-10-15) |
| `project_len` + bytes | 2 + n | `1..=128`, ASCII graphic |
| `sender_len` + bytes | 2 + n | `1..=128`, ASCII graphic |
| `destination_len` + bytes | 2 + n | `1..=128`; peer for DIRECT, room for ROOM |
| `client_message_id` | 16 | non-nil UUID; RFC 9562 byte order |
| `server_message_id` | 16 | non-nil v1 UUID, RFC 4122 variant; RFC 9562 byte order |
| `created_at_ms` | 8 | i64 Unix ms; equals `(tick_100ns - 0x01B21DD213814000) / 10000` |
| `received_at_ms` | 8 | i64 Unix ms at admission; diagnostics only |
| `payload_fingerprint` | 32 | existing SHA-256 claim fingerprint; §9 |
| `auth_attest_len` + bytes | 2 + n | `0..=168`; opaque bounded authorization evidence |
| `delivery_hint` | 1 | enumerated hint; never a routing dependency |
| `content_len` + bytes | 4 + n | `1..=16000` bytes, valid UTF-8 |

Fixed size 122 bytes. The full ADMIT is one atomic frame: global `admission_seq`, per-stream
`stream_seq`, the exact scope (deriving the stream key), and the payload are committed together.
`PENDING` is **snapshot only**; normal append streams contain `ADMIT`, `COMPLETE`, `QUARANTINE`, and the offline `QUARANTINE_CLEAR`.
The mask lives **only in the 1-byte frame-header `flags`** of a `PENDING` frame: bit 0 = MIRRORED,
bit 1 = PERSISTED, bit 2 = PROJECTION_READY, bit 3 = PUBLISHED, bit 4 = `PENDING` marker (the marker
is **not** a mask bit). The 2-byte payload `flags` field is reserved in both `ADMIT` and `PENDING`;
it is never a second mask. `ADMIT` frame-header flags are zero. This is the **single** PENDING mask
semantics. The mask is cumulative and closed: PUBLISHED implies PROJECTION_READY
implies PERSISTED implies MIRRORED. `PERSISTED` covers the canonical row **and all**
conversation/room/membership side effects being durable. Under the selected **P2 ordered
publisher**, bits 0-1 are the per-record durable facts; bits 2-3 are optional legacy/observability
flags and are not written per record. The publication proof is the stream's `ready_prefix_seq`
(all projection rows in the batch acknowledged at the required write quorum) and
`last_published_seq` (the contiguous head after CAS or resolved commit), not a per-record bit.
Payload reclamation requires bits 0-1 **and** `stream_seq <= last_published_seq`. A `Persisted`
ack means bits 0-1, **not** published; discovery may lag. The projected row is idempotent and
immutable.

### 6.2 `COMPLETE` payload (60 bytes; 96-byte frame)

| Field | Size | Rule |
| --- | --- | --- |
| `payload_version` | 1 | `1` |
| `reserved` | 3 | zero |
| `admission_seq` | 8 | i64 target; never a `frame_lsn` or offset |
| `server_message_id` | 16 | must equal the retained binding's id |
| `payload_fingerprint` | 32 | must equal the retained binding's fingerprint |

The cumulative mask is in the **1-byte frame-header `flags`** bits 0..3 (same field/width as
`PENDING`); bit 4 is zero for `COMPLETE`. Under P2, bits 0-1 are the per-record durable facts and
bits 2-3 are optional legacy/observability; publication is proven by the stream's
`last_published_seq`, not by a per-record bit. Recovery **always** looks up the retained binding by
`admission_seq` and verifies
`server_message_id` + fingerprint; a mismatch or an unknown target fails closed at any position,
including below the snapshot base. A duplicate below the base is a no-op only when the exact binding
is retained and already fully settled: bits 0-1 set **and** `stream_seq <= last_published_seq`. A
known **pending** binding below the base is still updated;
it is never blindly ignored. A quarantined sequence never loses quarantine. Completion writes are
coalesced; redundant duplicate bits are suppressed.

### 6.3 `IDENTITY` payload (identity-only; no message content)

| Field | Size | Rule |
| --- | --- | --- |
| `payload_version` | 1 | `1` |
| `kind` | 1 | `1`/`2` |
| `state` | 1 | `0` Pending, `1` Mirrored, `2` Persisted, `3` ProjectionReady, `4` Published, `5` Sealed, `6` Quarantined, `7` BindingOnly, `8` HistoricalComplete, `9` IdentityOnly |
| `reserved` | 1 | zero |
| `admission_seq` | 8 | i64; `0` only for `BindingOnly`, `HistoricalComplete`, `IdentityOnly` |
| `tick_100ns` | 8 | exact; retained even for sealed/binding-only |
| exact scope | 6 + <=384 | three identifiers exactly as §6.1; **never hashed or truncated** |
| `client_message_id` | 16 | exact |
| `server_message_id` | 16 | exact |
| `created_at_ms` | 8 | exact |
| `payload_fingerprint` | 32 | exact; the only payload representation after sealing |

`Sealed`, `BindingOnly`, `HistoricalComplete`, and `IdentityOnly` records keep the full exact scope in the durable authority indefinitely; a local hot record may be dropped only after the authority is confirmed answerable. `HistoricalComplete` is a fully imported historical binding with no local admission slot; `IdentityOnly` is a retained dedup binding with no payload/stream position. Both are distinct from an imported orphan `BindingOnly` and their state byte is preserved across the snapshot, never collapsed into `BindingOnly`. A hash is a lookup index, never
the stored identity. A duplicate scope with different bytes fails closed; it is never overwritten.
`IDENTITY`/`PENDING`/`QUARANTINE` for one key may coexist in a snapshot; they merge only when they
validate the same binding (same id, fingerprint, tick). `ADMIT`/`PENDING` payload uniqueness is per
`admission_seq`; `BindingOnly`, `HistoricalComplete`, and `IdentityOnly` with `admission_seq=0` are exempt. The stream key and `stream_seq` are
not repeated here; the `STREAM` table preserves the counters.

### 6.4 `QUARANTINE` payload (14 + <=256 bytes)

`payload_version` 1, `reason_code` 1 (`1` publication permanent failure, `2` mirror conflict, `3`
fingerprint/invariant mismatch), `prior_settle_bits` 1 (the durable mask at quarantine time; never
assumed later), `reserved` 1, `admission_seq` 8, `detail_len` 2, `detail` bytes.
The payload and identity are retained; the **own stream's** publication prefix is blocked. Other
streams continue: their `Persisted` acks and effects are not blocked merely because another stream is
quarantined, unless a genuinely shared database dependency fails. `QUARANTINE` is illegal for a
position already at or below `last_published_seq`; a post-publication failure is retried and alerted,
never quarantined, and the batch rule never regresses a published head. Global disk/index caps can
still stop all admission.

### 6.5 `SNAPSHOT_HEADER` (160 bytes) and 6.6 `SNAPSHOT_TRAILER` (72 bytes)

Header has **23 fields and sums to 160 bytes**: `version` 1, `reserved` 1, `header_len` 2 (=160),
`authority_id` 16, `namespace` 4, `writer_id` 4, `authority_epoch` 8, `generation` 8,
`generation_nonce` 16, `parent_generation` 8, `parent_manifest_crc32c` 4, `next_frame_lsn` 8,
`next_admission_seq` 8 (i64), `max_tick_100ns` 8, `max_observed_clock_ms` 8, `identity_count` 8,
`pending_count` 8, `pending_bytes` 8, `quarantine_count` 8, `stream_count` 8, `safe_offset` 8,
`header_crc32c` 4, `reserved` 4. `dataset_epoch` is **not** in the header; it is in the manifest and
every `STREAM` frame.

Trailer sums to **72 bytes**: `version` 1, `reserved` 3, `frame_count` 8, `first_frame_lsn` 8,
`last_frame_lsn` 8, `identity_count` 8, `pending_count` 8, `quarantine_count` 8, `stream_count` 8,
`frames_crc32c` 4 (running CRC32C over every preceding frame byte), `reserved` 8. The trailer's own
payload CRC is in its frame trailer.

`SNAPSHOT_META` for capacity is **368 bytes**, not the raw payload: 64-byte file segment header +
framed header `(160+36)` + framed trailer `(72+36)`. The manifest records the header/trailer frame
CRCs, `streams_crc32c`, and the exact file length. Counters, clock, and stream state are present even
when counts are zero.

### 6.7 `STREAM` payload (61 + <=384 bytes)

| Field | Size | Rule |
| --- | --- | --- |
| `payload_version` | 1 | `1` |
| `stream_key_version` | 1 | `1` |
| `bucket_encoding_version` | 1 | `1`; persisted with the stream |
| `kind` | 1 | `1`/`2` |
| `stream_flags` | 1 | bit 0 = typed empty/no backend UUID |
| `backend_uuid_kind` | 1 | `0` none/room, `1` legacy random v4, `2` deterministic V5 |
| `reserved` | 1 | zero |
| `next_stream_seq` | 8 | i64, `>= 1`; next slot to assign |
| `ready_prefix_seq` | 8 | i64, `0..next-1`; contiguous quorum-acknowledged projection prefix |
| `last_published_seq` | 8 | i64, `0..ready`; contiguous PUBLISHED prefix |
| `dataset_epoch` | 8 | u64; publisher CAS guard |
| `backend_conversation_uuid` | 16 | audited DM `conversation_id`; zero for ROOM/empty |
| `project_len` + bytes | 2 + n | exact, stable UTF-8/ASCII |
| `party_a_len` + bytes | 2 + n | exact framed key |
| `party_b_len` + bytes | 2 + n | exact framed key; empty for ROOM |

`STREAM` is checkpoint/control state, not a new query table. It is written for **every** known
stream, including an empty `dm_lookup` stream with no identity and zero IDs. It retains the audited
backend DM conversation UUID (legacy random or V5) even when zero identities remain, so recovery can
reconstruct `exact pair -> backend UUID` and the reverse collision guard. ROOM streams set
`backend_uuid_kind=0`, `stream_flags` typed-empty, and a zero UUID. The snapshot writes one per
stream sorted by `(kind, project, party_a, party_b)`; the manifest's `streams_crc32c` covers the
section. All counters and the backend mapping are preserved across every checkpoint.

### 6.8 `QUARANTINE_CLEAR` payload (98 + <=512 bytes)

| Field | Size | Rule |
| --- | --- | --- |
| `payload_version` | 1 | `1` |
| `opcode_version` | 1 | `1` |
| `reserved` | 2 | zero |
| `admission_seq` | 8 | i64; target |
| `server_message_id` | 16 | must match the retained binding |
| `payload_fingerprint` | 32 | must match the retained binding |
| `previous_reason_code` | 1 | must match the prior `QUARANTINE` |
| `repair_attempt` | 1 | bounded operator-gated attempt counter, `1..=MAX_REPAIR_ATTEMPTS` (3) |
| `previous_detail_hash` | 32 | SHA-256 of the prior `QUARANTINE` payload |
| `authorization_len` + bytes | 2 + n | `<=256`; operator authorization/audit id |
| `rationale_len` + bytes | 2 + n | `<=256`; repaired-validation rationale |

`QUARANTINE_CLEAR` is **not** an ordinary online command and is **not** an external journal edit or
a second process. It is appended by the single owned writer under explicit operator authorization.
It reopens the **same** `admission_seq` and `stream_seq`: it allocates no new slot and creates no
hole. Before clearing, the writer revalidates the payload CRC, exact scope, `server_message_id`,
`created_at`, fingerprint, `stream_key_version`, and derived stream key, then restores the
`prior_settle_bits` recorded in `QUARANTINE` (never an assumed mask). Per reason:
publication fault -> clear and redrive; mirror/fingerprint conflict -> clear **only after** the DB
canonical binding is verified to match, otherwise stay blocked and never prefer the local id. The
attempt counter is bounded and each attempt needs one operator gate; a replay is last-state-wins by
`frame_lsn`; repair emits no PUBLISHED/head/client-delivered event; repeated failure re-quarantines
and retains the payload/identity. The snapshot retains **up to 3** `QUARANTINE_CLEAR` records per quarantined binding, ordered by
`repair_attempt`/`frame_lsn`; it does not fold them. The attempt count and prior state are
reconstructible from those records. A mismatch in id, fingerprint, prior reason, prior mask, or
prior detail hash fails closed. When `MAX_REPAIR_ATTEMPTS` is exhausted, the standard path stops,
the record stays retained and client-visible blocked; only an explicitly approved operator config
increase, with a fresh capacity check, may permit further bounded attempts. Never discard, skip, or
renumber. Tests must crash before and after each repair append. Online client input never creates a
`QUARANTINE_CLEAR`.

## 7. Bounds, checked arithmetic, `safe_offset`

`MAX_CONTENT_BYTES = 4000 chars * 4 UTF-8 bytes = 16000`; `MAX_ID_LEN = 128` (`validate.rs`).

| Constant | Value | Derivation |
| --- | --- | --- |
| `FRAME_HEADER` / `FRAME_TRAILER` | 32 / 4 | §5 |
| `SEGMENT_HEADER` | 64 | §4 |
| `ADMIT_FIXED` | 122 | fixed fields in §6.1 |
| `ADMIT_MAX` | 16674 | `122 + 3*128 + 168 + 16000` |
| `ADMIT_MIN` | 126 | `122 + 3*1 + 0 + 1` |
| `FRAME_ADMIT_MAX` | 16710 | `16674 + 36` |
| `IDENTITY_FIXED` / `IDENTITY_MAX` | 98 / 482 | `98 + 3*128` |
| `FRAME_IDENTITY_MAX` | 518 | `482 + 36` |
| `COMPLETE_FIXED` / `FRAME_COMPLETE` | 60 / 96 | `60 + 36`; 4-bit mask fits one byte |
| `FRAME_QUARANTINE_MAX` | 306 | `14 + 256 + 36` |
| `REPAIR_FIXED` / `REPAIR_MAX` / `FRAME_REPAIR_MAX` | 98 / 610 / 646 | `98 + 2*256 + 36`; `MAX_REPAIR_ATTEMPTS=3` |
| `STREAM_FIXED` / `STREAM_MAX` / `FRAME_STREAM_MAX` | 61 / 445 / 481 | `61 + 3*128 + 36` |
| `DM_MAPPING_ALLOWANCE` | 464 B/stream | exact key + backend UUID + index overhead |
| `MAX_FRAME_PAYLOAD` / `MAX_FRAME` | 16674 / 16710 | largest type in v1 |
| `MAX_FRAME_RESERVE` | 32768 | conservative allocation/reserve ceiling |
| `MANIFEST_FIXED` / max segment entry | 195 / 111 | SEALED entry bound: role1+name_len2+name64+first8+headerCRC4+valid_end8+physical_len8+last8+validCRC4+tailCRC4 |
| `MANIFEST_MAX` at 4,096 segments | 454,915 | `195 + 64` name + `4096*111`, exact |
| `SNAPSHOT_META` | 368 | 64 file header + `(160+36)` + `(72+36)` |
| `SEGMENT_TARGET` | 64 MiB | 4,016 max-size frames; a frame never splits |
| `MAX_STREAMS` | 262,144 | configured map/table cap; no eviction |
| `MAX_QUARANTINE_COUNT` | 262,144 | equals `MAX_PENDING_COUNT`; alert threshold, not a separate admission cap |

Every length is checked: `payload_len <= 16674`; `32 + payload_len + 4 <= 16710`; `content_len <=
16000`; ID lengths `1..=128`; `auth_attest_len <= 168`; all additions use checked arithmetic and
overflow fails closed before allocation. `tick_100ns <= 2^60 - 1` and `>= 0x01B21DD213814000`
(the Gregorian offset); a value outside that range fails closed. `admission_seq <= i64::MAX` and
`stream_seq <= i64::MAX`; increment overflow fails closed. `frame_lsn` and `byte_offset` use checked
u64 arithmetic. Unknown opcode, unknown version, non-zero reserved bytes, and unknown flag bits fail
closed.

`MAX_FRAME` is 16,710 bytes; a 32 KiB ceiling is conservative for allocation and reserve. A future
16 KiB content maximum (16,384 bytes) still fits under 32 KiB. `safe_offset` is the highest byte
offset of a **complete, header-trusted frame** in the active segment: the 32-byte header passed its
CRC, its declared `32 + payload_len + 4` lies within EOF, and the payload CRC passed. It is a
physical EOF bound, not a recipient cursor, not a client ack, and not a durability proof. A
recipient cursor can never authorize physical truncation. A sealed segment records
`sealed_valid_end` + `physical_len`; recovery never interprets bytes after `sealed_valid_end`.

## 8. Codec decision: explicit v1, not protobuf/serde

**Chosen:** an explicit little-endian codec with fixed offsets, explicit length prefixes, and
CRC32C. The journal needs byte-exact canonical bytes, a fixed header with physical LSN/epoch, and
bounded decoding before allocation.

- **Protobuf/prost rejected.** Protobuf serialization is not canonical: field order, varint
  encodings, unknown fields, default omission, and maps can produce different bytes for the same
  logical value, and it is explicitly documented as unsuitable for fingerprints/equality
  (`protobuf.dev`: "Proto Serialization Is Not Canonical"). A custom frame around a non-canonical
  payload does not make the payload canonical. `prost` adds generated types and a second schema
  surface for no recovery benefit.
- **Serde/JSON/bincode/repr(C) rejected.** Rust layout, field order, enum tags, and endianness are
  not a storage format; `serde_json` is not canonical; `repr(C)` still permits padding and version
  drift. No `unsafe` transmute or direct struct overlay.
- **UUIDs** use RFC 9562 byte order. In Rust, `Uuid::as_bytes()` returns the 16-octet value in that
  order; `to_bytes_le` is forbidden. v1 UUIDs are validated as version 1, RFC 4122 variant, non-nil,
  with `created_at_ms` matching the embedded timestamp.
- **Strings**: identifiers are ASCII graphic; content is UTF-8 and re-validated on read. The
  fingerprint is the existing SHA-256 over the domain tag and length-prefixed scope/content; the WAL
  stores it and recomputes it for every `PENDING`/`ADMIT` payload.
- **Versioning**: `frame_version` and each payload's `payload_version` are both `1`. Unknown
  versions, opcodes, non-zero reserved fields, and unknown flag bits fail closed. v2 must use a new
  version/type; v1 is never extended in place.
- **Allocation**: header magic/version/opcode/epoch/`payload_len`/header CRC are checked before the
  payload is read or allocated. Payload CRC is checked before semantic decoding. A corrupt length is
  bounded to 16,674 bytes, not an arbitrary allocation.

## 9. Source references and handoff

| Concern | Source |
| --- | --- |
| Claim scope, kind values, canonical id/time | `peroxo/src/actors/user_session/identity.rs`; `chat-service/proto/chat_service.proto` (`DIRECT=1`, `ROOM=2`) |
| Content/id bounds | `peroxo/src/validate.rs`: `MAX_CONTENT_CHARS=4000`, `MAX_ID_LEN=128` |
| Wire fields and stored payload | `peroxo/src/chat.rs`; `docs/CHAT_ORDERING_AND_IDENTITY.md` §2 |
| Fingerprint / no TTL / exact scope | `chat-service/src/queries.rs`: `payload_fingerprint`; `docs/CHAT_ORDERING_AND_IDENTITY.md` |
| Envelope/auth-attest budget | [ACTOR_INTEGRATION.md](ACTOR_INTEGRATION.md) §5: fixed 122 + scope 384 + attest 168 = 674 B before content, under 1 KiB |
| Acceptance/ack classes | [FAILURE_MODEL.md](FAILURE_MODEL.md) §0–§5 |
| Identity retention/states | [IDENTITY_AND_DEDUPLICATION.md](IDENTITY_AND_DEDUPLICATION.md) §3, §6 |
| Stream cursor/publication | [SYNC_DESIGN.md](SYNC_DESIGN.md) §3–§7; exact framed key; dense per-stream `stream_seq` |
| Legacy DM UUID mapping | MIGRATION §2c: import all `dm_lookup`, injective exact pair <-> legacy UUID per project; `STREAM` retains the audited UUID |
| CRC32C | RFC 3720 App. B: polynomial `0x11EDC6F41`, reflected form `0x82F63B78`, complemented result; `crc32c` 0.6.9 or `crc` 3.4 `CRC_32_ISCSI` |
| UUIDv1/byte order | RFC 9562 §5.1; `uuid::Uuid::as_bytes` docs |
| Protobuf non-canonical | `protobuf.dev/programming-guides/serialization-not-canonical/` |
| fsync/fdatasync/rename/write | Linux man-pages `fsync(2)`, `fdatasync(2)`, `rename(2)`, `write(2)` |

**Approval gate / integration notes.** `SYNC_DESIGN.md` §4 uses the kernel-write boundary; under Mode R
baseline that means a complete `write_all` reached the kernel, not `fdatasync`. Only D/D+ may claim
stable storage. The benchmark specialist must recompute the exact constants after the 4-bit mask
change (the byte sizes above are normative, but this document does **not** claim a frozen digest).
The actor owner must freeze §7 together with the `ACTOR_INTEGRATION` envelope budget; changing
either side is a format review, not a runtime negotiation. The legacy DM UUID import/mapping and the
exact-pair collision guard are a storage approval gate, not a production fix in this branch.
