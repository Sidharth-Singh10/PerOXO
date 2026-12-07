# PerOXO local journal: architecture decision package

**Status: proposed; not approved for implementation.** This branch changes documentation only.
There is no journal implementation, new dependency, schema change, LWT removal, or deployment change.

## Start here

| Document | Responsibility |
| --- | --- |
| [Failure model](FAILURE_MODEL.md) | Exact recovery boundary, OS assumptions, failure matrix |
| [Record format](RECORD_FORMAT.md) | Versioned framing, bounded decoding, integrity |
| [Identity](IDENTITY_AND_DEDUPLICATION.md) | Authority, clock handling, indefinite deduplication |
| [Recovery and reclamation](RECOVERY_AND_RECLAMATION.md) | Completion, checkpoints, rotation, safe deletion |
| [Actors](ACTOR_INTEGRATION.md) | Ownership, bounded channels, acknowledgements, lifecycle |
| [Synchronization](SYNC_DESIGN.md) | A proposed completeness-safe publication protocol |
| [Migration](MIGRATION.md) | Historical claims, server trust boundary, rollback |
| [Evaluation](BENCHMARK_AND_FAULT_TEST_PLAN.md) | Alternatives, performance targets, fault oracles |
| [Roadmap](IMPLEMENTATION_ROADMAP.md) | Reviewable stages and go/no-go criteria |
| [First slice](FIRST_SLICE.md) | Isolated journal core: codec, scan, single append owner |
| [Conversation ID defect](CONVERSATION_IDENTITY_DEFECT.md) | Delimiter ambiguity, isolation impact, remediation |
| [Adversarial review](ADVERSARIAL_REVIEW.md) | Counterexamples, resolutions, residual decisions |

## Refinement decisions (2026-12)

The following are accepted for the design; they do not authorize production integration:

1. Single local admission authority; process-crash recovery on the same healthy kernel and retained
   filesystem.
2. Complete kernel-visible append before acceptance or live visibility; no mandatory per-message
   fsync in the initial mode.
3. Dedicated writer outside critical async actor loops; bounded asynchronous persistence.
4. Separate `LocallyAccepted` and `Persisted` milestones; canonical identity stable.
5. Strict recovery validation and fail-closed corruption handling.
6. Per-stream synchronization publication, not a global watermark; no physical offsets as public
   cursors.
7. Asynchronous ScyllaDB create-or-verify LWT retained initially.
8. The custom-versus-SQLite decision happens **before** broad WAL implementation; the isolated
   first slice contains only codec, strict scan, append and lock.
9. Existing identity retention is not operationally viable at scale; see
   [identity retention](IDENTITY_AND_DEDUPLICATION.md) §9 for the comparison and the recommended
   per-device sequence / Scylla-authority hybrid. **Option E is the only one that keeps new-message
   admission independent of Scylla; D is a transitional fallback that reintroduces the lookup and
   may miss the live latency gate.** It requires an explicit guarantee/client-contract approval; the
   recommended sequence also needs a v2 ADMIT layout, so v1 remains frozen for the first slice.
10. The conversation-ID delimiter ambiguity is a separate reliability defect; see
    [the assessment](CONVERSATION_IDENTITY_DEFECT.md). Migration stays blocked on an approved guard.

**Performance gates:** live p50 < 1 ms, p95 < 2 ms, p99 < 5 ms; `LocallyAccepted` p50 < 1 ms; live
routing independent of ScyllaDB stalls within admission capacity and authorization constraints.
This gate is only satisfiable for new messages under the per-device-sequence retention option (E);
the no-client-change cold-lookup fallback (D) reintroduces a Scylla read on the new-message path.
`Persisted` sub-5 ms is an optimization objective, not an initial hard gate.

No item above is a measurement. The benchmark evidence remains a pre-freeze snapshot, and no WAL
prototype has been run.

## 1. Reproducible baselines and verification

| Role | Exact reference | Location |
| --- | --- | --- |
| Original performance reference | `18c4127` | original source remains untouched |
| Reliability correctness reference | `4646ed2dcc7996c4233ff38c53b1688552cc5736` | `/home/levi/per_oxo-reliability`, `fix/reliability-foundations` |
| Architecture / future WAL work | branches from the same reliability commit | `/home/levi/per_oxo-wal`, `feat/custom-wal` |

