//! Bounded, claims-only historical identity staging importer.
//!
//! This binary is an evaluation/integration tool. It does **not** open the
//! admission journal, connect to a broker, read production data, mint a
//! server UUID or timestamp, recompute a payload fingerprint, or create an
//! authority. It reads a pre-exported, disposable historical claim snapshot
//! from local files and writes a *fresh* SQLite staging artifact.
//!
//! # Stage is not activation
//!
//! The output is deliberately **not** an admissible journal:
//!
//! * its `application_id` is `IMPT`, not the journal's `PERX`;
//! * its `user_version` is `1`, not the journal schema version;
//! * it has only `stage_meta` and `stage_claims`, never `journal_meta`,
//!   `clock_state`, `identities`, `pending` or `streams`;
//! * it stores no payload, envelope, admission sequence or stream sequence;
//! * `stage_meta.state` is `incomplete` until a complete marker is committed
//!   after a full re-scan, digest comparison and `PRAGMA integrity_check`.
//!
//! Core `Journal::open_existing` rejects this file at its journal-mode,
//! application-id and schema checks before any claim table is interpreted.
//! `verify` rejects an incomplete artifact and refuses to call it admissible.
//! Activation is a separate,
//! lead-owned slice: it must verify the complete marker, import the preserved
//! bindings into the real journal (including binding-only orphans), seed the
//! durable clock high-water at or above the imported maximum, fence every
//! legacy mint, and only then consider admission. This tool does none of that.
//!
//! # Input contract
//!
//! The input is two local files: a strict manifest and a strict data file.
//! Both are ASCII/UTF-8 with LF line endings only. The manifest is a flat
//! `key=value` file with no blank lines, no comments, no duplicate keys and no
//! unknown keys. Required keys, in any order:
//!
//! ```text
//! format=peroxo.identity-claim-snapshot
//! format_version=1
//! encoding=hex-fields-v1
//! ordering=pk-ascending
//! record_type=claim
//! source=message_identity
//! payload=none
//! claim_states=orphan,message_present
//! canonical_time=timeuuid-v1
//! project_id=<lowercase hex of the single tenant/project id>
//! allowed_kinds=<1|2|1,2>
//! dataset_epoch=<positive canonical decimal>
//! snapshot_id=<1..=128 ASCII graphic characters>
//! expected_count=<positive canonical decimal>
//! expected_digest=<64 lowercase hex characters>
//! ```
//!
//! The data file has exactly `expected_count` lines, each ending in one LF and
//! containing exactly eleven tab-separated fields:
//!
//! ```text
//! claim
//! <project_id hex>
//! <sender_id hex>
//! <kind: 1|2>
//! <destination_id hex>
//! <client_message_id: 32 lowercase hex characters>
//! <server_message_id: 32 lowercase hex characters>
//! <canonical_tick_100ns: canonical decimal>
//! <canonical_timestamp_ms: canonical decimal>
//! <claim_state: orphan|message_present>
//! <payload_fingerprint: 64 lowercase hex characters>
//! ```
//!
//! IDs are lowercase hex of their exact UTF-8 bytes. They must pass the core
//! `is_valid_id` gate (1..=128 ASCII graphic bytes). `client_message_id` must
//! be non-nil. `server_message_id` must be an RFC 4122 v1 timeuuid; the
//! explicit tick must equal the tick embedded in it; `canonical_timestamp_ms`
//! must equal the millisecond value derived from that tick. The fingerprint is
//! stored exactly as supplied and is never recomputed because no payload is
//! present. `orphan` means the source claim had no message row;
//! `message_present` means the source observed a message row, but this
//! artifact still carries **no payload** for either state.
//!
//! Rows must be in strict primary-key ascending order:
//! `(project_id, sender_id, kind, destination_id, client_message_id)` as
//! UTF-8 bytes, numeric kind and UUID bytes. Equal keys are rejected as a
//! duplicate/conflict. A unique `server_message_id` index rejects the same
//! canonical server binding appearing under two scopes.
//!
//! # Digest and completion
//!
//! `expected_digest` is:
//!
//! ```text
//! SHA256(
//!   "peroxo.identity-import.claims.v1" ||
//!   for each record in file order:
//!     "peroxo.identity-import.claim.v1" ||
//!     LP64(project_id_utf8) || LP64(sender_id_utf8) || kind_u8 ||
//!     LP64(destination_id_utf8) || client_message_id[16] ||
//!     server_message_id[16] || tick_u64_be || timestamp_ms_i64_be ||
//!     state_u8 (orphan=1, message_present=2) || fingerprint[32]
//! )
//! LP64(x) = u64_be(len(x)) || x
//! ```
//!
//! The complete marker is:
//!
//! ```text
//! SHA256(
//!   "peroxo.identity-import.complete.v1" || version_u32_be ||
//!   LP64(snapshot_id) || LP64(project_id) || dataset_epoch_u64_be ||
//!   expected_count_u64_be || expected_digest[32] ||
//!   manifest_sha256[32] || data_sha256[32] ||
//!   max_tick_u64_be || max_timestamp_ms_i64_be ||
//!   orphan_count_u64_be || message_present_count_u64_be
//! )
//! ```
//!
//! The raw manifest and raw data SHA-256 values are recorded for provenance.
//! `verify --manifest` and `verify --data` re-check them; `verify` without
//! those options still re-scans the artifact and checks the internal marker.
//!
//! Rows are consumed with a bounded line buffer and durable per-batch commits;
//! the tool does not materialize the source file or claim set in memory.
//!
//! # Failure and retry
//!
//! The output path must not exist, including SQLite sidecars. There is no
//! force, overwrite, resume or `INSERT OR IGNORE` path. A failed import leaves
//! the artifact at `state=incomplete`; it is never admissible and must not be
//! activated. Retrying means choosing a **new** output path and using the same
//! source snapshot. A conflict (duplicate scope, duplicate server binding,
//! out-of-order rows, count/digest mismatch) fails closed rather than being
//! ignored.
//!
//! # Proposed core interface for the next slice
//!
//! This is deliberately **not** implemented here; schema and core changes are
//! lead-owned. The staging model uses `PreservedClaim` and `CompletedStage`
//! with these fields; the next slice should preserve the same claim fields in
//! its own contract and add:
//!
//! ```text
//! pub enum ImportedClaimState { Orphan, MessagePresent }
//!
//! pub struct ImportedClaim {
//!     pub project_id: String,
//!     pub sender_id: String,
//!     pub kind: u8,
//!     pub destination_id: String,
//!     pub client_message_id: [u8; 16],
//!     pub server_message_id: [u8; 16],
//!     pub canonical_tick_100ns: u64,
//!     pub canonical_timestamp_ms: i64,
//!     pub payload_fingerprint: [u8; 32],
//!     pub state: ImportedClaimState,
//! }
//!
//! pub struct ImportMetadata {
//!     pub snapshot_id: String,
//!     pub project_id: String,
//!     pub dataset_epoch: u64,
//!     pub expected_count: u64,
//!     pub claim_digest: [u8; 32],
//!     pub manifest_sha256: [u8; 32],
//!     pub data_sha256: [u8; 32],
//!     pub max_tick_100ns: u64,
//!     pub max_timestamp_ms: i64,
//!     pub orphan_count: u64,
//!     pub message_present_count: u64,
//!     pub complete_marker: [u8; 32],
//! }
//!
//! pub enum ImportClaimOutcome {
//!     Inserted,
//!     AlreadyExact,
//!     Conflict(ImportConflict),
//! }
//!
//! pub struct ImportConflict {
//!     pub existing: ImportedClaim,
//!     pub incoming: ImportedClaim,
//! }
//!
//! pub struct ImportedClaimKey<'a> {
//!     pub project_id: &'a str,
//!     pub sender_id: &'a str,
//!     pub kind: u8,
//!     pub destination_id: &'a str,
//!     pub client_message_id: &'a [u8; 16],
//! }
//!
//! impl Journal {
//!     // Binding-only: no admission_seq/stream_seq/pending row for an orphan.
//!     pub fn import_claim(
//!         &mut self,
//!         claim: &ImportedClaim,
//!     ) -> Result<ImportClaimOutcome, JournalError>;
//!
//!     // Durable marker + clock high-water. Exact retry is idempotent;
//!     // any count/digest/scope disagreement fails closed.
//!     pub fn finalize_import(
//!         &mut self,
//!         metadata: &ImportMetadata,
//!     ) -> Result<(), JournalError>;
//!
//!     pub fn import_complete(&self)
//!         -> Result<Option<ImportMetadata>, JournalError>;
//!
//!     // Heals only an existing orphan with the exact stored scope and
//!     // fingerprint. Preserves the stored server_message_id/tick/time and
//!     // allocates a pending/admission/stream position only because a real
//!     // payload has arrived. It never mints a new canonical identity.
//!     pub fn heal_orphan(
//!         &mut self,
//!         key: &ImportedClaimKey<'_>,
//!         payload: &[u8],
//!     ) -> Result<Admission, JournalError>;
//! }
//! ```
//!
//! The real schema will need a binding-only representation (nullable admission
//! locator or an equivalent imported-claim table), an `import_complete` marker
//! with source scope/count/digest, a unique `server_message_id` binding, and
//! unknown-miss admission blocked while import is incomplete. Those are not
//! changed by this tool.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, named_params, params, types::Type};
use sha2::{Digest, Sha256};

use sqlite_journal::journal::{is_valid_id, tick_to_ms, timeuuid_tick};

const IMPORTER_VERSION: &str = "peroxo-identity-import/1";
const STAGE_FORMAT: &str = "peroxo.identity-claim-snapshot";
const STAGE_FORMAT_VERSION: i64 = 1;
const STAGE_ENCODING: &str = "hex-fields-v1";
const STAGE_ORDERING: &str = "pk-ascending";
const STAGE_RECORD_TYPE: &str = "claim";
const STAGE_SOURCE: &str = "message_identity";
const STAGE_PAYLOAD_POLICY: &str = "none";
const STAGE_CLAIM_STATES: &str = "orphan,message_present";
const STAGE_CANONICAL_TIME: &str = "timeuuid-v1";

/// Deliberately distinct from `sqlite_journal::config::APPLICATION_ID`
/// (`PERX`). Opening this artifact with the journal core must fail before any
/// schema object is interpreted.
const STAGE_APPLICATION_ID: i64 = 0x494D_5054; // "IMPT"
const STAGE_USER_VERSION: i64 = 1;

const CLAIM_STREAM_DOMAIN: &[u8] = b"peroxo.identity-import.claims.v1";
const CLAIM_RECORD_DOMAIN: &[u8] = b"peroxo.identity-import.claim.v1";
const COMPLETE_DOMAIN: &[u8] = b"peroxo.identity-import.complete.v1";

const KIND_DIRECT: u8 = 1;
const KIND_ROOM: u8 = 2;

const MAX_ID_BYTES: usize = 128;
const MAX_ID_HEX: usize = MAX_ID_BYTES * 2;

const DEFAULT_BATCH: usize = 1_000;
const MAX_BATCH: usize = 5_000;
const DEFAULT_MAX_ROWS: u64 = 10_000_000;
const HARD_MAX_ROWS: u64 = 50_000_000;
const DEFAULT_MAX_LINE_BYTES: usize = 4_096;
const HARD_MAX_LINE_BYTES: usize = 16_384;
const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const HARD_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const HARD_MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

const MANIFEST_KEYS: [&str; 15] = [
    "format",
    "format_version",
    "encoding",
    "ordering",
    "record_type",
    "source",
    "payload",
    "claim_states",
    "canonical_time",
    "project_id",
    "allowed_kinds",
    "dataset_epoch",
    "snapshot_id",
    "expected_count",
    "expected_digest",
];

const STAGE_CLAIM_COLUMNS: [&str; 10] = [
    "project_id",
    "sender_id",
    "kind",
    "destination_id",
    "client_message_id",
    "server_message_id",
    "canonical_tick_100ns",
    "canonical_timestamp_ms",
    "claim_state",
    "payload_fingerprint",
];

const FORBIDDEN_JOURNAL_TABLES: [&str; 5] = [
    "journal_meta",
    "clock_state",
    "identities",
    "pending",
    "streams",
];

const STAGE_DDL: &str = r#"
CREATE TABLE stage_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    stage_format TEXT NOT NULL
        CHECK (stage_format = 'peroxo.identity-claim-snapshot'),
    stage_format_version INTEGER NOT NULL CHECK (stage_format_version = 1),
    importer_version TEXT NOT NULL CHECK (length(importer_version) > 0),
    encoding TEXT NOT NULL CHECK (encoding = 'hex-fields-v1'),
    ordering TEXT NOT NULL CHECK (ordering = 'pk-ascending'),
    record_type TEXT NOT NULL CHECK (record_type = 'claim'),
    source TEXT NOT NULL CHECK (source = 'message_identity'),
    payload_policy TEXT NOT NULL CHECK (payload_policy = 'none'),
    claim_states TEXT NOT NULL
        CHECK (claim_states = 'orphan,message_present'),
    canonical_time TEXT NOT NULL CHECK (canonical_time = 'timeuuid-v1'),
    snapshot_id TEXT NOT NULL CHECK (length(snapshot_id) BETWEEN 1 AND 128),
    project_id TEXT NOT NULL CHECK (length(project_id) BETWEEN 1 AND 128),
    allowed_kinds TEXT NOT NULL CHECK (allowed_kinds IN ('1', '2', '1,2')),
    dataset_epoch INTEGER NOT NULL CHECK (dataset_epoch > 0),
    expected_count INTEGER NOT NULL CHECK (expected_count > 0),
    expected_digest BLOB NOT NULL CHECK (length(expected_digest) = 32),
    manifest_sha256 BLOB NOT NULL CHECK (length(manifest_sha256) = 32),
    data_sha256 BLOB NOT NULL CHECK (length(data_sha256) = 32),
    input_bytes INTEGER NOT NULL CHECK (input_bytes >= 0),
    manifest_bytes INTEGER NOT NULL CHECK (manifest_bytes > 0),
    max_rows INTEGER NOT NULL CHECK (max_rows >= expected_count),
    max_line_bytes INTEGER NOT NULL CHECK (max_line_bytes > 0),
    max_file_bytes INTEGER NOT NULL CHECK (max_file_bytes > 0),
    batch_size INTEGER NOT NULL CHECK (batch_size > 0),
    state TEXT NOT NULL CHECK (state IN ('incomplete', 'complete')),
    committed_count INTEGER NOT NULL DEFAULT 0
        CHECK (committed_count >= 0 AND committed_count <= expected_count),
    committed_digest BLOB
        CHECK (committed_digest IS NULL OR length(committed_digest) = 32),
    final_count INTEGER
        CHECK (final_count IS NULL
               OR (final_count >= 0 AND final_count <= max_rows)),
    final_digest BLOB
        CHECK (final_digest IS NULL OR length(final_digest) = 32),
    max_tick_100ns INTEGER
        CHECK (max_tick_100ns IS NULL OR max_tick_100ns > 0),
    max_timestamp_ms INTEGER
        CHECK (max_timestamp_ms IS NULL OR max_timestamp_ms >= 0),
    orphan_count INTEGER
        CHECK (orphan_count IS NULL OR orphan_count >= 0),
    message_present_count INTEGER
        CHECK (message_present_count IS NULL OR message_present_count >= 0),
    complete_marker BLOB
        CHECK (complete_marker IS NULL OR length(complete_marker) = 32),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    completed_at_ms INTEGER
        CHECK (completed_at_ms IS NULL OR completed_at_ms >= 0),
    CHECK (
        (state = 'incomplete'
         AND complete_marker IS NULL
         AND completed_at_ms IS NULL
         AND final_count IS NULL
         AND final_digest IS NULL
         AND max_tick_100ns IS NULL
         AND max_timestamp_ms IS NULL
         AND orphan_count IS NULL
         AND message_present_count IS NULL)
        OR
        (state = 'complete'
         AND complete_marker IS NOT NULL
         AND completed_at_ms IS NOT NULL
         AND final_count IS NOT NULL
         AND final_digest IS NOT NULL
         AND max_tick_100ns IS NOT NULL
         AND max_timestamp_ms IS NOT NULL
         AND orphan_count IS NOT NULL
         AND message_present_count IS NOT NULL
         AND final_count = expected_count
         AND committed_count = expected_count
         AND final_digest = expected_digest
         AND committed_digest IS NOT NULL
         AND committed_digest = expected_digest
         AND orphan_count + message_present_count = final_count)
    )
) STRICT;

