# WAL Failure Model — Process-Only Crash Scope

**Status:** architecture contract; draft for adversarial storage review. No WAL implementation, production code, configuration, schema, benchmark, or script is added by this document.
**Failure scope:** one process dies by `SIGKILL` or Rust panic/abort; the filesystem and kernel remain the same and retain their state. Power loss, kernel panic, disk loss, filesystem corruption, NFS/CIFS server loss, and host/VM loss are **excluded**.
**WAL ownership:** the gateway process owns one dedicated blocking writer and its retained local directory; chat-service is the asynchronous persistence peer.
**Alignment:** `Accepted` here is the external name for the architecture documents’ `LocallyAccepted`/writer `Appended` state; byte-level framing and version values are owned by `RECORD_FORMAT.md`, not this document.

## 0. Shared decisions (lead summary)

1. **Admission is a complete kernel write, not a per-message fsync.** A record is accepted iff a single unbuffered `std::fs::File::write_all` of the complete frame returns `Ok(())` with every frame byte accepted by `write(2)`. Userspace `flush` is not an admission boundary; `BufWriter` must not sit on this path.
2. **Mode R is the required contract; sync modes are opt-in and not implemented.** Mode R performs **no** `fdatasync`/`fsync` before ack and makes no power-loss claim. `Durable`/`DurableNamespace` are future, separately approved modes; do not make `fdatasync` mandatory by accident, and do not shift power-failure scope into the baseline.
3. **Dedicated writer: full payload before ANY live/Accepted.** One dedicated writer owns appends and serializes records. It writes the complete frame to the WAL and `write_all` returns `Ok` before the gateway emits any live frame or any sender-visible `Accepted`/`LocallyAccepted` event. No “live first, persist later” on this path.
4. **Finish normal short writes; fail-stop on append failure.** A positive short write is normal: `write_all` continues the same frame while exclusive ownership prevents interleaving. Linux `EINTR` retries that syscall. If `write_all` returns an error (including `WriteZero`), do not retry the frame, append a later frame or append a completion; latch closed and recover the suffix explicitly.
5. **Immediate sticky latch on observed I/O errors.** A delayed `ENOSPC`, `EDQUOT`, or `EIO` observed at a later `write`, `fsync`/`fdatasync`, or `close` latches the log immediately: no further appends, no success acks, no tail repair while latched, no retry that treats the same state as success. Halt and preserve every segment. A poison marker is best-effort; a failing filesystem cannot guarantee it, so an operator-enforced restart interlock and verification are required. Do not claim every delayed error is inferable from bytes after restart.
6. **Late `EIO`/disk failure needs a recoverability qualification.** It belongs to the stronger invariant only if “the same filesystem remains recoverable” can be established. If it cannot, the contract halts, preserves all segments, and makes **no software-repair claim**. Checksums detect; they do not repair accepted corruption.
7. **Tail-only repair is sealing, narrowly defined.** A **provably incomplete final-active EOF tail** may be sealed at the manifest-recorded `safe_offset` for that `(generation_id, segment_ordinal)`; sealing is logical, retains every suffix byte, and starts a new segment. A full-length record with a checksum mismatch, a header CRC/checksum mismatch, a complete-frame checksum mismatch, or an unknown version/opcode/record type/flag/reserved field **fails closed and needs an operator**; never remove or silently seal over acknowledged data. Interior corruption always fails closed.
8. **Single writer, separate directories:** `O_APPEND` is atomic per `write(2)`, not per multi-write record; the dedicated writer’s serialization—not `O_APPEND`—ensures no other record interleaves until the current record is complete. `flock` is advisory and local; a directory lock is not a global fence. Never share a WAL directory between live writers.
9. **No page-cache overclaim:** in the process-only model, `Accepted` means “visible to a replacement process on the same kernel”. It does not mean writeback, stable storage, or power-loss durability. Metadata, volume, and container-lock preconditions are explicit in §6.1.
10. **Retirement is generation replacement, not checkpoint deletion.** The gateway is the sole WAL owner; old segments are unlinked only after a complete replacement generation is verified and selected and contains every locally retained exact identity, pending payload, quarantine record, and counter/clock/publication state. The `LOCK` inode is stable at the retained root. No simpler checkpoint/segment deletion path and no operator discard of accepted payload/bindings.
11. **Sync and reclamation boundary.** `admission_seq` is global internal order; sync uses a dense per-stream `stream_seq` and per-stream heads, with no global publication prefix. Under the selected P2 publisher, dense projection rows are written in order and all quorum-acknowledged before the per-stream head CAS; reclamation requires bits 0-1 and `stream_seq <= last_published_seq`. None of these sequences/cursors is a WAL byte offset or a seal/retirement authority.

## 1. Terms and ownership