Reliability was already committed and tracked its remote with no local difference or untracked files.
No additional reliability commit was needed. No existing history was rewritten, no merge or push
was performed, and neither main nor the message-editing worktree was modified.

Reverified on 2026-12-07, offline, with rustc/cargo 1.98.1 and protoc 36.1:

- Gateway: **76 passed**.
- chat-service: **33 unit tests passed**, 31 integration tests intentionally excluded by default.
- Those **31 integration tests passed** against the verified, disposable `peroxo-reliability-tests`
  container at `127.0.0.1:19043`, with RF=1 and consistency One. Tests at ports 9042/19042 were not run.
- auth-service: **8 passed**.
- Formatting and CI Clippy passed in all three crates; gateway `mongo_db` Clippy and all-features
  type checking also passed. Clippy uses the existing `-A clippy::result_large_err` exception.
- Total executed test cases: **148 passed, zero failed**. No multi-node or Compose validation.

Local evidence: `/tmp/opencode/wal-baseline-check/`. The original reliability docs retain some
historical wording ("upcoming" claim tests, no benchmark harness, queue wait "unbounded").
Do not interpret it as current evidence: admitted persistence jobs have whole-job deadlines,
whereas client retries can be arbitrarily late. This package supersedes those design assumptions
without changing the frozen baseline.

## 2. Verified architecture

```text
Authenticated UserSession
  └─ synchronous identity RPC
       chat-service: scoped LWT claim + read-back
  └─ canonical ID and timestamp
       MessageRouter / RoomActor
         ├─ best-effort local session enqueue → WebSocket
         └─ bounded asynchronous persistence → chat-service → ScyllaDB
```

| Established behaviour | Repository evidence |
| --- | --- |
| Exact claim scope and fingerprint | `chat-service/src/queries.rs`: `ClaimScope`, `payload_fingerprint`, `claim_message_identity` |
| One canonical v1 ID / milliseconds; validate before live | `peroxo/src/actors/user_session/identity.rs`: `ChatServiceIdentityClaimer`, `validate_claimed_identity` |
| Business writes require an immutable matching claim | `chat-service/src/chat_services.rs`: `enforce_claimed_identity`, `write_dm`, `write_room_message` |
| No TTL on identity claims | `chat-service/src/migrations/migration.rs`: `create_message_identity_table` |
| Event-ordered activity; frozen legacy cells | `chat-service/src/queries.rs`: `write_direct_message`, `write_room_message`, `effective_last_message` |
| Bounded work / RPCs, retries, cancellation | `peroxo/src/actors/persistance_actor/{scheduler,retry,error}.rs` |
| Canonical direct and room write objects | `peroxo/src/actors/persistance_actor/handlers.rs`: `DirectMessageWrite`, `RoomMessageWrite` |
| Recipient enqueue is not a receipt | `peroxo/src/actors/message_router/handlers.rs`, `peroxo/src/actors/room_actor.rs` |
| Room membership lives in its actor | `peroxo/src/actors/room_actor.rs`: `handle_send_message` |
| Message ID cursor can skip late stores | `chat-service/src/queries.rs`: `fetch_messages_after`; `tests_scylla::sync_cannot_return_a_message_stored_after_a_later_id` |
| `has_more` and stored client IDs exist | both `chat_service.proto` copies; `split_sync_page`; gateway `fetch_all_sync_pages` |
| Shutdown drains admitted work, not every router item | `peroxo/src/startup.rs`, `peroxo/src/state.rs`: `shutdown_persistence` |
| No gateway filesystem state or mounted data path | `docs/STORAGE_READINESS.md`, both Compose variants, `peroxo/Dockerfile` (`USER 10001:10001`) |

Keep these contracts. Replacing the synchronous LWT does not mean abandoning identity validation
or creating a second, inconsistent persistence path.

**Additional baseline risk discovered during review:** `queries.rs::deterministic_conversation_id`
joins the project and sorted user IDs with `|`, while valid IDs may contain that character.
Within project `p`, pairs `("a", "b|c")` and `("a|b", "c")` produce the same UUID input
`p|a|b|c`. The new sync projection must therefore use the exact length-framed participant stream
key, not assume that every legacy conversation UUID uniquely identifies one pair. Historical
mapping ambiguity must block migration pending explicit remediation; no production fix or silent
conversation rekey is made in this branch.

