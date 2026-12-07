# First custom-WAL slice — isolated journal core

**Status:** proposal for review. Docs-only: this document adds no code, dependency, schema,
configuration, Compose, or startup change, and authorizes no implementation by itself.
**Verified against:** `feat/custom-wal` @ `848c4ca`.
**Format authority:** [RECORD_FORMAT.md](RECORD_FORMAT.md) §2–§7. **Failure boundary:**
[FAILURE_MODEL.md](FAILURE_MODEL.md) Mode R. **Recovery rules:** [RECOVERY_AND_RECLAMATION.md](RECOVERY_AND_RECLAMATION.md)
§1–§4. Where this document and those disagree, those win; the disagreement is a review item, not a
local choice.

## 1. Purpose and position

The first slice is the smallest artefact that can be *wrong in an interesting way* on its own: a
versioned byte codec, a strict scanner, and one unbuffered append path over one file — with **no
production actor, router, database, sync, or startup wiring**. It exists to answer two questions
before any of that is designed:

1. Are the v1 bytes for an `ADMIT` and a `COMPLETE` frame exactly reproducible and exactly bounded?
2. After a process kill, does the strict scan classify the suffix correctly every time, and does it
   ever claim a frame that was never fully written?

It implements a strict **subset** of roadmap Stage 1 (isolated journal core: codec, strict scan,
single append owner). It does **not** advance any roadmap stage; the gates in
[IMPLEMENTATION_ROADMAP.md](IMPLEMENTATION_ROADMAP.md) §
"Independent review gates" still apply unchanged.

## 2. Scope

### 2.1 In scope

| # | Capability | Contract source |
| --- | --- | --- |
| S1 | Versioned encoding of one `ADMIT` and one `COMPLETE` frame, byte-exact | RECORD_FORMAT §5, §6.1, §6.2, §8 |
| S2 | Bounded decoding: magic, `frame_version`, opcode, flags, reserved, `payload_len`, checked arithmetic, pre-allocation limits | §5, §7 |
| S3 | CRC32C over header bytes `0..27` and over the payload bytes only | §5, §9 |
| S4 | One unbuffered `File::write_all` per append; no `BufWriter`, no `flush`, no `fsync`/`fdatasync` | FAILURE_MODEL §0.1, §2 |
| S5 | Strict scan of one segment from the 64-byte header to EOF, with suffix classification | RECOVERY §1.7, §3 |
| S6 | Partial-write / torn-tail detection that retains every byte and never truncates | RECOVERY §3, FAILURE_MODEL §5 |
| S7 | Process-crash recovery tests (SIGKILL, short write, EOF suffix, bad checksum, interior corruption, unknown version/opcode, duplicate append) | FAILURE_MODEL §7 |
| S8 | Exclusive writer ownership through a stable root `LOCK` | RECOVERY §1.1, FAILURE_MODEL §6 |

### 2.2 Explicitly out of scope

Actor/router integration; room authorization; identity retention policy; identity deduplication and
state machine; sync publication, cursors, per-stream heads; historical migration and import;
compaction, checkpoint/snapshot generation and generation replacement; Scylla mirror and LWT;
rotation and tail sealing; performance benchmarking; deployment, Compose, readiness, metrics.

Every one of those is *absent*, not merely disabled. §11 states why their absence is a design
property and not an omission.

## 3. Proposed boundary and layout

### 3.1 Crate boundary — proposal

Recommended: **a separate crate `wal-core/` at the repository root**, not a member of a workspace
(there is no root `Cargo.toml` in this repo), `publish = false`, no `[[bin]]`.

```text
wal-core/
  Cargo.toml            publish = false; deps: crc32c 0.6.9, libc (flock/O_NOFOLLOW); dev: none other
  src/lib.rs            public surface only (§4); re-exports, no logic
  src/consts.rs         frozen constants mirrored from RECORD_FORMAT §7 (§5.3)
  src/codec/mod.rs        encode + strict decode dispatch
  src/codec/admit.rs      ADMIT v1 body (RECORD_FORMAT §6.1)
  src/codec/complete.rs   COMPLETE v1 body + four settle bits (§6.2)
  src/layout.rs           directory verification, SLICE1 marker, segment naming
  src/lock.rs             LOCK open/verify/flock
  src/append.rs           Journal::append, unbuffered write_all, sticky latch
  src/scan.rs             strict scanner, suffix classification
  tests/                  golden bytes, bounds, scan matrix, crash, lock
```

