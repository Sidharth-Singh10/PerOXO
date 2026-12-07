# Adversarial architecture review

**Status: in review; no implementation approval.** This records design counterexamples, not
executed crash tests. Independent reviewer results and final dispositions must be recorded before
calling the package review-complete.

## Review method

Specialists draft non-overlapping documents against the frozen reliability baseline. The integrator
checks cross-document invariants, then fresh independent reviewers attack the proposed contracts.
An author's own confidence is not evidence that a counterexample has been excluded.

## Integration counterexamples

| Counterexample | Required disposition |
| --- | --- |
| Accept after userspace buffering, then SIGKILL before kernel write | Complete kernel-visible frame before acceptance **or live visibility**; no userspace-buffer-only success |
| Replace process-only boundary with mandatory per-message fsync | Do not silently change the selected failure model or comparator; stronger mode is separately approved and measured |
| Remove live LWT but introduce a remote sequence allocator before admission | Logical sequence belongs to the complete local admission frame; remote projection/publication runs asynchronously |
| Let local provisional ID reach recipients, discover old claim later | Full historical import plus exclusive local authority; exact conflict check before live. Unexpected mirror mismatch is an invariant failure, not normal ID remapping |
| Drop completed local bindings and consult Scylla on a later duplicate | Retain the durable exact authority indefinitely; local hot bindings may be evicted only to exact cold lookup |
| Keep only a hash of the scope after compaction | Preserve the exact scoped key; payload fingerprints retain the existing cryptographic assumption, not a new cross-scope aliasing contract |
| Call the existing minting claim RPC with a preassigned local ID | Specify a new authenticated create-or-verify supplied-canonical-identity protocol; existing write enforcement stays |
| Assign message 2, persist 2, advance cursor while 1 remains pending | Advance only over a proven completed contiguous prefix; publication and chronological order are distinct |
| Page contains 200 rows below ceiling H, return cursor H | Return last delivered sequence while more rows remain; move to H only after proving that scope's interval exhausted |
| Orphan old claim has no payload; migration drops it | Preserve its binding. Matching retry can supply payload under the old ID with a new ingestion sequence |
| Quarantine accepted message, operator silently skips it to unblock all tenants | Retain and block until repair. Any terminal skip/tombstone contract requires separate explicit approval |
| Complete checksum mismatch in the last segment is called a torn tail | Fail closed. Only a provably incomplete EOF suffix in the final active segment may be sealed |
| One write fails partially, later writes are appended behind it | Latch admission closed; no later append until explicit safe recovery |
| Payload is reclaimed after one message-row write | Completion includes every required side effect, identity mirror and safe sync publication |
| Per-message retry deadline expires and the scheduler discards it | Attempt budget is not retention; retain and reschedule bounded work |
| Directory lock is treated as cross-gateway fencing | A different directory bypasses it. Phase 1 requires operationally exclusive authority and prohibits independent live writers |
| Advertise <5 ms Persisted by timing only local acceptance | Separate milestones and unresolved latency tradeoff. Existing claim observations are not WAL measurements |
| Compare custom no-fsync acceptance to SQLite FULL commit | Compare equivalent process-crash contracts, including SQLite WAL/NORMAL |
| Run a pre-freeze snapshot and label it the final reliability commit | Record exact source and binary provenance; old results remain descriptive snapshot results |

These are mandatory corrections to initial drafts, not evidence of implementation defects: no WAL
code exists in this branch.

## Independent reviews

Fresh DeepSeek V4.1 Flash 1017 ECC reviewers independently examined:

1. **Filesystem/reclamation:** framing boundaries, syscall semantics, generation selection,
   descriptor rebasing, compaction space, identity survival and lock inode lifetime.
2. **Identity/security/migration:** competing claim producers, replica-under-read imports, future
   legacy clocks, nullable historical client IDs, rollback obligations, room authorization and
   authority credentials.
3. **Synchronization/actors:** first review completed; follow-up of the stream-local revision
   is in progress.

The first two reviews saw moving drafts, before record/recovery documents were available. Their
reports are not an all-clear. Several findings identified text already being corrected; the
non-duplicated findings below govern integration and require follow-up review of the final snapshot.