| Term | Meaning |
| --- | --- |
| Frame / record | One self-contained append unit: magic, version, length, payload, checksum, optional trailer. A complete record is not merely a valid header. |
| `Accepted` (`LocallyAccepted`) | `write_all` returned `Ok`; all bytes reached the kernel interface. Equivalent to the architecture documents’ `LocallyAccepted`/writer `Appended` state. |
| `Acknowledged` | A sender ack was emitted after `Accepted` (Mode R) or after sync success (future Mode D/D+). Acks are never emitted before the full frame is written. |
| `safe_offset` | The manifest-recorded end of the highest header-trusted complete frame in the selected generation's last segment, scoped to `(generation_id, segment_ordinal)`. Never a global offset, admission/stream sequence, recipient cursor/receipt, or sync token. No seal may cross below it. |
| Dedicated writer | The single task/actor that owns the append fd and serializes records. It writes the full payload before any live frame or `Accepted`/`LocallyAccepted` event. |
| Manifest / checkpoint | Verified generation state containing every locally retained exact identity binding, every pending payload, every quarantine record, completion/publication obligations, counters, clock high-water, and the manifest selector. Segment boundaries alone do not authorize retirement. Installation and selection follow `RECOVERY_AND_RECLAMATION.md`; Mode R means process-recoverable, not power durable. |
| Sender | Producer that owns the admission key, the append request, and the sender ack. States: `pending → appended → acknowledged`, or `failed/halted`. |
| Recipient | Consumer that owns apply/dedupe state and the persisted display cursor/receipt; neither is a WAL byte offset or seal authority. States: `unseen → delivered → applied → cursor_persisted`. |
| WAL owner | The gateway process's dedicated writer plus its recovery path; it owns the append offset, poison latch, manifest `safe_offset`, and generation/segment lifecycle. chat-service is a persistence peer and never opens the WAL. |
| Operator | Investigates invariant failures and repairs from verified evidence; cannot discard accepted payloads or bindings to bypass this contract. |

A sender ack is **not** recipient delivery or application. Exactly-once delivery is not claimed; at-least-once replay plus idempotence by stable record id/client key is the contract.

### 1.1 Sync and reclamation boundary

- **Two logical sequences, no global prefix.** `admission_seq` is global internal recovery/dispatch order. Sync uses a dense `stream_seq` per typed stream and per-stream heads; there is no global publication prefix and no global `sync_state`.
- **Ordered batch before head; prefix before removal.** The sole publisher writes a dense projection batch in `stream_seq` order, waits for every row to be quorum-acknowledged, then advances that stream's head with a conditional CAS at the verified prior head. Payload removal requires bits 0-1 and `stream_seq <= last_published_seq`, not a database row write or live frame alone. Exact steps are in `SYNC_DESIGN.md` and `RECOVERY_AND_RECLAMATION.md`.
- **No cursor is a WAL offset.** Recipient receipts, read cursors, `admission_seq`, `stream_seq`, and sync tokens never authorize sealing, physical offsets, or generation retirement.

## 2. Exact acceptance boundary

1. The append file is opened as a raw `File` (no `BufWriter`). `File::write_all` calls `write(2)` until every byte is accepted or a non-`Interrupted` error occurs. On Linux a short positive count is a normal partial write; `write_all` continues. `EINTR` is retried by `write_all`; Linux documents `EINTR` only when no bytes were written for that call. On the append path, only a `write_all` error latches; a positive short write is not an error.
2. A **complete kernel write** is `write_all` returning `Ok(())`: all frame bytes were accepted by the kernel. It does not mean the bytes were written to the storage device. `write(2)` says a successful return gives no guarantee of disk commitment, and errors may be delayed until a later `write`, `fsync`, or `close`.
3. A crash during `write_all` generally leaves a prefix. That prefix is **not necessarily structurally incomplete**: if every byte of the frame reached the kernel, it can be full-length and checksum-valid. A full-length, checksum-valid frame is a complete record: recovery replays it (it may be unacknowledged) and must not seal over it as “torn”.
4. `BufWriter` is forbidden on the acceptance path. `BufWriter::write_all` may return `Ok` with bytes still in userspace; `BufWriter::flush` only pushes them to the inner writer; `Drop` attempts a flush but **ignores its errors**. A panic/SIGKILL can therefore lose buffered bytes after an apparent “write”. `File::flush`/`Write::flush` is not a sync and is not a durability boundary.
5. If `write_all` fails after a prefix, the record is **not accepted**. The writer must not know or reuse the partial offset; recovery determines the torn prefix structurally. `Ok(0)` on a non-empty buffer becomes `WriteZero` and is a failure. A positive short write itself is normal and does not latch; only the returned `write_all` error does.
6. One record per append, ideally one `write(2)` call. `write_all` may issue several writes; a crash between them leaves a prefix. The dedicated writer’s serialization—not `O_APPEND`—is what makes a record all-or-nothing for recovery.

## 3. Recovery-only vs future durable modes

**The baseline is one complete kernel write per record, not a per-record fsync.** Mode R is the only required process-only contract. It performs no sync before ack; any delayed sync/writeback error is necessarily observed after that record's ack and cannot be “detected before ack”. **Mode D/D+ are future, opt-in stronger contracts.** Only when a future Mode D is explicitly approved is sync-before-ack mandatory, and only then can a sync error be detected before ack.