CREATE TABLE stage_claims (
    project_id TEXT NOT NULL CHECK (length(project_id) BETWEEN 1 AND 128),
    sender_id TEXT NOT NULL CHECK (length(sender_id) BETWEEN 1 AND 128),
    kind INTEGER NOT NULL CHECK (kind IN (1, 2)),
    destination_id TEXT NOT NULL CHECK (length(destination_id) BETWEEN 1 AND 128),
    client_message_id BLOB NOT NULL CHECK (length(client_message_id) = 16),
    server_message_id BLOB NOT NULL CHECK (length(server_message_id) = 16),
    canonical_tick_100ns INTEGER NOT NULL CHECK (canonical_tick_100ns > 0),
    canonical_timestamp_ms INTEGER NOT NULL
        CHECK (canonical_timestamp_ms >= 0),
    claim_state TEXT NOT NULL
        CHECK (claim_state IN ('orphan', 'message_present')),
    payload_fingerprint BLOB NOT NULL CHECK (length(payload_fingerprint) = 32),
    PRIMARY KEY (project_id, sender_id, kind, destination_id, client_message_id),
    CHECK (kind <> 1 OR sender_id <> destination_id)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX stage_claims_server_uuid
    ON stage_claims (server_message_id);
CREATE INDEX stage_claims_state
    ON stage_claims (claim_state);
"#;

const INSERT_STAGE_META_SQL: &str = r#"
INSERT INTO stage_meta (
    id, stage_format, stage_format_version, importer_version, encoding, ordering,
    record_type, source, payload_policy, claim_states, canonical_time,
    snapshot_id, project_id, allowed_kinds, dataset_epoch, expected_count,
    expected_digest, manifest_sha256, data_sha256, input_bytes, manifest_bytes,
    max_rows, max_line_bytes, max_file_bytes, batch_size, state,
    committed_count, created_at_ms
) VALUES (
    1, :stage_format, :stage_format_version, :importer_version, :encoding,
    :ordering, :record_type, :source, :payload_policy, :claim_states,
    :canonical_time, :snapshot_id, :project_id, :allowed_kinds, :dataset_epoch,
    :expected_count, :expected_digest, :manifest_sha256, :data_sha256,
    :input_bytes, :manifest_bytes, :max_rows, :max_line_bytes, :max_file_bytes,
    :batch_size, 'incomplete', 0, :created_at_ms
)
"#;

const UPDATE_STAGE_META_COMMITTED_SQL: &str = r#"
UPDATE stage_meta
   SET committed_count = :committed_count,
       committed_digest = :committed_digest
 WHERE id = 1 AND state = 'incomplete'
"#;

const FINALIZE_STAGE_SQL: &str = r#"
UPDATE stage_meta
   SET state = 'complete',
       committed_count = :final_count,
       committed_digest = :final_digest,
       final_count = :final_count,
       final_digest = :final_digest,
       max_tick_100ns = :max_tick_100ns,
       max_timestamp_ms = :max_timestamp_ms,
       orphan_count = :orphan_count,
       message_present_count = :message_present_count,
       data_sha256 = :data_sha256,
       input_bytes = :input_bytes,
       complete_marker = :complete_marker,
       completed_at_ms = :completed_at_ms
 WHERE id = 1 AND state = 'incomplete'
"#;

const INSERT_CLAIM_SQL: &str = r#"
INSERT INTO stage_claims (
    project_id, sender_id, kind, destination_id, client_message_id,
    server_message_id, canonical_tick_100ns, canonical_timestamp_ms,
    claim_state, payload_fingerprint
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
"#;

const STAGE_META_SELECT: &str = r#"
SELECT stage_format, stage_format_version, importer_version, encoding, ordering,
       record_type, source, payload_policy, claim_states, canonical_time,
       snapshot_id, project_id, allowed_kinds, dataset_epoch, expected_count,
       expected_digest, manifest_sha256, data_sha256, input_bytes, manifest_bytes,
       max_rows, max_line_bytes, max_file_bytes, batch_size, state,
       committed_count, committed_digest, final_count, final_digest,
       max_tick_100ns, max_timestamp_ms, orphan_count, message_present_count,
       complete_marker, created_at_ms, completed_at_ms
  FROM stage_meta
 WHERE id = 1
"#;

const SCAN_CLAIMS_SQL: &str = r#"
SELECT project_id, sender_id, kind, destination_id, client_message_id,
       server_message_id, canonical_tick_100ns, canonical_timestamp_ms,
       claim_state, payload_fingerprint
  FROM stage_claims
 ORDER BY project_id, sender_id, kind, destination_id, client_message_id
 LIMIT ?1
"#;

const USAGE: &str = "\
identity_import <command> [options]

Commands:
  stage     Import a claims-only snapshot into a fresh staging SQLite artifact.
  verify    Fully validate a completed staging artifact (read-only).
  inspect   Show staging state without validating it (read-only).
  contract  Print the input/metadata contract and proposed core interface.

Common options:
  --help                       Print this message.

stage:
  --manifest <path>            Strict snapshot manifest (required).
  --data <path>                Strict claims data file (required).
  --db <path>                  Fresh output path; must not exist (required).
  --batch <n>                  Rows per durable commit (default 1000, 1..=5000).
  --max-rows <n>               Row bound (default 10000000, <=50000000).
  --max-line-bytes <n>         Per-line bound (default 4096, <=16384).
  --max-file-bytes <n>         Data-file bound (default 8 GiB, <=64 GiB).
  --max-manifest-bytes <n>     Manifest bound (default 65536, <=1048576).
  --out <path>                 Write the JSON report to this new file.

verify:
  --db <path>                  Completed staging artifact (required).
  --manifest <path>            Re-read and compare the original manifest.
  --data <path>                Re-hash the original data file and compare.
  --out <path>                 Write the JSON report to this new file.

inspect:
  --db <path>                  Staging artifact (required).
  --out <path>                 Write the JSON report to this new file.

Exit code: 0 success, 1 failure.";

const CONTRACT: &str = r##"PEROXO identity import staging contract (version 1)

STAGE VS ACTIVATION
  stage writes an isolated claims-only SQLite artifact. It is not a journal:
  application_id=0x494D5054 ("IMPT"), user_version=1, only stage_meta and
  stage_claims, no payload/admission/stream/authority tables. Incomplete or
  interrupted artifacts are never admissible. Activation is a separate,
  lead-owned slice: verify the marker, import binding-only claims into the real
  journal, seed the clock high-water, fence legacy mints, heal orphans only on a
  real payload, and only then enable admission. This tool performs no activation.

MANIFEST (strict ASCII/UTF-8, LF only, no blank/comment/duplicate/unknown lines)
  format=peroxo.identity-claim-snapshot
  format_version=1
  encoding=hex-fields-v1
  ordering=pk-ascending
  record_type=claim
  source=message_identity
  payload=none
  claim_states=orphan,message_present
  canonical_time=timeuuid-v1
  project_id=<lowercase hex of the exact tenant/project id>
  allowed_kinds=<1|2|1,2>
  dataset_epoch=<positive canonical decimal>
  snapshot_id=<1..=128 ASCII graphic characters>
  expected_count=<positive canonical decimal>
  expected_digest=<64 lowercase hex characters>

DATA (exactly expected_count lines, each LF-terminated, eleven tabs)
  claim <project_hex> <sender_hex> <kind> <destination_hex>
  <client_uuid_hex> <server_uuid_hex> <tick_100ns> <timestamp_ms>
  <orphan|message_present> <fingerprint_hex>

  IDs are lowercase hex of exact UTF-8 bytes and must pass is_valid_id
  (1..=128 ASCII graphic bytes). client_message_id must be non-nil.
  server_message_id must be RFC 4122 v1; tick must equal the embedded tick;
  timestamp_ms must equal tick_to_ms(tick). fingerprint is stored exactly and
  is never recomputed. Rows are strictly ascending by
  (project_id, sender_id, kind, destination_id, client_message_id); equal keys
  are duplicate/conflict. server_message_id is globally unique across scopes.
  orphan = source claim had no message row; message_present = source observed a
  message row. No payload or message body is present in either state.

DIGEST
  expected_digest = SHA256(
    "peroxo.identity-import.claims.v1" ||
    for each record in file order:
      "peroxo.identity-import.claim.v1" ||
      LP64(project) || LP64(sender) || kind_u8 || LP64(destination) ||
      client[16] || server[16] || tick_u64_be || timestamp_i64_be ||
      state_u8(orphan=1, message_present=2) || fingerprint[32])
  LP64(x) = u64_be(len(x)) || x

  complete_marker = SHA256(
    "peroxo.identity-import.complete.v1" || version_u32_be ||
    LP64(snapshot_id) || LP64(project) || epoch_u64_be || count_u64_be ||
    expected_digest[32] || manifest_sha256[32] || data_sha256[32] ||
    max_tick_u64_be || max_timestamp_i64_be ||
    orphan_count_u64_be || message_present_count_u64_be)

BOUNDS AND FAILURE
  Manifest size, data-file size, line length, row count, field length and batch
  size are bounded. Commits are bounded. The complete marker is written only
  after a full ordered re-scan, digest/count comparison, and PRAGMA
  integrity_check. The output path must be fresh; there is no overwrite, force,
  resume or INSERT OR IGNORE. A failure leaves state=incomplete, which verify
  rejects. Retry with a new output path.

STAGING READ VIEW
  SELECT project_id, sender_id, kind, destination_id, client_message_id,
         server_message_id, canonical_tick_100ns, canonical_timestamp_ms,
         claim_state, payload_fingerprint
    FROM stage_claims
   ORDER BY project_id, sender_id, kind, destination_id, client_message_id;
  stage_meta row id=1 carries the verified count/digest, bounds, hashes,
  max tick/time, orphan/present counts and complete marker.

PROPOSED CORE INTERFACE (lead-owned; not implemented here)
  enum ImportedClaimState { Orphan, MessagePresent }
  struct ImportedClaim {
    project_id: String, sender_id: String, kind: u8, destination_id: String,
    client_message_id: [u8;16], server_message_id: [u8;16],
    canonical_tick_100ns: u64, canonical_timestamp_ms: i64,
    payload_fingerprint: [u8;32], state: ImportedClaimState,
  }
  struct ImportMetadata {
    snapshot_id: String, project_id: String, dataset_epoch: u64,
    expected_count: u64, claim_digest: [u8;32], manifest_sha256: [u8;32],
    data_sha256: [u8;32], max_tick_100ns: u64, max_timestamp_ms: i64,
    orphan_count: u64, message_present_count: u64,
    complete_marker: [u8;32],
  }
  enum ImportClaimOutcome { Inserted, AlreadyExact, Conflict(ImportConflict) }
  struct ImportConflict { existing: ImportedClaim, incoming: ImportedClaim }
  struct ImportedClaimKey<'a> {
    project_id: &'a str, sender_id: &'a str, kind: u8,
    destination_id: &'a str, client_message_id: &'a [u8;16],
  }
  impl Journal {
    fn import_claim(&mut self, claim: &ImportedClaim)
        -> Result<ImportClaimOutcome, JournalError>;
    fn finalize_import(&mut self, metadata: &ImportMetadata)
        -> Result<(), JournalError>;
    fn import_complete(&self) -> Result<Option<ImportMetadata>, JournalError>;
    fn heal_orphan(&mut self, key: &ImportedClaimKey<'_>, payload: &[u8])
        -> Result<Admission, JournalError>;
  }
  The core schema still needs a binding-only representation, durable
  import_complete state, unique server_message_id, and unknown-miss blocking
  while import is incomplete. Those are pending lead contracts.
"##;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ImportError {
    Usage(String),
    Io(String),
    Manifest(String),
    Invalid(String),
    Conflict(String),
    Bounds(String),
    Sqlite(String),
    Incomplete(String),
    Verify(String),
    Internal(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Usage(message) => write!(formatter, "{message}"),
            ImportError::Io(message) => write!(formatter, "I/O: {message}"),
            ImportError::Manifest(message) => write!(formatter, "manifest: {message}"),
            ImportError::Invalid(message) => write!(formatter, "{message}"),
            ImportError::Conflict(message) => write!(formatter, "conflict: {message}"),
            ImportError::Bounds(message) => write!(formatter, "bound: {message}"),
            ImportError::Sqlite(message) => write!(formatter, "sqlite: {message}"),
            ImportError::Incomplete(message) => write!(formatter, "incomplete: {message}"),
            ImportError::Verify(message) => write!(formatter, "verify: {message}"),
            ImportError::Internal(message) => write!(formatter, "internal: {message}"),
        }
    }
}

impl std::error::Error for ImportError {}

impl From<io::Error> for ImportError {
    fn from(value: io::Error) -> Self {
        ImportError::Io(value.to_string())
    }
}

impl From<rusqlite::Error> for ImportError {
    fn from(value: rusqlite::Error) -> Self {
        ImportError::Sqlite(value.to_string())
    }
}

fn invalid_at(line: u64, reason: impl Into<String>) -> ImportError {
    ImportError::Invalid(format!("line {line}: {}", reason.into()))
}

fn conflict_at(line: u64, reason: impl Into<String>) -> ImportError {
    ImportError::Conflict(format!("line {line}: {}", reason.into()))
}

// ---------------------------------------------------------------------------
// Preserved model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimState {
    Orphan,
    MessagePresent,
}

