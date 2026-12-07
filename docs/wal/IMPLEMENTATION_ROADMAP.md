# Implementation roadmap — approval required

**Nothing in this roadmap has been implemented.** File paths below are proposed targets,
not files to create during this design assignment. The current production lifecycle stays intact.

## Dependency order

The order now puts the storage decision and a minimal isolated core **before** any broad WAL
implementation. Identity retention, the conversation-ID defect and migration remain independent
gates; they must not be discovered after deletion or publication is implemented.

```text
0 decisions: identity retention, conversation-ID guard, performance gates, decision rule
   → 0.5 isolated A/B prototypes (custom vs SQLite WAL/NORMAL) and pre-registered decision
        → 1 isolated journal core: codec, strict scan, one append owner (FIRST_SLICE.md)
             ├─ 2 per-stream publication proof and replicated-consistency tests
             └─ 3 manifest, rotation, tail seal, poison interlock (still isolated)
                  → 4 identity/completion/reclamation for the selected retention policy
                       → 5 bounded actor integration (not enabled)
                            → 6 historical migration, writer protocol, rollback (BLOCKED on pair guard)
                                 → 7 full fault campaign and fair benchmark
                                      → 8 explicit deployment approval
```

No stage authorizes the next one automatically. Each slice must have an independent review,
reproducible tests, and a rollback that preserves any locally accepted messages.

## Stage 0 — approve the contract and evaluation gates

**Objective:** decide whether evaluating a custom journal is justified and which identity contract
the design is allowed to assume.

- **Dependencies:** this package and the frozen reliability reference.
- **Likely files:** `docs/wal/*`; future benchmark harness manifests outside product crates.
- **Invariant:** no silent weakening of identity guarantees; any finite deduplication window must
  recognize expiry explicitly and reject an expired retry rather than mint a new message. No
  conflation of process recovery with physical persistence.
- **Tests/evidence:** baseline tests; benchmark snapshot/source hashes; the proposed decision rule in
  `BENCHMARK_AND_FAULT_TEST_PLAN.md` §3.7. No implementation timing invented.
- **Acceptance:** explicit approval of single authority, retained filesystem, client capability
  migration, **identity-retention decision**, **conversation-ID defect remediation plan**, performance
  gates, sync publication tradeoff, and storage-failure handling. Record the **required rate** and
  the pre-registered decision-rule digest (§3.7) before Stage 0.5. The storage choice itself is made
  in Stage 0.5, not here.
- **Risks:** the existing benchmark used a snapshot, not the exact final reliability commit;
  rate-limited 64/s observations are not saturation results.
- **Rollback:** retain the current LWT architecture; no production change exists.

## Stage 0.5 — early custom-versus-SQLite evaluation

**Objective:** decide whether custom storage is justified before building the complete WAL.

- **Dependencies:** Stage 0 decisions; the decision rule in `BENCHMARK_AND_FAULT_TEST_PLAN.md` §3.7.
- **Likely files:** two isolated prototype crates or a prototype directory outside production
  crates; shared workload/fixture definitions; report artifacts. No production wiring.
- **Invariants:** both prototypes provide equivalent process-crash recovery; identical workload and
  failure model; no raw-append-only comparison.
- **Workload:** admission, scoped identity check, duplicate detection, canonical assignment,
  completion tracking, simulated persistence/ack milestones, SIGKILL recovery and scan.
- **Metrics:** live/Accepted p50/p95/p99, throughput at 100/1k/10k offered, RSS, disk bytes/message,
  write amplification, time to first admission and full replay, fsync/commit counts, complexity.
- **Acceptance:** the pre-registered rule in §3.7 is evaluated exactly once. Custom proceeds only if
  it meets all live/Accepted targets while SQLite fails one by the stated margin, and beats SQLite
  on throughput/RSS/recovery with zero oracle violations. Otherwise SQLite WAL/NORMAL is selected.
- **Risks:** a prototype is not the full WAL; passing authorizes implementation, not a production
  performance claim. Missing or ambiguous measurements resolve to SQLite.
- **Rollback:** delete the prototypes; no production change exists. A `SQLite-selected` outcome ends
  the custom-engine path: Stages 1–4 are not started and the SQLite-backed design is specified
  separately.

## Stage 1 — isolated journal core

**Objective:** implement only the smallest artefact that can prove the format and crash boundary.

- **Dependencies:** Stage 0.5 `custom-proceed`, approved `RECORD_FORMAT.md`, `FAILURE_MODEL.md`,
  `RECOVERY_AND_RECLAMATION.md` §1–§4, and `FIRST_SLICE.md`.
- **Likely files:** a separate non-published crate (proposal: `wal-core/`); codec, scanner, append,
  lock, tests. No production actor, database, sync, identity-retention or migration code.