**Terminology rule:** “fsynced locally” must not describe Mode R. No per-message fsync is selected by this contract.

**Ordering invariant O1 (application-enforced):** the dedicated writer appends the complete frame to the WAL and gets `write_all == Ok` **before** any live frame is emitted to a recipient and **before** any sender-visible `Accepted`/`LocallyAccepted` event. The WAL cannot enforce this by itself; the gateway must not run a “deliver live, persist asynchronously” path for records covered by this contract. A live-first path makes the recipient’s copy the only copy and is a protocol violation.

| Mode | Admission before ack | Promise | Not promised |
| --- | --- | --- | --- |
| **R — recoverability (required baseline)** | `File::write_all(frame) == Ok` | A complete frame is visible to a replacement process on the same kernel after SIGKILL/panic and can be replayed. A structurally incomplete suffix can be sealed by tail repair (logical; bytes retained). | Writeback, stable storage, power-loss survival, directory-entry survival across system crash. |
| **D — durable file (future; not implemented)** | `write_all` + `fdatasync(file)` or `fsync(file) == Ok` | File content, plus metadata required to retrieve it (including size where applicable), is stable across system crash. | Directory-entry durability for a new/renamed name. |
| **D+ — durable namespace (future; not implemented)** | Mode D + `fsync(parent_dir)` after create/rename/link/unlink | The name itself is stable across system crash. | Anything outside the stated directory/file. |

Only Mode R is selected in this phase; D/D+ are future and not implemented.

`File::sync_data` is the `fdatasync`-like operation; it may skip metadata not needed for retrieval and may be implemented as `sync_all` on some platforms. `File::sync_all` is the `fsync`-like operation. `fsync(file)` does **not** flush the containing directory entry; an explicit directory `fsync` is required for D+.

Ack classes:

| Ack | Precondition | States |
| --- | --- | --- |
| `Rejected` | Pre-append validation/capacity rejection; no I/O error or ambiguous append | Safe to retry under the stated typed reason; no locally accepted message exists. |
| `Accepted` | Full `write_all` Ok (Mode R) | Recoverable across process death, not durable. A later writeback error invalidates the durability implication, not the existence of the ack. |
| `Durable` | Full `write_all` + successful `fdatasync`/`fsync` (Mode D, future; not implemented) | File-content durability; namespace only if D+. |
| `Halted` | Poison/fail-closed latch | Outcome unknown; do not retry in place; recovery/operator required. |

## 4. Delayed writeback errors: latch, qualify, halt, preserve

`ENOSPC`, `EDQUOT`, and `EIO` may be reported after `write_all` returned `Ok`, at a later `write`, `fsync`/`fdatasync`, or `close`. Linux writeback errors since 4.13 are promised to be reportable by subsequent writes and by `fsync`; local filesystems may report them to all file descriptors open on the file, while NFS is more precise and has different failure timing.

- **Immediate fail-closed latch.** Any append/sync/close/writeback error transitions `CLEAN → POISONED` immediately. Do not continue other records or treat a later success as clearing it. The latch is sticky for the process lifetime. Persist an error marker if possible, but a failing filesystem cannot guarantee that marker; an observed storage incident also requires an operator-enforced restart interlock and verification. Do not claim every delayed error is inferable from bytes after restart.
- **Mode R has no pre-ack sync check.** Because Mode R does not sync before ack, a delayed error for a given record is necessarily observed after that record's ack. Do not describe it as a pre-ack durability check. Only a future opt-in Mode D can turn a sync error into “no ack”.
- **Qualify `EIO`/disk failure.** A late `EIO` after kernel acceptance is not covered by the stronger durable invariant merely because the bytes were accepted. It is in scope only if the same filesystem remains recoverable. `EIO` or disk failure outside that intact-filesystem assumption is out of scope for the durable claim; `ENOSPC`/`EDQUOT` with an otherwise intact filesystem may be recoverable after operator remediation.
- **No software-repair claim.** Checksums detect corruption; they do not repair accepted corruption. For `ENOSPC`/`EDQUOT` with an intact filesystem, an operator may remediate; after a clean recovery, automatic action is still limited to sealing a provably incomplete final-active suffix at the manifest-recorded `safe_offset` for that `(generation_id, segment_ordinal)`, retaining every byte. For `EIO` without a recoverability qualification, the contract only halts and preserves; restore from a known-good source. Never claim software repaired the accepted log.
- **Halt and preserve every segment.** Stop admission, fail readiness, surface `Halted`/outcome-unknown to the sender, and do not overwrite, rewrite, delete, or append after the error. Preserve all segments and checkpoint material for diagnosis.
- **Unresolved cache assumption:** after a writeback error, do not assume the page cache still holds readable, complete bytes or that the file size is unchanged. Filesystem behaviour varies. Recovery may read and verify, but a clean checksum is required before reuse; otherwise operator action.