impl ClaimState {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "orphan" => Some(ClaimState::Orphan),
            "message_present" => Some(ClaimState::MessagePresent),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            ClaimState::Orphan => "orphan",
            ClaimState::MessagePresent => "message_present",
        }
    }

    fn digest_code(self) -> u8 {
        match self {
            ClaimState::Orphan => 1,
            ClaimState::MessagePresent => 2,
        }
    }
}

/// The exact preserved claim binding. It contains no payload and no admission
/// or stream locator. `server_message_id` and the two time fields are copied
/// from the source, never minted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreservedClaim {
    project_id: String,
    sender_id: String,
    kind: u8,
    destination_id: String,
    client_message_id: [u8; 16],
    server_message_id: [u8; 16],
    canonical_tick_100ns: u64,
    canonical_timestamp_ms: i64,
    claim_state: ClaimState,
    payload_fingerprint: [u8; 32],
}

#[derive(Debug, Clone)]
struct ParsedClaim {
    line: u64,
    claim: PreservedClaim,
}

#[derive(Debug, Clone)]
struct ClaimKey {
    project_id: String,
    sender_id: String,
    kind: u8,
    destination_id: String,
    client_message_id: [u8; 16],
}

impl ClaimKey {
    fn from_claim(claim: &PreservedClaim) -> Self {
        Self {
            project_id: claim.project_id.clone(),
            sender_id: claim.sender_id.clone(),
            kind: claim.kind,
            destination_id: claim.destination_id.clone(),
            client_message_id: claim.client_message_id,
        }
    }
}

fn compare_claim_keys(left: &ClaimKey, right: &ClaimKey) -> Ordering {
    left.project_id
        .as_bytes()
        .cmp(right.project_id.as_bytes())
        .then_with(|| left.sender_id.as_bytes().cmp(right.sender_id.as_bytes()))
        .then_with(|| left.kind.cmp(&right.kind))
        .then_with(|| {
            left.destination_id
                .as_bytes()
                .cmp(right.destination_id.as_bytes())
        })
        .then_with(|| left.client_message_id.cmp(&right.client_message_id))
}

#[derive(Debug, Clone)]
struct Manifest {
    snapshot_id: String,
    project_id: String,
    allowed_kinds: u8,
    dataset_epoch: u64,
    expected_count: u64,
    expected_digest: [u8; 32],
    manifest_sha256: [u8; 32],
    manifest_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct Bounds {
    max_rows: u64,
    max_line_bytes: usize,
    max_file_bytes: u64,
    max_manifest_bytes: u64,
}

#[derive(Debug, Clone)]
struct ScanStats {
    count: u64,
    digest: [u8; 32],
    orphan_count: u64,
    message_present_count: u64,
    max_tick_100ns: u64,
    max_timestamp_ms: i64,
}

#[derive(Debug, Clone)]
struct CompletedStage {
    snapshot_id: String,
    project_id: String,
    allowed_kinds: u8,
    dataset_epoch: u64,
    expected_count: u64,
    claim_digest: [u8; 32],
    manifest_sha256: [u8; 32],
    data_sha256: [u8; 32],
    max_tick_100ns: u64,
    max_timestamp_ms: i64,
    orphan_count: u64,
    message_present_count: u64,
    complete_marker: [u8; 32],
    input_bytes: u64,
    completed_at_ms: i64,
}

#[derive(Debug, Clone)]
struct StageMeta {
    stage_format: String,
    stage_format_version: i64,
    importer_version: String,
    encoding: String,
    ordering: String,
    record_type: String,
    source: String,
    payload_policy: String,
    claim_states: String,
    canonical_time: String,
    snapshot_id: String,
    project_id: String,
    allowed_kinds: String,
    dataset_epoch: i64,
    expected_count: i64,
    expected_digest: [u8; 32],
    manifest_sha256: [u8; 32],
    data_sha256: [u8; 32],
    input_bytes: i64,
    manifest_bytes: i64,
    max_rows: i64,
    max_line_bytes: i64,
    max_file_bytes: i64,
    batch_size: i64,
    state: String,
    committed_count: i64,
    committed_digest: Option<[u8; 32]>,
    final_count: Option<i64>,
    final_digest: Option<[u8; 32]>,
    max_tick_100ns: Option<i64>,
    max_timestamp_ms: Option<i64>,
    orphan_count: Option<i64>,
    message_present_count: Option<i64>,
    complete_marker: Option<[u8; 32]>,
    created_at_ms: i64,
    completed_at_ms: Option<i64>,
}

#[derive(Debug)]
struct ClaimValidator<'a> {
    project_id: &'a str,
    allowed_kinds: u8,
}

impl<'a> ClaimValidator<'a> {
    #[allow(clippy::too_many_arguments)]
    fn validate(
        &self,
        location: &str,
        project_id: String,
        sender_id: String,
        kind: u8,
        destination_id: String,
        client_message_id: [u8; 16],
        server_message_id: [u8; 16],
        canonical_tick_100ns: u64,
        canonical_timestamp_ms: i64,
        claim_state: ClaimState,
        payload_fingerprint: [u8; 32],
    ) -> Result<PreservedClaim, ImportError> {
        let fail = |reason: String| ImportError::Invalid(format!("{location}: {reason}"));

        if project_id != self.project_id {
            return Err(fail(
                "tenant/project binding does not match the manifest".into(),
            ));
        }
        if !kind_allowed(self.allowed_kinds, kind) {
            return Err(fail(format!("kind {kind} is not allowed by the manifest")));
        }
        if !is_valid_id(&sender_id) {
            return Err(fail("sender_id is not a valid ASCII graphic id".into()));
        }
        if !is_valid_id(&destination_id) {
            return Err(fail(
                "destination_id is not a valid ASCII graphic id".into(),
            ));
        }
        if kind == KIND_DIRECT && sender_id == destination_id {
            return Err(fail(
                "a DIRECT claim cannot have sender_id == destination_id".into(),
            ));
        }
        if client_message_id == [0u8; 16] {
            return Err(fail("client_message_id must not be nil".into()));
        }

        let embedded_tick = timeuuid_tick(&server_message_id)
            .ok_or_else(|| fail("server_message_id must be an RFC 4122 v1 timeuuid".into()))?;
        if embedded_tick != canonical_tick_100ns {
            return Err(fail(format!(
                "canonical_tick_100ns {canonical_tick_100ns} does not match the server UUID tick {embedded_tick}"
            )));
        }
        let embedded_ms = tick_to_ms(embedded_tick).map_err(|_| {
            fail("server_message_id tick is outside the supported timeuuid range".into())
        })?;
        if embedded_ms != canonical_timestamp_ms {
            return Err(fail(format!(
                "canonical_timestamp_ms {canonical_timestamp_ms} does not match the server UUID time {embedded_ms}"
            )));
        }

        Ok(PreservedClaim {
            project_id,
            sender_id,
            kind,
            destination_id,
            client_message_id,
            server_message_id,
            canonical_tick_100ns,
            canonical_timestamp_ms,
            claim_state,
            payload_fingerprint,
        })
    }
}

fn kind_allowed(mask: u8, kind: u8) -> bool {
    match kind {
        KIND_DIRECT => mask & 1 != 0,
        KIND_ROOM => mask & 2 != 0,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Command {
    Stage(StageArgs),
    Verify(VerifyArgs),
    Inspect(InspectArgs),
    Contract,
}

#[derive(Debug)]
struct StageArgs {
    manifest: PathBuf,
    data: PathBuf,
    db: PathBuf,
    batch: usize,
    bounds: Bounds,
    out: Option<PathBuf>,
}

#[derive(Debug)]
struct VerifyArgs {
    db: PathBuf,
    manifest: Option<PathBuf>,
    data: Option<PathBuf>,
    out: Option<PathBuf>,
}

#[derive(Debug)]
struct InspectArgs {
    db: PathBuf,
    out: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct RawArgs {
    values: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("identity_import: {error}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<(), ImportError> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let command = parse_cli(&arguments)?;
    match command {
        Command::Stage(args) => run_stage(args),
        Command::Verify(args) => run_verify(args),
        Command::Inspect(args) => run_inspect(args),
        Command::Contract => {
            print!("{CONTRACT}");
            Ok(())
        }
    }
}

fn parse_cli(arguments: &[String]) -> Result<Command, ImportError> {
    let Some(first) = arguments.first() else {
        return Err(ImportError::Usage(format!("missing command\n\n{USAGE}")));
    };
    if first.as_str() == "--help" || first.as_str() == "-h" {
        print!("{USAGE}");
        std::process::exit(0);
    }
    let rest = &arguments[1..];
    match first.as_str() {
        "stage" => parse_stage(rest).map(Command::Stage),
        "verify" => parse_verify(rest).map(Command::Verify),
        "inspect" => parse_inspect(rest).map(Command::Inspect),
        "contract" => {
            if rest.len() == 1 && (rest[0].as_str() == "--help" || rest[0].as_str() == "-h") {
                print!("{USAGE}");
                std::process::exit(0);
            }
            if !rest.is_empty() {
                return Err(ImportError::Usage("contract takes no options".into()));
            }
            Ok(Command::Contract)
        }
        other => Err(ImportError::Usage(format!(
            "unknown command '{other}'\n\n{USAGE}"
        ))),
    }
}

fn parse_raw(
    rest: &[String],
    value_names: &[&str],
    flag_names: &[&str],
) -> Result<RawArgs, ImportError> {
    let mut raw = RawArgs::default();
    let mut index = 0;
    while index < rest.len() {
        let argument = &rest[index];
        if argument.as_str() == "--help" || argument.as_str() == "-h" {
            print!("{USAGE}");
            std::process::exit(0);
        }
        let Some(name) = argument.strip_prefix("--") else {
            return Err(ImportError::Usage(format!(
                "unexpected positional argument '{argument}'"
            )));
        };
        if name.contains('=') {
            return Err(ImportError::Usage(format!(
                "use '--{name}' as two arguments, not '='"
            )));
        }
        if flag_names.contains(&name) {
            if !raw.flags.insert(name.to_string()) {
                return Err(ImportError::Usage(format!("duplicate flag '--{name}'")));
            }
            index += 1;
            continue;
        }
        if value_names.contains(&name) {
            if raw.values.contains_key(name) {
                return Err(ImportError::Usage(format!("duplicate option '--{name}'")));
            }
            let value = rest
                .get(index + 1)
                .ok_or_else(|| ImportError::Usage(format!("'--{name}' needs a value")))?;
            if value.is_empty() {
                return Err(ImportError::Usage(format!(
                    "'--{name}' needs a non-empty value"
                )));
            }
            raw.values.insert(name.to_string(), value.clone());
            index += 2;
            continue;
        }
        return Err(ImportError::Usage(format!("unknown option '--{name}'")));
    }
    Ok(raw)
}

fn required_value<'a>(raw: &'a RawArgs, name: &str) -> Result<&'a str, ImportError> {
    raw.values
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| ImportError::Usage(format!("missing required option '--{name}'")))
}

fn optional_value<'a>(raw: &'a RawArgs, name: &str) -> Option<&'a str> {
    raw.values.get(name).map(String::as_str)
}

fn parse_u64_option(raw: &RawArgs, name: &str, default: Option<u64>) -> Result<u64, ImportError> {
    match optional_value(raw, name) {
        Some(value) => value
            .parse::<u64>()
            .map_err(|error| ImportError::Usage(format!("'--{name}' is not a u64: {error}"))),
        None => {
            default.ok_or_else(|| ImportError::Usage(format!("missing required option '--{name}'")))
        }
    }
}

fn parse_usize_option(raw: &RawArgs, name: &str, default: usize) -> Result<usize, ImportError> {
    match optional_value(raw, name) {
        Some(value) => value
            .parse::<usize>()
            .map_err(|error| ImportError::Usage(format!("'--{name}' is not a usize: {error}"))),
        None => Ok(default),
    }
}

fn parse_out(raw: &RawArgs) -> Option<PathBuf> {
    optional_value(raw, "out").map(PathBuf::from)
}

fn parse_stage(rest: &[String]) -> Result<StageArgs, ImportError> {
    let raw = parse_raw(
        rest,
        &[
            "manifest",
            "data",
            "db",
            "batch",
            "max-rows",
            "max-line-bytes",
            "max-file-bytes",
            "max-manifest-bytes",
            "out",
        ],
        &[],
    )?;
    let manifest = PathBuf::from(required_value(&raw, "manifest")?);
    let data = PathBuf::from(required_value(&raw, "data")?);
    let db = PathBuf::from(required_value(&raw, "db")?);

    let batch = parse_usize_option(&raw, "batch", DEFAULT_BATCH)?;
    if !(1..=MAX_BATCH).contains(&batch) {
        return Err(ImportError::Usage(format!(
            "'--batch' must be in 1..={MAX_BATCH}"
        )));
    }
    let max_rows = parse_u64_option(&raw, "max-rows", Some(DEFAULT_MAX_ROWS))?;
    if !(1..=HARD_MAX_ROWS).contains(&max_rows) {
        return Err(ImportError::Usage(format!(
            "'--max-rows' must be in 1..={HARD_MAX_ROWS}"
        )));
    }
    let max_line_bytes = parse_usize_option(&raw, "max-line-bytes", DEFAULT_MAX_LINE_BYTES)?;
    if !(64..=HARD_MAX_LINE_BYTES).contains(&max_line_bytes) {
        return Err(ImportError::Usage(format!(
            "'--max-line-bytes' must be in 64..={HARD_MAX_LINE_BYTES}"
        )));
    }
    let max_file_bytes = parse_u64_option(&raw, "max-file-bytes", Some(DEFAULT_MAX_FILE_BYTES))?;
    if !(1_024..=HARD_MAX_FILE_BYTES).contains(&max_file_bytes) {
        return Err(ImportError::Usage(format!(
            "'--max-file-bytes' must be in 1024..={HARD_MAX_FILE_BYTES}"
        )));
    }
    let max_manifest_bytes =
        parse_u64_option(&raw, "max-manifest-bytes", Some(DEFAULT_MAX_MANIFEST_BYTES))?;
    if !(128..=HARD_MAX_MANIFEST_BYTES).contains(&max_manifest_bytes) {
        return Err(ImportError::Usage(format!(
            "'--max-manifest-bytes' must be in 128..={HARD_MAX_MANIFEST_BYTES}"
        )));
    }

    Ok(StageArgs {
        manifest,
        data,
        db,
        batch,
        bounds: Bounds {
            max_rows,
            max_line_bytes,
            max_file_bytes,
            max_manifest_bytes,
        },
        out: parse_out(&raw),
    })
}

fn parse_verify(rest: &[String]) -> Result<VerifyArgs, ImportError> {
    let raw = parse_raw(rest, &["db", "manifest", "data", "out"], &[])?;
    Ok(VerifyArgs {
        db: PathBuf::from(required_value(&raw, "db")?),
        manifest: optional_value(&raw, "manifest").map(PathBuf::from),
        data: optional_value(&raw, "data").map(PathBuf::from),
        out: parse_out(&raw),
    })
}