| Independent finding | Disposition in this package |
| --- | --- |
| Remote minting RPC remains usable after import | Require disablement on every instance before final snapshot and probe before opening traffic |
| Repeating an under-read export count/digest misses the same replica's claims | Add reconciled-source/RF/DC/scan-consistency evidence; target-cluster export procedure remains a Stage 6 gate |
| Future-dated legacy ID poisons global clock or becomes unwritable | Abort migration on out-of-bound clock inventory; do not drop binding or bypass the future-time write gate |
| In-place `import_complete` header rewrite tears | Install completion via verified generation/atomic selector protocol, never segment-header mutation |
| NULL legacy client UUID prevents matching real stored history | Match canonical row/parties; use the claim's client UUID for fingerprint; NULL is unknown, not unequal |
| Untouched orphan bindings permanently block rollback | They are non-blocking if no new local payload was accepted and their old DB binding remains intact |
| Quarantined accepted payload cannot be drained during rollback | Deliberate safety restriction: retain compatible journal ownership until repaired; archive-only rollback is not delivery preservation |
| One tenant can consume capacity; global prefix creates cross-tenant denial of service | Add per-project quotas and replace the proposed global publication prefix with dense stream-local prefixes; global storage/index limits still apply |
| Generic shared-secret or insecure mode can invoke the new mirror | Require separately enrolled authority-specific permission/credential and prohibit insecure mirror mode |
| Signed room cursor is mistaken for membership authorization | Add typed room stream and a fresh per-request RoomActor membership assertion gate; until approved refuse room sync |
| Old cursor after initial bootstrap is stranded | Typed capability-negotiated reset to scoped zero cursor after complete bootstrap; no reset as a substitute for recovering lost accepted data |
| Physical LSN, byte offset and logical admission sequence are conflated | Separate coordinates; stable logical completion targets, generation-qualified physical locators |
| Stale descriptor aliases bytes after replacement | Quiescence/invalidation and identity/digest-checked re-resolution required in reclamation protocol |
| Seal deletes the only local exact binding | Seal authorizes payload removal only; deletion requires selected replacement preserving every locally retained binding |
| Replacement generation cannot fit beside old data | Reserve full replacement arena and control/recovery headroom before admission; scheduler in-flight count is not the pending-byte budget |
| Quarantine holds every per-session waiter forever | One session waiter per record plus finite absolute deadline; release waiter slot without cancelling accepted work |
| Active segment must equal the manifest's initial empty-file size | Distinguish active minimum/protected extent from immutable sealed exact extent; scan valid active EOF rather than rejecting every post-append restart |
| Authority epoch and sync dataset epoch share one ambiguous field | Separate enrolment from dataset identity and bind both where required; an ordinary restart never invents either |
| Bootstrap installs remote heads before local stream counters survive | Select complete local manifest/STREAM state first; fail closed if a remote head exceeds locally justified `next_stream_seq - 1` |
| Lowering the configured stream cap truncates retained counters | Refuse startup or migration when retained streams exceed capacity; never truncate a counter and reuse a sequence |
| Quarantine has no repair operation, so "retained until repair" is prose | Add an approved versioned repair that re-drives the same identity/position after the fault is fixed; never discard, skip or renumber |
| A blocked stream consumes the global pending budget and stops all admission | Enforce per-stream and per-project pending caps before append; reject only that stream's new work, never evict |
| Publication head advances past a record whose projection row is missing | Ordered batch writes all rows, waits for quorum acknowledgements, then CASes the contiguous head; per-record READY is optional |
| Indeterminate create-vs-advance on a zero head is resolved by an absent read | Absent and zero are different conditionals; retry the same idempotent conditional and use serial reads only to interpret an explicit failure |
| Rotation acknowledges in a new file before listing it | Create and verify empty segment, atomically select it in the manifest, then allow the first append; unlisted data-bearing files are never silently deleted |
| Dense stream counters disappear during payload compaction | Persist stream sequence in payload/binding state plus bounded stream checkpoint records; include stream state in memory/arena budgets |
| A stale completion below the snapshot base is ignored | Apply by exact retained admission/canonical/fingerprint binding; pending work below a snapshot base can still advance |
| Projection READY is set from a local read-back, so the head can outrun quorum visibility | Superseded by P2: the ordered batch requires quorum acknowledgements before the head CAS; per-record bit 2 is optional |
| Repair attempt budget exhaustion becomes a permanent silent block | Exhaustion stops the standard path but is client-visible and recoverable by an explicitly approved, capacity-checked budget extension; never discard |
| Snapshot folds repair records and loses the attempt bound | Retain the bounded repair state per quarantined binding across checkpoints, or carry its fields explicitly; folding without them is not allowed |
| Quarantine metadata has an independent cap smaller than the admitted population | Capacity for quarantine/repair must cover every record that can fail; exceeding an alert threshold must not refuse to record a required quarantine |
| Mirror conflict has no defined remediation | Treat as an integrity event: verify exact binding; a same-payload duplicate may proceed only through an approved client-visible alias, otherwise stay blocked. Never prefer an id silently |
| Head lost after startup yields an empty "caught up" page for a cursor at zero | Consult retained local stream state: a stream with prior published positions fails closed on an absent head; only a genuinely new stream returns H=0 |
| Poison marker is best-effort but restart auto-seals an unmarked tail | Recovery checks the incident interlock first; without positive cleanliness evidence it fails closed instead of sealing an acknowledged tail |

Independent review does **not** substitute for future fault tests. Findings about the concrete
record format and replacement selector remain pending until their final documents are reviewed.

### Synchronization review decisions

- **Accepted:** globally numbered buckets have unacceptable sparse-stream read amplification even
  with bounded work per call. The proposal now commits global internal admission order plus a dense
  per-stream sequence in each full payload frame. Public cursors and bucket keys use the latter.
- **Accepted:** per-stream publication heads remove unnecessary cross-tenant prefix HOL. Counters,
  proof joins and heads must be bounded and survive compaction; this is not free state.
