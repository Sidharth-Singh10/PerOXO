# Identity, obligations and retention

**Status:** core contract implemented through Phase A-C; Phase D is not passed
and authority cutover is not approved. Production LWT remains the current
authority. `docs/wal/` is frozen historical input. **[I]** implemented, **[P]**
proposed, **[A-C]** evaluated by current evidence only.

Source status: reviewed against the uncommitted draft snapshot; the immutable code
freeze is not yet committed. Earlier snapshot references are not HEAD evidence.
Draft evidence: 8 lib + 25 integration tests pass; target clippy; not acceptance.

## 1. Exact identity

A logical message is the exact immutable scope:

```text
(project_id, sender_id, kind, destination_id, client_message_id)
```

`kind` is 1 DIRECT / 2 ROOM. Core schema `identities` uses this exact primary key
and stores canonical id/time/fingerprint/status **[I][A-C]**. The bound id/time
never changes; a known key resolves before capacity rejection. A hash is only an
index, never the equality decision. Payload reclamation never removes the
binding. There is no TTL.

## 2. Fingerprint is production-exact

Core `payload_fingerprint` now matches production byte-for-byte **[I][A-C]**:

```text
SHA256("peroxo.message-identity.v1" ||
       LP64(project) || LP64(sender) || LP64(destination) || LP64(content) ||
       kind_u8 || client_message_id[16])
LP64(x) = u64_be(len(x)) || x
```

The client UUID is included because production includes it; server UUID and
timestamp are not. Domain, field order, length width and framing are fixed.
Production vectors are pinned in the core tests. Do not "improve" this function
or permit a mirror to rewrite the canonical id.

A mirror response with a **different canonical id for the same fingerprint** is
an invariant conflict, not a duplicate. Stop/quarantine before visibility where
possible and never overwrite either binding.

## 3. Clock and the hard authority cutover

The core has a durable `clock_state` high-water, clock sequence, rollover and
lead bound **[I][A-C]**. That is a core capability, **not** authorization to mint
in production. Production keeps `Uuid::now_v1` and its future-skew policy until an
explicit versioned local-authority cutover is approved.

At that cutover only:

- allocate server-side 100 ns ticks from `max(now, last_tick+1)`, persist the
  high-water, and derive `canonical_timestamp_ms` from the exact tick;
- preserve every imported historical canonical tick/UUID exactly and seed the
  high-water at or above the verified imported maximum;
- retain the production future-event/skew policy until separately approved;
- never use a client tick.

A different local clock or node id is not a fence. No local mint, ack or live
publication may run in parallel with production LWT (see G-AUTHORITY in
[`ARCHITECTURE.md`](ARCHITECTURE.md)). Shadow work may only read/record existing
canonical identities or use offline synthetic data.

## 4. Orphan bindings and import completeness (H3)

The core cannot represent an imported claim without a pending payload:
`identities` requires an admission locator, every identity path loads a `pending`
row, and `journal_meta` has no `import_complete` marker **[I]**. That is a
**missing integration feature**, not a success.

Required design before G-AUTHORITY:

- a binding-only state with nullable admission/stream locators, or an equivalent
  representation that does not require a fabricated `pending` row;
- orphan claims imported with exact scope, canonical UUID/time and fingerprint;
  no payload or DB completion is invented;
- a healed resend keeps the **original UUID/time**, creates a pending row only
  when a payload actually arrives, and allocates a new admission/stream position
  only then;
- a durable `import_complete` marker with source digest/count and dataset scope.

`import_complete = false` must block unknown-miss admission in any production
candidate until a verified cutover. An isolated synthetic `initialize` is valid
for evaluation only, never as evidence that production history is complete.

## 5. Mirror, persistence and publication obligations (M1)

The core exposes `mark_persisted` and the evaluation-only
`simulate_publish_streams`/`simulate_publish_admissions` **[I][A-C]**. These are
**synthetic local state transitions**, not a real mirror, database persistence or
P2 publication proof. They must not authorize production payload deletion.

Per-record obligations needed for production:

| Obligation | Proof |
| --- | --- |
| Mirror | chat-service/Scylla row matches canonical id, timestamp and fingerprint; verify-only, no mint |
| Persisted | canonical message row plus every required conversation/room/membership side effect confirmed |
| Published | stream's contiguous P2 projection/head covers this `stream_seq` |

A completion names the exact binding and is verified; retries are idempotent and
never mint. A conflict is quarantined, not overwritten. Until real mirror,
persist and P2 proof exist, reclaim is evaluation-only.

## 6. Quarantine

Core `quarantine_batch` moves 1/2 to state 4, and reclaim excludes state 4
**[I][A-C]**. But the schema has no reason/scope field: that remains an
integration gap.

A production quarantine must record a reason scoped to the message/stream, block
that stream's contiguous publication and reclaim, and consume the configured
pending/storage cap. It never discards the envelope or binding. A global identity
invariant breach (for example different id/same fingerprint) additionally fails
new admission closed. Repair preserves the same canonical id, timestamp,
fingerprint and stream position.

## 7. Sequences and reclamation

- `admission_seq` is global internal order. `stream_seq` is dense per typed
  stream and is the only local publication coordinate.
- Duplicate/conflict consumes no sequence. An imported orphan that later heals
  preserves its old canonical id/time and receives new positions only with a real
  payload.
- Core reclaim requires state 3 **and** the stream's `published_through_seq`
  covering the row, and never removes the identity **[I][A-C]**. A bare published
  flag without the watermark does not reclaim.
- Production reclaim also requires the real mirror/persist/P2 obligations in §5.

## 8. Retention, storage cap and identities

Identities are retained indefinitely. On a balanced workload only pending payload
and WAL are bounded; the identity table keeps growing and eventually causes typed
admission rejection. That is expected, not silent eviction.

`validate_bounded` is enforced by both `initialize` and `open_existing`
**[I][A-C]**: `max_storage_bytes` and `max_identities` must be non-zero unless
`unsafe_allow_unbounded` is explicitly true (default `false`). Acceptance must
use finite caps and no unsafe flag; evaluation pre-registers a finite cap with an
environment capacity/safety rationale. The checkpoint candidate reserve is at
least 528 MiB ([policy](CHECKPOINT_POLICY.md)). Never evict identity state.

## 9. Failure residual (H2)

A local `COMMIT` outcome is process-crash recoverability on a healthy kernel with
retained files, not unqualified durability. Power loss, reset, filesystem loss or
restoring an older snapshot can lose the canonical binding; a retry can then
create a second identity unless remote reconciliation fences and resolves it.

This assignment does not authorize changing that failure model. A process-crash
test cannot prove power-loss identity. Future recovery after suspected
authority/file loss must fence and reconcile remote/import state, not treat a
missing local binding as new. A restored backup is not a complete record of later
acknowledgements.

## 10. Validation parity (H5, fixed)

`validate_content` matches gateway input validation: at most 4,000 **characters**
and 16,000 UTF-8 bytes, trimmed-empty rejected, control characters except CR/LF/
tab rejected; IDs are non-empty ASCII graphic, at most 128 bytes **[I][A-C]**.
This is tested core behaviour, not Phase D acceptance.

## 11. Blockers

1. Binding-only/orphan representation and `import_complete` marker.
2. Verified complete import and seeded high-water.
3. Real per-record mirror obligation and production reclaim gate.
4. Quarantine reason/scope fields.
5. G-AUTHORITY cutover; no parallel local mint/live.

These are pending integration gates, not blockers to the already-run A-C core
evaluation or Phase D storage acceptance.