fn parse_inspect(rest: &[String]) -> Result<InspectArgs, ImportError> {
    let raw = parse_raw(rest, &["db", "out"], &[])?;
    Ok(InspectArgs {
        db: PathBuf::from(required_value(&raw, "db")?),
        out: parse_out(&raw),
    })
}

// ---------------------------------------------------------------------------
// Manifest parsing
// ---------------------------------------------------------------------------

fn parse_manifest(
    path: &Path,
    max_manifest_bytes: u64,
    bounds: &Bounds,
) -> Result<Manifest, ImportError> {
    let metadata = require_regular_file(path, "manifest")?;
    if metadata.len() > max_manifest_bytes {
        return Err(ImportError::Manifest(format!(
            "{} is {} bytes, above the {max_manifest_bytes}-byte manifest bound",
            path.display(),
            metadata.len()
        )));
    }
    let file = File::open(path)
        .map_err(|error| ImportError::Manifest(format!("open {}: {error}", path.display())))?;
    let mut limited = file.take(max_manifest_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| ImportError::Manifest(format!("read {}: {error}", path.display())))?;
    if bytes.len() as u64 > max_manifest_bytes {
        return Err(ImportError::Manifest(format!(
            "{} is larger than the {max_manifest_bytes}-byte manifest bound",
            path.display()
        )));
    }
    let after_metadata = fs::metadata(path).map_err(|error| {
        ImportError::Manifest(format!("stat {} after read: {error}", path.display()))
    })?;
    if after_metadata.len() != bytes.len() as u64 || after_metadata.len() != metadata.len() {
        return Err(ImportError::Manifest(format!(
            "{} changed size while being read; the manifest is not stable",
            path.display()
        )));
    }
    if let (Ok(before_modified), Ok(after_modified)) =
        (metadata.modified(), after_metadata.modified())
    {
        if before_modified != after_modified {
            return Err(ImportError::Manifest(format!(
                "{} changed modification time while being read; the manifest is not stable",
                path.display()
            )));
        }
    }
    let manifest_sha256 = sha256_bytes(&bytes);
    if bytes.contains(&b'\r') {
        return Err(ImportError::Manifest(
            "manifest must use LF line endings only; CR was found".into(),
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| ImportError::Manifest(format!("manifest is not UTF-8: {error}")))?;

    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    if lines.is_empty() {
        return Err(ImportError::Manifest("manifest is empty".into()));
    }

    let mut values = BTreeMap::new();
    for (index, raw_line) in lines.iter().enumerate() {
        let line_number = index + 1;
        let line: &str = *raw_line;
        if line.is_empty() {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: blank lines are not allowed"
            )));
        }
        if !line.is_ascii() {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: manifest must be ASCII"
            )));
        }
        if line.trim() != line {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: leading/trailing whitespace is not canonical"
            )));
        }
        let (key, value) = line.split_once('=').ok_or_else(|| {
            ImportError::Manifest(format!("line {line_number}: expected key=value"))
        })?;
        if key.is_empty() || value.is_empty() {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: empty key or value"
            )));
        }
        if !key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: invalid key '{key}'"
            )));
        }
        if values.insert(key.to_string(), value.to_string()).is_some() {
            return Err(ImportError::Manifest(format!(
                "line {line_number}: duplicate key '{key}'"
            )));
        }
    }

    for key in MANIFEST_KEYS {
        if !values.contains_key(key) {
            return Err(ImportError::Manifest(format!("missing key '{key}'")));
        }
    }
    for key in values.keys() {
        if !MANIFEST_KEYS.contains(&key.as_str()) {
            return Err(ImportError::Manifest(format!("unknown key '{key}'")));
        }
    }

    require_manifest_value(&values, "format", STAGE_FORMAT)?;
    require_manifest_value(&values, "format_version", "1")?;
    require_manifest_value(&values, "encoding", STAGE_ENCODING)?;
    require_manifest_value(&values, "ordering", STAGE_ORDERING)?;
    require_manifest_value(&values, "record_type", STAGE_RECORD_TYPE)?;
    require_manifest_value(&values, "source", STAGE_SOURCE)?;
    require_manifest_value(&values, "payload", STAGE_PAYLOAD_POLICY)?;
    require_manifest_value(&values, "claim_states", STAGE_CLAIM_STATES)?;
    require_manifest_value(&values, "canonical_time", STAGE_CANONICAL_TIME)?;

    let project_id = decode_hex_id_raw(manifest_value(&values, "project_id")?)
        .map_err(|error| ImportError::Manifest(format!("project_id: {error}")))?;
    let snapshot_id = manifest_value(&values, "snapshot_id")?.to_string();
    if !is_valid_id(&snapshot_id) {
        return Err(ImportError::Manifest(
            "snapshot_id must be 1..=128 ASCII graphic characters".into(),
        ));
    }
    let allowed_kinds = parse_allowed_kinds(manifest_value(&values, "allowed_kinds")?)
        .map_err(ImportError::Manifest)?;
    let dataset_epoch = parse_canonical_u64(manifest_value(&values, "dataset_epoch")?)
        .map_err(|error| ImportError::Manifest(format!("dataset_epoch: {error}")))?;
    if dataset_epoch == 0 || dataset_epoch > i64::MAX as u64 {
        return Err(ImportError::Manifest(
            "dataset_epoch must be positive and fit the staging integer column".into(),
        ));
    }
    let expected_count = parse_canonical_u64(manifest_value(&values, "expected_count")?)
        .map_err(|error| ImportError::Manifest(format!("expected_count: {error}")))?;
    if expected_count == 0 {
        return Err(ImportError::Manifest(
            "expected_count must be positive; an empty claim snapshot is not a valid historical import"
                .into(),
        ));
    }
    if expected_count > bounds.max_rows || expected_count > HARD_MAX_ROWS {
        return Err(ImportError::Manifest(format!(
            "expected_count {expected_count} exceeds the configured row bound {}",
            bounds.max_rows.min(HARD_MAX_ROWS)
        )));
    }
    let expected_digest =
        decode_hex_fixed_raw::<32>(manifest_value(&values, "expected_digest")?)
            .map_err(|error| ImportError::Manifest(format!("expected_digest: {error}")))?;

    Ok(Manifest {
        snapshot_id,
        project_id,
        allowed_kinds,
        dataset_epoch,
        expected_count,
        expected_digest,
        manifest_sha256,
        manifest_bytes: bytes.len() as u64,
    })
}

fn manifest_value<'a>(
    values: &'a BTreeMap<String, String>,
    key: &str,
) -> Result<&'a String, ImportError> {
    values
        .get(key)
        .ok_or_else(|| ImportError::Manifest(format!("missing key '{key}'")))
}

fn require_manifest_value(
    values: &BTreeMap<String, String>,
    key: &str,
    expected: &str,
) -> Result<(), ImportError> {
    let actual = values
        .get(key)
        .ok_or_else(|| ImportError::Manifest(format!("missing key '{key}'")))?;
    if actual != expected {
        return Err(ImportError::Manifest(format!(
            "{key} must be '{expected}', got '{actual}'"
        )));
    }
    Ok(())
}

fn parse_allowed_kinds(value: &str) -> Result<u8, String> {
    match value {
        "1" => Ok(1),
        "2" => Ok(2),
        "1,2" => Ok(3),
        _ => Err(format!(
            "allowed_kinds must be exactly 1, 2 or 1,2; got '{value}'"
        )),
    }
}

fn allowed_kinds_text(mask: u8) -> &'static str {
    match mask {
        1 => "1",
        2 => "2",
        _ => "1,2",
    }
}

// ---------------------------------------------------------------------------
// Data parsing and validation
// ---------------------------------------------------------------------------

fn parse_record(
    line: &str,
    line_number: u64,
    validator: &ClaimValidator<'_>,
) -> Result<ParsedClaim, ImportError> {
    let location = format!("line {line_number}");
    let mut fields = line.split('\t');

    let record_type = take_field(&mut fields, &location, "record_type")?;
    if record_type != STAGE_RECORD_TYPE {
        return Err(invalid_at(
            line_number,
            format!("record_type must be '{STAGE_RECORD_TYPE}'"),
        ));
    }
    let project_hex = take_field(&mut fields, &location, "project_id")?;
    let sender_hex = take_field(&mut fields, &location, "sender_id")?;
    let kind_text = take_field(&mut fields, &location, "kind")?;
    let destination_hex = take_field(&mut fields, &location, "destination_id")?;
    let client_hex = take_field(&mut fields, &location, "client_message_id")?;
    let server_hex = take_field(&mut fields, &location, "server_message_id")?;
    let tick_text = take_field(&mut fields, &location, "canonical_tick_100ns")?;
    let timestamp_text = take_field(&mut fields, &location, "canonical_timestamp_ms")?;
    let state_text = take_field(&mut fields, &location, "claim_state")?;
    let fingerprint_hex = take_field(&mut fields, &location, "payload_fingerprint")?;

    if fields.next().is_some() {
        return Err(invalid_at(
            line_number,
            "record has more than eleven tab-separated fields",
        ));
    }

    let project_id = decode_hex_id_raw(project_hex)
        .map_err(|error| invalid_at(line_number, format!("project_id: {error}")))?;
    let sender_id = decode_hex_id_raw(sender_hex)
        .map_err(|error| invalid_at(line_number, format!("sender_id: {error}")))?;
    let kind =
        parse_kind(kind_text).map_err(|error| invalid_at(line_number, format!("kind: {error}")))?;
    let destination_id = decode_hex_id_raw(destination_hex)
        .map_err(|error| invalid_at(line_number, format!("destination_id: {error}")))?;
    let client_message_id = decode_hex_fixed_raw::<16>(client_hex)
        .map_err(|error| invalid_at(line_number, format!("client_message_id: {error}")))?;
    let server_message_id = decode_hex_fixed_raw::<16>(server_hex)
        .map_err(|error| invalid_at(line_number, format!("server_message_id: {error}")))?;
    let canonical_tick_100ns = parse_canonical_u64(tick_text)
        .map_err(|error| invalid_at(line_number, format!("canonical_tick_100ns: {error}")))?;
    let canonical_timestamp_ms = parse_canonical_i64_nonneg(timestamp_text)
        .map_err(|error| invalid_at(line_number, format!("canonical_timestamp_ms: {error}")))?;
    let claim_state = ClaimState::parse(state_text).ok_or_else(|| {
        invalid_at(
            line_number,
            "claim_state must be 'orphan' or 'message_present'",
        )
    })?;
    let payload_fingerprint = decode_hex_fixed_raw::<32>(fingerprint_hex)
        .map_err(|error| invalid_at(line_number, format!("payload_fingerprint: {error}")))?;

    let claim = validator.validate(
        &location,
        project_id,
        sender_id,
        kind,
        destination_id,
        client_message_id,
        server_message_id,
        canonical_tick_100ns,
        canonical_timestamp_ms,
        claim_state,
        payload_fingerprint,
    )?;
    Ok(ParsedClaim {
        line: line_number,
        claim,
    })
}

fn take_field<'a, I>(fields: &mut I, location: &str, name: &str) -> Result<&'a str, ImportError>
where
    I: Iterator<Item = &'a str>,
{
    fields
        .next()
        .ok_or_else(|| ImportError::Invalid(format!("{location}: missing {name} field")))
}

fn parse_kind(value: &str) -> Result<u8, String> {
    match value {
        "1" => Ok(KIND_DIRECT),
        "2" => Ok(KIND_ROOM),
        _ => Err(format!("kind must be 1 or 2, got '{value}'")),
    }
}

// ---------------------------------------------------------------------------
// Hashing and canonical encodings
// ---------------------------------------------------------------------------

fn new_claim_hasher() -> Sha256 {
    let mut hasher = Sha256::new();
    hasher.update(CLAIM_STREAM_DOMAIN);
    hasher
}

fn update_lp64(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn update_claim_digest(hasher: &mut Sha256, claim: &PreservedClaim) {
    hasher.update(CLAIM_RECORD_DOMAIN);
    update_lp64(hasher, claim.project_id.as_bytes());
    update_lp64(hasher, claim.sender_id.as_bytes());
    hasher.update([claim.kind]);
    update_lp64(hasher, claim.destination_id.as_bytes());
    hasher.update(claim.client_message_id);
    hasher.update(claim.server_message_id);
    hasher.update(claim.canonical_tick_100ns.to_be_bytes());
    hasher.update(claim.canonical_timestamp_ms.to_be_bytes());
    hasher.update([claim.claim_state.digest_code()]);
    hasher.update(claim.payload_fingerprint);
}

#[allow(clippy::too_many_arguments)]
fn compute_complete_marker(
    snapshot_id: &str,
    project_id: &str,
    dataset_epoch: u64,
    expected_count: u64,
    expected_digest: &[u8; 32],
    manifest_sha256: &[u8; 32],
    data_sha256: &[u8; 32],
    max_tick_100ns: u64,
    max_timestamp_ms: i64,
    orphan_count: u64,
    message_present_count: u64,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(COMPLETE_DOMAIN);
    hasher.update((STAGE_FORMAT_VERSION as u32).to_be_bytes());
    update_lp64(&mut hasher, snapshot_id.as_bytes());
    update_lp64(&mut hasher, project_id.as_bytes());
    hasher.update(dataset_epoch.to_be_bytes());
    hasher.update(expected_count.to_be_bytes());
    hasher.update(expected_digest);
    hasher.update(manifest_sha256);
    hasher.update(data_sha256);
    hasher.update(max_tick_100ns.to_be_bytes());
    hasher.update(max_timestamp_ms.to_be_bytes());
    hasher.update(orphan_count.to_be_bytes());
    hasher.update(message_present_count.to_be_bytes());
    hasher.finalize().into()
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_file(path: &Path) -> Result<([u8; 32], u64), ImportError> {
    let file = File::open(path)
        .map_err(|error| ImportError::Io(format!("open {}: {error}", path.display())))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| ImportError::Bounds("data file size overflow".into()))?;
    }
    Ok((hasher.finalize().into(), total))
}

fn now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn decode_hex_fixed_raw<const N: usize>(field: &str) -> Result<[u8; N], String> {
    if field.len() != N * 2 {
        return Err(format!(
            "must be exactly {} lowercase hex characters, got {}",
            N * 2,
            field.len()
        ));
    }
    let bytes = field.as_bytes();
    let mut output = [0u8; N];
    for index in 0..N {
        let high = hex_nibble(bytes[2 * index])
            .ok_or_else(|| "must contain only lowercase hex characters 0-9 and a-f".to_string())?;
        let low = hex_nibble(bytes[2 * index + 1])
            .ok_or_else(|| "must contain only lowercase hex characters 0-9 and a-f".to_string())?;
        output[index] = (high << 4) | low;
    }
    Ok(output)
}