## 3. Architectural recommendation

**Conditional go for a specialized local-journal evaluation, not unconditional approval to build.**
The strongest existing competitor is an application pending-message journal in SQLite WAL mode
with `synchronous=NORMAL`, which already addresses application-crash recovery.
The custom journal must justify its maintenance burden under equivalent guarantees.

The specialized shape is one identity/admission owner, one append writer, bounded asynchronous
persistence, and explicit completion. It is not a database replacement and has no replication.
Phase 1 supports exactly one admission authority, one retained local directory, and the same
running kernel/filesystem after a process exits. Authentication may still depend on existing
auth-service resources; eliminating Scylla identity RPCs does not eliminate authentication.

The performance motivation is real but narrower than a capacity claim: the existing short,
approximately 64-message/s run reports live p50 **0.412 → 12.15 ms** and acknowledgement p50
**2.895 → 14.119 ms**, with a claim mean of **11.126 ms**. The comparison is original `18c4127`
versus a **pre-freeze reliability snapshot**, not versus the exact `4646ed2` reference verified
above. Host co-tenancy, sequential runs and missing binary hashes limit causal attribution.
See [the provenance audit](BENCHMARK_AND_FAULT_TEST_PLAN.md), not these numbers alone, before
using them in a performance claim.

Local append removes the identity network round trip from live acceptance. It does not remove
asynchronous claim verification from `Persisted`; the aspirational sub-5-ms Persisted target
therefore remains a specific unresolved evaluation/approval question, not a promised benefit.

**Revised performance gates (proposed engineering targets, not measured guarantees):**

| Milestone | Target |
| --- | --- |
| Live delivery | p50 < 1 ms, p95 < 2 ms, p99 < 5 ms |
| `LocallyAccepted` | p50 < 1 ms |
| Live routing | independent of ScyllaDB stalls within available admission capacity and authorization constraints |
| `Persisted` | sub-5 ms is an optimization objective, **not** an initial hard gate |

Asynchronous identity verification is retained for database-side correctness. A target is not a
measurement: the existing benchmark is a pre-freeze snapshot, and no WAL prototype has been run.

### Required invariants

1. No `LocallyAccepted` event **and no live notification** before the entire canonical message
   crosses the process-recoverability boundary.
2. The full payload remains recoverable until all required database/projection side effects
   have succeeded. Retry exhaustion is scheduling state, not permission to discard a record.
3. The scoped identity mapping and payload binding survive restart and payload reclamation.
   Existing indefinite deduplication is not silently replaced by a retention window; RAM
   residency may be bounded, but a cold lookup resolves against the durable exact authority.
4. Out-of-order completions never reclaim an unfinished earlier message.
5. A sync cursor advances only over server-proven, read-visible published work, not arbitrary
   TimeUUIDs or assigned-but-unpersisted sequence numbers.
6. Every resource is bounded. When identity capacity or pending storage fills, stop admitting
   new logical messages; do not evict correctness state.
7. Ambiguous outcomes are retried using the same canonical identity. Neither the journal nor
   the database is advertised as providing exactly-once WebSocket delivery.

### Conditions attached to those invariants

Stating an invariant unconditionally would overclaim. These conditions are part of the contract:

- **Complete import:** canonical-before-live is conditional on a verified complete historical
  identity import and exclusion of every competing claim producer. The target-cluster
  reconciled-replica scan procedure is a Stage 6 gate, not yet validated; a mirror disagreement is
  a fail-closed integrity event.
- **Replicated consistency:** the no-skip publication argument relies on `W+R>N` at the shipping
  RF/CL. Only a single RF=1 node at `CL=One` has been exercised. Multi-node behaviour is documented
  semantics until the replicated test passes.
- **Process-only recovery:** `LocallyAccepted` is conditional on the same kernel and an intact,
  retained filesystem. A best-effort poison marker plus an operator interlock covers observed I/O
  incidents; recovery does not claim to repair an unhealthy filesystem or a lost local journal.