Reviewable core is `codec/`, `scan.rs`, `append.rs` (≈ six files). This path is a **proposal**; a
feature-gated `peroxo/src/journal_core/` is the rejected alternative (§6.1).

### 3.2 On-disk layout for the slice — three files

```text
<root>/LOCK                                stable flock root; never replaced or unlinked
<root>/SLICE1                              non-format interlock marker; 12 bytes
<root>/seg-0-<32 hex nonce>-0.wal          the single active segment (generation 0, ordinal 0)
```

**Decision: no `MANIFEST`, no snapshot, no `POISON` file in this slice.** A manifest's only job is
to *select* among generations; with exactly one generation and no rotation there is nothing to
select, and a half-manifest would be format debt that the real slice must migrate or discard. The
consequences are stated as invariants, not hidden:

- No persisted `safe_offset` floor. The floor is recomputed by the scan on every open, so
  "damage below the floor" degenerates into "interior corruption" (§7 I-9).
- No tail seal. A torn tail cannot be sealed into a *selected* generation, so the slice **refuses to
  open for append** instead (§6.4, I-7). This is strictly more conservative than the contract.
- The directory is not a generation. Production recovery must never select it, and this slice must
  never open a generation directory. Both directions are enforced mechanically (§10).

`SLICE1` content: magic `POXS`, version `u16 = 1`, reserved `u16 = 0`, CRC32C over bytes `0..7`.
It is not part of any frame, generation, or manifest, is referenced by no contract, and is deleted
with the module. Its sole purpose is cross-slice misdirection defence: `open` refuses a directory
that has `MANIFEST` (a real generation), and production code that requires `MANIFEST` fails closed on
a slice directory (RECORD_FORMAT §3.1: missing manifest with data files is `NotInitialized`).

Segment name `seg-0-<nonce>-0.wal` matches the §3 pattern at `generation = 0`, `ordinal = 0`, is 44
bytes (bound is 64), and the nonce is per creation attempt and never reused.

## 4. Public API surface

Narrow by construction: no get/put/iterate/query/cursor, no transaction, no delete, no truncate, no
rotate, no checkpoint, no repair, no generic `Read`/`Write` exposure.

```rust
// wal-core/src/lib.rs — the whole public surface
pub const MAX_FRAME: usize;                      // 16710 (RECORD_FORMAT §7)

pub struct JournalConfig {
    pub root: PathBuf,
    pub authority_id: [u8; 16],
    pub namespace: u32,
    pub writer_id: u32,
    pub authority_epoch: u64,
}

pub struct FrameSlot { pub frame_lsn: u64, pub authority_epoch: u64 }

pub struct Frame(/* private: validated canonical bytes, 36 <= len <= MAX_FRAME */);
impl Frame {
    pub fn decode(bytes: &[u8]) -> Result<Frame, DecodeError>;  // S2, S3
    pub fn as_bytes(&self) -> &[u8];
    pub fn header(&self) -> FrameHeader;                        // copied decoded fields
}

pub fn encode_admit(v: &AdmitV1, slot: FrameSlot) -> Result<Frame, EncodeError>;      // S1
pub fn encode_complete(v: &CompleteV1, slot: FrameSlot) -> Result<Frame, EncodeError>; // S1

pub struct Journal(/* opaque, !Sync via PhantomData<Cell<()>> */);
impl Journal {
    pub fn open(cfg: &JournalConfig) -> Result<Journal, OpenError>;      // S8 + S5
    pub fn append(&mut self, frame: &Frame) -> Result<Appended, AppendError>; // S4
    pub fn safe_offset(&self) -> u64;                                   // last complete frame end
    pub fn high_water(&self) -> HighWater;                              // { next_frame_lsn, frame_count }
    pub fn close(self) -> Result<(), CloseError>;                       // drop only; no flush, no sync
}

pub struct Appended { pub frame_lsn: u64, pub byte_offset: u64,
                      pub frame_len: u32, pub safe_offset: u64 }

pub enum Visit { Continue, Stop }
pub fn scan(root: &Path, visit: &mut dyn FnMut(&FrameHeader) -> Visit)
    -> Result<ScanReport, ScanError>;                                   // S5, read-only, no lock
pub struct ScanReport { pub frames: u64, pub last_frame_lsn: Option<u64>, pub safe_offset: u64 }
```