fn decode_hex_id_raw(field: &str) -> Result<String, String> {
    if field.is_empty() {
        return Err("must not be empty".into());
    }
    if field.len() > MAX_ID_HEX {
        return Err(format!(
            "hex form is {} bytes, above the {MAX_ID_HEX}-byte bound",
            field.len()
        ));
    }
    if field.len() % 2 != 0 {
        return Err("hex form must have an even number of characters".into());
    }
    let bytes = field.as_bytes();
    let mut output = Vec::with_capacity(field.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_nibble(pair[0])
            .ok_or_else(|| "must contain only lowercase hex characters 0-9 and a-f".to_string())?;
        let low = hex_nibble(pair[1])
            .ok_or_else(|| "must contain only lowercase hex characters 0-9 and a-f".to_string())?;
        output.push((high << 4) | low);
    }
    let text = std::str::from_utf8(&output)
        .map_err(|error| format!("decoded bytes are not UTF-8: {error}"))?;
    if !is_valid_id(text) {
        return Err(format!(
            "decoded id must be 1..={MAX_ID_BYTES} ASCII graphic bytes"
        ));
    }
    Ok(text.to_string())
}

fn parse_canonical_u64(value: &str) -> Result<u64, String> {
    if value.is_empty() {
        return Err("must not be empty".into());
    }
    if value.len() > 1 && value.starts_with('0') {
        return Err("must be canonical decimal without leading zeroes".into());
    }
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("must contain decimal digits only".into());
    }
    value
        .parse::<u64>()
        .map_err(|error| format!("not a u64: {error}"))
}

fn parse_canonical_i64_nonneg(value: &str) -> Result<i64, String> {
    let parsed = parse_canonical_u64(value)?;
    i64::try_from(parsed).map_err(|_| "does not fit a non-negative i64".to_string())
}

// ---------------------------------------------------------------------------
// Input/output path guards
// ---------------------------------------------------------------------------

fn require_regular_file(path: &Path, label: &str) -> Result<fs::Metadata, ImportError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| ImportError::Io(format!("stat {label} {}: {error}", path.display())))?;
    if !metadata.file_type().is_file() {
        return Err(ImportError::Io(format!(
            "{label} {} must be a regular file, not a symlink or special file",
            path.display()
        )));
    }
    Ok(metadata)
}

fn ensure_fresh_output(db: &Path, inputs: &[&Path]) -> Result<(), ImportError> {
    if db.as_os_str().is_empty() {
        return Err(ImportError::Usage("'--db' must not be empty".into()));
    }
    let parent = db
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent_metadata = fs::metadata(parent).map_err(|error| {
        ImportError::Io(format!(
            "output parent {} is not accessible: {error}",
            parent.display()
        ))
    })?;
    if !parent_metadata.is_dir() {
        return Err(ImportError::Io(format!(
            "output parent {} is not a directory",
            parent.display()
        )));
    }
    if fs::symlink_metadata(db).is_ok() {
        return Err(ImportError::Io(format!(
            "refusing to overwrite existing output {}",
            db.display()
        )));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(db, suffix);
        if fs::symlink_metadata(&sidecar).is_ok() {
            return Err(ImportError::Io(format!(
                "refusing output {} because sidecar {} already exists",
                db.display(),
                sidecar.display()
            )));
        }
    }

    let output_resolved = resolved_output_path(db)?;
    for &input in inputs {
        let input_resolved = fs::canonicalize(input).map_err(|error| {
            ImportError::Io(format!("resolve input {}: {error}", input.display()))
        })?;
        if output_resolved == input_resolved {
            return Err(ImportError::Io(format!(
                "output {} must not be the same path as input {}",
                db.display(),
                input.display()
            )));
        }
    }
    Ok(())
}

fn resolved_output_path(path: &Path) -> Result<PathBuf, ImportError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|error| {
        ImportError::Io(format!(
            "resolve output parent {}: {error}",
            parent.display()
        ))
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| ImportError::Io(format!("output {} has no file name", path.display())))?;
    Ok(parent.join(name))
}

fn ensure_report_path(report: &Path, db: &Path) -> Result<(), ImportError> {
    if fs::symlink_metadata(report).is_ok() {
        return Err(ImportError::Io(format!(
            "refusing to overwrite existing report {}",
            report.display()
        )));
    }
    let report_path = resolved_output_path(report)?;
    let db_path = resolved_output_path(db)?;
    if report_path == db_path {
        return Err(ImportError::Io(
            "report path must not be the staging database path".into(),
        ));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(db, suffix);
        if report_path == resolved_output_path(&sidecar)? {
            return Err(ImportError::Io(format!(
                "report path must not use the SQLite sidecar name {}",
                sidecar.display()
            )));
        }
    }
    Ok(())
}

fn create_fresh_file(path: &Path) -> Result<(), ImportError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                ImportError::Io(format!(
                    "refusing to overwrite existing output {}",
                    path.display()
                ))
            } else {
                ImportError::Io(format!("create {}: {error}", path.display()))
            }
        })?;
    drop(file);
    restrict_output_permissions(path)?;
    Ok(())
}

fn restrict_output_permissions(path: &Path) -> Result<(), ImportError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            ImportError::Io(format!(
                "restrict permissions on {}: {error}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> Result<(), ImportError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = File::open(parent).map_err(|error| {
        ImportError::Io(format!(
            "open output directory {} for durability sync: {error}",
            parent.display()
        ))
    })?;
    match directory.sync_all() {
        Ok(()) => Ok(()),
        // Some filesystems do not support fsync on a directory. SQLite has
        // already fsynced the database commit; treat an explicitly
        // unsupported directory sync as non-fatal rather than rejecting a
        // complete artifact.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(ImportError::Io(format!(
            "sync output directory {}: {error}",
            parent.display()
        ))),
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_path: &Path) -> Result<(), ImportError> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Staging database setup
// ---------------------------------------------------------------------------

fn open_stage_writer(path: &Path) -> Result<Connection, ImportError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(path, flags).map_err(|error| {
        ImportError::Io(format!("open staging database {}: {error}", path.display()))
    })?;
    configure_stage_connection(&connection)?;
    Ok(connection)
}

fn configure_stage_connection(connection: &Connection) -> Result<(), ImportError> {
    connection.pragma_update(None, "page_size", 4096)?;
    let journal_mode = pragma_text(connection, "journal_mode=DELETE")?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Err(ImportError::Internal(format!(
            "staging database journal_mode is {journal_mode}, expected delete"
        )));
    }
    connection.pragma_update(None, "synchronous", "FULL")?;
    let synchronous = pragma_i64(connection, "synchronous")?;
    if synchronous != 2 {
        return Err(ImportError::Internal(format!(
            "staging database synchronous is {synchronous}, expected 2 (FULL)"
        )));
    }
    let locking_mode = pragma_text(connection, "locking_mode=EXCLUSIVE")?;
    if !locking_mode.eq_ignore_ascii_case("exclusive") {
        return Err(ImportError::Internal(format!(
            "staging database locking_mode is {locking_mode}, expected exclusive"
        )));
    }
    connection.pragma_update(None, "cache_size", -65_536)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "mmap_size", 0)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.pragma_update(None, "trusted_schema", false)?;
    connection.pragma_update(None, "busy_timeout", 5_000)?;
    connection.pragma_update(None, "application_id", STAGE_APPLICATION_ID)?;
    connection.pragma_update(None, "user_version", STAGE_USER_VERSION)?;
    Ok(())
}

fn create_stage_schema(
    connection: &mut Connection,
    manifest: &Manifest,
    batch_size: usize,
    bounds: &Bounds,
    data_size: u64,
) -> Result<(), ImportError> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(STAGE_DDL)?;
    // Zero is a sentinel for an incomplete artifact; it is replaced with the
    // actual raw-data SHA-256 in the same transaction that sets completion.
    let zero_digest = [0u8; 32];
    let dataset_epoch = i64::try_from(manifest.dataset_epoch)
        .map_err(|_| ImportError::Internal("dataset_epoch overflow".into()))?;
    let expected_count = i64::try_from(manifest.expected_count)
        .map_err(|_| ImportError::Internal("expected_count overflow".into()))?;
    let input_bytes =
        i64::try_from(data_size).map_err(|_| ImportError::Internal("data size overflow".into()))?;
    let manifest_bytes = i64::try_from(manifest.manifest_bytes)
        .map_err(|_| ImportError::Internal("manifest size overflow".into()))?;
    let max_rows = i64::try_from(bounds.max_rows)
        .map_err(|_| ImportError::Internal("max_rows overflow".into()))?;
    let max_line_bytes = i64::try_from(bounds.max_line_bytes)
        .map_err(|_| ImportError::Internal("max_line_bytes overflow".into()))?;
    let max_file_bytes = i64::try_from(bounds.max_file_bytes)
        .map_err(|_| ImportError::Internal("max_file_bytes overflow".into()))?;
    let batch_size = i64::try_from(batch_size)
        .map_err(|_| ImportError::Internal("batch size overflow".into()))?;
    transaction.execute(
        INSERT_STAGE_META_SQL,
        named_params! {
            ":stage_format": STAGE_FORMAT,
            ":stage_format_version": STAGE_FORMAT_VERSION,
            ":importer_version": IMPORTER_VERSION,
            ":encoding": STAGE_ENCODING,
            ":ordering": STAGE_ORDERING,
            ":record_type": STAGE_RECORD_TYPE,
            ":source": STAGE_SOURCE,
            ":payload_policy": STAGE_PAYLOAD_POLICY,
            ":claim_states": STAGE_CLAIM_STATES,
            ":canonical_time": STAGE_CANONICAL_TIME,
            ":snapshot_id": &manifest.snapshot_id,
            ":project_id": &manifest.project_id,
            ":allowed_kinds": allowed_kinds_text(manifest.allowed_kinds),
            ":dataset_epoch": dataset_epoch,
            ":expected_count": expected_count,
            ":expected_digest": &manifest.expected_digest[..],
            ":manifest_sha256": &manifest.manifest_sha256[..],
            ":data_sha256": &zero_digest[..],
            ":input_bytes": input_bytes,
            ":manifest_bytes": manifest_bytes,
            ":max_rows": max_rows,
            ":max_line_bytes": max_line_bytes,
            ":max_file_bytes": max_file_bytes,
            ":batch_size": batch_size,
            ":created_at_ms": now_ms(),
        },
    )?;
    transaction.commit()?;
    Ok(())
}

fn pragma_i64(connection: &Connection, name: &str) -> Result<i64, ImportError> {
    connection
        .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .map_err(ImportError::from)
}

fn pragma_text(connection: &Connection, sql: &str) -> Result<String, ImportError> {
    connection
        .query_row(sql, [], |row| row.get(0))
        .map_err(ImportError::from)
}

fn ensure_stage_schema(connection: &Connection) -> Result<(), ImportError> {
    let application_id = pragma_i64(connection, "application_id")?;
    if application_id != STAGE_APPLICATION_ID {
        return Err(ImportError::Verify(format!(
            "application_id {application_id} is not the staging id {STAGE_APPLICATION_ID}; this is not an identity staging artifact"
        )));
    }
    let user_version = pragma_i64(connection, "user_version")?;
    if user_version != STAGE_USER_VERSION {
        return Err(ImportError::Verify(format!(
            "user_version {user_version} is not the staging version {STAGE_USER_VERSION}"
        )));
    }

    let mut tables = BTreeSet::new();
    let mut statement =
        connection.prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        tables.insert(row?);
    }
    for required in ["stage_meta", "stage_claims"] {
        if !tables.contains(required) {
            return Err(ImportError::Verify(format!(
                "required staging table {required} is missing"
            )));
        }
    }
    for forbidden in FORBIDDEN_JOURNAL_TABLES {
        if tables.contains(forbidden) {
            return Err(ImportError::Verify(format!(
                "forbidden journal table {forbidden} is present in a staging artifact"
            )));
        }
    }
    for table in &tables {
        if table.as_str() != "stage_meta"
            && table.as_str() != "stage_claims"
            && !table.starts_with("sqlite_")
        {
            return Err(ImportError::Verify(format!(
                "unexpected table {table} is present in a staging artifact"
            )));
        }
    }

    let columns = table_columns(connection, "stage_claims")?;
    for required in STAGE_CLAIM_COLUMNS {
        if !columns.contains(required) {
            return Err(ImportError::Verify(format!(
                "required stage_claims column {required} is missing"
            )));
        }
    }
    for forbidden in ["payload", "envelope", "content", "message_text"] {
        if columns.contains(forbidden) {
            return Err(ImportError::Verify(format!(
                "forbidden payload column {forbidden} is present in stage_claims"
            )));
        }
    }
    let meta_rows: i64 =
        connection.query_row("SELECT COUNT(*) FROM stage_meta", [], |row| row.get(0))?;
    if meta_rows != 1 {
        return Err(ImportError::Verify(format!(
            "stage_meta must contain exactly one row, found {meta_rows}"
        )));
    }
    let meta_columns = table_columns(connection, "stage_meta")?;
    for forbidden in ["payload", "envelope", "content", "message_text"] {
        if meta_columns.contains(forbidden) {
            return Err(ImportError::Verify(format!(
                "forbidden payload column {forbidden} is present in stage_meta"
            )));
        }
    }
    if table_primary_key(connection, "stage_meta")? != vec!["id".to_string()] {
        return Err(ImportError::Verify(
            "stage_meta primary key is not the single id row".into(),
        ));
    }
    let expected_primary_key = vec![
        "project_id".to_string(),
        "sender_id".to_string(),
        "kind".to_string(),
        "destination_id".to_string(),
        "client_message_id".to_string(),
    ];
    if table_primary_key(connection, "stage_claims")? != expected_primary_key {
        return Err(ImportError::Verify(
            "stage_claims primary key is not the exact scope tuple".into(),
        ));
    }
    if !index_is_unique(
        connection,
        "stage_claims",
        "stage_claims_server_uuid",
        &["server_message_id"],
    )? {
        return Err(ImportError::Verify(
            "stage_claims_server_uuid is missing or is not a full unique index on server_message_id"
                .into(),
        ));
    }
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> Result<BTreeSet<String>, ImportError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let mut columns = BTreeSet::new();
    for row in rows {
        columns.insert(row?);
    }
    Ok(columns)
}

fn table_primary_key(connection: &Connection, table: &str) -> Result<Vec<String>, ImportError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(5)?, row.get::<_, String>(1)?))
    })?;
    let mut positions = Vec::new();
    for row in rows {
        let (position, name) = row?;
        if position > 0 {
            positions.push((position, name));
        }
    }
    positions.sort_by_key(|(position, _)| *position);
    Ok(positions.into_iter().map(|(_, name)| name).collect())
}