- **Invariants:** bounded allocations before decoding; exact canonical bytes; complete unbuffered
  append before `Appended`; strict scan; only a provably incomplete active tail is repairable;
  unknown versions/opcodes/interior corruption fail closed; one exclusive writer.
- **Tests:** the `FIRST_SLICE.md` T1–T16 matrix, including every truncation offset, short writes,
  full-length bad checksums, interior corruption, unknown versions/opcodes, SIGKILL campaign, and
  `strace` proof of no `fsync` on the append path.
- **Acceptance:** `FIRST_SLICE.md` E1–E8 and review packet P1–P7. Compilation and green unit tests
  are not sufficient.
- **Risks:** checksum detection is not correction; fuzzing is evidence, not proof; a torn tail is
  terminal in this slice by design.
- **Rollback:** remove the unused crate; no listener, database, or real accepted message is involved.

## Stage 2 — completeness-safe sync protocol in isolation

**Objective:** prove the publication rule against the existing late-arrival counterexample.
- **Dependencies:** Stage 1 and approved `SYNC_DESIGN.md`; canonical identities remain unchanged.
  Includes a **minimal durable per-stream head store** (`STREAM.ready_prefix_seq`/
  `last_published_seq` + startup reconciliation) so the protocol can be tested; it does not include
  compaction or generation replacement (Stage 4).
- **Likely files:** disposable test schema/fixtures and test-only read paths; a minimal isolated
  stream-head persistence for the test harness. Do **not** edit `chat_service.proto` or production
  query modules in this stage; the production cutover belongs to Stage 6.
- **Invariants:** cursor positions refer to a stable logical stream, not file offsets;
  global admission order and dense per-stream positions are committed together; advertised
  publication never exceeds that stream's proven readable completed prefix. A sequence number
  assigned before persistence is not proof that earlier entries were stored.
- **Tests:** store 2 before 1, crash between row/projection/publication writes, stale and ahead
  watermarks, identical replay, permanent blocker, concurrent readers, cross-tenant cursors,
  sparse conversations under heavy unrelated traffic, deterministic historical-bootstrap resume,
  legacy typed cursor reset, and client crash before saving a page. Check the ordered batch writes
  all rows before the conditional head mutation, and that the head only advances after quorum acks.
  Include bootstrap crash points: partial projections, partial head installs, and a crash before the
  local stream counter is selected; the remote-ahead case must fail closed rather than overwrite.
  Include a repaired quarantine returning to the same position, and per-stream/per-project
  pending-cap rejection without affecting other streams.
- **Acceptance:** every accepted entry is either below a safe published prefix and queryable,
  or still behind the prefix with an observable pending/blocking state. No client is told it is
  caught up past an unresolved message. A **replicated, multi-node RF/CL test** is owned by this
  stage: single-node RF=1 is not evidence for the `W+R>N` publication claim, and conditional
  timeout resolution must be exercised against the real replicated cluster.
- **Risks:** bounded per-stream counter/head state and publication-mutation cost; same-stream
  head-of-line blocking; consistency-level intersection, authorization reads and historical snapshot
  stability. Global-prefix/sparse-global-bucket scanning is a rejected initial draft.
- **Rollback:** do not activate a new cursor; retain old endpoints alongside tests until cutover.

## Stage 3 — manifest, rotation, tail seal and poison interlock

**Objective:** make the isolated journal survive multiple segments and a torn tail without
truncating acknowledged data. Append ownership is already exercised in Stage 1.

- **Dependencies:** Stage 1 review packet P1–P7; approved RECORD_FORMAT manifest and
  RECOVERY §1–§6.
- **Likely files:** the same isolated crate; manifest/selector, immutable sealed descriptors,
  active-segment floor, rotation, seal, poison marker, and repeated-kill tests.
- **Invariants:** exactly one selected generation; manifest is a floor, never an exact active EOF;
  rotation lists the new empty active segment before the first append; only a provably incomplete
  final-active suffix is sealed; a complete bad-checksum frame or interior damage fails closed;
  poison is checked before any seal or listen; segment deletion requires a verified complete
  replacement preserving every binding and counter.
- **Tests:** crash at every create/list/append/rotate/seal/install/unlink step; repeated kills;
  manifest missing/corrupt/target-digest mismatch; active descriptor floor; sealed descriptor exact
  length and tail digest; poison across restart; no acknowledged frame lost.
- **Acceptance:** the crash matrix leaves exactly one valid selectable generation or fails closed
  with evidence; no accepted frame is removed by sealing; no unlisted data-bearing segment is
  deleted.
- **Risks:** manifest/namespace crash behaviour is more complex than single-file append; `EXDEV`,
  rename ordering and directory-entry durability deserve independent review.
