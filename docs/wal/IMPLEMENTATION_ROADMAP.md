# Implementation roadmap — approval required

**Nothing in this roadmap has been implemented.** File paths below are proposed targets,
not files to create during this design assignment. The current production lifecycle stays intact.

## Dependency order

The supplied stage order needs one change: design and prove synchronization, identity retention,
and migration **before** enabling local acceptance in production. They determine what completion
means and which bytes may be reclaimed; they cannot be bolted on after deletion is implemented.

```text
0 decisions / reproducible comparison
     ├─ 1 codec and recovery scanner
     └─ 2 sync publication proof and disposable-schema tests
            │
1 → 3 append owner and failure boundary
         → 4 identity retention, completion, rotation and reclamation
              → 5 bounded actor integration (not enabled)
                   → 6 historical import, writer protocol, rollback
                        → 7 crash campaign and fair benchmark
                             → 8 explicit deployment approval
```

No stage authorizes the next one automatically. Each slice must have an independent review,
reproducible tests, and a rollback that preserves any locally accepted messages.

## Stage 0 — approve the contract and evaluation gates

**Objective:** decide whether evaluating a custom journal is justified.

- **Dependencies:** this package and the frozen reliability reference.
- **Likely files:** `docs/wal/*`; future benchmark harness manifests outside product crates.
- **Invariant:** no silent weakening from indefinite scoped identity to a finite retry window;
  no conflation of process recovery with physical persistence.
- **Tests/evidence:** baseline tests; benchmark snapshot/source hashes; compare planned SQLite
  WAL/NORMAL and custom page-cache-boundary guarantees. No implementation timing invented.
- **Acceptance:** explicit approval of single authority, retained filesystem, client capability
  migration, identity capacity, chosen sync publication tradeoff, and storage-failure handling.
  Pick workload/latency/error budgets from the evaluation document.
- **Risks:** the existing benchmark used a snapshot, not necessarily the exact final reliability
  commit; rate-limited 64/s observations are not saturation results.
- **Rollback:** retain the current LWT architecture; no production change exists.

## Stage 1 — standalone format and strict recovery scanner

**Objective:** prove an unambiguous versioned representation before writing live traffic.

- **Dependencies:** approved `RECORD_FORMAT.md` and `FAILURE_MODEL.md`.
- **Likely files:** a small isolated journal module/crate; codec/scanner tests and fuzz targets.
  Do not expose a generic database/backend API.
- **Invariants:** bounded allocations before decoding; exact scope and immutable payload preserved;
  checksummed complete prefix; unknown formats or interior corruption fail closed.
- **Tests:** byte-level round-trips, golden fixtures, every truncation offset, invalid lengths,
  invalid UTF-8/IDs, checksum flips, unknown versions, sequence overflow and malformed controls.
- **Acceptance:** scanner returns the same logical state from all valid equivalent histories;
  only a proven incomplete active tail is repairable, never a complete bad-checksum frame.
- **Risks:** checksum detection is not correction; fuzzing is evidence, not proof of storage safety.
- **Rollback:** remove the unused module; no listener, database, or real accepted message is involved.

## Stage 2 — completeness-safe sync protocol in isolation

**Objective:** prove the publication rule against the existing late-arrival counterexample.
- **Dependencies:** approved `SYNC_DESIGN.md`; canonical identities remain unchanged.
- **Likely files:** later disposable test schema/fixtures; both `chat_service.proto` copies,
  `chat-service/src/{queries,chat_services}.rs`; new isolated publication tests.
- **Invariants:** cursor positions refer to a stable logical stream, not file offsets;
  global admission order and dense per-stream positions are committed together; advertised
  publication never exceeds that stream's proven readable completed prefix. A sequence number
  assigned before persistence is not proof that earlier entries were stored.
- **Tests:** store 2 before 1, crash between row/projection/publication writes, stale and ahead
  watermarks, identical replay, permanent blocker, concurrent readers, cross-tenant cursors,
  sparse conversations under heavy unrelated traffic, deterministic historical-bootstrap resume,
  legacy typed cursor reset, and client crash before saving a page. Check local READY before
  conditional head mutation and local PUBLISHED confirmation afterward.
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

## Stage 3 — single append owner and process-crash boundary

**Objective:** implement the minimal writer only after the format and oracle exist.

- **Dependencies:** Stage 1; a retained local directory with provisioned ownership.
- **Likely files:** proposed `peroxo/src/journal/{writer,recovery}.rs`, focused subprocess tests;
  dependencies only after explicit review.
- **Invariants:** exclusive directory owner; no accepted/live result before complete record
  write to the kernel; no interleaving a later frame after a partial append; errors latch closed.