A preflight capacity rejection before an append is a clean retryable rejection. An actual
`ENOSPC`/`EDQUOT` write error latches closed even if that syscall accepted zero bytes: it is not
permission to retry the frame in place. The log may have a prefix from an earlier syscall.

## 5. Torn-tail and corruption policy

**Terminology:** where another draft says “truncatable”, this document means the logical seal defined by `RECOVERY_AND_RECLAMATION.md`; no physical truncation occurs. Exact byte layout, CRC coverage, and constants are owned by `RECORD_FORMAT.md`; this section states the recovery-facing rules.

Three invariants make the repair boundary sound:

- **O1 — full payload before ANY live/Accepted.** The dedicated writer completes the WAL append before live delivery or any sender-visible `Accepted`/`LocallyAccepted` event. This is application-enforced and is not detectable by the WAL alone.
- **I1 — no ack before completeness.** A sender ack is emitted only after the full frame `write_all` returned `Ok` (and sync, in future D/D+). Therefore an acknowledged frame is complete.
- **I2 — no record after a failed append.** After a `write_all` error on a frame, the writer appends nothing else to that log, including a completion trailer for the failed record or a later record. A positive short write before completion is normal and is continued by `write_all`; it does not itself trigger I2. Therefore a torn/invalid region is necessarily a suffix.

Rules:

1. Validate exact framing before trusting a length: the fixed 32-byte frame header (magic, `frame_version`, type/opcode, flags, `payload_len`, epoch, `frame_lsn`, header CRC over bytes 0..27), `payload_len <= 16674` checked before allocation, checked `32 + payload_len + 4 <= 16710`, the declared end within EOF, the payload CRC over exactly `payload_len` bytes, and the 4-byte trailer. Only fewer than 32 bytes at the verified final boundary, or a valid bounded header whose declared end exceeds EOF, is an incomplete-tail candidate. Header CRC failure with at least 32 bytes present, unknown frame/payload version, unknown opcode/record type/flag, non-zero reserved fields, or out-of-range length fails closed even if the claimed body extends past EOF; never skip an unknown record type. A valid complete frame advances the scan's `safe_offset`; the manifest records it at checkpoint.
2. **Automatic tail repair is sealing, not physical truncation.** Only a provably incomplete final-active EOF suffix may be sealed at the manifest-recorded `safe_offset` for that `(generation_id, segment_ordinal)`, starting at a record boundary. Retain every suffix byte, record the seal boundary in the selected manifest (`safe_offset`), and start a new segment; the torn frame consumes no committed `admission_seq`/`frame_lsn`. A full-length frame is never “provably incomplete”. Only the active last segment is eligible; sealed/older segments are read-only and any damage there fails closed. No interior repair.
3. If bytes that parse as a complete later record follow an invalid/incomplete region, I2 has been violated (second writer, bug, or external modification). Fail closed; do not seal or remove.
4. **A full-length record at the tail with a checksum mismatch is not a torn tail and is not presumed unacknowledged.** It may be an acknowledged record corrupted in place; a checksum failure is not proof of a torn write. Fail closed; no sealing or removal; operator. Likewise, a header CRC/checksum mismatch or a complete-frame checksum mismatch fails closed.
5. An unknown version, opcode/record type, flag bit, or non-zero reserved field fails closed at any position and is never skipped or sealed over, even at the tail. A newer format may define length/completion/checksum differently; removing it could destroy acknowledged data. Forward compatibility must be explicit, not inferred.
6. Checksums detect, but do not repair. A checksum can validate a fully present frame; it cannot prove the frame was not torn if a suffix happens to form a valid-looking record. The structural, version, and `safe_offset` rules—not the checksum alone—govern the tail. A later passing checksum does not repair accepted corruption.
7. A crash during `write_all` can leave either (a) a structurally incomplete prefix, or (b) a full-length valid frame. Case (a) is a candidate for final-active-tail sealing; case (b) is a complete record and must be replayed, not sealed over. The distinction is structural completeness plus checksum, not the mere fact that the process crashed.
8. Recovery is idempotent: a crash during recovery re-runs the same scan; sealing is monotonic, retains evidence, and never resurrects or physically removes bytes.
9. A manifest `safe_offset` is generation/segment-relative and is a floor: damage below it fails closed. No sender or recipient cursor/receipt is converted into a physical offset or seal authority. Even without a separate acknowledgement ledger, O1/I1/I2 and verified frame boundaries prevent treating an accepted complete frame as an incomplete suffix under the intact-filesystem assumption. Corruption outside that assumption is detected and fails closed, not repaired by guessing which frames were acknowledged.
10. A segment that was not freshly zeroed/append-only, or that contains stale bytes beyond the logical end, violates the torn-tail assumptions. Do not preallocate with stale data; do not reuse a segment.
11. After sealing, appends resume only in a fresh segment created under the namespace rules in §6; do not append after a sealed/poisoned tail.
12. Only the final active segment may be sealed automatically. If the manifest/namespace indicates the tail is in a retired or non-active segment, fail closed.