`scan` is an offline/recovery/test entry point, not a concurrent reader: it takes no lock, so the
caller must ensure no writer is appending. `Journal::open` holds the exclusive lock for the writing
lifetime; production recovery scans before opening the writer.
`AdmitV1` / `CompleteV1` are plain structs whose fields are exactly the rows of RECORD_FORMAT §6.1
and §6.2, one field per row, no defaults, no `Option`. `frame_lsn` is a **header** field finalized at
encode time and *checked*, not patched, at append: `append` requires
`frame.header().frame_lsn == high_water().next_frame_lsn` and
`frame.header().authority_epoch == cfg.authority_epoch`, else `LsnMismatch` / `EpochMismatch`. The
encoder therefore stays pure and the physical duplicate guard is deterministic at the API (§8 T10).

`Frame::decode` is the only way to obtain a `Frame` from bytes, so no caller can smuggle a
non-canonical or unbounded frame into `append`. `encode_*` also round-trips through the decoder
(`encode -> decode -> compare`) as a self-check, so a frame that `append` accepts is one the scanner
can always re-read.

`append` returns `Ok` **iff** one unbuffered `File::write_all` accepted every frame byte. It performs
no `sync_data`, no `sync_all`, no `flush`, and holds no user-space buffer (FAILURE_MODEL §0.1–0.2).
O1 ("no live frame or `Accepted` before this `Ok`") is an application obligation of the future actor
slice and is not enforceable or tested here.

`close` deliberately returns a `Result` instead of relying on `Drop`: a delayed `EDQUOT`/`EIO` reported at
`close(2)` is an incident that must surface (FAILURE_MODEL §7 row 14), and a `Drop` impl that ignores it
would repeat the `BufWriter` mistake in a different place.

### 4.1 Error taxonomy

| Type | Variants (closed set; no `anyhow`, no untyped strings) |
| --- | --- |
| `OpenError` | `NotInitialized`, `WrongDirectory{SliceMarkerMissing\|ManifestPresent\|UnexpectedEntry}`, `NotRegularFile{path}`, `LockHeld`, `SegmentHeaderInvalid{class}`, `TornTail{safe_offset, suffix_len}`, `FailClosed{offset, class}`, `Io(errno)` |
| `AppendError` | `Halted{reason}` (sticky latch), `SegmentFull{safe_offset}`, `LsnMismatch{expected, actual}`, `EpochMismatch`, `Io(errno)` → also latches `Halted` |
| `DecodeError` | `Magic`, `FrameVersion`, `UnknownOpcode`, `UnsupportedInSlice{opcode}`, `Flags`, `Reserved`, `Length{field, value}`, `Overflow{field}`, `HeaderCrc`, `PayloadCrc`, `Field{field, reason}`, `SettleMaskNotClosed` |
| `ScanError` | `NotInitialized`, `TornTail{safe_offset, suffix_len, suffix_class}`, `FailClosed{offset, class}`, `Io(errno)` |
| `CloseError` | `Io(errno)` only — never swallowed |

`UnknownOpcode` (`0x0A..=0x7F`, `0x80..=0xFF`) and `UnsupportedInSlice` (`0x03..=0x09`) are distinct
on purpose: the first is a format violation that fails closed forever, the second is a valid v1 frame
this slice deliberately does not implement. The slice must never become the format authority for
records it does not model.

## 5. Format reuse

### 5.1 Taken verbatim, not redefined