- **Indefinite identity retention:** indefinite means no TTL or time window and no loss of exact
  deduplication. The durable authority (existing Scylla `message_identity`, or the local identity
  generation in `local_only` mode) retains every binding. Only RAM residency is bounded: a cold
  retry performs an exact lookup and is never guessed. This preserves the guarantee but adds an
  availability/latency dependency on the authority for cold retries; a per-device sequence is the
  recommended way to keep the new-message path free of that lookup. The retention decision and its
  client-protocol gate are in [identity](IDENTITY_AND_DEDUPLICATION.md) §9.
- **Room sync:** not part of the guaranteed contract until its typed request and current-membership
  assertion protocol are approved and tested.

### Proposed flow

```text
UserSession: authenticate, bounds, canonical input
        │
RoomActor authorization decision where needed (no disk or database wait)
        │
bounded local admission ── overloaded/invalid/conflict → explicit rejection
        │
single identity + append owner
        ├─ full scoped-key check and immutable binding
        ├─ assign canonical TimeUUID / timestamp once
        └─ append complete recoverable record
                      │
             process-recoverability boundary
                 ┌────┴─────────────────────┐
                 ▼                          ▼
      LocallyAccepted + best-effort      bounded persistence dispatcher
      router/session fan-out                │
                                         chat-service
                              create-or-verify supplied identity
                              same idempotent message side effects
                              plus completeness-safe sync projection
                                           │
                                  completion to append owner
                                           │
                             payload reclamation only when safe
                             identity binding remains retained
```

The exact framing, recovery state machine, sync publication protocol, and migration prerequisites
are specified by the linked documents. They are review gates, not implementation placeholders.

### Shared vocabulary

| Term | Meaning |
| --- | --- |
| Physical record sequence / LSN | Internal order of every encoded frame, including control frames; never a public cursor |
| Logical admission sequence | Global internal ingestion position committed with a complete new payload; independent of TimeUUID event order |
| Stream sequence | Dense position in one typed DM/room stream, committed in the same payload frame; public sync token coordinate |
| Canonical identity | Scoped client key bound to immutable payload fingerprint, TimeUUID and derived timestamp |
| Identity/authority epoch | Persisted authority enrolment version; not a distributed lease or a substitute for writer exclusion |
| Sync dataset epoch | Stable version of the bootstrapped logical stream; distinct from authority enrolment and unchanged by ordinary restarts/compaction |
| Sync cursor | Opaque, scoped, versioned server token describing a proven scan position within a publication ceiling |
| `LocallyAccepted` | Complete payload recoverable after same-kernel process termination under the selected filesystem assumptions |
| Live notification | Best-effort routing attempt after local acceptance; not synchronization publication or recipient receipt |
| `Persisted` | Existing database message write and required conversation/room/membership effects confirmed, with matching claim verified; sync projection may still be pending |
| Stream projection ready | That stream's contiguous projection rows are acknowledged at the required write quorum; not a per-record proof under P2 |
| Sync published | Projection readable under the chosen consistency contract, within that stream's proven contiguous published prefix, confirmed back to the local journal |
| Reclaimable payload | All required persistence, mirror and publication obligations completed; exact identity binding still retained |

An already-known duplicate does not consume another ingestion/stream position merely because the client
retries. An imported orphan that receives its first recoverable payload does need a new ingestion
position, while keeping its old canonical ID and timestamp.

“Known identities still resolve” means they are never evicted or reassigned. A cold identity
resolves through the durable exact authority; if that authority is unreachable, the result is a
typed retryable failure, not a new identity. Neither path bypasses channel/waiter bounds or a
poisoned writer. Healing a binding-only orphan also needs a payload slot.

`Persisted` need not wait behind a publication blocker. Reclamation waits for the same stream's
publication: separating those states keeps acknowledgements honest without deleting evidence
needed to finish discovery. Other streams may publish and reclaim independently. Global finite
disk/index limits and per-project quotas still apply; exhaustion stops admission rather than
abandoning messages.

### Common state model

Recovery/reclamation owns the exact encoded state; the semantic model shared by all documents is:

```text
Prepared (no accepted payload)
   → Appended/Pending
   → Mirrored
   → Persisted
   → Stream projection ready (contiguous batch quorum-acknowledged; stream-level)
   → Stream published (last_published_seq covers the record; stream-level)
   → Sealed (bits 0-1 + published prefix; payload eligible for removal)
   → IdentityOnly (selected replacement has dropped payload, never the binding)
```