fn index_is_unique(
    connection: &Connection,
    table: &str,
    index: &str,
    expected_columns: &[&str],
) -> Result<bool, ImportError> {
    let mut statement = connection.prepare(&format!("PRAGMA index_list({table})"))?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut found = None;
    for row in rows {
        let (name, unique, partial) = row?;
        if name.as_str() == index {
            found = Some(unique == 1 && partial == 0);
            break;
        }
    }
    if found != Some(true) {
        return Ok(false);
    }
    drop(statement);
    let mut columns_statement = connection.prepare(&format!("PRAGMA index_info({index})"))?;
    let columns = columns_statement
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<Result<Vec<_>, _>>()?;
    let expected = expected_columns
        .iter()
        .map(|column| (*column).to_string())
        .collect::<Vec<_>>();
    Ok(columns == expected)
}

fn open_stage_reader(path: &Path) -> Result<Connection, ImportError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(path, flags).map_err(|error| {
        ImportError::Io(format!("open staging artifact {}: {error}", path.display()))
    })?;
    connection.pragma_update(None, "query_only", true)?;
    connection.pragma_update(None, "trusted_schema", false)?;
    connection.pragma_update(None, "busy_timeout", 5_000)?;
    Ok(connection)
}

// ---------------------------------------------------------------------------
// Stage command
// ---------------------------------------------------------------------------

fn run_stage(args: StageArgs) -> Result<(), ImportError> {
    let manifest_metadata = require_regular_file(&args.manifest, "manifest")?;
    let data_metadata = require_regular_file(&args.data, "data")?;
    let manifest_resolved = fs::canonicalize(&args.manifest).map_err(|error| {
        ImportError::Io(format!(
            "resolve manifest {}: {error}",
            args.manifest.display()
        ))
    })?;
    let data_resolved = fs::canonicalize(&args.data).map_err(|error| {
        ImportError::Io(format!("resolve data {}: {error}", args.data.display()))
    })?;
    if manifest_resolved == data_resolved {
        return Err(ImportError::Io(
            "manifest and data must be different files".into(),
        ));
    }
    if manifest_metadata.len() > args.bounds.max_manifest_bytes {
        return Err(ImportError::Manifest(format!(
            "{} is {} bytes, above the {}-byte manifest bound",
            args.manifest.display(),
            manifest_metadata.len(),
            args.bounds.max_manifest_bytes
        )));
    }
    if data_metadata.len() > args.bounds.max_file_bytes {
        return Err(ImportError::Bounds(format!(
            "{} is {} bytes, above the {}-byte data bound",
            args.data.display(),
            data_metadata.len(),
            args.bounds.max_file_bytes
        )));
    }
    ensure_fresh_output(&args.db, &[args.manifest.as_path(), args.data.as_path()])?;
    if let Some(out) = &args.out {
        ensure_report_path(out, &args.db)?;
    }

    let manifest = parse_manifest(&args.manifest, args.bounds.max_manifest_bytes, &args.bounds)?;
    let data_size = data_metadata.len();
    if data_size == 0 {
        return Err(ImportError::Bounds(format!(
            "data file is empty; the manifest requires {} records",
            manifest.expected_count
        )));
    }
    let minimum_data_bytes = manifest.expected_count.saturating_mul(2);
    if data_size < minimum_data_bytes {
        return Err(ImportError::Bounds(format!(
            "data file has {data_size} bytes, below the minimum {minimum_data_bytes} for {} non-empty records",
            manifest.expected_count
        )));
    }
    create_fresh_file(&args.db)?;

    let completed = match stage_after_reserve(&args, &manifest, data_size) {
        Ok(completed) => completed,
        Err(error) => {
            eprintln!(
                "identity_import: staging did not confirm completion; {} is not admissible unless verify reports state=complete. Do not activate it. If verify does not report complete, retry with a fresh --db path.",
                args.db.display()
            );
            return Err(error);
        }
    };
    if let Err(error) = sync_parent_directory(&args.db) {
        eprintln!(
            "identity_import: artifact {} was finalized, but the output-directory durability sync failed; run verify before trusting it.",
            args.db.display()
        );
        return Err(error);
    }

    let report = stage_report(&args.db, &completed);
    emit_report(&report, args.out.as_deref())?;
    Ok(())
}

fn stage_after_reserve(
    args: &StageArgs,
    manifest: &Manifest,
    data_size: u64,
) -> Result<CompletedStage, ImportError> {
    let mut connection = open_stage_writer(&args.db)?;
    create_stage_schema(
        &mut connection,
        manifest,
        args.batch,
        &args.bounds,
        data_size,
    )?;
    stage_into(&mut connection, args, manifest, data_size)
}

fn stage_into(
    connection: &mut Connection,
    args: &StageArgs,
    manifest: &Manifest,
    data_size: u64,
) -> Result<CompletedStage, ImportError> {
    let data_file = File::open(&args.data)
        .map_err(|error| ImportError::Io(format!("open data {}: {error}", args.data.display())))?;
    let before = data_file.metadata()?;
    if !before.is_file() {
        return Err(ImportError::Io(format!(
            "data {} is no longer a regular file",
            args.data.display()
        )));
    }
    if before.len() != data_size {
        return Err(ImportError::Bounds(
            "data file size changed between validation and open".into(),
        ));
    }

    let mut reader = BufReader::with_capacity(64 * 1024, data_file);
    let mut raw_hasher = Sha256::new();
    let mut raw_bytes = 0u64;
    let mut line = Vec::with_capacity(args.bounds.max_line_bytes.min(8 * 1024));
    let validator = ClaimValidator {
        project_id: &manifest.project_id,
        allowed_kinds: manifest.allowed_kinds,
    };

    let mut parsed_count = 0u64;
    let mut previous_key: Option<ClaimKey> = None;
    let mut batch: Vec<ParsedClaim> = Vec::with_capacity(args.batch);
    let mut committed_count = 0u64;
    let mut committed_digest = new_claim_hasher();

    loop {
        let read = read_bounded_line(&mut reader, args.bounds.max_line_bytes, &mut line)?;
        if read == 0 {
            break;
        }
        raw_bytes = raw_bytes
            .checked_add(read as u64)
            .ok_or_else(|| ImportError::Bounds("data file size overflow".into()))?;
        if raw_bytes > args.bounds.max_file_bytes {
            return Err(ImportError::Bounds(format!(
                "data file exceeded the {}-byte bound while reading",
                args.bounds.max_file_bytes
            )));
        }
        raw_hasher.update(&line);

        if line.last() != Some(&b'\n') {
            return Err(ImportError::Invalid(format!(
                "line {}: every record must end with exactly one LF",
                parsed_count + 1
            )));
        }
        line.pop();
        if line.contains(&b'\r') {
            return Err(ImportError::Invalid(format!(
                "line {}: CR is not allowed; use LF line endings",
                parsed_count + 1
            )));
        }
        if line.is_empty() {
            return Err(ImportError::Invalid(format!(
                "line {}: blank lines are not allowed",
                parsed_count + 1
            )));
        }
        if !line.iter().all(|byte| byte.is_ascii()) {
            return Err(ImportError::Invalid(format!(
                "line {}: records must be ASCII",
                parsed_count + 1
            )));
        }
        let text = std::str::from_utf8(&line).map_err(|error| {
            ImportError::Invalid(format!(
                "line {}: record is not valid UTF-8: {error}",
                parsed_count + 1
            ))
        })?;

        if parsed_count >= manifest.expected_count {
            return Err(ImportError::Bounds(format!(
                "data file contains more than the expected {} records",
                manifest.expected_count
            )));
        }
        let parsed = parse_record(text, parsed_count + 1, &validator)?;

        let key = ClaimKey::from_claim(&parsed.claim);
        if let Some(previous) = &previous_key {
            match compare_claim_keys(previous, &key) {
                Ordering::Less => {}
                Ordering::Equal => {
                    return Err(conflict_at(
                        parsed.line,
                        "duplicate or conflicting primary key; each exact scope must appear once",
                    ));
                }
                Ordering::Greater => {
                    return Err(invalid_at(
                        parsed.line,
                        "rows must be in strict pk-ascending order",
                    ));
                }
            }
        }
        previous_key = Some(key);

        parsed_count += 1;
        batch.push(parsed);
        if batch.len() >= args.batch {
            flush_batch(
                connection,
                &mut batch,
                &mut committed_count,
                &mut committed_digest,
                manifest.expected_count,
            )?;
        }
    }

    let after = reader.get_ref().metadata()?;
    if after.len() != before.len() || raw_bytes != before.len() {
        return Err(ImportError::Bounds(
            "data file changed size while being read; import is not stable".into(),
        ));
    }
    if let (Ok(before_modified), Ok(after_modified)) = (before.modified(), after.modified()) {
        if before_modified != after_modified {
            return Err(ImportError::Bounds(
                "data file modification time changed while being read; import is not stable".into(),
            ));
        }
    }

    if parsed_count != manifest.expected_count {
        return Err(ImportError::Bounds(format!(
            "data file contained {parsed_count} records, expected {}",
            manifest.expected_count
        )));
    }
    flush_batch(
        connection,
        &mut batch,
        &mut committed_count,
        &mut committed_digest,
        manifest.expected_count,
    )?;

    let data_sha256: [u8; 32] = raw_hasher.finalize().into();
    finalize_stage(
        connection,
        manifest,
        committed_count,
        &committed_digest,
        data_sha256,
        raw_bytes,
    )
}

fn flush_batch(
    connection: &mut Connection,
    batch: &mut Vec<ParsedClaim>,
    committed_count: &mut u64,
    committed_digest: &mut Sha256,
    expected_count: u64,
) -> Result<(), ImportError> {
    if batch.is_empty() {
        return Ok(());
    }
    let next_count = committed_count
        .checked_add(batch.len() as u64)
        .ok_or_else(|| ImportError::Bounds("committed row count overflow".into()))?;
    if next_count > expected_count {
        return Err(ImportError::Bounds(
            "batch would exceed the expected record count".into(),
        ));
    }

    let mut next_digest = (*committed_digest).clone();
    for parsed in batch.iter() {
        update_claim_digest(&mut next_digest, &parsed.claim);
    }
    let next_digest_bytes: [u8; 32] = next_digest.clone().finalize().into();

    let transaction = connection.transaction()?;
    {
        let mut statement = transaction.prepare(INSERT_CLAIM_SQL)?;
        for parsed in batch.iter() {
            let claim = &parsed.claim;
            let tick = i64::try_from(claim.canonical_tick_100ns)
                .map_err(|_| ImportError::Internal("tick overflow".into()))?;
            let executed = statement
                .execute(params![
                    claim.project_id.as_str(),
                    claim.sender_id.as_str(),
                    i64::from(claim.kind),
                    claim.destination_id.as_str(),
                    &claim.client_message_id[..],
                    &claim.server_message_id[..],
                    tick,
                    claim.canonical_timestamp_ms,
                    claim.claim_state.as_str(),
                    &claim.payload_fingerprint[..],
                ])
                .map_err(|error| map_insert_error(error, claim, parsed.line))?;
            if executed != 1 {
                return Err(ImportError::Internal(format!(
                    "line {}: INSERT changed {executed} rows",
                    parsed.line
                )));
            }
        }
    }
    let committed_count_i64 = i64::try_from(next_count)
        .map_err(|_| ImportError::Internal("committed count overflow".into()))?;
    let updated = transaction.execute(
        UPDATE_STAGE_META_COMMITTED_SQL,
        named_params! {
            ":committed_count": committed_count_i64,
            ":committed_digest": &next_digest_bytes[..],
        },
    )?;
    if updated != 1 {
        return Err(ImportError::Internal(
            "stage_meta progress update did not affect exactly one row".into(),
        ));
    }
    transaction.commit()?;

    *committed_count = next_count;
    *committed_digest = next_digest;
    batch.clear();
    Ok(())
}

fn map_insert_error(error: rusqlite::Error, claim: &PreservedClaim, line: u64) -> ImportError {
    if let rusqlite::Error::SqliteFailure(code, message) = &error {
        if code.code == rusqlite::ErrorCode::ConstraintViolation {
            let text = message.as_deref().unwrap_or("constraint violation");
            if text.contains("stage_claims.server_message_id") {
                return conflict_at(
                    line,
                    format!(
                        "server_message_id {} is already bound to another scope",
                        hex_encode(&claim.server_message_id)
                    ),
                );
            }
            if text.contains("CHECK constraint failed") {
                return invalid_at(
                    line,
                    format!("staged claim violates an internal constraint: {text}"),
                );
            }
            return conflict_at(line, format!("constraint rejected the claim: {text}"));
        }
    }
    ImportError::Sqlite(error.to_string())
}

fn finalize_stage(
    connection: &mut Connection,
    manifest: &Manifest,
    committed_count: u64,
    committed_digest: &Sha256,
    data_sha256: [u8; 32],
    input_bytes: u64,
) -> Result<CompletedStage, ImportError> {
    ensure_stage_schema(connection)?;
    let validator = ClaimValidator {
        project_id: &manifest.project_id,
        allowed_kinds: manifest.allowed_kinds,
    };
    let scan = scan_stored_claims(connection, &validator, manifest.expected_count)?;

    if scan.count != manifest.expected_count {
        return Err(ImportError::Verify(format!(
            "stored row count {} does not equal expected {}",
            scan.count, manifest.expected_count
        )));
    }
    if scan.digest != manifest.expected_digest {
        return Err(ImportError::Verify(format!(
            "stored claim digest {} does not equal expected {}",
            hex_encode(&scan.digest),
            hex_encode(&manifest.expected_digest)
        )));
    }
    if scan.count != committed_count {
        return Err(ImportError::Verify(format!(
            "stored row count {} does not equal committed count {}",
            scan.count, committed_count
        )));
    }
    let committed_bytes: [u8; 32] = (*committed_digest).clone().finalize().into();
    if committed_bytes != scan.digest {
        return Err(ImportError::Verify(format!(
            "streamed digest {} does not equal stored digest {}",
            hex_encode(&committed_bytes),
            hex_encode(&scan.digest)
        )));
    }

    integrity_check(connection)?;

    let complete_marker = compute_complete_marker(
        &manifest.snapshot_id,
        &manifest.project_id,
        manifest.dataset_epoch,
        manifest.expected_count,
        &manifest.expected_digest,
        &manifest.manifest_sha256,
        &data_sha256,
        scan.max_tick_100ns,
        scan.max_timestamp_ms,
        scan.orphan_count,
        scan.message_present_count,
    );
    let completed_at_ms = now_ms();

    let final_count = i64::try_from(scan.count)
        .map_err(|_| ImportError::Internal("final count overflow".into()))?;
    let max_tick_100ns = i64::try_from(scan.max_tick_100ns)
        .map_err(|_| ImportError::Internal("max tick overflow".into()))?;
    let orphan_count = i64::try_from(scan.orphan_count)
        .map_err(|_| ImportError::Internal("orphan count overflow".into()))?;
    let message_present_count = i64::try_from(scan.message_present_count)
        .map_err(|_| ImportError::Internal("message_present count overflow".into()))?;
    let input_bytes_i64 = i64::try_from(input_bytes)
        .map_err(|_| ImportError::Internal("input size overflow".into()))?;
    let transaction = connection.transaction()?;
    let updated = transaction.execute(
        FINALIZE_STAGE_SQL,
        named_params! {
            ":final_count": final_count,
            ":final_digest": &scan.digest[..],
            ":max_tick_100ns": max_tick_100ns,
            ":max_timestamp_ms": scan.max_timestamp_ms,
            ":orphan_count": orphan_count,
            ":message_present_count": message_present_count,
            ":data_sha256": &data_sha256[..],
            ":input_bytes": input_bytes_i64,
            ":complete_marker": &complete_marker[..],
            ":completed_at_ms": completed_at_ms,
        },
    )?;
    if updated != 1 {
        return Err(ImportError::Internal(
            "staging finalization did not affect exactly one incomplete row".into(),
        ));
    }
    transaction.commit()?;

    Ok(CompletedStage {
        snapshot_id: manifest.snapshot_id.clone(),
        project_id: manifest.project_id.clone(),
        allowed_kinds: manifest.allowed_kinds,
        dataset_epoch: manifest.dataset_epoch,
        expected_count: manifest.expected_count,
        claim_digest: manifest.expected_digest,
        manifest_sha256: manifest.manifest_sha256,
        data_sha256,
        max_tick_100ns: scan.max_tick_100ns,
        max_timestamp_ms: scan.max_timestamp_ms,
        orphan_count: scan.orphan_count,
        message_present_count: scan.message_present_count,
        complete_marker,
        input_bytes,
        completed_at_ms,
    })
}