| Element | Source | Slice use |
| --- | --- | --- |
| Segment header, 64 bytes, magic `POXG` | §4 | written once at creation, CRC and reserved bytes verified on every open |
| Frame header/trailer, `32 + N + 4` | §5 | magic `POXW`, `frame_version = 1`, `payload_len <= 16674`, epoch must equal segment header, header CRC over `0..27`, payload CRC over payload only |
| `ADMIT` body, fixed 122 + 3 ids + attest + content | §6.1 | encoded and decoded; all field bounds enforced; semantics deferred (§11) |
| `COMPLETE` body, 60 bytes / 96-byte frame | §6.2 | encoded and decoded; target `admission_seq`, `server_message_id`, `payload_fingerprint` carried opaquely |
| Four settle bits in the 1-byte header `flags` | §6.1, §6.2 | bits 0..3 cumulative; bit 4 must be `0` for `COMPLETE`; bits 5..7 unknown ⇒ `Flags`; `ADMIT` flags must be `0` |
| Bounds and checked arithmetic | §7 | mirrored into `consts.rs` with a digest (§12 P2) |
| CRC32C definition | §9 | RFC 3720 App. B, reflected `0x82F63B78`, complemented; golden vector `0xE3069283` over `"123456789"` |

The four settle bits are exercised as a **structural** rule: a `COMPLETE` whose mask sets
`PUBLISHED` without `PROJECTION_READY` (or `PROJECTION_READY` without `PERSISTED`, or `PERSISTED`
without `MIRRORED`) is rejected as `SettleMaskNotClosed`, because closedness is checkable from the
byte alone. Every *stateful* settle obligation (which bit is already durable, whether a target
exists) is deferred.

### 5.2 Deliberately not used

`IDENTITY`, `PENDING`, `QUARANTINE`, `QUARANTINE_CLEAR`, `SNAPSHOT_HEADER`, `SNAPSHOT_TRAILER`,
`STREAM`: decoded as `UnsupportedInSlice`. `MAX_FRAME_RESERVE` (32768) is used only as the
allocation ceiling assertion. No `MANIFEST` fields, no locator, no `dataset_epoch`.

### 5.3 Slice-local constants (need ratification)

| Constant | Value | Note |
| --- | --- | --- |
| `FIRST_FRAME_LSN` | `1` | RECORD_FORMAT fixes monotonic `u64` only, never a start value; `0` stays unused so the manifest can assign later |
| `SLICE1_NAME` / `SLICE1_FIXED` | `"SLICE1"` / 12 bytes | non-format interlock (§3.2) |
| `SEGMENT_NAME` | `seg-0-<nonce32>-0.wal` | 44 bytes, §3 pattern at `gen=0`, `ord=0` |
| Segment cap | `SEGMENT_TARGET` = 64 MiB | `safe_offset + frame_len <= cap`, else `SegmentFull`; no rotation |

Both `FIRST_FRAME_LSN = 1` and `SLICE1` are the only slice-local format-adjacent choices. They are
listed here so a reviewer can reject them cheaply rather than discover them in code.

## 6. Decisions

### 6.1 D1 — separate crate, not a feature-gated module

**Decision:** `wal-core/` at the repo root, `publish = false`, no bin, no workspace membership, no
edge from `peroxo`.
**Pros:** unreachable by construction (Cargo cannot link what no manifest depends on); no production
`Cargo.toml` diff; independent dependency audit; deletable in one `rm -rf`.
**Cons:** constants are duplicated from `peroxo/src/validate.rs` (`MAX_ID_LEN`, `MAX_CONTENT_CHARS`)
rather than shared — mitigated by a digest check (§12 P2).
**Alternatives:** (a) `peroxo/src/journal_core/` behind `#[cfg(feature = "journal_core")]` — rejected:
it edits the production manifest, compiles into the production crate namespace, and one stray `mod`
line reaches the binary; (b) a git submodule or external repo — rejected: review friction with no
safety gain.
**Status:** proposed.

### 6.2 D2 — no manifest in the first slice

**Decision:** §3.2. **Pros:** no half-format; nothing to select; no rotation/sealing code paths that
could be wrong; the scanner floor is recomputed each open, so there is no stale-floor class of bug.
**Cons:** torn tail is terminal for the directory (no seal); no persisted floor, so the
"damage below the floor" rule is untestable here (I-9); a real generation cannot be produced.
**Alternatives:** minimal `GEN` descriptor — rejected: it is a manifest with one descriptor and would
have to be migrated or deleted; full manifest with snapshot fields zeroed — rejected: it would demand
snapshot/stream validation that §5.2 excludes.
**Status:** proposed.