These are proof milestones, not independent databases or actor classes. `LiveNotified` is an
orthogonal best-effort event. `Deferred` and `Quarantined` annotate retained work; neither erases
the binding, assigns another ID, consumes another sequence on retry, or authorizes removal.
A quarantine may be repaired and retried; there is no phase-1 discard/skip transition.
An ordinary canonical/publication quarantine blocks only its own stream's discovery. A quarantine
caused by an identity/invariant breach (for example, a mirror disagreement that proves the local
authority was incomplete) additionally fails new admission closed globally until investigated.

`ImportedBindingOnly` has no new accepted payload or ingestion position until a matching resend
is appended. `HistoricalComplete` requires separate offline message/projection/side-effect proof;
claims alone never establish it. A completed duplicate may resolve offline from retained proof,
but an imported binding needing healing must pass the payload/control capacity checks.

## 4. Decisions that must be approved before implementation

- **Failure-model name:** `LocallyAccepted` promises process-crash recoverability only, not
  kernel, power, disk, or host-loss recovery. A later fsync mode is a different promise and benchmark.
- **Single authority:** enforce one process per directory with an OS lock, and operationally forbid
  another authority using a different directory. Filesystem locking is not a distributed fence.
- **Identity history:** preserve existing exact mappings through the complete offline import. The
  durable authority retains them indefinitely; RAM residency is a bounded hot window, and a cold
  miss is resolved exactly, never guessed. Approve the retention/client-novelty decision before
  Stage 4.
- **DM mapping:** audit the complete legacy pair/conversation inventory and reject ambiguous
  mappings. Approve a collision-prevention/migration contract before admitting new pairs; reusing
  delimiter-derived UUIDs without a local exact-pair collision guard is not safe.
- **Storage failure:** fail closed on partial append / uncertain I/O. A healthy retained filesystem is
  a precondition; a checksum detects corruption but does not repair it.
- **Sync publication:** approve dense stream-local positions, bounded per-stream state, conditional
  publication heads and the cursor cutover; a sequence assigned before persistence is insufficient
  on its own. The initial global-prefix/global-bucket draft was rejected during adversarial review:
  it coupled tenants and made quiet streams scan unrelated traffic.
- **Client capabilities:** add acceptance notifications without relabelling `Persisted`, and migrate
  synchronization cursors explicitly. Production-client source is absent (the demo is not proof of
  production support), so compatibility is not assumed.
- **Room reads:** approve the typed room-sync/current-membership assertion protocol. The existing
  UUID-only DM sync and caller-less room-history RPC cannot simply be reused. Until that gate is
  satisfied, room catch-up must be explicitly unavailable, not advertised as guaranteed.
- **Authority security:** disable every legacy minting endpoint before the final import. The new
  supplied-identity method requires an authority-specific credential and cannot run in insecure mode.
- **Storage and privacy:** provision and verify retained storage outside the container writable
  layer, correct service ownership, encrypted-at-rest storage and protected backups. Define access,
  export retention and privacy-erasure obligations explicitly: deleting a retained binding changes
  the indefinite deduplication contract and is not an automatic cleanup action.
- **Repair and isolation:** approve an audited repair that resumes the same canonical identity and
  stream position, plus per-stream/per-project unretired-pending caps. Without repair, a valid
  quarantined message can never resume; without caps, one blocked stream can consume the shared
  outage budget and stop admissions for unrelated tenants.
- **Evaluation gate:** compare against SQLite under the same failure model before selecting custom.
- **Rollback:** never roll back by deleting a journal containing locally accepted pending work.
  A breaking downgrade that cannot consume retained work is not a rollback path.

## 5. Future distributed direction

Keep scoped identity, canonical envelope, admission outcome, persistence completion, and sync-cursor
meaning stable. Do not publish physical file offsets as identities.

A second gateway needs exclusive scope ownership, fencing checked by writers, and a safe transfer
of pending work and historical identities. A local lock or sticky load balancer alone supplies none
of that. A replicated queue/log can replace this local journal; building consensus on top of it is
not an assumed next phase.