fn scan_stored_claims(
    connection: &Connection,
    validator: &ClaimValidator<'_>,
    expected_count: u64,
) -> Result<ScanStats, ImportError> {
    let scan_limit = expected_count
        .checked_add(1)
        .ok_or_else(|| ImportError::Bounds("scan limit overflow".into()))?;
    let scan_limit = i64::try_from(scan_limit)
        .map_err(|_| ImportError::Internal("scan limit overflow".into()))?;
    let mut statement = connection.prepare(SCAN_CLAIMS_SQL)?;
    let mut rows = statement.query(params![scan_limit])?;
    let mut hasher = new_claim_hasher();
    let mut count = 0u64;
    let mut orphan_count = 0u64;
    let mut message_present_count = 0u64;
    let mut max_tick_100ns = 0u64;
    let mut max_timestamp_ms: Option<i64> = None;

    while let Some(row) = rows.next()? {
        let project_id: String = row.get(0)?;
        let sender_id: String = row.get(1)?;
        let kind_i64: i64 = row.get(2)?;
        let kind = u8::try_from(kind_i64).map_err(|_| {
            ImportError::Invalid(format!(
                "stored row: kind {kind_i64} is outside the u8 range"
            ))
        })?;
        let destination_id: String = row.get(3)?;
        let client_bytes: Vec<u8> = row.get(4)?;
        let client_message_id = fixed_16(&client_bytes, "client_message_id")?;
        let server_bytes: Vec<u8> = row.get(5)?;
        let server_message_id = fixed_16(&server_bytes, "server_message_id")?;
        let tick_i64: i64 = row.get(6)?;
        let canonical_tick_100ns = u64::try_from(tick_i64).map_err(|_| {
            ImportError::Invalid(format!(
                "stored row: canonical_tick_100ns {tick_i64} is negative"
            ))
        })?;
        let canonical_timestamp_ms: i64 = row.get(7)?;
        let state_text: String = row.get(8)?;
        let claim_state = ClaimState::parse(&state_text).ok_or_else(|| {
            ImportError::Invalid(format!(
                "stored row: claim_state '{state_text}' is not orphan or message_present"
            ))
        })?;
        let fingerprint_bytes: Vec<u8> = row.get(9)?;
        let payload_fingerprint = fixed_32(&fingerprint_bytes, "payload_fingerprint")?;

        let claim = validator.validate(
            "stored row",
            project_id,
            sender_id,
            kind,
            destination_id,
            client_message_id,
            server_message_id,
            canonical_tick_100ns,
            canonical_timestamp_ms,
            claim_state,
            payload_fingerprint,
        )?;
        update_claim_digest(&mut hasher, &claim);
        count = count
            .checked_add(1)
            .ok_or_else(|| ImportError::Bounds("stored row count overflow".into()))?;
        match claim_state {
            ClaimState::Orphan => orphan_count += 1,
            ClaimState::MessagePresent => message_present_count += 1,
        }
        max_tick_100ns = max_tick_100ns.max(canonical_tick_100ns);
        max_timestamp_ms = Some(match max_timestamp_ms {
            Some(current) => current.max(canonical_timestamp_ms),
            None => canonical_timestamp_ms,
        });
    }

    Ok(ScanStats {
        count,
        digest: hasher.finalize().into(),
        orphan_count,
        message_present_count,
        max_tick_100ns,
        max_timestamp_ms: max_timestamp_ms.unwrap_or(0),
    })
}

fn fixed_16(bytes: &[u8], name: &str) -> Result<[u8; 16], ImportError> {
    bytes.try_into().map_err(|_| {
        ImportError::Invalid(format!(
            "stored row: {name} has {} bytes, expected 16",
            bytes.len()
        ))
    })
}

fn fixed_32(bytes: &[u8], name: &str) -> Result<[u8; 32], ImportError> {
    bytes.try_into().map_err(|_| {
        ImportError::Invalid(format!(
            "stored row: {name} has {} bytes, expected 32",
            bytes.len()
        ))
    })
}

fn integrity_check(connection: &Connection) -> Result<(), ImportError> {
    let mut statement = connection.prepare("PRAGMA integrity_check")?;
    let results = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if results.len() == 1 && results[0].as_str() == "ok" {
        Ok(())
    } else {
        Err(ImportError::Verify(format!(
            "PRAGMA integrity_check failed: {}",
            results.join("; ")
        )))
    }
}

// ---------------------------------------------------------------------------
// Verify and inspect
// ---------------------------------------------------------------------------

fn run_verify(args: VerifyArgs) -> Result<(), ImportError> {
    require_regular_file(&args.db, "staging artifact")?;
    if let Some(out) = &args.out {
        ensure_report_path(out, &args.db)?;
    }
    if let Some(manifest) = &args.manifest {
        require_regular_file(manifest, "manifest")?;
    }
    if let Some(data) = &args.data {
        require_regular_file(data, "data")?;
    }

    let connection = open_stage_reader(&args.db)?;
    ensure_stage_schema(&connection)?;
    let meta = validate_stage_meta(read_stage_meta(&connection)?)?;

    if meta.state.as_str() != "complete" {
        let report = incomplete_report(&args.db, &meta);
        emit_report(&report, args.out.as_deref())?;
        return Err(ImportError::Incomplete(format!(
            "{} is state={} (committed {} of {} rows); it is not admissible as a journal. Retry with a fresh --db path.",
            args.db.display(),
            meta.state,
            meta.committed_count,
            meta.expected_count
        )));
    }

    let allowed_kinds = parse_allowed_kinds(&meta.allowed_kinds)
        .map_err(|error| ImportError::Verify(format!("allowed_kinds: {error}")))?;

    if let Some(manifest_path) = &args.manifest {
        let bounds = Bounds {
            max_rows: u64::try_from(meta.max_rows)
                .map_err(|_| ImportError::Verify("max_rows is negative".into()))?,
            max_line_bytes: usize::try_from(meta.max_line_bytes)
                .map_err(|_| ImportError::Verify("max_line_bytes is invalid".into()))?,
            max_file_bytes: u64::try_from(meta.max_file_bytes)
                .map_err(|_| ImportError::Verify("max_file_bytes is negative".into()))?,
            max_manifest_bytes: HARD_MAX_MANIFEST_BYTES,
        };
        let manifest = parse_manifest(manifest_path, bounds.max_manifest_bytes, &bounds)?;
        if manifest.manifest_sha256 != meta.manifest_sha256 {
            return Err(ImportError::Verify(format!(
                "manifest SHA-256 {} does not match the staged {}",
                hex_encode(&manifest.manifest_sha256),
                hex_encode(&meta.manifest_sha256)
            )));
        }
        if manifest.manifest_bytes != meta.manifest_bytes as u64 {
            return Err(ImportError::Verify(format!(
                "manifest is {} bytes, staged manifest is {} bytes",
                manifest.manifest_bytes, meta.manifest_bytes
            )));
        }
        if manifest.snapshot_id != meta.snapshot_id {
            return Err(ImportError::Verify("manifest snapshot_id mismatch".into()));
        }
        if manifest.project_id != meta.project_id {
            return Err(ImportError::Verify("manifest project_id mismatch".into()));
        }
        if manifest.dataset_epoch != meta.dataset_epoch as u64 {
            return Err(ImportError::Verify(
                "manifest dataset_epoch mismatch".into(),
            ));
        }
        if manifest.expected_count != meta.expected_count as u64 {
            return Err(ImportError::Verify(
                "manifest expected_count mismatch".into(),
            ));
        }
        if manifest.expected_digest != meta.expected_digest {
            return Err(ImportError::Verify(
                "manifest expected_digest mismatch".into(),
            ));
        }
        if manifest.allowed_kinds != allowed_kinds {
            return Err(ImportError::Verify(
                "manifest allowed_kinds mismatch".into(),
            ));
        }
    }

    if let Some(data_path) = &args.data {
        let (data_sha256, data_bytes) = sha256_file(data_path)?;
        if data_sha256 != meta.data_sha256 {
            return Err(ImportError::Verify(format!(
                "data SHA-256 {} does not match the staged {}",
                hex_encode(&data_sha256),
                hex_encode(&meta.data_sha256)
            )));
        }
        if data_bytes != meta.input_bytes as u64 {
            return Err(ImportError::Verify(format!(
                "data file is {data_bytes} bytes, staged input is {} bytes",
                meta.input_bytes
            )));
        }
    }

    let validator = ClaimValidator {
        project_id: &meta.project_id,
        allowed_kinds,
    };
    let expected_count = meta.expected_count as u64;
    let scan = scan_stored_claims(&connection, &validator, expected_count)?;

    if scan.count != expected_count {
        return Err(ImportError::Verify(format!(
            "stored row count {} does not equal expected {}",
            scan.count, expected_count
        )));
    }
    if scan.digest != meta.expected_digest {
        return Err(ImportError::Verify(format!(
            "stored digest {} does not equal expected {}",
            hex_encode(&scan.digest),
            hex_encode(&meta.expected_digest)
        )));
    }
    if meta.final_count != Some(scan.count as i64) {
        return Err(ImportError::Verify(
            "final_count does not equal the stored count".into(),
        ));
    }
    if meta.final_digest != Some(scan.digest) {
        return Err(ImportError::Verify(
            "final_digest does not equal the stored digest".into(),
        ));
    }
    if meta.committed_count != scan.count as i64 {
        return Err(ImportError::Verify(
            "committed_count does not equal the stored count".into(),
        ));
    }
    if meta.committed_digest != Some(scan.digest) {
        return Err(ImportError::Verify(
            "committed_digest does not equal the stored digest".into(),
        ));
    }
    if meta.orphan_count != Some(scan.orphan_count as i64) {
        return Err(ImportError::Verify("orphan_count mismatch".into()));
    }
    if meta.message_present_count != Some(scan.message_present_count as i64) {
        return Err(ImportError::Verify("message_present_count mismatch".into()));
    }
    if meta.max_tick_100ns != Some(scan.max_tick_100ns as i64) {
        return Err(ImportError::Verify("max_tick_100ns mismatch".into()));
    }
    if meta.max_timestamp_ms != Some(scan.max_timestamp_ms) {
        return Err(ImportError::Verify("max_timestamp_ms mismatch".into()));
    }

    integrity_check(&connection)?;

    let marker = compute_complete_marker(
        &meta.snapshot_id,
        &meta.project_id,
        meta.dataset_epoch as u64,
        expected_count,
        &meta.expected_digest,
        &meta.manifest_sha256,
        &meta.data_sha256,
        scan.max_tick_100ns,
        scan.max_timestamp_ms,
        scan.orphan_count,
        scan.message_present_count,
    );
    if meta.complete_marker != Some(marker) {
        return Err(ImportError::Verify(
            "complete_marker does not match the staged metadata and rows".into(),
        ));
    }

    let report = complete_report(&args.db, &meta, &scan, &marker);
    emit_report(&report, args.out.as_deref())?;
    Ok(())
}

fn run_inspect(args: InspectArgs) -> Result<(), ImportError> {
    require_regular_file(&args.db, "staging artifact")?;
    if let Some(out) = &args.out {
        ensure_report_path(out, &args.db)?;
    }
    let connection = open_stage_reader(&args.db)?;
    ensure_stage_schema(&connection)?;
    let meta = validate_stage_meta(read_stage_meta(&connection)?)?;
    let report = inspect_report(&args.db, &meta);
    emit_report(&report, args.out.as_deref())?;
    Ok(())
}

fn read_stage_meta(connection: &Connection) -> Result<StageMeta, ImportError> {
    let meta = connection.query_row(STAGE_META_SELECT, [], |row| {
        Ok(StageMeta {
            stage_format: row.get(0)?,
            stage_format_version: row.get(1)?,
            importer_version: row.get(2)?,
            encoding: row.get(3)?,
            ordering: row.get(4)?,
            record_type: row.get(5)?,
            source: row.get(6)?,
            payload_policy: row.get(7)?,
            claim_states: row.get(8)?,
            canonical_time: row.get(9)?,
            snapshot_id: row.get(10)?,
            project_id: row.get(11)?,
            allowed_kinds: row.get(12)?,
            dataset_epoch: row.get(13)?,
            expected_count: row.get(14)?,
            expected_digest: read_blob32(row, 15, "expected_digest")?,
            manifest_sha256: read_blob32(row, 16, "manifest_sha256")?,
            data_sha256: read_blob32(row, 17, "data_sha256")?,
            input_bytes: row.get(18)?,
            manifest_bytes: row.get(19)?,
            max_rows: row.get(20)?,
            max_line_bytes: row.get(21)?,
            max_file_bytes: row.get(22)?,
            batch_size: row.get(23)?,
            state: row.get(24)?,
            committed_count: row.get(25)?,
            committed_digest: read_optional_blob32(row, 26, "committed_digest")?,
            final_count: row.get(27)?,
            final_digest: read_optional_blob32(row, 28, "final_digest")?,
            max_tick_100ns: row.get(29)?,
            max_timestamp_ms: row.get(30)?,
            orphan_count: row.get(31)?,
            message_present_count: row.get(32)?,
            complete_marker: read_optional_blob32(row, 33, "complete_marker")?,
            created_at_ms: row.get(34)?,
            completed_at_ms: row.get(35)?,
        })
    })?;
    Ok(meta)
}