## 6. Namespace, locks, checkpoints, and pre-existing paths

- **Process crash vs system crash.** New files, `rename`, `link`, and `unlink` change the VFS namespace in kernel memory; after a process crash on the same kernel they are immediately visible to a replacement process. Across a system crash they may be lost or reordered. `rename` atomically replaces a name (readers see old or new, not a missing target), and `unlink` removes a name, but neither operation is durable without a parent-directory `fsync`. `fsync(file)` does not flush the directory entry.
- **`rename`, `link`, `unlink`.** `rename` atomically replaces within one mounted filesystem; cross-filesystem moves fail with `EXDEV` and must not fall back to copy+delete. `link` never overwrites and returns `EEXIST`; treat that as contention/duplicate, not success. `unlink` removes the name; an open fd keeps the inode until close, and on NFS an unlink can behave unexpectedly. None of these makes a multi-record sequence atomic.
- **`O_APPEND` is not a multi-write transaction.** `O_APPEND` positions each `write(2)` at EOF atomically, so concurrent writers cannot overlap within one `write`. It does not make `write_all`’s multiple writes atomic and cannot protect against a second writer. With **one dedicated writer** that appends records serially and does not begin the next record until the current one is complete, no other **record** interleaves even if `write_all` issues multiple syscalls; that is the writer’s serialization, not an `O_APPEND` guarantee.
- **`flock` and directory locks are not global fences.** `flock` is advisory, attached to the open file description, and released when all such descriptors close/process exits. A lock on the directory or a lock file does not stop a non-cooperating process, does not span separate directories, separate volumes, or hosts, and has different semantics on NFS/CIFS. Two containers that actually open the same inode may conflict, but that is a cooperative guard only; a container that ignores the lock, uses another directory/inode, or mounts a different volume is not fenced. Deployment must enforce one writer and separate directories.
- **Conservative checkpoint/retirement.** `Sealed` permits payload removal, never deletion of the exact identity binding. Old segments may be unlinked only after a complete replacement generation contains every locally retained exact identity, every pending payload, every quarantine record, and all counter/clock/publication state; it is verified, selected by an atomic same-filesystem manifest replacement, and proven to cover all of them. Quiesce or invalidate/re-resolve generation-bound readers/descriptors before deletion. Exact steps belong to `RECOVERY_AND_RECLAMATION.md`; do not add a second segment-deletion shortcut based only on `safe_offset` or completion counters.
- **Stable lock inode.** The `LOCK` file is at the retained root, outside replaceable generations. Open with `O_CLOEXEC`/`O_NOFOLLOW`, verify a regular file, hold the descriptor for the process lifetime, and never unlink/recreate or inherit it during compaction. Replacing the locked inode would let another process lock a different file at the same name.
- **Pre-existing paths.** The data directory is operator-provisioned, owned by the service identity, not world-writable, and is not created at runtime. Open with no-follow/`O_NOFOLLOW` and verify a regular file; if the expected path is missing, the wrong type, a symlink, or unexpectedly linked, fail closed rather than silently creating over it. A new segment is created with exclusive/no-overwrite semantics; a pre-existing target is not overwritten. Assume no external truncation, no second writer, and no stale preallocated bytes.

### 6.1 Metadata, volume, and container-lock preconditions

- **Metadata:** one regular file per segment; no symlink components for the final path; stable device/inode identity; expected owner/mode; expected link count; atomic `rename`/`link`/`unlink` within one mounted filesystem; parent-directory `fsync`; manifest/snapshot header/trailer CRC and exact lengths; stable `LOCK` inode at the retained root; no stale preallocation; buffered regular-file I/O (no `O_DIRECT`); no reuse of a segment.
- **Volume:** all segments, the manifest/snapshot, and the lock live on one volume mounted at the configured data path; no cross-device `rename`/`link`; the volume survives container recreation; ownership maps to the runtime service identity (for example uid/gid `10001:10001`) and is verified after restore; the volume is not the container’s writable layer; space/quota headroom and inode headroom are monitored; the mount type and filesystem are known and covered by the assumptions in §8.
- **Container lock:** exactly one container/process may write a given WAL directory. A volume may host multiple directories only if each is isolated and deployment enforces one writer per directory. Orchestration must enforce a single replica per directory; `restart: unless-stopped` must not be allowed to create a second writer on the same directory; readiness must fail on lock contention. A lock inside the container is only a cooperative guard: it cannot stop another container that ignores it, uses a different directory/inode, mounts a different volume, or runs on another host. Even when containers share the same lock inode, the guard remains advisory. Separate directories per writer are mandatory; a directory lock is not a global fence.
- **Manifest is the sole selector.** A missing manifest fails closed unconditionally at ordinary boot, even in an empty directory; only an explicit offline init/import-complete procedure may create the first manifest. Missing with any data file fails closed and preserves. A corrupt or mismatched manifest fails closed and is preserved; never fall back to `MANIFEST.tmp`, `MANIFEST.prev`, newest mtime, or highest name. With a valid manifest, scan listed segments only. A listed but missing/mismatched segment fails closed; an unlisted orphan may be deleted only after a valid manifest exists and the file is proven unreferenced. No retirement or deletion shortcut.