### 6.3 D3 — two body types only (`ADMIT`, `COMPLETE`)

**Decision:** §5.2. **Pros:** `ADMIT` is the only type that reaches `MAX_FRAME` (16710), so the
largest-frame bound and the largest-payload bound are proven end-to-end; `COMPLETE` is fixed-size and
carries the four settle bits, so flags/mask handling is exercised without any state. Together they
cover both size regimes with the smallest body count. **Cons:** a segment written by the full writer
is not readable by the slice; acceptable because the slice writes only its own test segments.
**Alternatives:** envelope-only with an opaque payload — rejected: it would prove neither the
`ADMIT` field bounds nor the 16710 bound, which are the constants most likely to be wrong.
**Status:** proposed.

### 6.4 D4 — refuse on a torn tail; never seal, never truncate

**Decision:** `Journal::open` returns `Ok` only for a clean segment. A provably incomplete suffix
(`< 32` bytes at EOF, or a valid bounded header whose declared end exceeds EOF) returns
`Err(TornTail{..})`, and the caller cannot obtain an appendable `Journal`. No physical truncation, no
logical seal, no write after a torn region.
**Pros:** "append after a torn tail" is unrepresentable, not merely discouraged; I2 cannot be
violated by the slice's own code; every suffix byte is retained as evidence by construction.
**Cons:** a single torn append makes the directory append-dead until an operator supplies a fresh
directory; acceptable because the slice has no users.
**Alternatives:** `SafeOffsetTruncate` mode — rejected: RECOVERY §3 and FAILURE_MODEL §5.2 forbid
physical truncation; seal-and-rotate — rejected: needs the manifest (D2).
**Status:** proposed.

### 6.5 D5 — `payload_fingerprint` is opaque in this slice

**Decision:** the 32 bytes are carried, bounded, and CRC-protected; they are never recomputed,
compared, indexed, or interpreted. `ADMIT` semantic checks (UUIDv1 timestamp relation, dense
`stream_seq`, unique `admission_seq`, scope correctness) are **not** performed.
**Pros:** the slice cannot accidentally become the second owner of the canonical claim semantics in
`chat-service/src/queries.rs`; it cannot be read as a retention or deduplication decision (§11).
**Cons:** the slice's evidence says nothing about semantic validity of stored frames.
**Status:** proposed.

## 7. Invariants

| # | Invariant | Enforced by |
| --- | --- | --- |
| I-1 | A `Frame` value is always canonical v1 bytes, `36..=16710` long, and re-decodes to itself | private constructor + encode→decode self-check |
| I-2 | No decode allocates before magic, version, opcode, flags, reserved, `payload_len`, and header CRC pass; no allocation exceeds `MAX_FRAME_RESERVE` | decode order + allocation counter test |
| I-3 | Every length and offset addition is checked; overflow fails closed before allocation | `checked_add` on all arithmetic |
| I-4 | The only write call on the append path is `write_all` on an unbuffered `File`; no `BufWriter`, no `flush`, no `sync_data`/`sync_all` | code shape + `strace` gate (T16) |
| I-5 | `append == Ok` ⟺ every frame byte reached the kernel; `Err` leaves the frame not accepted and, for `Io`, latches `Halted` for the process lifetime | append.rs |
| I-6 | `frame_lsn` is strictly increasing and `authority_epoch` matches the segment header, on write and on read | append check + scanner check |
| I-7 | Append is reachable only on a clean segment; a torn or failed-closed segment yields no `Journal` | `open` total-or-refuse (D4) |
| I-8 | No byte is ever truncated, removed, or overwritten; file length is monotone for the process lifetime | no `set_len`, no seek-back, no `O_TRUNC` after creation |
| I-9 | Interior corruption, a full-length bad checksum, a bad header CRC, an unknown version/opcode/flag/reserved, and a valid frame after an invalid region all fail closed | strict scanner |
| I-10 | A full-length, checksum-valid frame at EOF is a complete record even if the process died mid-`write_all`; it is scanned and reported, never classified as torn | suffix classifier (checksum + declared end, not crash timing) |
| I-11 | Exactly one process appends: `&mut self`, `!Sync`, and `flock(LOCK_EX\|LOCK_NB)` on a stable regular-file inode | type + lock |
| I-12 | Scan is read-only and idempotent: repeated scans return identical reports and leave the file byte-identical | no write fd in `scan` |

