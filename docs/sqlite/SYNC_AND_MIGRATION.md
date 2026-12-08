# Lifecycle, backup, sync and migration

**Status:** design only; no production migration, deployment or LWT cutover is
authorized. The core lifecycle/lock/clock work is Phase A-C **[I][A-C]**; Phase D
is not passed. `docs/wal/` is frozen historical input. **[P]** proposed.

Source status: reviewed against the uncommitted draft snapshot; the immutable code
freeze is not yet committed. Earlier snapshot references are not HEAD evidence.
Draft evidence: 8 lib + 25 integration tests pass; target clippy; not acceptance.

## 1. Lifecycle and local validation

Actual core API **[I][A-C]**:

- `Journal::initialize` creates a new authority; `open_existing`/`open` never
  create a missing database, refuse an empty file, a WAL-only remain, symlink,
  wrong `application_id`, wrong schema version, wrong authority or dataset
  epoch, and take a stable advisory writer lock.
- `journal_meta` stores authority id, dataset epoch, next admission and
  initialization; `clock_state` stores durable tick/sequence/node high-water.
- `open_existing` validates meta/clock before admission; all local SQLite work is
  local and short. `initialize` is an administrative/test path, not service
  startup.

Still missing for migration/integration: `import_complete` with source
digest/count, orphan/binding-only representation, and authority generation (see
§3). A synthetic isolated `initialize` is valid for evaluation only; it is not
evidence that production claims/history are complete.

## 2. Failure model and backup (H2)

`synchronous=NORMAL` in WAL is process-crash recovery on a healthy kernel with
retained files. A local `COMMIT` outcome is **not unqualifiedly durable**. Power
loss, reset, filesystem loss or restoring an older snapshot can lose the
canonical binding; a retry can then create a second identity unless remote
reconciliation fences and resolves it.

- A process-crash test cannot prove power-loss identity.
- A restored backup is an older snapshot, **not proof** that later acknowledged
  journal entries survive. Record the RPO gap; never present restore as complete
  rollback or claim snapshots contain the last acknowledgements.
- Future recovery after suspected authority/file loss must fence and reconcile
  remote/import state; it must not mint a miss.

Use SQLite's online backup API, not a naked `.db` copy. The persistent state is
the `journal.db` + `-wal` + `-shm` trio; the WAL is part of the database and must
not be deleted, copied alone or separated. The last connection normally
checkpoints and may remove sidecars; never do that by hand.

The reviewed `Cargo.toml` does not enable rusqlite `backup`; that is a missing
implementation gate. Backup verification must check identity/schema/authority/
dataset/import state and `integrity_check`; restore must fence every old writer
**before** resuming and must state the RPO gap.

## 3. Authority generation and external fencing (H4)

The core lock is a per-database advisory lock plus `authority_id`/node. It does
**not** stop a cloned database at `/a` and `/b` with separate locks. A persisted
generation or node id alone cannot stop a cloned pair or fence an old writer;
nothing about a generation is automatically enforced by code.

Proposed **[P]**: an explicit authority generation plus an external/operational
lease or fence held by the deployment. The generation is recorded in authority
metadata, exported with the journal, and checked at every startup and write
activation. The external fence must reject an older generation before it can
open a writer; a cloned `/a` and `/b` must not both hold a valid lease.

Restore requires proof that the old writer is stopped or externally fenced, then
a generation advance and gap reconciliation. Reconciliation compares the restored
snapshot's last known acknowledgements with the remote/import state and reports
the gap; it must not mint a missing local key. Dataset epoch is not an authority
fence. No generation-based cutover is claimed until the fence is implemented and
tested.

## 4. Historical import and hard cutover (H1/H3)

Until explicit G-AUTHORITY cutover, production LWT remains the production
authority and local SQLite must not mint/ack/live in parallel. The cutover
requires:

- verified **complete** import of every `message_identity` row at a stopped
  world, including orphan claims with no message row;
- binding-only representation with nullable admission locators, or equivalent,
  so an orphan does not require a fabricated pending row;
- a durable `import_complete` marker and source digest/count; `false` blocks
  unknown-miss admission in any production candidate;
- healing a resend under the **same historical UUID/time**, allocating a pending
  row/position only when a real payload arrives;
- every legacy mint fenced, one local canonical authority, Scylla mirror
  verify-only, and a mirror disagreement treated as a global integrity event.

A mirror response with a different id for the same fingerprint is a conflict:
stop/quarantine before visibility where possible, never overwrite. No silent
migration, historical rewrite, conversation split or rekey is authorized; those
need a separate approved runbook and inventory disposition.

Import is stopped-world and all-or-nothing. Count and digest the complete source,
re-read the count/digest after the scan, record RF/DC/scan consistency and use a
verified snapshot or reconciled replica set; a live single-replica page walk is
insufficient. Abort on any source change, under-read or unexplained claim. An
orphan is a binding-only record, not a fabricated message and not a sync proof;
claims alone do not prove historical message rows or publication.

## 5. Sync boundary (M6)

`stream_seq` is only the local publication coordinate. The existing production
sync cursor is a message-ID/UUID cursor whose late-arrival hole is unresolved: a
message stored later with an older id can be skipped. Stream-local P2 does not by
itself close that hole. No production cursor mechanism is implemented or
validated here.

G-SYNC must pass before deployment. A storage acceptance pass is not a sync pass,
and a published local watermark is not a production cursor.

## 6. Security and data access

The production exposure inventory is unknown. Any inventory must use read-only
exports against an authorized snapshot; this assignment performs no production
access. Findings need written disposition before migration. Split/rekey is not
authorized. G-SECURITY is reviewed independently; cherry-pick only after review.

## 7. Tests and blockers

Required before migration/deployment:

- initialize/open-existing and lock tests against the frozen artifact;
- verified complete import including orphans, import-complete false/true,
  binding-only heal preserving UUID/time;
- external authority lease/generation fence and clone/restore test;
- backup/restore via SQLite API with RPO-gap acknowledgement;
- real mirror/persist/P2 proof, not synthetic `mark_persisted`/`simulate_*`;
- G-SYNC cursor mechanism resolving late arrivals;
- Phase D performance/SIGKILL acceptance and running-executable runtime record;
- source manifest/commit freeze.
- G-AUTHORITY is separate from G-STORAGE; a storage pass does not authorize
  migration or cutover.

Blockers: orphan/import-complete representation; authority generation/external
fence; backup feature; real mirror/persist/P2 proof; redrive driver; production
sync; Phase D. No production integration or LWT removal is authorized. Import,
fencing, real mirror and actor/sync work are pending integration gates, not
prerequisites for the already-run A-C evaluation.

## 8. Sources checked

- SQLite WAL, backup and pragmas: <https://sqlite.org/wal.html>,
  <https://sqlite.org/backup.html>, <https://sqlite.org/pragma.html>.
- SQLite 3.51.3 WAL-reset fix: <https://sqlite.org/releaselog/3_51_3.html>,
  <https://sqlite.org/wal.html#walresetbug>.
- rusqlite 0.41.1 `backup`: <https://docs.rs/rusqlite/0.41.1/rusqlite/backup/index.html>.