## 7. Failure matrix

`S` = sender state, `R` = recipient state, `W` = WAL/disk/namespace state. “Owner” is the component that must act. Assumptions not repeated in every row are in §8.

| # | Injection point | Owner | Sender state | Recipient state | WAL / namespace state | Contract action |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | Clean append; full `write_all` Ok; no sync; no crash | WAL | `acknowledged` (Accepted) | cursor advanced after apply | full frame in page cache; same-kernel visible | Continue; replay only after restart. No disk-durability claim, no per-message fsync. |
| 2 | `SIGKILL` during `write_all`; structural prefix | WAL | `appended` not acknowledged | unchanged | structurally incomplete suffix at EOF | On restart, seal only this final-active suffix at the manifest `safe_offset` for that generation/segment; retain bytes, start a new segment, rerun. Never append after it. |
| 3 | `SIGKILL` after the last `write(2)` accepts all bytes but before `write_all` returns | WAL | no ack; outcome unknown | unchanged (O1: live not yet emitted) | full-length, checksum-valid record at EOF | Treat as a complete unacknowledged record; replay it; do **not** seal over it as torn. |
| 4 | Live frame emitted before full WAL append / `Accepted` | Sender | no valid `Accepted`; O1 violated | may hold the only copy | WAL has no record or a partial record | Protocol violation of O1. Stop and fail closed; do not emit `Accepted`; reconcile only under explicit operator control; never discard an accepted payload/binding or claim the live-first copy durable. |
| 5 | Positive short write is normal; then `ENOSPC` mid-frame; process lives | WAL | `failed`, no ack | unchanged | partial prefix; no later record | The short write itself is not a failure; the `write_all` `ENOSPC` error latches `POISONED`; do not retry the remainder; halt; preserve; recovery/operator. |
| 6 | `write_all` Ok, then panic before sender ack | Sender | no ack; local state lost | may have received live frame | complete frame in page cache | Recovery replays; duplicate possible; dedupe by stable id. Direct `File` write avoids `BufWriter` loss. |
| 7 | `write_all` Ok, Accepted ack, then `SIGKILL` | WAL | `acknowledged` (Accepted) | cursor may be behind | complete frame; same-kernel visible | Replay; at-least-once. Accepted is recoverable, not durable. |
| 8 | Future Mode D: `write_all` Ok, `fdatasync` Ok, Durable ack, then `SIGKILL` | WAL | `acknowledged` (Durable) | cursor behind | file data/size synced; existing path | Replay; file-content durability would hold in future Mode D. Namespace unchanged. |
| 9 | New segment created, record accepted, `SIGKILL` before directory `fsync` | WAL | `acknowledged` (Accepted) | behind | new name visible same kernel; not system-crash durable | Process-only restart sees it. Future D+ would `fsync` the parent before ack. |
| 10 | `rename(temp→final)` succeeds, `SIGKILL` before directory `fsync` | WAL | `acknowledged` if ack followed rename | behind | final name visible same kernel; atomic replacement | Restart sees final name. Future D+ requires parent `fsync`. |
| 11 | Segment unlinked/retired before a complete replacement generation is verified/selected; process kill vs power loss | WAL | earlier `accepted`/`acknowledged` | unaffected by WAL offset | old files may remain; selected generation may be incomplete; power loss can resurrect old names | Unlink only after the selected manifest proves **all** exact identities, pending payloads, quarantine records, and counter/clock/publication state. Recovery tolerates old files; a required missing/mismatched file fails closed. No shortcut from `safe_offset` or completion counters. |
| 12 | Delayed `ENOSPC` at `fsync` after Accepted ack | WAL | `acknowledged` (Accepted), then `Halted` | may have applied live copy | frame in cache; disk state unknown; error may repeat on later write/fsync | Immediate `POISONED` latch; no append/ack/seal; halt and preserve. Operator may remediate and verify; no silent repair. |
| 13 | Delayed `EIO` at `fsync` after Accepted ack | WAL | `acknowledged` (Accepted), then `Halted` | may have applied | EIO may relate to earlier writes or another fd | Immediate `POISONED` latch; halt and preserve **all** segments. If “same filesystem remains recoverable” is not established, outside the strong invariant; no software-repair claim. |
| 14 | Delayed `EDQUOT` at `close` after Accepted ack | WAL | `acknowledged` (Accepted), then `Halted` | unchanged/behind | close reports quota failure; data may be pending | Immediate `POISONED` latch; never retry `close`; halt and preserve; operator remediation/verify. |
| 15 | Future Mode D: `fsync` returns `EIO` after a Durable ack (out-of-model physical) | Operator | `acknowledged` (Durable) | may have applied | earlier `fsync` was Ok; later anomaly | Halt, preserve all segments, operator. Do not claim repair; do not rewrite in place. |
| 16 | `EINTR` before any frame byte; `write_all` retries | WAL | `pending` | unchanged | clean boundary | Continue; if killed before retry, no bytes were written. Linux guarantees `EINTR` only before data. |
| 17 | Recipient applies a record, then panics before persisting its cursor | Recipient | `acknowledged` (Accepted; future Durable) | `applied`, cursor old | complete frame; cursor behind | Replay duplicate; recipient dedupes by stable id. At-least-once. |
| 18 | Recipient persists display cursor/receipt, then the WAL has a torn final-active tail | WAL | `accepted`/`acknowledged` | `cursor_persisted` (display only) | provably incomplete suffix independent of the cursor | The recipient cursor is **not** a WAL offset and cannot authorize sealing. The WAL independently seals only a provably incomplete final-active suffix at the manifest `safe_offset` for that generation/segment; replay from WAL records, not the cursor. |
| 19 | Full-length record at tail with checksum mismatch (all bytes present) | Operator | possibly `acknowledged` | possibly not applied | complete-sized frame; bad checksum | `FAIL_CLOSED`; do not seal or remove; preserve evidence; operator. Cannot assume torn or unacknowledged. |
| 20 | Header CRC/checksum mismatch at tail | Operator | earlier acks may exist | behind | header present but fails its own CRC/checksum | `FAIL_CLOSED`; do not seal or remove; operator. The header is not trustworthy enough to declare the tail incomplete. |
| 21 | Interior anomaly: invalid/incomplete region followed by a complete later frame, or middle checksum failure | Operator | earlier acks exist | cursor somewhere | not a suffix | `FAIL_CLOSED`; never seal or remove. I2 violated; preserve evidence and repair/restore. |
| 22 | Unknown version/opcode/record type/flag/reserved field at the tail | Operator | earlier acks may exist | behind | header/frame with unknown format | `FAIL_CLOSED`; never skip or seal over it, even at tail. Unknown length/completion rules may be accepted data. |
| 23 | Two cooperating processes; exclusive nonblocking `flock` (`LOCK_EX` + `LOCK_NB`) on the same lock file; second starts | Sender | second fails before append | unchanged | no interleave | Second exits/logs; single writer. `flock` is advisory and local, not global authority. |
| 24 | Non-cooperating second writer, or two writers in separate dirs; `O_APPEND` interleaves records | Operator | both may believe they own the log | may read interleaved frames | invalid frame sequence; per-`write` atomicity only | `FAIL_CLOSED` on parse; separate directories required; stop both and repair. `O_APPEND` is not a multi-write transaction. |
| 25 | Container/orchestrator starts a second writer on the same WAL directory/inode; in-container lock is not a global fence | Operator | both may ack | may read interleaved frames | invalid frame sequence; duplicate writers | `FAIL_CLOSED`; enforce one writer per WAL directory; a directory lock does not fence another mount/path/host/volume. |
| 26 | Pre-existing WAL path missing, wrong type, symlink, or unexpected link at startup | Operator | startup | n/a | path untrusted | `FAIL_CLOSED`; no runtime directory creation; open no-follow and verify regular file; provision/fix. |
| 27 | `SIGKILL` during recovery tail sealing | WAL | n/a | cursor unchanged | sealing may be complete, partial, or not started | Rerun recovery idempotently; re-scan; seal only at the manifest `safe_offset` for that generation/segment; retain bytes; verify before append. |
| 28 | `Ok(0)`/`WriteZero` mid-frame | WAL | `failed`, no ack | unchanged | possible partial prefix | `POISONED`/torn; latch; do not retry remainder; recovery/operator. |
| 29 | Manifest missing/corrupt/mismatched at startup (ordinary boot never auto-initializes) | Operator | startup | n/a | selector untrusted; old files may exist | `FAIL_CLOSED`; only an explicit offline init may create the first manifest; preserve; never choose temp/prev/newest/mtime/name; no fallback. |