## 8. Test matrix

`Oracle` is the crash oracle for T4/T5: a frame the child reported as `Appended` must be present and
valid after recovery. Frames not reported may be either absent or present-and-valid; nothing else is
permitted.

| # | Fault / history | Construction | Expected | Oracle |
| --- | --- | --- | --- | --- |
| T1 | Golden bytes | min `ADMIT` (payload 126 / frame 162 B), max `ADMIT` (payload 16674 / frame **16710** B), `COMPLETE` (payload 60 / frame 96 B) vs hex fixtures derived by hand from §5/§6 | exact byte equality both ways | n/a |
| T2 | Decoder bounds | `payload_len` 16675; `32+len+4` overflow; `content_len` 16001; id 0 and 129; attest 169; `tick_100ns` below Gregorian offset and `> 2^60-1`; `admission_seq` 0 / negative / `i64::MAX+1`; non-UTF-8 content; non-graphic id; nil UUID; `frame_version` 0/2; `payload_version` 0/2; non-zero reserved; flag bits 5..7; `ADMIT` flags ≠ 0; unclosed settle mask | distinct `DecodeError` per case, all before allocation > `MAX_FRAME_RESERVE` | n/a |
| T3 | Truncation sweep | for each T1 fixture, a file per prefix length `k ∈ [0, len]` after a valid prefix | `k` in-frame and `< 32` ⇒ `TornTail`; `32 <= k`, header valid, declared end `> k` ⇒ `TornTail`; `k == len` ⇒ clean; `safe_offset` == prior frame end in every case | every reported `Appended` frame still scans clean |
| T4 | SIGKILL during append | child opens, appends N frames reporting each, then appends a large frame while the parent kills at a seeded randomized delay; ≥ 200 runs, seeds logged | clean or `TornTail` only — never `FailClosed`; no valid frame after a torn region | all reported frames recover |
| T5 | Short write | in-crate unit test with a `Write` wrapper over the real file capping each `write(2)` at 1 byte, and a second wrapper returning `Ok(0)` after `k` bytes | 1-byte cap ⇒ `Ok`, frame complete, one logical frame on scan; `Ok(0)` ⇒ `WriteZero`, `append` errors, `Halted` latched, fresh scan sees `TornTail` at the prior `safe_offset` | oracle holds in both |
| T6 | EOF suffix | hand-built: 1..31 trailing bytes; valid header with declared end 1 byte past EOF; a 500-byte junk suffix | `TornTail{safe_offset, suffix_len}`; file length and every suffix byte unchanged; no append possible | no deleted byte |
| T7 | Full-length bad checksum | flip one payload byte (length unchanged); flip one header byte (header CRC); flip a byte in the stored payload CRC | `FailClosed` at that offset with the matching class; `open` refuses; file unmodified | n/a |
| T8 | Interior corruption | valid, valid, corrupt-header, valid; valid, junk, valid-looking-complete-frame; corrupt middle payload CRC | `FailClosed` (I2 violation), explicitly **not** `TornTail` | n/a |
| T9 | Unknown version / opcode | opcode `0x0A`, `0x7F`, `0x80`, `0xFF`; `frame_version` 2 — each in the middle **and** at EOF | `FailClosed` at both positions; never skipped, never sealed | n/a |
| T10 | Duplicate append | (a) re-supply the previous `frame_lsn`; (b) append the identical logical payload twice with successive lsns | (a) `LsnMismatch`, zero bytes written; (b) both accepted as two physical frames; scan reports 2 frames — logical dedupe is not claimed here | n/a |
| T11 | Lock ownership | second `open` on the same root; child killed while holding; `LOCK` replaced by a symlink; `LOCK` replaced by a directory | `LockHeld`; parent acquires after child death; `NotRegularFile` / `O_NOFOLLOW` refusal | n/a |
| T12 | Wrong directory | missing `SLICE1` with `seg-*` present; `MANIFEST` present; missing root | `WrongDirectory`, `WrongDirectory`, `NotInitialized`; no directory is created at runtime | no writes on error paths |
| T13 | Segment cap | append until `safe_offset + len > 64 MiB` | `SegmentFull`; `safe_offset` unchanged; cap not exceeded | n/a |
| T14 | Idempotent recovery | open→close→open; three consecutive `scan`s (hash before/after) | identical `safe_offset` and `HighWater`; file SHA-256 unchanged | n/a |
| T15 | Torn tail is terminal | after T6, attempt every public entry point that could append | no `Journal` value exists; compile-level impossibility asserted in the test | n/a |
| T16 | No fsync on the append path | `strace -f -e trace=fsync,fdatasync,write` over the T4 child loop; plus a CI grep gate for `sync_all`/`sync_data`/`flush`/`BufWriter` in `src/` | zero `fsync`/`fdatasync`; `write` calls bounded by `frame_len` | n/a |