- **Rollback:** discard test generations only; no production wiring exists.

## Stage 4 — identities, completion and bounded reclamation

**Objective:** make recovery repeatable and storage consumption controlled.

- **Dependencies:** Stages 1–3, the persistence/publication completion contract, and the approved
  identity-retention decision (`IDENTITY_AND_DEDUPLICATION.md` §9), plus a written restatement of
  `ARENA`/`N_MAX` as `N_hot` and the cold-lookup path. Stage 4 cannot pick a capacity
  model before that decision.
- **Likely files:** journal hot-identity index, completion handling, segment/checkpoint code, and
  the exact read-only authority lookup; no general B-tree/LSM/query layer.
- **Invariants:** a duplicate resolves to the same canonical pair after restart and compaction;
  same key/different content fails before visibility; a RAM miss is resolved against the durable
  authority, never guessed as novelty; per-record completion does not skip holes; identity-only
  records outlive payloads; old bytes disappear only after an authoritative replacement exists.
  Global/stream counters and clock high-water survive reclamation of the last payload.
  Reserve the complete replacement arena before admission can consume that space; quiesce readers
  and rebuild generation-qualified locators before deleting old bytes.
- **Tests:** completion pattern `Y Y N Y Y`; crash at every generation-install/delete step;
  client duplicate after payload reclamation; duplicate after eviction, cold retry with authority
  present/absent/unreachable; duplicate after import; hot-capacity full; compaction out of space;
  malformed manifest; references to reclaimed segments.
- **Acceptance:** the recovered logical state before and after successful compaction is equivalent;
  failed compaction leaves one complete selectable generation. Capacity rejection never evicts
  an accepted unfinished message or a required identity.
- **Risks:** the durable identity authority grows with message history; the RAM hot index is
  bounded. Compaction needs spare space and introduces a maintenance pause. Stop admissions when
  provisioning limits are reached.
- **Rollback:** before production enablement, discard only test generations; after enablement,
  use migration/rollback inventory checks rather than reverting the writer binary blindly.

## Stage 5 — actor integration and persistent pending-work scheduling

**Objective:** connect admission, live routing and existing worker attempts without unbounded work.

- **Dependencies:** Stages 2–4.
- **Likely files:** `user_session/{session,handlers,identity}.rs`, `message_router/*`,
  `room_actor.rs`, `persistance_actor/{handlers,retry,scheduler}.rs`, `chat.rs`, `state.rs`,
  `startup.rs`, `metrics.rs`; concrete immutable message type separated from oneshot senders.
- **Invariants:** room authorization precedes admission; writer I/O stays off async actor loops;
  client disconnect does not cancel accepted journal ownership; bounded workers hydrate only
  bounded pending descriptors; retry exhaustion returns work to the retained backlog.
- **Tests:** slow/unavailable database with responsive routing, saturated journal/channel/index,
  slow recipient, dropped notifier, cancellation before first poll, room leave during admission,
  failed completion notification, finite waiter expiry, router crash after append, restart during
  backlog drain and bounded repeated scans of retained pending work without an ephemeral retry trigger.
- **Acceptance:** no payload-dependent unbounded task/list/map; no permanent failure silently drops
  accepted work; startup rebuilds authority before listeners but does not wait for database drain.
  Shutdown has an explicit admission/router barrier and leaves every unfinished item recoverable.
  The new barrier is not present in the baseline: stop socket producers, drain into the still-open
  writer, then close admission, drain bounded workers and preserve unfinished records.
- **Risks:** receipt and history waiters already have bounds/observability gaps; a journal does not
  automatically fix them. Keep changes necessary to the acceptance contract narrowly scoped.
- **Rollback:** keep the new path disabled until Stage 6 proves historical and server compatibility.

## Stage 6 — historical migration, writer trust and client protocol

**Status: BLOCKED pending the DM pair/UUID guard review and the source/replica completeness
procedure.** This stage cannot be approved by checklist alone; the block is recorded in
`MIGRATION.md` §2c.

**Objective:** remove live-path LWT safely, not just bypass the current enforcement function.

- **Dependencies:** Stages 2–5 and `MIGRATION.md`.
- **Likely files:** import/verify tooling, both protobuf files, `chat-service` canonical-write
  validation and identity-mirror queries, `chat.rs`, gateway state initialization, deployment docs.
  Compose/data-directory changes belong here in the future, not in this design branch.
- **Invariants:** complete historical identity coverage at cutover; exactly one writable authority;
  orphan claims retain their canonical binding; asynchronous server verification never mints a
  second ID; `LocallyAccepted`, `Persisted`, and sync publication are distinguishable.