fn sql_blob_length_error(index: usize, name: &str, length: usize) -> rusqlite::Error {
    let source: Box<dyn std::error::Error + Send + Sync> = Box::new(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{name} must be 32 bytes, found {length}"),
    ));
    rusqlite::Error::FromSqlConversionFailure(index, Type::Blob, source)
}

fn read_blob32(
    row: &rusqlite::Row<'_>,
    index: usize,
    name: &str,
) -> Result<[u8; 32], rusqlite::Error> {
    let value: Vec<u8> = row.get(index)?;
    let array: [u8; 32] = value
        .as_slice()
        .try_into()
        .map_err(|_| sql_blob_length_error(index, name, value.len()))?;
    Ok(array)
}

fn read_optional_blob32(
    row: &rusqlite::Row<'_>,
    index: usize,
    name: &str,
) -> Result<Option<[u8; 32]>, rusqlite::Error> {
    let value: Option<Vec<u8>> = row.get(index)?;
    let Some(bytes) = value else {
        return Ok(None);
    };
    let array: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| sql_blob_length_error(index, name, bytes.len()))?;
    Ok(Some(array))
}

fn validate_stage_meta(meta: StageMeta) -> Result<StageMeta, ImportError> {
    if meta.stage_format.as_str() != STAGE_FORMAT {
        return Err(ImportError::Verify(format!(
            "stage_format is '{}', expected '{STAGE_FORMAT}'",
            meta.stage_format
        )));
    }
    if meta.stage_format_version != STAGE_FORMAT_VERSION {
        return Err(ImportError::Verify(format!(
            "stage_format_version is {}, expected {STAGE_FORMAT_VERSION}",
            meta.stage_format_version
        )));
    }
    if meta.importer_version.is_empty() {
        return Err(ImportError::Verify(
            "importer_version must not be empty".into(),
        ));
    }
    if meta.encoding.as_str() != STAGE_ENCODING
        || meta.ordering.as_str() != STAGE_ORDERING
        || meta.record_type.as_str() != STAGE_RECORD_TYPE
        || meta.source.as_str() != STAGE_SOURCE
        || meta.payload_policy.as_str() != STAGE_PAYLOAD_POLICY
        || meta.claim_states.as_str() != STAGE_CLAIM_STATES
        || meta.canonical_time.as_str() != STAGE_CANONICAL_TIME
    {
        return Err(ImportError::Verify(
            "staging metadata format/encoding/ordering/payload markers disagree".into(),
        ));
    }
    if !is_valid_id(&meta.snapshot_id) {
        return Err(ImportError::Verify("snapshot_id is invalid".into()));
    }
    if !is_valid_id(&meta.project_id) {
        return Err(ImportError::Verify("project_id is invalid".into()));
    }
    let _ = parse_allowed_kinds(&meta.allowed_kinds)
        .map_err(|error| ImportError::Verify(format!("allowed_kinds: {error}")))?;
    if meta.dataset_epoch <= 0 {
        return Err(ImportError::Verify("dataset_epoch must be positive".into()));
    }
    if meta.expected_count <= 0 {
        return Err(ImportError::Verify(
            "expected_count must be positive".into(),
        ));
    }
    if meta.expected_count > HARD_MAX_ROWS as i64 {
        return Err(ImportError::Verify(format!(
            "expected_count {} exceeds the supported hard bound {HARD_MAX_ROWS}",
            meta.expected_count
        )));
    }
    if meta.max_rows < meta.expected_count || meta.max_rows > HARD_MAX_ROWS as i64 {
        return Err(ImportError::Verify(
            "max_rows is below expected_count or above the supported hard bound".into(),
        ));
    }
    if meta.max_line_bytes <= 0 || meta.max_line_bytes > HARD_MAX_LINE_BYTES as i64 {
        return Err(ImportError::Verify("max_line_bytes is invalid".into()));
    }
    if meta.max_file_bytes <= 0 || meta.max_file_bytes > HARD_MAX_FILE_BYTES as i64 {
        return Err(ImportError::Verify("max_file_bytes is invalid".into()));
    }
    if meta.batch_size <= 0 || meta.batch_size > MAX_BATCH as i64 {
        return Err(ImportError::Verify("batch_size is invalid".into()));
    }
    if meta.input_bytes < 0
        || meta.manifest_bytes <= 0
        || meta.manifest_bytes > HARD_MAX_MANIFEST_BYTES as i64
        || meta.created_at_ms < 0
        || meta.input_bytes > meta.max_file_bytes
    {
        return Err(ImportError::Verify(
            "input_bytes, manifest_bytes, created_at_ms or the data-size bound is invalid".into(),
        ));
    }
    if meta.committed_count < 0 || meta.committed_count > meta.expected_count {
        return Err(ImportError::Verify(
            "committed_count is outside expected_count".into(),
        ));
    }
    if meta.committed_count == 0 && meta.committed_digest.is_some() {
        return Err(ImportError::Verify(
            "committed_digest is present with zero committed rows".into(),
        ));
    }
    if meta.committed_count > 0 && meta.committed_digest.is_none() {
        return Err(ImportError::Verify(
            "committed_count is positive but committed_digest is missing".into(),
        ));
    }

    match meta.state.as_str() {
        "incomplete" => {
            if meta.final_count.is_some()
                || meta.final_digest.is_some()
                || meta.max_tick_100ns.is_some()
                || meta.max_timestamp_ms.is_some()
                || meta.orphan_count.is_some()
                || meta.message_present_count.is_some()
                || meta.complete_marker.is_some()
                || meta.completed_at_ms.is_some()
            {
                return Err(ImportError::Verify(
                    "incomplete staging metadata contains complete-only fields".into(),
                ));
            }
        }
        "complete" => {
            if meta.final_count != Some(meta.expected_count)
                || meta.committed_count != meta.expected_count
            {
                return Err(ImportError::Verify(
                    "complete staging count does not equal expected_count".into(),
                ));
            }
            if meta.final_digest != Some(meta.expected_digest)
                || meta.committed_digest != Some(meta.expected_digest)
            {
                return Err(ImportError::Verify(
                    "complete staging digest does not equal expected_digest".into(),
                ));
            }
            let orphan = meta
                .orphan_count
                .ok_or_else(|| ImportError::Verify("orphan_count is missing".into()))?;
            let present = meta
                .message_present_count
                .ok_or_else(|| ImportError::Verify("message_present_count is missing".into()))?;
            if orphan < 0
                || present < 0
                || orphan
                    .checked_add(present)
                    .map(|sum| sum != meta.expected_count)
                    .unwrap_or(true)
            {
                return Err(ImportError::Verify(
                    "orphan_count + message_present_count does not equal expected_count".into(),
                ));
            }
            if meta.max_tick_100ns.map(|tick| tick <= 0).unwrap_or(true)
                || meta.max_timestamp_ms.map(|ms| ms < 0).unwrap_or(true)
            {
                return Err(ImportError::Verify(
                    "complete staging max tick/time is missing or invalid".into(),
                ));
            }
            if meta.complete_marker.is_none()
                || meta.completed_at_ms.map(|ms| ms < 0).unwrap_or(true)
            {
                return Err(ImportError::Verify(
                    "complete staging marker or completion time is missing".into(),
                ));
            }
            if meta.data_sha256 == [0u8; 32] || meta.manifest_sha256 == [0u8; 32] {
                return Err(ImportError::Verify(
                    "complete staging artifact has an unset source hash".into(),
                ));
            }
            if meta.input_bytes <= 0 {
                return Err(ImportError::Verify(
                    "complete staging artifact has no input bytes".into(),
                ));
            }
        }
        other => {
            return Err(ImportError::Verify(format!(
                "unknown staging state '{other}'"
            )));
        }
    }
    Ok(meta)
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

fn stage_report(db: &Path, completed: &CompletedStage) -> String {
    json_obj(vec![
        ("tool", json_str("identity_import")),
        ("command", json_str("stage")),
        ("state", json_str("complete")),
        ("verified", json_bool(true)),
        ("verification", json_str("full_scan_and_integrity_check")),
        ("admissible_as_journal", json_bool(false)),
        ("activation", json_str("not_performed")),
        ("db", json_str(&db.display().to_string())),
        ("snapshot_id", json_str(&completed.snapshot_id)),
        ("project_id", json_str(&completed.project_id)),
        ("dataset_epoch", json_num(completed.dataset_epoch)),
        (
            "allowed_kinds",
            json_str(allowed_kinds_text(completed.allowed_kinds)),
        ),
        ("expected_count", json_num(completed.expected_count)),
        (
            "claim_digest",
            json_str(&hex_encode(&completed.claim_digest)),
        ),
        (
            "manifest_sha256",
            json_str(&hex_encode(&completed.manifest_sha256)),
        ),
        ("data_sha256", json_str(&hex_encode(&completed.data_sha256))),
        ("input_bytes", json_num(completed.input_bytes)),
        ("max_tick_100ns", json_num(completed.max_tick_100ns)),
        ("max_timestamp_ms", json_num(completed.max_timestamp_ms)),
        ("orphan_count", json_num(completed.orphan_count)),
        (
            "message_present_count",
            json_num(completed.message_present_count),
        ),
        (
            "complete_marker",
            json_str(&hex_encode(&completed.complete_marker)),
        ),
        ("completed_at_ms", json_num(completed.completed_at_ms)),
        (
            "not_claimed",
            json_array(vec![
                json_str("production authority"),
                json_str("activation or cutover"),
                json_str("source broker or database access"),
                json_str("payload or message-row import"),
                json_str("mirror or publication proof"),
            ]),
        ),
    ])
}

fn complete_report(db: &Path, meta: &StageMeta, scan: &ScanStats, marker: &[u8; 32]) -> String {
    json_obj(vec![
        ("tool", json_str("identity_import")),
        ("command", json_str("verify")),
        ("state", json_str("complete")),
        ("verified", json_bool(true)),
        ("verification", json_str("full_scan_and_integrity_check")),
        ("admissible_as_journal", json_bool(false)),
        ("activation", json_str("not_performed")),
        ("db", json_str(&db.display().to_string())),
        ("snapshot_id", json_str(&meta.snapshot_id)),
        ("project_id", json_str(&meta.project_id)),
        ("dataset_epoch", json_num(meta.dataset_epoch)),
        ("allowed_kinds", json_str(&meta.allowed_kinds)),
        ("expected_count", json_num(meta.expected_count)),
        ("stored_count", json_num(scan.count)),
        ("claim_digest", json_str(&hex_encode(&scan.digest))),
        (
            "manifest_sha256",
            json_str(&hex_encode(&meta.manifest_sha256)),
        ),
        ("data_sha256", json_str(&hex_encode(&meta.data_sha256))),
        ("input_bytes", json_num(meta.input_bytes)),
        ("max_tick_100ns", json_num(scan.max_tick_100ns)),
        ("max_timestamp_ms", json_num(scan.max_timestamp_ms)),
        ("orphan_count", json_num(scan.orphan_count)),
        (
            "message_present_count",
            json_num(scan.message_present_count),
        ),
        ("complete_marker", json_str(&hex_encode(marker))),
        (
            "not_claimed",
            json_array(vec![
                json_str("production authority"),
                json_str("activation or cutover"),
                json_str("source broker or database access"),
                json_str("payload or message-row import"),
                json_str("mirror or publication proof"),
            ]),
        ),
    ])
}

fn inspect_report(db: &Path, meta: &StageMeta) -> String {
    let complete = meta.state.as_str() == "complete";
    json_obj(vec![
        ("tool", json_str("identity_import")),
        ("command", json_str("inspect")),
        ("state", json_str(&meta.state)),
        ("verified", json_bool(false)),
        ("verification", json_str("not_run")),
        ("admissible_as_journal", json_bool(false)),
        ("activation", json_str("not_performed")),
        ("db", json_str(&db.display().to_string())),
        ("snapshot_id", json_str(&meta.snapshot_id)),
        ("project_id", json_str(&meta.project_id)),
        ("dataset_epoch", json_num(meta.dataset_epoch)),
        ("allowed_kinds", json_str(&meta.allowed_kinds)),
        ("expected_count", json_num(meta.expected_count)),
        ("committed_count", json_num(meta.committed_count)),
        ("final_count", json_opt_num(meta.final_count)),
        (
            "next",
            json_str(if complete {
                "run verify with this artifact"
            } else {
                "do not activate; retry with a fresh --db path"
            }),
        ),
    ])
}

fn incomplete_report(db: &Path, meta: &StageMeta) -> String {
    json_obj(vec![
        ("tool", json_str("identity_import")),
        ("command", json_str("verify")),
        ("state", json_str(&meta.state)),
        ("verified", json_bool(false)),
        ("verification", json_str("not_run")),
        ("admissible_as_journal", json_bool(false)),
        ("activation", json_str("not_performed")),
        ("db", json_str(&db.display().to_string())),
        ("snapshot_id", json_str(&meta.snapshot_id)),
        ("project_id", json_str(&meta.project_id)),
        ("expected_count", json_num(meta.expected_count)),
        ("committed_count", json_num(meta.committed_count)),
        (
            "next",
            json_str("do not activate; retry with a fresh --db path"),
        ),
    ])
}

fn emit_report(report: &str, out: Option<&Path>) -> Result<(), ImportError> {
    println!("{report}");
    if let Some(path) = out {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    ImportError::Io(format!(
                        "refusing to overwrite existing report {}",
                        path.display()
                    ))
                } else {
                    ImportError::Io(format!("create report {}: {error}", path.display()))
                }
            })?;
        restrict_output_permissions(path)?;
        file.write_all(report.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        sync_parent_directory(path)?;
    }
    Ok(())
}

fn json_obj(fields: Vec<(&str, String)>) -> String {
    let mut output = String::from("{");
    for (index, (key, value)) in fields.into_iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push('"');
        output.push_str(key);
        output.push_str("\":");
        output.push_str(&value);
    }
    output.push('}');
    output
}

fn json_array(values: Vec<String>) -> String {
    format!("[{}]", values.join(","))
}

fn json_str(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character.is_control() => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn json_num<T: std::fmt::Display>(value: T) -> String {
    value.to_string()
}

fn json_opt_num<T: std::fmt::Display>(value: Option<T>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".into())
}

fn json_bool(value: bool) -> String {
    if value { "true".into() } else { "false".into() }
}

// ---------------------------------------------------------------------------
// Bounded line reader
// ---------------------------------------------------------------------------

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    output: &mut Vec<u8>,
) -> Result<usize, ImportError> {
    output.clear();
    loop {
        let (take, newline) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                return Ok(output.len());
            }
            let newline = available.iter().position(|&byte| byte == b'\n');
            let take = newline
                .map(|position| position + 1)
                .unwrap_or(available.len());
            if output.len().saturating_add(take) > max_bytes {
                return Err(ImportError::Bounds(format!(
                    "input line exceeds the {max_bytes}-byte bound"
                )));
            }
            output.extend_from_slice(&available[..take]);
            (take, newline.is_some())
        };
        reader.consume(take);
        if newline {
            return Ok(output.len());
        }
    }
}