T2/T3 are the "every truncation offset" and "invalid lengths" evidence required by roadmap Stage 1
acceptance; T4/T5 are the Stage 1 process-crash evidence. T8's floor rule is *not* testable without a
manifest (I-9) and is recorded as a deferred rule.

## 9. Exit criteria

Implementation is done when all of the following hold and are recorded in the slice's report:

| # | Criterion |
| --- | --- |
| E1 | T1–T16 pass on Linux x86_64, on a documented local filesystem (state ext4 vs overlayfs; do not extrapolate to NFS/CIFS) |
| E2 | T4 campaign: ≥ 200 seeded runs, 0 oracle violations, 0 `FailClosed` outcomes, 0 classifications outside `{clean, TornTail}` |
| E3 | T3 sweep: exhaustive per offset for three fixtures, 0 unclassified prefixes, 0 cases where a reported frame was absent |
| E4 | T16: zero `fsync`/`fdatasync` observed and the grep gate is green |
| E5 | Fuzz target (`Frame::decode`, 10 CPU-minutes, corpus committed): no panic, no abort, no allocation above `MAX_FRAME_RESERVE` |
| E6 | No `unsafe` outside `libc` FFI in `lock.rs`; FFI is the only `libc` use and is documented |
| E7 | Unreachability gates in §10 all green, including `git diff --stat` showing zero changes to production paths |
| E8 | Every deferred rule is listed with its owning document, and the constant digest is recorded |

Compilation and green unit tests are necessary, not sufficient: per the roadmap gate, an independent
reviewer must attempt a message-loss or false-completeness counterexample and record the outcome.

## 10. Unreachability from production

| Gate | Check |
| --- | --- |
| G1 | `wal-core/` is a separate crate with `publish = false`, no `[[bin]]`, no workspace membership |
| G2 | `peroxo/Cargo.toml`, `chat-service/Cargo.toml`, and all other manifests are unchanged; `cargo tree -p per_oxo -e normal,build,dev` contains no `wal-core` edge |
| G3 | `grep -rn "wal_core\|wal-core" peroxo/ chat-service/ auth-service/ user-service/` returns nothing |
| G4 | `peroxo/src/{main,startup,state}.rs` are byte-identical to `848c4ca`; no feature flag is added anywhere in `peroxo/Cargo.toml` |
| G5 | The slice is built and tested in its own CI job; no other job depends on it |
| G6 | Runtime misdirection: `open` refuses a directory containing `MANIFEST`; production recovery treats a slice directory as `NotInitialized` (no manifest) and fails closed |
| G7 | Data posture: fixtures only, no production message content, never pointed at the production data directory |

G6 is the only runtime guard and the only one that matters at 3 a.m.; G1–G5 make the guard unlikely
to be needed.

## 11. Why this does not pre-empt the identity or retention decision

The un-made decisions are `IDENTITY_AND_DEDUPLICATION.md` §3/§6 (retention, exact-scope states,
dedup) and the privacy/erasure decision referenced by IMPLEMENTATION_ROADMAP Stage 6. The slice is
insulated from each by a structural gap, not a promise:

| Open decision | Structural gap in this slice |
| --- | --- |
| Indefinite retention vs bounded retention; erasure/export policy | The slice never deletes a byte (I-8), so it fixes no retention horizon. A future policy applies to a segment it wrote without rewriting any frame. |
| Identity states (`Pending`…`IdentityOnly`), `BindingOnly` import semantics | `IDENTITY` is `UnsupportedInSlice`; no state enum exists in the crate. |
| Deduplication (`admission_seq` uniqueness, dense `stream_seq`, exact-scope equality) | Not checked anywhere; `admission_seq`/`stream_seq` are opaque positive `i64` fields (D5). |
| Fingerprint semantics and the canonical claim owner | `payload_fingerprint` is stored as 32 opaque bytes and never recomputed (D5); `chat-service/src/queries.rs` remains the only owner. |
| Stream/key derivation, backend UUID mapping, per-stream heads | `STREAM` is `UnsupportedInSlice`; no key derivation code exists. |
| Sync publication, cursors, `READY`/`PUBLISHED` ordering | Absent; the settle bits are validated only for closedness, never for state. |
| Lifecycle: manifest selection, rotation, seal, retirement | No manifest, no rotation, no seal (D2, D4). |

The consequence to state plainly: because the slice stores **opaque canonical bytes of already-frozen
format sections**, any later retention or identity policy can be implemented over its output. Nothing
in this slice has to be undone to decide them.

Data-handling caveat, stated because the privacy decision is unmade: the slice *can* physically store
`ADMIT` content up to 16000 bytes. It is therefore restricted to synthetic fixture data, and G1–G7
are the enforcement. If a reviewer wants a hard guarantee rather than a procedural one, the cheapest
addition is a `Frame` provenance flag that refuses non-fixture content — **not proposed here**
because it adds an API concept the real slice would drop.

## 12. Evidence that authorizes the next slice

A review packet, not a green build:

| # | Artefact |
| --- | --- |
| P1 | E1–E8 results with command lines, seeds, and the crash-campaign log |
| P2 | Constant digest: SHA-256 of `consts.rs` plus the RECORD_FORMAT §7 table it mirrors, so drift is detectable without reading code |
| P3 | Deviation log: every place the slice is stricter or narrower than the four contracts, each dispositioned as *fix*, *defer with owner*, or *contract amendment requested*. T8 (no floor), D4 (no seal), §5.2 (unimplemented opcodes), and the unchecked `created_at_ms`/`tick_100ns` relation must appear in it. |
| P4 | The two §5.3 ratifications (`FIRST_FRAME_LSN = 1`, `SLICE1` marker) accepted, replaced, or dropped |
| P5 | A written list of failure modes the next slice introduces that this one cannot have exercised: `MANIFEST` rename commit, `EXDEV`, sealed-descriptor digest mismatch, repeated-kill rotation matrix, seal-then-crash, `POISON` across restart, locator revalidation |
| P6 | Confirmation that no code in the tree reads or compares `payload_fingerprint`, and that no identity/retention decision was made incidentally |
| P7 | The independent reviewer's counterexample attempt and its resolution |

Authorized next slice, if and only if P1–P7 are accepted: **manifest + rotation + tail seal +
`POISON` interlock, still isolated, still with no actor integration** (the part of RECOVERY §1.4–§3
that D2/D4 excluded). That slice is what makes a torn tail legally continueable and gives the scanner
a persisted floor.

**Not authorized by this packet:** logical recovery of `ADMIT`/`COMPLETE` state, identity retention,
sync, migration, compaction, production enablement. Each keeps its own gate; the identity/retention
gate additionally requires the `IDENTITY_AND_DEDUPLICATION` §6 and Stage 6 privacy decisions, which
this slice deliberately left untouched.

## 13. Open review questions

1. Accept `FIRST_FRAME_LSN = 1` and the `SLICE1` interlock marker as slice-local, or fold both into
   RECORD_FORMAT as v1 constants before coding?
2. Is `ADMIT` encoding in scope before the fingerprint owner is frozen (D5), or should slice 1 ship
   `COMPLETE` plus a fixed-size synthetic body only — accepting that the 16710 bound then stays
   unproven?
3. Is a torn-tail-terminal directory (D4) acceptable for the whole slice, or must a test-only
   "fresh generation" helper exist so crash campaigns can continue without operator intervention?
4. Does refusing `UnsupportedInSlice` opcodes risk the slice silently becoming a de-facto format
   authority, and should the error message instead name the owning document and section?