- **Tests:** short writes, EINTR, ENOSPC/EDQUOT/EIO, kill before/during/after the final write,
  append success with acknowledgement lost, lock contention and wrong permissions.
- **Acceptance:** an external acceptance/live oracle never names a message absent from recovery
  after SIGKILL on the same healthy filesystem/kernel. No panic or cancellation can bypass ownership.
- **Risks:** page-cache pressure can stall ordinary writes; stronger system-crash guarantees require
  a different sync/namespace protocol and are not inferred from these tests.
- **Rollback:** keep production sessions on the existing claim path; only test directories exist.

## Stage 4 — identities, completion and bounded reclamation

**Objective:** make recovery repeatable and storage consumption controlled.

- **Dependencies:** Stages 1–3 and the required persistence/publication completion contract.
- **Likely files:** proposed journal identity index, completion handling, segment/checkpoint code;
  no general B-tree/LSM/query layer.
- **Invariants:** a duplicate resolves to the same canonical pair after restart and compaction;
  same key/different content fails before visibility; per-record completion does not skip holes;
  identity-only records outlive payloads; old bytes disappear only after an authoritative replacement
  exists. Global/stream counters and clock high-water survive reclamation of the last payload.
  Reserve the complete replacement arena before admission can consume that space; quiesce readers
  and rebuild generation-qualified locators before deleting old bytes.
- **Tests:** completion pattern `Y Y N Y Y`; crash at every generation-install/delete step;
  client duplicate after payload reclamation; duplicate after import; identity capacity full;
  compaction out of space; malformed manifest; references to reclaimed segments.
- **Acceptance:** the recovered logical state before and after successful compaction is equivalent;
  failed compaction leaves one complete selectable generation. Capacity rejection never evicts
  an accepted unfinished message or a required identity.
- **Risks:** indefinite retention grows disk and index memory forever; compaction needs spare space
  and introduces a maintenance pause. Stop admissions when provisioning limits are reached.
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
  target cluster (never `CL=One`); a defined procedure for resolving any ambiguous legacy DM
  pair/UUID mapping (no silent rekey or merge); room-sync typed request plus current-membership
  assertion/revocation protocol; audited repair operator gate and attempt-budget extension; privacy,
  export-retention and erasure decision for the retained exact-scope journal.
- **Tests:** missing/truncated import, an under-read replica source, unknown key while database
  offline, historical conflicting retry, orphan claim with retry-supplied payload, wrong authority,
  partial identity mirror, import restart, ambiguous legacy DM pair/UUID mappings (including `|`
  in valid IDs), downgrade with pending work and disk-capacity failure. Old-client capability cannot
  be verified from this repository because no production client source is present; that remains an
  external integration gate, not a passing local test.
- **Acceptance:** a new local send succeeds without a synchronous Scylla call; old retries preserve
  identity; database outage does not stop admission while bounded resources remain. No rollback
  path loses accepted payloads or identity bindings.
  Legacy minting endpoints are disabled before the final snapshot and probed on every instance;
  only the separately enrolled authority may call the supplied-identity method. Do not claim room
  discoverability until its assertion protocol is approved and tested.
- **Risks:** importing all old claims and retaining them may exceed local capacity; migration must
  refuse rather than import partially. A read-back fallback restores the dependency being removed.
- **Rollback:** stop admissions, drain/reconcile all pending data and identity state, verify the
  database-side inventory, then switch to the reliability authority. If it cannot drain, keep the
  local authority; do not delete or bypass it to force rollback.

## Stage 7 — independent fault campaign and fair A/B/C evaluation

**Objective:** establish correctness and measured value before selecting custom storage.

- **Dependencies:** all prior stages.
- **Likely files:** isolated fault harness, workload runner, fixtures, benchmark manifests and reports;
  production instrumentation only where required to place deterministic crash points.
- **Invariants:** externally observed acceptance/live events are covered by recovered payload or
  proven completed persistence; compare identical guarantees and ACK milestones.
- **Tests:** the complete matrix in `BENCHMARK_AND_FAULT_TEST_PLAN.md`, randomized repeated crash
  schedules, sustained 100/1,000/10,000 messages/s targets and load ramp, compaction/recovery while
  admitting traffic, disk pressure and duplicate-after-reclamation.
- **Acceptance:** zero oracle violations; qualified latency/error/resource budgets over repeated
  trials; explain every rejection and every missing observation. SQLite WAL/NORMAL must run the
  same identity, retention, recovery and completion workload before claiming a custom advantage.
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
- **Acceptance:** owner sign-off on process-only recovery, capacity policy, indefinite identity
  growth, stream-local head-of-line behaviour, retained encrypted storage and export/privacy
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