## 8. Unresolved physical-I/O assumptions

These are assumptions the contract depends on; they are not proven by the process-only model and must be re-evaluated for the actual filesystem/device.

1. **Same-kernel page cache is stable.** A full `write_all` is assumed readable by a replacement process on the same kernel. A writeback error may invalidate this; the contract therefore poisons rather than relying on cache state.
2. **Same filesystem remains recoverable for the stronger invariant.** A late `EIO` after kernel acceptance is not covered by a durable claim unless this qualification holds. If it does not, only halt-and-preserve is promised; software repair is not.
3. **Filesystem error semantics.** The model follows Linux man-pages for local filesystems. NFS/CIFS/overlay/FUSE can defer or misreport errors; NFS can report a failed `rename`/`link` after the server performed it, and `O_APPEND` is unsafe for multi-writer NFS. Do not apply this model unchanged to network filesystems.
4. **No silent bit rot or checksum collision.** Checksums detect corruption within their strength; they do not repair, and a collision is not modelled. A strong hash and a versioned frame are required. A passing checksum is evidence, not a repair of accepted corruption.
5. **No stale bytes or preallocation.** A torn tail is unambiguous only if segments start empty and are append-only. Preallocated/stale suffix bytes, reuse, or external truncation break tail detection.
6. **Sealing is logical; no physical truncation is assumed.** A provably incomplete suffix is retained as evidence; a new segment starts after the last valid frame. Physical deletion occurs only by verified generation replacement, never by `ftruncate`-style tail repair.
7. **No direct I/O.** `O_DIRECT` partial failures can leave the offset region inconsistent per `write(2)`; this model assumes buffered regular-file I/O.
8. **`fsync`/`fdatasync` success is meaningful.** Device caches or a lying device can defeat it; that is a physical/device failure outside the stated scope, but it must not be silently claimed as covered.
9. **Advisory locking is only cooperative.** `flock` does not enforce authority; the deployment guarantee is one writer per WAL directory, with directories isolated (and preferably one writer per volume allocation). A directory lock is not a global fence, and a volume is not a global lock domain.
10. **No cursor/offset conflation.** Manifest `safe_offset` is process-recoverable in Mode R and scoped to its generation/segment; it is not global. Client sync cursors, `stream_seq`, receipts, and `admission_seq` have no role in authorizing sealing or unlink.
11. **Dedicated-writer ordering is application-enforced.** The WAL cannot detect a live frame emitted before its append; O1 is a gateway protocol obligation and must be tested at that boundary.
12. **Generation replacement and namespace coupling.** Retirement is safe only after a complete replacement generation is verified and selected and contains every locally retained exact identity, pending payload, quarantine record, and counter/clock/publication state. Recovery treats old names as possibly still present. D+ is a future, unimplemented mode for power-loss namespace durability.
13. **D/D+ are future, not implemented.** Only Mode R is selected in this phase; no fsync or power-loss claim is made, and a future mode needs separate approval/benchmark.
14. **Poison persistence is best-effort.** A failing filesystem cannot guarantee a poison marker; an operator-enforced restart interlock and verification are required. No claim that every delayed error is inferable from bytes after restart.