- **Accepted:** intra-record order is mirror → canonical side effects/membership → projection.
  The selected P2 ordered publisher writes dense projection batches in `stream_seq` order, waits for
  all quorum acknowledgements, then CASes the head; per-record READY/PUBLISHED are optional and not
  reclamation proofs.
- **Accepted:** deterministic bootstrap manifests, dense-range verification, legacy cursor reset,
  persistent signing keys, authorization-read consistency, finite waiter lifetime and reader
  quiescence are explicit gates.
- **Not adopted as mandatory:** replacing publication CAS with a custom monotone database
  mutation-timestamp protocol. It is a viable separately provable alternative, not automatically
  safer or faster. The proposal keeps conditional per-stream updates with serial timeout
  resolution, batching and measured cost; it never combines `USING TIMESTAMP` with a condition.
- **Not accepted:** a verified exhausted numeric scan boundary necessarily skips messages. The
  global-bucket draft was rejected for cost/isolation, not because that statement was proven.
- **Not accepted:** archiving a quarantined accepted payload permits an old binary to resume while
  unable to consume it. That would weaken the required eventual persistence/recovery contract.
  Keep a compatible journal owner until repaired and drained, or seek a separately approved contract.
- **Third independent audit:** found the projection-READY/quorum ambiguity, repair-attempt and
  quarantine-cap liveness gaps, mirror-conflict remediation gap, head-loss read path, and roadmap
  gate gaps. The package now requires the ordered projection batch to be quorum-acknowledged before the head CAS, retains bounded
  repair state, sizes quarantine metadata to the admitted population, defines mirror-conflict as a
  global integrity gate with no silent id preference, consults local stream state on an absent head,
  and records the missing replicated/room/repair/privacy/client gates in the roadmap.
- **Arithmetic independently checked:** a review claimed the snapshot-header field list summed to
  168 B rather than 160 B. Executing the listed widths gives **160 B**; that finding was not adopted.
  All final fixed-width sums were re-executed: ADMIT 122, IDENTITY 98, COMPLETE 60, QUARANTINE
  270, QUARANTINE_CLEAR 610, STREAM 445, snapshot header 160 / trailer 72 / meta 368,
  manifest 195 after adding `K`.
- **Capacity example corrected twice:** the first `N_MAX` was not derivable from the stated RAM
  budgets, and the later pass still under-sized quarantine metadata. The authoritative worked
  example now uses `RAM_TOTAL = 2 GiB`, quarantine capacity equal to the admitted population, and
  three bounded repair attempts: `N_MAX = 2,458,049`, `FULL_ARENA = 2,650,123,269 B`, peak
  `6,086,097,105 B`, exact `Qmin = 4.874 GiB`. Benchmark numbers cite `RECOVERY` §8 and remain
  provisioning inputs, not measured results.

## Refinement pass (2026-12)

| Finding | Disposition |
| --- | --- |
| Indefinite in-memory identity index is operationally unusable: `N_MAX` fills in 40.97 min at 1k/s | Replaced by a bounded hot index over a durable exact authority; cold misses resolve exactly, never by guessing. Recommended per-device sequence removes the new-message lookup. See IDENTITY §9. |
| Bounded retention alone silently duplicates old retries | Rejected. Absence is ambiguous without a complete store or a client novelty proof. The design distinguishes present / proven absent / unanswerable. |
| Bloom filter as a capacity substitute | Rejected: O(n), false negatives if evicted levels are dropped; may only optimize a complete authority. |
| Conversation identity delimiter collision | Proven code defect with cross-pair read impact. Independent assessment and phased remediation in `CONVERSATION_IDENTITY_DEFECT.md`; migration blocked until Phase 0/1. |
| Custom-vs-SQLite evaluation was too late | Moved to Stage 0.5 with a pre-registered decision rule before broad implementation. |
| First slice too broad | Reduced to an isolated crate: codec, strict scan, one append owner, lock; no actors, identity, sync, migration or compaction. |
| Per-record READY/PUBLISHED joins were more complex than necessary | Replaced by P2 ordered per-stream publisher and stream-level prefix; bits 2-3 remain optional in the v1 bytes. Subject to fresh review. |

## Residual approval gates

- Accept the process-only recovery boundary and retained-storage operational assumptions.
- Approve the identity-retention decision: bounded hot index + durable exact authority, and either
  the per-device sequence client change (recommended) or the no-client-change cold-lookup fallback.
- Approve dense stream-local publication, the P2 ordered-publisher semantic amendment, and
  same-stream blocking.
- Approve per-stream/per-project retention caps and the approved quarantine-repair procedure.
- Resolve the aspirational Persisted latency target versus asynchronous backend LWT verification.
- Approve the client cursor/acceptance protocol migration and complete historical import.
- Approve the conversation-ID Phase 0 inventory and Phase 1 guard before any WAL cutover.
- Select custom storage only after the Stage 0.5 equivalent-guarantee evaluation; otherwise use SQLite.

No passing test or benchmark in the frozen baseline validates the proposed WAL. Future crash,
corruption, migration, concurrency and replicated-read tests are implementation gates.