- **Required approvals before coding:** validated reconciled-replica full-scan procedure for the
  target cluster (never `CL=One`); **Phase 0 collision inventory and Phase 1 creation-time ambiguity
  guard** from `CONVERSATION_IDENTITY_DEFECT.md` §10, with a written disposition for every aliased
  conversation; room-sync typed request plus current-membership assertion/revocation protocol;
  audited repair operator gate and attempt-budget extension; privacy, export-retention and erasure
  decision for the retained exact-scope journal.
- **Tests:** missing/truncated import, an under-read replica source, unknown key while database
  offline, historical conflicting retry, orphan claim with retry-supplied payload, wrong authority,
  partial identity mirror, import restart, ambiguous legacy DM pair/UUID mappings (including `|`
  in valid IDs), downgrade with pending work and disk-capacity failure. Old-client capability cannot
  be verified from this repository because no production client source is present; that remains an
  external integration gate, not a passing local test.
- **Acceptance:** under the per-device-sequence option (E), a new local send succeeds without a
  synchronous Scylla call; under the cold-lookup fallback (D), a new key requires one exact read and
  the Scylla-independent latency gate is explicitly **not** met. Old retries preserve identity;
  database outage does not mint, and admission continues only while the required authority path is
  available. No rollback path loses accepted payloads or identity bindings.
  Legacy minting endpoints are disabled before the final snapshot and probed on every instance;
  only the separately enrolled authority may call the supplied-identity method. Do not claim room
  discoverability until its assertion protocol is approved and tested.
- **Risks:** importing all old claims and retaining them may exceed local capacity; migration must
  refuse rather than import partially. A read-back fallback restores the dependency being removed.
- **Rollback:** stop admissions, drain/reconcile all pending data and identity state, verify the
  database-side inventory, then switch to the reliability authority. If it cannot drain, keep the
  local authority; do not delete or bypass it to force rollback.

## Stage 7 — independent fault campaign and fair A/B/C evaluation

**Objective:** establish correctness and measured value of the selected engine under the full WAL,
not only the Stage 0.5 prototype.

- **Dependencies:** all prior stages and the Stage 0.5 decision.
- **Likely files:** isolated fault harness, workload runner, fixtures, benchmark manifests and reports;
  production instrumentation only where required to place deterministic crash points.
- **Invariants:** externally observed acceptance/live events are covered by recovered payload or
  proven completed persistence; compare identical guarantees and ACK milestones.
- **Tests:** the complete matrix in `BENCHMARK_AND_FAULT_TEST_PLAN.md`, randomized repeated crash
  schedules, sustained 100/1,000/10,000 messages/s targets and load ramp, compaction/recovery while
  admitting traffic, disk pressure and duplicate-after-reclamation.
- **Acceptance:** zero oracle violations; qualified latency/error/resource budgets over repeated
  trials; explain every rejection and every missing observation. If SQLite was selected in Stage 0.5,
  it runs the same identity, retention, recovery and completion workload before any custom claim.
- **Risks:** low-rate averages hide tails; checkpoint/deletion pauses and permanent head-of-line
  blockers can dominate long runs. A filesystem cache benchmark alone is insufficient.
- **Rollback:** keep reliability as the deployable reference; reject custom if it lacks a material,
  repeatable advantage commensurate with the maintenance burden.

## Stage 8 — explicit release decision

**Objective:** production approval is separate from code completion.

- **Dependencies:** independent security/storage/concurrency review, Stage 7 reports, operator drills.
- **Likely files:** release/cutover runbook, exact binary/config/schema identities, capacity settings.
- **Invariant:** no claimed power/kernel/host-loss tolerance; no unsupported multi-writer mode.
- **Tests:** restore to the same host class, capacity alert and disk-full drill, rejected
  second authority, rollback inventory verification, repair-after-fault and attempt-budget
  extension drill, mirror-conflict tabletop, room membership assertion/revocation drill, and
  external client acceptance/sync capability checks. Client capability remains external to this
  repository; it cannot be marked passed from local tests.
- **Acceptance:** owner sign-off on process-only recovery, capacity policy, the identity-retention
  decision and cold-lookup availability, stream-local head-of-line behaviour, retained encrypted storage and export/privacy
  retention, room-read authorization, collision-remediation decision for any legacy ambiguous pair,
  operational repair and physical-loss risk.
- **Rollback:** the verified migration runbook; never "restore yesterday's journal and resume".

## Independent review gates

At each gate ask a reviewer who did not author the slice to construct a message-loss,
identity-conflict, cursor-skip, or reclaim-before-completion counterexample. Record counterexamples
and resolutions. Compilation and passing unit tests are necessary but not proof of crash safety.

**Stop/go rule:** an unresolved accepted-message-loss or identity-reuse counterexample blocks
production enablement. Missing performance evidence blocks claims of superiority over SQLite,
not honest discussion of the custom design.