## 9. References

Rust standard-library APIs were checked through Context7 (`/websites/doc_rust-lang_stable_std`); Linux semantics were read from the current man-pages. Official sources:

- `Write::write_all`: <https://doc.rust-lang.org/stable/std/io/trait.Write.html#method.write_all>
- `BufWriter` (drop/flush errors ignored): <https://doc.rust-lang.org/stable/std/io/struct.BufWriter.html>
- `File::sync_data`: <https://doc.rust-lang.org/stable/std/fs/struct.File.html#method.sync_data>
- `File::sync_all`: <https://doc.rust-lang.org/stable/std/fs/struct.File.html#method.sync_all>
- `OpenOptions::append` (`O_APPEND`): <https://doc.rust-lang.org/stable/std/fs/struct.OpenOptions.html#method.append>
- `write(2)`: <https://man7.org/linux/man-pages/man2/write.2.html>
- `fsync(2)` / `fdatasync(2)`: <https://man7.org/linux/man-pages/man2/fsync.2.html>
- `open(2)` (`O_APPEND`, `O_DSYNC`, `O_SYNC`): <https://man7.org/linux/man-pages/man2/open.2.html>
- `rename(2)`: <https://man7.org/linux/man-pages/man2/rename.2.html>
- `link(2)`: <https://man7.org/linux/man-pages/man2/link.2.html>
- `unlink(2)`: <https://man7.org/linux/man-pages/man2/unlink.2.html>
- `close(2)` (delayed errors; do not retry): <https://man7.org/linux/man-pages/man2/close.2.html>
- `flock(2)` (advisory, open-file-description scope): <https://man7.org/linux/man-pages/man2/flock.2.html>

## 10. Adversarial storage review focus

1. Is any path emitting a live frame or `Accepted` before the complete WAL `write_all` (O1)?
2. Are Mode R and future Mode D claims separated, with no accidental per-message fsync or power-loss claim?
3. Do observed `EIO`/disk failures latch immediately, preserve every segment, treat the poison marker as best-effort with an operator interlock, and avoid any software-repair claim?
4. Is automatic tail repair sealing only a provably incomplete final-active EOF suffix at the manifest `safe_offset` for that generation/segment, retaining bytes?
5. Do complete CRC/checksum mismatches, unknown versions/opcodes/record types/flags, and interior corruption fail closed without removing accepted data?
6. Are metadata, volume, stable-`LOCK`, and container-lock preconditions explicit, and is the directory lock correctly described as non-global?
7. Are sync and reclamation separated: global `admission_seq` internal, dense per-stream `stream_seq`, no global prefix, ordered projection batch quorum-acknowledged before the per-stream head CAS, `last_published_seq` before payload removal, and no cursor used as a WAL offset?
8. Is retirement only a verified, selected, complete generation replacement preserving all exact identities, pending payloads, quarantine records, and counter/clock/publication state, with no simpler checkpoint deletion path?
