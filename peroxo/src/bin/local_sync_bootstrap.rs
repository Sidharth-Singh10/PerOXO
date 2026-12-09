//! Offline verification/bootstrap of the direct P2 sync projection.
//!
//! This binary is an operator tool for the **disposable local MVP** only. It
//! reads a pre-exported, offline direct-message manifest and a plain data file,
//! verifies the complete export count/digest and canonical ordering, and then
//! asks the already-committed chat-service `PublishDirectSync` RPC to verify
//! that every supplied canonical direct message row is already persisted. The
//! caller never supplies message text or timestamps: the server reads the
//! canonical `direct_messages` row itself.
//!
//! # What this is not
//!
//! * It does not activate a route, install `HEADS_INSTALLED`, reset a cursor,
//!   mutate legacy data, or open the admission journal.
//! * It does not import identity claims. The claims-only snapshot owned by
//!   `sqlite-journal/src/bin/identity_import.rs` is a distinct artifact; an
//!   orphan claim or a missing claim is not evidence about this projection.
//! * It makes no production, migration, or cutover claim. Even a complete run
//!   reports `route_activation_ready=false`.
//! * It does not write any local progress file. A restart repeats the exact
//!   covered rows from stream position 1; the server verifies covered rows
//!   idempotently instead of rewriting them.
//! * It covers only participant pairs that have at least one exported row.
//!   `PublishDirectSync` rejects an empty batch, so an empty/known stream has
//!   no row to publish here and no zero head is installed or asserted.
//!
//! # Inactive-epoch precondition
//!
//! `PublishDirectSync` has no endpoint that proves a dataset epoch has never
//! been activated, and this tool does not invent one. The manifest must say
//! `target_epoch_state=inactive` and `offline_actor=stopped`, and the operator
//! must pass both `--confirm-target-epoch-inactive` and
//! `--offline-actor-stopped`. Those are **operator attestations**, not
//! cryptographic proof. Stop the gateway/actor and confirm no other publisher
//! uses the target epoch before running `publish`.
//!
//! # Input contract
//!
//! The manifest is a flat, strict `key=value` file: ASCII/UTF-8, LF line
//! endings only, no blank lines, no comments, no duplicate keys, and no
//! unknown keys. Required keys, in any order:
//!
//! ```text
//! format=peroxo.direct-sync-bootstrap-export
//! format_version=1
//! encoding=hex-fields-v1
//! ordering=pair-bytes-timeuuid-v1
//! record_type=direct-message
//! source=direct_messages
//! deployment=disposable-local
//! target_epoch_state=inactive
//! offline_actor=stopped
//! project_id=<lowercase hex of the exact UTF-8 project id>
//! dataset_epoch=<positive canonical decimal>
//! snapshot_id=<1..=128 ASCII graphic characters>
//! expected_count=<positive canonical decimal>
//! expected_digest=<64 lowercase hex characters>
//! ```
//!
//! The data file has exactly `expected_count` lines, each LF-terminated and
//! containing exactly five tab-separated fields:
//!
//! ```text
//! direct<TAB><project_id hex><TAB><sender_id hex><TAB><recipient_id hex><TAB><message_id: 32 lowercase hex characters>
//! ```
//!
//! IDs are lowercase hex of their exact UTF-8 bytes and must pass the core
//! `is_valid_id` gate (1..=128 ASCII graphic bytes). `sender_id` and
//! `recipient_id` must differ. `message_id` must be an RFC 4122 v1 TimeUUID.
//! Rows must already be sorted by canonical participant pair, then by the full
//! 16-byte TimeUUID, both ascending. Pair order compares the byte-sorted
//! `(party_a, party_b)` tuple lexicographically. Equal pair+message keys are a
//! duplicate and fail. This is the chronology contract: milliseconds alone are
//! not a total order, so the full TimeUUID is the tie-break.
//!
//! The tool assigns dense per-stream positions `stream_seq = 1..B_pair` in that
//! file order. It never renumbers or rewrites the exported canonical ids. A
//! duplicate id inside one pair is rejected by the scan. A duplicate id across
//! two pairs is rejected by the server's canonical row/pair check rather than
//! by an unbounded global id set in this tool.
//!
//! # Digest
//!
//! ```text
//! expected_digest = SHA256(
//!   "peroxo.direct-sync-bootstrap.export.v1" ||
//!   for each row in file order:
//!     "peroxo.direct-sync-bootstrap.row.v1" ||
//!     LP64(project_id_utf8) || LP64(sender_id_utf8) ||
//!     LP64(recipient_id_utf8) || message_id[16]
//! )
//! LP64(x) = u64_be(len(x)) || x
//! ```
//!
//! The manifest and data files are also SHA-256 hashed and recorded in the
//! plan/result for operator provenance. The export digest is checked before any
//! RPC is sent.
//!
//! # Bounds and restart
//!
//! Manifest size, data-file size, line length, row count, and RPC batch size
//! are bounded. The export is streamed twice (verify, then publish), so memory
//! is O(line + batch), not O(dataset). `PublishDirectSync` accepts at most 500
//! rows per batch; this tool defaults to and caps at that value. A retry starts
//! again at sequence 1 for each pair and sends the same exact rows. Covered
//! rows are accepted only for verification by the server.
//!
//! # Output
//!
//! NDJSON records are printed to stdout: `plan`, per-pair progress, and one
//! final `result`. `state=supplied_export_complete` means the supplied complete
//! export was verified end-to-end; it never means the projection is ready for
//! route activation. `state=supplied_export_partial` with the counters and last
//! attempted pair/batch is sufficient to distinguish an interrupted run from a
//! complete one. Credentials are never printed.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use per_oxo::chat_service_client::ChatServiceClient;
use per_oxo::{DirectSyncBatchEntry, PublishDirectSyncRequest};
use sqlite_journal::journal::{is_valid_id, timeuuid_tick};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use url::{Host, Url};

const TOOL_VERSION: &str = "peroxo-local-sync-bootstrap/1";

const MANIFEST_FORMAT: &str = "peroxo.direct-sync-bootstrap-export";
const MANIFEST_FORMAT_VERSION: &str = "1";
const MANIFEST_ENCODING: &str = "hex-fields-v1";
const MANIFEST_ORDERING: &str = "pair-bytes-timeuuid-v1";
const MANIFEST_RECORD_TYPE: &str = "direct-message";
const MANIFEST_SOURCE: &str = "direct_messages";
const MANIFEST_DEPLOYMENT: &str = "disposable-local";
const MANIFEST_TARGET_EPOCH_STATE: &str = "inactive";
const MANIFEST_OFFLINE_ACTOR: &str = "stopped";

const EXPORT_DOMAIN: &[u8] = b"peroxo.direct-sync-bootstrap.export.v1";
const ROW_DOMAIN: &[u8] = b"peroxo.direct-sync-bootstrap.row.v1";

const MAX_ID_BYTES: usize = 128;
const MESSAGE_ID_BYTES: usize = 16;
const DIGEST_BYTES: usize = 32;

const DEFAULT_BATCH: usize = 500;
const MAX_BATCH: usize = 500;
const DEFAULT_MAX_ROWS: u64 = 10_000_000;
const HARD_MAX_ROWS: u64 = 50_000_000;
const DEFAULT_MAX_LINE_BYTES: usize = 4_096;
const HARD_MAX_LINE_BYTES: usize = 16_384;
const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const HARD_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const HARD_MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
const MAX_CONNECT_TIMEOUT_SECS: u64 = 60;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 120;
const MAX_REQUEST_TIMEOUT_SECS: u64 = 600;

const MAX_ENDPOINT_BYTES: usize = 512;
const MAX_SECRET_BYTES: usize = 512;
const MAX_ENV_NAME_BYTES: usize = 128;

const DEFAULT_CREDENTIAL_ENV: &str = "PER_OXO_LOCAL_AUTHORITY_MIRROR_SECRET";
const DEFAULT_SHARED_SECRET_ENV: &str = "GRPC_SHARED_SECRET";
const AUTHORITY_CREDENTIAL_HEADER: &str = "x-authority-credential";
const AUTH_HEADER: &str = "authorization";

const MANIFEST_KEYS: [&str; 14] = [
    "format",
    "format_version",
    "encoding",
    "ordering",
    "record_type",
    "source",
    "deployment",
    "target_epoch_state",
    "offline_actor",
    "project_id",
    "dataset_epoch",
    "snapshot_id",
    "expected_count",
    "expected_digest",
];

const USAGE: &str = "\
local_sync_bootstrap <command> [options]

Commands:
  verify    Validate the offline export manifest, count, digest and ordering.
  publish   Verify the export, then call the authenticated PublishDirectSync
            RPC to verify every already-persisted canonical row.
  contract  Print the exact input/manifest/output contract.
  help      Print this message.

Common options:
  --manifest <path>              Strict bootstrap export manifest (required).
  --data <path>                  Strict direct-message export data (required).
  --max-rows <n>                 Row bound (default 10000000, <=50000000).
  --max-line-bytes <n>           Per-line bound (default 4096, <=16384).
  --max-file-bytes <n>           Data-file bound (default 8 GiB, <=64 GiB).
  --max-manifest-bytes <n>       Manifest bound (default 65536, <=1048576).
  --help                         Print this message.

publish options:
  --endpoint <url>               Loopback HTTP gRPC endpoint, e.g.
                                 http://127.0.0.1:50052 (required).
  --batch-size <n>               Rows per RPC (default 500, 1..=500).
  --credential-env <name>        Env var holding the dedicated authority
                                 credential (default
                                 PER_OXO_LOCAL_AUTHORITY_MIRROR_SECRET).
  --shared-secret-env <name>     Env var holding the generic service bearer
                                 secret (default GRPC_SHARED_SECRET; absent
                                 means no authorization header, which is valid
                                 only with ALLOW_INSECURE_GRPC=1 on the server).
  --connect-timeout-secs <n>     Connect timeout (default 10, 1..=60).
  --request-timeout-secs <n>     RPC timeout (default 120, 1..=600).
  --confirm-target-epoch-inactive
                                 Operator attestation that the target dataset
                                 epoch is not active.
  --offline-actor-stopped        Operator attestation that the gateway/actor is
                                 stopped and no other publisher is running.

Exit code: 0 success, 1 failure, 2 usage error.

This tool writes no local database, cursor, head or progress file. It reports
route_activation_ready=false even after a complete run: route activation is a
separate operation that this tool does not perform.";

const CONTRACT: &str = r##"PEROXO direct sync bootstrap export contract (version 1)

PURPOSE
  Verify that a supplied, complete offline direct-message export is already
  persisted canonically, by sending only bounds-checked identity batches to the
  authenticated local PublishDirectSync RPC. The server reads message text and
  timestamps from direct_messages; the caller never supplies content.

NOT ACTIVATION
  This tool does not activate a route, install HEADS_INSTALLED, reset/mutate a
  cursor, import identity claims, open the journal, write a progress file, or
  make a production/migration/cutover claim. A complete result is still
  route_activation_ready=false. Only pairs with at least one exported row are
  covered; PublishDirectSync rejects an empty batch, so no empty/known stream
  zero head is installed or asserted here.

MANIFEST (strict ASCII/UTF-8, LF only, no blank/comment/duplicate/unknown lines)
  format=peroxo.direct-sync-bootstrap-export
  format_version=1
  encoding=hex-fields-v1
  ordering=pair-bytes-timeuuid-v1
  record_type=direct-message
  source=direct_messages
  deployment=disposable-local
  target_epoch_state=inactive
  offline_actor=stopped
  project_id=<lowercase hex of the exact UTF-8 project id>
  dataset_epoch=<positive canonical decimal>
  snapshot_id=<1..=128 ASCII graphic characters>
  expected_count=<positive canonical decimal>
  expected_digest=<64 lowercase hex characters>

DATA (exactly expected_count lines, each LF-terminated, five tab-separated fields)
  direct <project_hex> <sender_hex> <recipient_hex> <message_id_hex>

  IDs are lowercase hex of exact UTF-8 bytes and must pass is_valid_id
  (1..=128 ASCII graphic bytes). sender_id and recipient_id must differ.
  message_id is exactly 16 bytes and must be an RFC 4122 v1 TimeUUID.
  Rows must already be sorted by canonical participant pair and then by the
  full 16-byte TimeUUID, ascending. The pair order compares the byte-sorted
  (party_a, party_b) tuple lexicographically. Equal pair+message keys are a
  duplicate and fail. The full TimeUUID is the tie-break; milliseconds alone
  are not a total order. Dense stream_seq=1..B_pair follows this file order;
  canonical ids are preserved exactly and never renumbered.

DIGEST
  expected_digest = SHA256(
    "peroxo.direct-sync-bootstrap.export.v1" ||
    for each row in file order:
      "peroxo.direct-sync-bootstrap.row.v1" ||
      LP64(project) || LP64(sender) || LP64(recipient) || message_id[16])
  LP64(x) = u64_be(len(x)) || x

  The manifest and data files are separately SHA-256 hashed and recorded in the
  NDJSON plan/result. The export count/digest is checked before any RPC.

INACTIVE EPOCH AND STOPPED ACTOR
  The RPC surface has no proof that an epoch was never activated. The manifest
  fields target_epoch_state=inactive and offline_actor=stopped, plus
  --confirm-target-epoch-inactive and --offline-actor-stopped, are operator
  attestations, not proof. Stop the gateway/actor and confirm no other
  publisher uses the target epoch before publish. If a remote head exceeds the
  supplied pair end, the run fails rather than claiming completeness.

BOUNDS AND RESTART
  Manifest size, file size, line length, row count and batch size are bounded.
  Publishing streams the file again with O(line + batch) memory. At most 500
  rows per RPC. There is no resume/progress file: re-run publish and it replays
  the exact rows from stream position 1 for every pair. The server verifies
  covered rows idempotently.

OUTPUT
  NDJSON on stdout. plan records exact input paths/hashes, project, epoch,
  snapshot, count/digest, pair count and attestations. pair records per-pair
  expected rows, batches and published head. result is
  state=supplied_export_complete only after every pair reached its exact B_pair, or
  state=supplied_export_partial with rows/pairs/batch counters after an interruption.
  Both always report route_activation_ready=false and activation=not_performed.

ENDPOINT
  publish accepts only an explicit loopback HTTP endpoint with an explicit port
  (localhost, 127.0.0.1, or ::1). It refuses a missing endpoint, a remote host,
  a URL path/query/fragment, or a non-HTTP scheme. The dedicated authority
  credential is read from an environment variable, never from argv, and is
  never printed."##;

#[tokio::main]
async fn main() -> ExitCode {
    match run(env::args().skip(1).collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(BootstrapError::Usage(message)) => {
            eprintln!("status=error");
            eprintln!("command=usage");
            eprintln!("error={message}");
            eprintln!();
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
        Err(error) => {
            eprintln!("status=error");
            eprintln!("error={error}");
            ExitCode::from(1)
        }
    }
}

#[derive(Debug)]
enum BootstrapError {
    Usage(String),
    Refuse(String),
    Io(String),
    Bounds(String),
    Contract(String),
    Verify(String),
    Rpc(String),
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => write!(formatter, "{message}"),
            Self::Refuse(message) => write!(formatter, "refused: {message}"),
            Self::Io(message) => write!(formatter, "io: {message}"),
            Self::Bounds(message) => write!(formatter, "bounds: {message}"),
            Self::Contract(message) => write!(formatter, "contract: {message}"),
            Self::Verify(message) => write!(formatter, "verification: {message}"),
            Self::Rpc(message) => write!(formatter, "rpc: {message}"),
        }
    }
}

impl std::error::Error for BootstrapError {}

impl From<io::Error> for BootstrapError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

type Result<T> = std::result::Result<T, BootstrapError>;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Verify,
    Publish,
    Contract,
}

impl Command {
    fn name(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Publish => "publish",
            Self::Contract => "contract",
        }
    }
}

#[derive(Debug)]
struct Args {
    command: Command,
    manifest: Option<PathBuf>,
    data: Option<PathBuf>,
    endpoint: Option<String>,
    batch_size: Option<usize>,
    credential_env: Option<String>,
    shared_secret_env: Option<String>,
    connect_timeout_secs: Option<u64>,
    request_timeout_secs: Option<u64>,
    offline_actor_stopped: bool,
    target_epoch_inactive: bool,
    max_rows: Option<u64>,
    max_line_bytes: Option<usize>,
    max_file_bytes: Option<u64>,
    max_manifest_bytes: Option<u64>,
}

impl Args {
    fn parse(raw: Vec<String>) -> Result<Option<Self>> {
        let mut iter = raw.into_iter();
        let Some(first) = iter.next() else {
            return Ok(None);
        };
        if matches!(first.as_str(), "-h" | "--help" | "help") {
            return Ok(None);
        }
        let command = match first.as_str() {
            "verify" => Command::Verify,
            "publish" => Command::Publish,
            "contract" => Command::Contract,
            other => {
                return Err(BootstrapError::Usage(format!(
                    "unknown command {other}; expected verify, publish, contract or help"
                )));
            }
        };
        let mut args = Self {
            command,
            manifest: None,
            data: None,
            endpoint: None,
            batch_size: None,
            credential_env: None,
            shared_secret_env: None,
            connect_timeout_secs: None,
            request_timeout_secs: None,
            offline_actor_stopped: false,
            target_epoch_inactive: false,
            max_rows: None,
            max_line_bytes: None,
            max_file_bytes: None,
            max_manifest_bytes: None,
        };
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "-h" | "--help" => return Ok(None),
                "--manifest" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.manifest, PathBuf::from(value), &flag)?;
                }
                "--data" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.data, PathBuf::from(value), &flag)?;
                }
                "--endpoint" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.endpoint, value, &flag)?;
                }
                "--batch-size" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.batch_size,
                        parse_usize_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                "--credential-env" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.credential_env, value, &flag)?;
                }
                "--shared-secret-env" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.shared_secret_env, value, &flag)?;
                }
                "--connect-timeout-secs" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.connect_timeout_secs,
                        parse_u64_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                "--request-timeout-secs" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.request_timeout_secs,
                        parse_u64_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                "--offline-actor-stopped" => {
                    args.offline_actor_stopped = true;
                }
                "--confirm-target-epoch-inactive" => {
                    args.target_epoch_inactive = true;
                }
                "--max-rows" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(&mut args.max_rows, parse_u64_flag(&value, &flag)?, &flag)?;
                }
                "--max-line-bytes" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.max_line_bytes,
                        parse_usize_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                "--max-file-bytes" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.max_file_bytes,
                        parse_u64_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                "--max-manifest-bytes" => {
                    let value = next_value(&mut iter, &flag)?;
                    set_once(
                        &mut args.max_manifest_bytes,
                        parse_u64_flag(&value, &flag)?,
                        &flag,
                    )?;
                }
                other => {
                    return Err(BootstrapError::Usage(format!(
                        "unknown option {other}; run with --help"
                    )));
                }
            }
        }
        Ok(Some(args))
    }
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next()
        .ok_or_else(|| BootstrapError::Usage(format!("{flag} requires a value")))
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<()> {
    if slot.is_some() {
        return Err(BootstrapError::Usage(format!(
            "{flag} was specified more than once"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_u64_flag(value: &str, flag: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BootstrapError::Usage(format!(
            "{flag} requires a non-negative decimal integer"
        )));
    }
    value
        .parse::<u64>()
        .map_err(|_| BootstrapError::Usage(format!("{flag} value is too large")))
}

fn parse_usize_flag(value: &str, flag: &str) -> Result<usize> {
    let parsed = parse_u64_flag(value, flag)?;
    usize::try_from(parsed).map_err(|_| BootstrapError::Usage(format!("{flag} value is too large")))
}

async fn run(raw: Vec<String>) -> Result<()> {
    let Some(args) = Args::parse(raw)? else {
        print!("{USAGE}");
        return Ok(());
    };

    match args.command {
        Command::Contract => {
            print!("{CONTRACT}");
            println!();
            Ok(())
        }
        Command::Verify => run_verify(args),
        Command::Publish => run_publish(args).await,
    }
}

#[derive(Debug, Clone, Copy)]
struct Bounds {
    max_rows: u64,
    max_line_bytes: usize,
    max_file_bytes: u64,
    max_manifest_bytes: u64,
}

fn resolve_bounds(args: &Args) -> Result<Bounds> {
    let max_rows = args.max_rows.unwrap_or(DEFAULT_MAX_ROWS);
    if max_rows == 0 || max_rows > HARD_MAX_ROWS {
        return Err(BootstrapError::Bounds(format!(
            "--max-rows must be 1..={HARD_MAX_ROWS}"
        )));
    }

    let max_line_bytes = args.max_line_bytes.unwrap_or(DEFAULT_MAX_LINE_BYTES);
    if max_line_bytes == 0 || max_line_bytes > HARD_MAX_LINE_BYTES {
        return Err(BootstrapError::Bounds(format!(
            "--max-line-bytes must be 1..={HARD_MAX_LINE_BYTES}"
        )));
    }

    let max_file_bytes = args.max_file_bytes.unwrap_or(DEFAULT_MAX_FILE_BYTES);
    if max_file_bytes == 0 || max_file_bytes > HARD_MAX_FILE_BYTES {
        return Err(BootstrapError::Bounds(format!(
            "--max-file-bytes must be 1..={HARD_MAX_FILE_BYTES}"
        )));
    }

    let max_manifest_bytes = args
        .max_manifest_bytes
        .unwrap_or(DEFAULT_MAX_MANIFEST_BYTES);
    if max_manifest_bytes == 0 || max_manifest_bytes > HARD_MAX_MANIFEST_BYTES {
        return Err(BootstrapError::Bounds(format!(
            "--max-manifest-bytes must be 1..={HARD_MAX_MANIFEST_BYTES}"
        )));
    }

    Ok(Bounds {
        max_rows,
        max_line_bytes,
        max_file_bytes,
        max_manifest_bytes,
    })
}

fn resolve_batch_size(args: &Args) -> Result<usize> {
    let batch = args.batch_size.unwrap_or(DEFAULT_BATCH);
    if batch == 0 || batch > MAX_BATCH {
        return Err(BootstrapError::Bounds(format!(
            "--batch-size must be 1..={MAX_BATCH}"
        )));
    }
    Ok(batch)
}

fn resolve_timeouts(args: &Args) -> Result<(Duration, Duration)> {
    let connect = args
        .connect_timeout_secs
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    if connect == 0 || connect > MAX_CONNECT_TIMEOUT_SECS {
        return Err(BootstrapError::Bounds(format!(
            "--connect-timeout-secs must be 1..={MAX_CONNECT_TIMEOUT_SECS}"
        )));
    }
    let request = args
        .request_timeout_secs
        .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
    if request == 0 || request > MAX_REQUEST_TIMEOUT_SECS {
        return Err(BootstrapError::Bounds(format!(
            "--request-timeout-secs must be 1..={MAX_REQUEST_TIMEOUT_SECS}"
        )));
    }
    Ok((Duration::from_secs(connect), Duration::from_secs(request)))
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Manifest {
    project_id: String,
    dataset_epoch: i64,
    snapshot_id: String,
    expected_count: u64,
    expected_digest: [u8; DIGEST_BYTES],
    raw_sha256: [u8; DIGEST_BYTES],
}

fn load_manifest(path: &Path, bounds: &Bounds) -> Result<Manifest> {
    let bytes = read_bounded_file(path, bounds.max_manifest_bytes, "manifest")?;
    let raw_sha256 = sha256(&bytes);
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| BootstrapError::Contract("manifest is not valid UTF-8".to_string()))?;

    if text.is_empty() {
        return Err(BootstrapError::Contract("manifest is empty".into()));
    }
    if text.as_bytes().last() != Some(&b'\n') {
        return Err(BootstrapError::Contract(
            "manifest must end with a single LF".into(),
        ));
    }

    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last().copied() == Some("") {
        lines.pop();
    }
    if lines.is_empty() {
        return Err(BootstrapError::Contract("manifest has no fields".into()));
    }

    let mut fields = BTreeMap::new();
    for (index, line) in lines.iter().copied().enumerate() {
        if line.is_empty() {
            return Err(BootstrapError::Contract(format!(
                "manifest line {} is blank",
                index + 1
            )));
        }
        if !line.is_ascii() {
            return Err(BootstrapError::Contract(format!(
                "manifest line {} is not ASCII",
                index + 1
            )));
        }
        if line.contains('\r') {
            return Err(BootstrapError::Contract(format!(
                "manifest line {} contains CR; LF only is required",
                index + 1
            )));
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(BootstrapError::Contract(format!(
                "manifest line {} is not key=value",
                index + 1
            )));
        };
        if key.is_empty() || value.is_empty() {
            return Err(BootstrapError::Contract(format!(
                "manifest line {} has an empty key or value",
                index + 1
            )));
        }
        if !MANIFEST_KEYS.iter().any(|expected| *expected == key) {
            return Err(BootstrapError::Contract(format!(
                "manifest contains unknown key {key}"
            )));
        }
        if fields.insert(key, value).is_some() {
            return Err(BootstrapError::Contract(format!(
                "manifest repeats key {key}"
            )));
        }
    }

    if fields.len() != MANIFEST_KEYS.len() {
        return Err(BootstrapError::Contract(format!(
            "manifest must contain exactly {} keys, found {}",
            MANIFEST_KEYS.len(),
            fields.len()
        )));
    }

    require_manifest_value(&fields, "format", MANIFEST_FORMAT)?;
    require_manifest_value(&fields, "format_version", MANIFEST_FORMAT_VERSION)?;
    require_manifest_value(&fields, "encoding", MANIFEST_ENCODING)?;
    require_manifest_value(&fields, "ordering", MANIFEST_ORDERING)?;
    require_manifest_value(&fields, "record_type", MANIFEST_RECORD_TYPE)?;
    require_manifest_value(&fields, "source", MANIFEST_SOURCE)?;
    require_manifest_value(&fields, "deployment", MANIFEST_DEPLOYMENT)?;
    require_manifest_value(&fields, "target_epoch_state", MANIFEST_TARGET_EPOCH_STATE)?;
    require_manifest_value(&fields, "offline_actor", MANIFEST_OFFLINE_ACTOR)?;

    let project_id = decode_id_field(manifest_value(&fields, "project_id")?, "project_id")?;
    let dataset_epoch_raw =
        parse_canonical_u64(manifest_value(&fields, "dataset_epoch")?, "dataset_epoch")?;
    if dataset_epoch_raw == 0 {
        return Err(BootstrapError::Contract(
            "dataset_epoch must be positive".into(),
        ));
    }
    let dataset_epoch = i64::try_from(dataset_epoch_raw).map_err(|_| {
        BootstrapError::Contract("dataset_epoch exceeds the signed RPC range".into())
    })?;

    let snapshot_id = manifest_value(&fields, "snapshot_id")?.to_string();
    if !is_valid_id(&snapshot_id) {
        return Err(BootstrapError::Contract(
            "snapshot_id must be 1..=128 ASCII graphic bytes".into(),
        ));
    }

    let expected_count =
        parse_canonical_u64(manifest_value(&fields, "expected_count")?, "expected_count")?;
    if expected_count == 0 {
        return Err(BootstrapError::Contract(
            "expected_count must be positive".into(),
        ));
    }
    if expected_count > bounds.max_rows {
        return Err(BootstrapError::Bounds(format!(
            "expected_count {expected_count} exceeds --max-rows {}",
            bounds.max_rows
        )));
    }

    let digest_bytes = decode_lower_hex(
        manifest_value(&fields, "expected_digest")?,
        "expected_digest",
        Some(DIGEST_BYTES),
        DIGEST_BYTES,
    )?;
    let mut expected_digest = [0u8; DIGEST_BYTES];
    expected_digest.copy_from_slice(&digest_bytes);

    Ok(Manifest {
        project_id,
        dataset_epoch,
        snapshot_id,
        expected_count,
        expected_digest,
        raw_sha256,
    })
}

fn manifest_value<'a, 'b>(fields: &'a BTreeMap<&'b str, &'b str>, key: &str) -> Result<&'b str> {
    for (candidate, value) in fields.iter() {
        if *candidate == key {
            return Ok(*value);
        }
    }
    Err(BootstrapError::Contract(format!(
        "manifest is missing key {key}"
    )))
}

fn require_manifest_value<'a, 'b>(
    fields: &'a BTreeMap<&'b str, &'b str>,
    key: &str,
    expected: &str,
) -> Result<()> {
    if manifest_value(fields, key)? != expected {
        return Err(BootstrapError::Contract(format!(
            "manifest {key} must be {expected}"
        )));
    }
    Ok(())
}

fn parse_canonical_u64(value: &str, field: &str) -> Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BootstrapError::Contract(format!(
            "{field} is not a decimal integer"
        )));
    }
    if value.len() > 1 && value.starts_with('0') {
        return Err(BootstrapError::Contract(format!(
            "{field} is not canonical decimal (leading zero)"
        )));
    }
    value
        .parse::<u64>()
        .map_err(|_| BootstrapError::Contract(format!("{field} is too large")))
}

// ---------------------------------------------------------------------------
// Export rows and streaming
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ExportRow {
    sender_id: String,
    recipient_id: String,
    pair_a: String,
    pair_b: String,
    message_id: [u8; MESSAGE_ID_BYTES],
    message_id_string: String,
}

struct ExportReader {
    reader: BufReader<File>,
    line: Vec<u8>,
    line_no: u64,
    max_line_bytes: usize,
    max_line_seen: usize,
    max_rows: u64,
    max_file_bytes: u64,
    bytes_read: u64,
    project_id: String,
    previous_pair: Option<(String, String)>,
    previous_message_id: Option<[u8; MESSAGE_ID_BYTES]>,
    pair_count: u64,
}

impl ExportReader {
    fn open(path: &Path, project_id: &str, bounds: &Bounds) -> Result<Self> {
        let file = open_regular_file(path, "data export")?;
        let metadata = file.metadata()?;
        if metadata.len() > bounds.max_file_bytes {
            return Err(BootstrapError::Bounds(format!(
                "data export is {} bytes, above the {} byte bound",
                metadata.len(),
                bounds.max_file_bytes
            )));
        }
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, file),
            line: Vec::with_capacity(bounds.max_line_bytes.min(4096)),
            line_no: 0,
            max_line_bytes: bounds.max_line_bytes,
            max_line_seen: 0,
            max_rows: bounds.max_rows,
            max_file_bytes: bounds.max_file_bytes,
            bytes_read: 0,
            project_id: project_id.to_string(),
            previous_pair: None,
            previous_message_id: None,
            pair_count: 0,
        })
    }

    fn next_row(&mut self) -> Result<Option<ExportRow>> {
        if !read_bounded_line(&mut self.reader, self.max_line_bytes, &mut self.line)? {
            return Ok(None);
        }
        self.line_no += 1;
        if self.line_no > self.max_rows {
            return Err(BootstrapError::Bounds(format!(
                "data export exceeds the {} row bound",
                self.max_rows
            )));
        }
        let line_len = self.line.len() as u64;
        self.bytes_read = self.bytes_read.saturating_add(line_len);
        if self.bytes_read > self.max_file_bytes {
            return Err(BootstrapError::Bounds(format!(
                "data export exceeds the {} byte bound",
                self.max_file_bytes
            )));
        }
        self.max_line_seen = self.max_line_seen.max(self.line.len());

        let row = parse_row(&self.line, self.line_no, &self.project_id)?;

        let mut new_pair = false;
        match &self.previous_pair {
            None => new_pair = true,
            Some((previous_a, previous_b)) => {
                match (row.pair_a.as_str(), row.pair_b.as_str())
                    .cmp(&(previous_a.as_str(), previous_b.as_str()))
                {
                    Ordering::Less => {
                        return Err(BootstrapError::Contract(format!(
                            "data line {} pair ({}, {}) sorts before the previous pair",
                            self.line_no, row.pair_a, row.pair_b
                        )));
                    }
                    Ordering::Equal => {
                        if let Some(previous_id) = self.previous_message_id {
                            if row.message_id == previous_id {
                                return Err(BootstrapError::Contract(format!(
                                    "data line {} repeats canonical message id {}",
                                    self.line_no, row.message_id_string
                                )));
                            }
                            if row.message_id < previous_id {
                                return Err(BootstrapError::Contract(format!(
                                    "data line {} message id {} is not strictly ascending",
                                    self.line_no, row.message_id_string
                                )));
                            }
                        }
                    }
                    Ordering::Greater => {
                        new_pair = true;
                    }
                }
            }
        }

        if new_pair {
            self.pair_count += 1;
        }
        self.previous_pair = Some((row.pair_a.clone(), row.pair_b.clone()));
        self.previous_message_id = Some(row.message_id);
        Ok(Some(row))
    }

    fn last_line(&self) -> &[u8] {
        &self.line
    }

    fn pair_count(&self) -> u64 {
        self.pair_count
    }

    fn max_line_seen(&self) -> usize {
        self.max_line_seen
    }

    fn file_bytes(&self) -> u64 {
        self.bytes_read
    }
}

fn parse_row(line: &[u8], line_no: u64, expected_project: &str) -> Result<ExportRow> {
    if line.last() != Some(&b'\n') {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} does not end with LF"
        )));
    }
    let body = &line[..line.len() - 1];
    if body.contains(&b'\r') {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} contains CR; LF only is required"
        )));
    }
    let text = std::str::from_utf8(body)
        .map_err(|_| BootstrapError::Contract(format!("data line {line_no} is not valid UTF-8")))?;
    let mut fields = text.split('\t');

    let tag = fields
        .next()
        .ok_or_else(|| BootstrapError::Contract(format!("data line {line_no} is empty")))?;
    if tag != "direct" {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} record type is {tag}, expected direct"
        )));
    }
    let project_hex = required_field(&mut fields, line_no, "project_id")?;
    let sender_hex = required_field(&mut fields, line_no, "sender_id")?;
    let recipient_hex = required_field(&mut fields, line_no, "recipient_id")?;
    let message_hex = required_field(&mut fields, line_no, "message_id")?;
    if fields.next().is_some() {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} has more than five fields"
        )));
    }

    let project_id = decode_id_field(project_hex, "project_id")?;
    if project_id != expected_project {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} project_id does not match the manifest"
        )));
    }

    let sender_id = decode_id_field(sender_hex, "sender_id")?;
    let recipient_id = decode_id_field(recipient_hex, "recipient_id")?;
    if sender_id == recipient_id {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} sender_id and recipient_id must differ"
        )));
    }

    let message_bytes = decode_lower_hex(
        message_hex,
        "message_id",
        Some(MESSAGE_ID_BYTES),
        MESSAGE_ID_BYTES,
    )?;
    let mut message_id = [0u8; MESSAGE_ID_BYTES];
    message_id.copy_from_slice(&message_bytes);
    if timeuuid_tick(&message_id).is_none() {
        return Err(BootstrapError::Contract(format!(
            "data line {line_no} message_id must be an RFC 4122 v1 TimeUUID"
        )));
    }

    let (pair_a, pair_b) = canonical_pair(&sender_id, &recipient_id);
    Ok(ExportRow {
        message_id_string: uuid_string(&message_id),
        sender_id,
        recipient_id,
        pair_a,
        pair_b,
        message_id,
    })
}

fn required_field<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    line_no: u64,
    name: &str,
) -> Result<&'a str> {
    fields
        .next()
        .ok_or_else(|| BootstrapError::Contract(format!("data line {line_no} is missing {name}")))
}

fn canonical_pair(sender: &str, recipient: &str) -> (String, String) {
    if sender.as_bytes() < recipient.as_bytes() {
        (sender.to_string(), recipient.to_string())
    } else {
        (recipient.to_string(), sender.to_string())
    }
}

fn uuid_string(id: &[u8; MESSAGE_ID_BYTES]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(36);
    for (index, &byte) in id.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            output.push('-');
        }
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[derive(Debug)]
struct ScanSummary {
    row_count: u64,
    pair_count: u64,
    digest: [u8; DIGEST_BYTES],
    data_sha256: [u8; DIGEST_BYTES],
    file_bytes: u64,
    max_line_seen: usize,
}

fn scan_export(path: &Path, manifest: &Manifest, bounds: &Bounds) -> Result<ScanSummary> {
    let mut reader = ExportReader::open(path, &manifest.project_id, bounds)?;
    let mut raw_hasher = Sha256::new();
    let mut row_hasher = Sha256::new();
    row_hasher.update(EXPORT_DOMAIN);

    let mut count = 0u64;
    while let Some(row) = reader.next_row()? {
        raw_hasher.update(reader.last_line());
        if count >= manifest.expected_count {
            return Err(BootstrapError::Verify(format!(
                "data export contains more than expected_count={} rows",
                manifest.expected_count
            )));
        }
        update_row_digest(&mut row_hasher, &manifest.project_id, &row);
        count += 1;
    }

    if count != manifest.expected_count {
        return Err(BootstrapError::Verify(format!(
            "data export has {count} rows, expected_count is {}",
            manifest.expected_count
        )));
    }

    let digest = row_hasher.finalize();
    if digest != manifest.expected_digest {
        return Err(BootstrapError::Verify(format!(
            "data export digest {} does not match manifest expected_digest {}",
            hex_encode(&digest),
            hex_encode(&manifest.expected_digest)
        )));
    }

    Ok(ScanSummary {
        row_count: count,
        pair_count: reader.pair_count(),
        digest,
        data_sha256: raw_hasher.finalize(),
        file_bytes: reader.file_bytes(),
        max_line_seen: reader.max_line_seen(),
    })
}

fn update_row_digest(hasher: &mut Sha256, project_id: &str, row: &ExportRow) {
    hasher.update(ROW_DOMAIN);
    update_lp64(hasher, project_id.as_bytes());
    update_lp64(hasher, row.sender_id.as_bytes());
    update_lp64(hasher, row.recipient_id.as_bytes());
    hasher.update(&row.message_id);
}

fn update_lp64(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

// ---------------------------------------------------------------------------
// Verify command
// ---------------------------------------------------------------------------

fn run_verify(args: Args) -> Result<()> {
    let manifest_path = require_path(&args.manifest, "--manifest")?;
    let data_path = require_path(&args.data, "--data")?;
    let bounds = resolve_bounds(&args)?;
    let manifest = load_manifest(&manifest_path, &bounds)?;
    let summary = scan_export(&data_path, &manifest, &bounds)?;

    let inputs = Inputs {
        manifest_path: manifest_path.as_path(),
        data_path: data_path.as_path(),
        manifest: &manifest,
        summary: &summary,
    };
    emit_plan(&inputs, Command::Verify, None, None);
    emit_verify_result(&inputs, &args);
    Ok(())
}

// ---------------------------------------------------------------------------
// Publish command
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PublishProgress {
    pairs_total: u64,
    pairs_completed: u64,
    rows_attempted: u64,
    rows_verified: u64,
    batches_sent: u64,
    current_pair: Option<(String, String)>,
    current_pair_index: u64,
    current_seq: i64,
    last_batch_first_seq: i64,
    last_batch_last_seq: i64,
}

impl PublishProgress {
    fn new(pairs_total: u64) -> Self {
        Self {
            pairs_total,
            pairs_completed: 0,
            rows_attempted: 0,
            rows_verified: 0,
            batches_sent: 0,
            current_pair: None,
            current_pair_index: 0,
            current_seq: 0,
            last_batch_first_seq: 0,
            last_batch_last_seq: 0,
        }
    }
}

async fn run_publish(args: Args) -> Result<()> {
    if !args.target_epoch_inactive {
        return Err(BootstrapError::Refuse(
            "--confirm-target-epoch-inactive is required; the target dataset epoch must be inactive"
                .into(),
        ));
    }
    if !args.offline_actor_stopped {
        return Err(BootstrapError::Refuse(
            "--offline-actor-stopped is required; stop the gateway/actor and any other publisher"
                .into(),
        ));
    }

    let manifest_path = require_path(&args.manifest, "--manifest")?;
    let data_path = require_path(&args.data, "--data")?;
    let endpoint_raw = args
        .endpoint
        .as_deref()
        .ok_or_else(|| BootstrapError::Usage("publish requires an explicit --endpoint".into()))?;
    let endpoint = validate_endpoint(endpoint_raw)?;
    let batch_size = resolve_batch_size(&args)?;
    let bounds = resolve_bounds(&args)?;
    let (connect_timeout, request_timeout) = resolve_timeouts(&args)?;

    let manifest = load_manifest(&manifest_path, &bounds)?;
    let summary = scan_export(&data_path, &manifest, &bounds)?;

    let inputs = Inputs {
        manifest_path: manifest_path.as_path(),
        data_path: data_path.as_path(),
        manifest: &manifest,
        summary: &summary,
    };
    emit_plan(
        &inputs,
        Command::Publish,
        Some(batch_size),
        Some(endpoint.as_str()),
    );

    let mut progress = PublishProgress::new(summary.pair_count);
    let credential = match read_credential(args.credential_env.as_deref()) {
        Ok(credential) => credential,
        Err(error) => {
            emit_partial(&inputs, &args, &progress, &error);
            return Err(error);
        }
    };
    let shared_secret = match read_optional_shared_secret(args.shared_secret_env.as_deref()) {
        Ok(shared_secret) => shared_secret,
        Err(error) => {
            emit_partial(&inputs, &args, &progress, &error);
            return Err(error);
        }
    };

    let channel = match connect(endpoint.as_str(), connect_timeout, request_timeout).await {
        Ok(channel) => channel,
        Err(error) => {
            emit_partial(&inputs, &args, &progress, &error);
            return Err(error);
        }
    };
    let mut client = ChatServiceClient::new(channel);

    let second_scan = match publish_pass(
        &mut client,
        &manifest,
        data_path.as_path(),
        &bounds,
        batch_size,
        &credential,
        shared_secret.as_ref(),
        &mut progress,
    )
    .await
    {
        Ok(scan) => scan,
        Err(error) => {
            emit_partial(&inputs, &args, &progress, &error);
            return Err(error);
        }
    };

    if second_scan.row_count != summary.row_count
        || second_scan.pair_count != summary.pair_count
        || second_scan.digest != summary.digest
        || second_scan.data_sha256 != summary.data_sha256
        || second_scan.file_bytes != summary.file_bytes
    {
        let error = BootstrapError::Verify(
            "data export changed between the verify pass and the publish pass; partial run only"
                .into(),
        );
        emit_partial(&inputs, &args, &progress, &error);
        return Err(error);
    }
    if progress.pairs_completed != summary.pair_count {
        let error = BootstrapError::Verify(format!(
            "only {} of {} pairs completed",
            progress.pairs_completed, summary.pair_count
        ));
        emit_partial(&inputs, &args, &progress, &error);
        return Err(error);
    }
    if progress.rows_verified != summary.row_count {
        let error = BootstrapError::Verify(format!(
            "verified {} rows, expected {}",
            progress.rows_verified, summary.row_count
        ));
        emit_partial(&inputs, &args, &progress, &error);
        return Err(error);
    }

    emit_complete(&inputs, &args, &progress);
    Ok(())
}

async fn connect(
    endpoint: &str,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Channel> {
    let endpoint = Endpoint::from_shared(endpoint.to_string())
        .map_err(|error| BootstrapError::Refuse(format!("invalid endpoint: {error}")))?
        .connect_timeout(connect_timeout)
        .timeout(request_timeout);
    endpoint
        .connect()
        .await
        .map_err(|error| BootstrapError::Rpc(format!("could not connect to endpoint: {error}")))
}

async fn publish_pass(
    client: &mut ChatServiceClient<Channel>,
    manifest: &Manifest,
    data_path: &Path,
    bounds: &Bounds,
    batch_size: usize,
    credential: &MetadataValue<Ascii>,
    shared_secret: Option<&MetadataValue<Ascii>>,
    progress: &mut PublishProgress,
) -> Result<ScanSummary> {
    let mut reader = ExportReader::open(data_path, &manifest.project_id, bounds)?;
    let mut raw_hasher = Sha256::new();
    let mut row_hasher = Sha256::new();
    row_hasher.update(EXPORT_DOMAIN);

    let mut count = 0u64;
    let mut batch: Vec<DirectSyncBatchEntry> = Vec::with_capacity(batch_size);
    let mut current_pair: Option<(String, String)> = None;
    let mut seq_in_pair = 0i64;
    let mut pair_batches = 0u64;
    let mut last_head: Option<i64> = None;

    while let Some(row) = reader.next_row()? {
        raw_hasher.update(reader.last_line());
        if count >= manifest.expected_count {
            return Err(BootstrapError::Verify(format!(
                "data export contains more than expected_count={} rows",
                manifest.expected_count
            )));
        }
        update_row_digest(&mut row_hasher, &manifest.project_id, &row);
        count += 1;

        let pair = (row.pair_a.clone(), row.pair_b.clone());
        if current_pair.as_ref() != Some(&pair) {
            if let Some(previous_pair) = current_pair.clone() {
                finish_pair(
                    client,
                    manifest,
                    credential,
                    shared_secret,
                    progress,
                    &mut batch,
                    &previous_pair,
                    seq_in_pair,
                    pair_batches,
                    &mut last_head,
                )
                .await?;
            }

            current_pair = Some(pair.clone());
            seq_in_pair = 0;
            pair_batches = 0;
            last_head = None;
            progress.current_pair = Some(pair);
            progress.current_pair_index = progress.current_pair_index.saturating_add(1);
        }

        seq_in_pair = seq_in_pair.checked_add(1).ok_or_else(|| {
            BootstrapError::Verify("stream position reached the sequence ceiling".into())
        })?;
        progress.current_seq = seq_in_pair;
        batch.push(DirectSyncBatchEntry {
            stream_seq: seq_in_pair,
            sender_id: row.sender_id,
            recipient_id: row.recipient_id,
            message_id: row.message_id_string,
        });

        if batch.len() == batch_size {
            send_pair_batch(
                client,
                manifest,
                credential,
                shared_secret,
                progress,
                &mut batch,
                &mut pair_batches,
                &mut last_head,
            )
            .await?;
        }
    }

    if let Some(previous_pair) = current_pair {
        finish_pair(
            client,
            manifest,
            credential,
            shared_secret,
            progress,
            &mut batch,
            &previous_pair,
            seq_in_pair,
            pair_batches,
            &mut last_head,
        )
        .await?;
    }

    if count != manifest.expected_count {
        return Err(BootstrapError::Verify(format!(
            "data export has {count} rows, expected_count is {}",
            manifest.expected_count
        )));
    }

    let digest = row_hasher.finalize();
    if digest != manifest.expected_digest {
        return Err(BootstrapError::Verify(format!(
            "data export digest {} does not match manifest expected_digest {}",
            hex_encode(&digest),
            hex_encode(&manifest.expected_digest)
        )));
    }

    Ok(ScanSummary {
        row_count: count,
        pair_count: reader.pair_count(),
        digest,
        data_sha256: raw_hasher.finalize(),
        file_bytes: reader.file_bytes(),
        max_line_seen: reader.max_line_seen(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn send_pair_batch(
    client: &mut ChatServiceClient<Channel>,
    manifest: &Manifest,
    credential: &MetadataValue<Ascii>,
    shared_secret: Option<&MetadataValue<Ascii>>,
    progress: &mut PublishProgress,
    batch: &mut Vec<DirectSyncBatchEntry>,
    pair_batches: &mut u64,
    last_head: &mut Option<i64>,
) -> Result<()> {
    let len = batch.len();
    if len == 0 {
        return Ok(());
    }
    let first_seq = batch[0].stream_seq;
    let last_seq = batch[len - 1].stream_seq;
    progress.rows_attempted = progress.rows_attempted.saturating_add(len as u64);
    progress.last_batch_first_seq = first_seq;
    progress.last_batch_last_seq = last_seq;

    let sent = std::mem::take(batch);
    let head = send_batch(client, manifest, sent, credential, shared_secret).await?;

    progress.rows_verified = progress.rows_verified.saturating_add(len as u64);
    progress.batches_sent = progress.batches_sent.saturating_add(1);
    *pair_batches = (*pair_batches).saturating_add(1);
    *last_head = Some(head);
    check_batch_head(head, last_seq, manifest.expected_count)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn finish_pair(
    client: &mut ChatServiceClient<Channel>,
    manifest: &Manifest,
    credential: &MetadataValue<Ascii>,
    shared_secret: Option<&MetadataValue<Ascii>>,
    progress: &mut PublishProgress,
    batch: &mut Vec<DirectSyncBatchEntry>,
    pair: &(String, String),
    pair_last_seq: i64,
    pair_batches: u64,
    last_head: &mut Option<i64>,
) -> Result<()> {
    let mut batches = pair_batches;
    if !batch.is_empty() {
        send_pair_batch(
            client,
            manifest,
            credential,
            shared_secret,
            progress,
            batch,
            &mut batches,
            last_head,
        )
        .await?;
    }

    let head = (*last_head).ok_or_else(|| {
        BootstrapError::Verify("a completed pair has no published head".to_string())
    })?;
    check_pair_head(head, pair_last_seq, manifest.expected_count)?;

    progress.pairs_completed = progress.pairs_completed.saturating_add(1);
    emit_pair(
        progress.current_pair_index,
        progress.pairs_total,
        &pair.0,
        &pair.1,
        pair_last_seq,
        batches,
        head,
    );
    Ok(())
}

fn check_batch_head(head: i64, batch_last_seq: i64, expected_total: u64) -> Result<()> {
    if head < batch_last_seq {
        return Err(BootstrapError::Verify(format!(
            "published head {head} did not cover the batch through {batch_last_seq}"
        )));
    }
    if u64::try_from(head).map_or(true, |head| head > expected_total) {
        return Err(BootstrapError::Verify(format!(
            "published head {head} exceeds the complete export count {expected_total}"
        )));
    }
    Ok(())
}

fn check_pair_head(head: i64, pair_last_seq: i64, expected_total: u64) -> Result<()> {
    if head > pair_last_seq {
        return Err(BootstrapError::Verify(format!(
            "published head {head} exceeds the pair end {pair_last_seq}; the target epoch is not inactive or the export is incomplete"
        )));
    }
    if head < pair_last_seq {
        return Err(BootstrapError::Verify(format!(
            "published head {head} did not reach the pair end {pair_last_seq}"
        )));
    }
    if u64::try_from(head).map_or(true, |head| head > expected_total) {
        return Err(BootstrapError::Verify(format!(
            "published head {head} exceeds the complete export count {expected_total}"
        )));
    }
    Ok(())
}

fn emit_pair(
    pair_index: u64,
    pairs_total: u64,
    pair_a: &str,
    pair_b: &str,
    rows: i64,
    batches: u64,
    head: i64,
) {
    println!(
        "{}",
        json_obj(vec![
            ("tool", json_str("local_sync_bootstrap")),
            ("version", json_str(TOOL_VERSION)),
            ("event", json_str("pair")),
            ("pair_index", json_num(pair_index)),
            ("pairs_total", json_num(pairs_total)),
            ("pair_a", json_str(pair_a)),
            ("pair_b", json_str(pair_b)),
            ("rows", json_num(rows)),
            ("batches", json_num(batches)),
            ("published_through_seq", json_num(head)),
            ("state", json_str("verified")),
        ])
    );
}

// ---------------------------------------------------------------------------
// Bounded input helpers
// ---------------------------------------------------------------------------

fn require_path(value: &Option<PathBuf>, flag: &str) -> Result<PathBuf> {
    (*value)
        .clone()
        .ok_or_else(|| BootstrapError::Usage(format!("{flag} is required")))
}

fn read_bounded_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>> {
    let mut file = open_regular_file(path, label)?;
    let metadata = file.metadata()?;
    if metadata.len() > max_bytes {
        return Err(BootstrapError::Bounds(format!(
            "{label} is {} bytes, above the {max_bytes} byte bound",
            metadata.len()
        )));
    }
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.by_ref().take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(BootstrapError::Bounds(format!(
            "{label} exceeds the {max_bytes} byte bound"
        )));
    }
    Ok(bytes)
}

fn open_regular_file(path: &Path, label: &str) -> Result<File> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| BootstrapError::Io(format!("{label} {}: {error}", path.display())))?;
    if metadata.file_type().is_symlink() {
        return Err(BootstrapError::Refuse(format!(
            "{label} {} is a symlink",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(BootstrapError::Refuse(format!(
            "{label} {} is not a regular file",
            path.display()
        )));
    }
    let file = File::open(path)
        .map_err(|error| BootstrapError::Io(format!("{label} {}: {error}", path.display())))?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(BootstrapError::Refuse(format!(
            "{label} {} is not a regular file after open",
            path.display()
        )));
    }
    Ok(file)
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    output: &mut Vec<u8>,
) -> Result<bool> {
    output.clear();
    loop {
        let (take, saw_newline) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if output.is_empty() {
                    return Ok(false);
                }
                return Err(BootstrapError::Contract(
                    "data export must end with LF".into(),
                ));
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let take = newline
                .map(|position| position + 1)
                .unwrap_or(available.len());
            if output.len().saturating_add(take) > max_bytes {
                return Err(BootstrapError::Bounds(format!(
                    "data line exceeds the {max_bytes} byte bound"
                )));
            }
            output.extend_from_slice(&available[..take]);
            (take, newline.is_some())
        };
        reader.consume(take);
        if saw_newline {
            return Ok(true);
        }
    }
}

// ---------------------------------------------------------------------------
// Hex and ids
// ---------------------------------------------------------------------------

fn decode_id_field(value: &str, field: &str) -> Result<String> {
    let bytes = decode_lower_hex(value, field, None, MAX_ID_BYTES)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| BootstrapError::Contract(format!("{field} is not valid UTF-8")))?;
    if !is_valid_id(text) {
        return Err(BootstrapError::Contract(format!(
            "{field} must be 1..=128 ASCII graphic bytes"
        )));
    }
    Ok(text.to_string())
}

fn decode_lower_hex(
    value: &str,
    field: &str,
    exact_bytes: Option<usize>,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if value.is_empty() {
        return Err(BootstrapError::Contract(format!("{field} is empty")));
    }
    if value.len() % 2 != 0 {
        return Err(BootstrapError::Contract(format!(
            "{field} must have an even number of hex characters"
        )));
    }
    let byte_len = value.len() / 2;
    if byte_len > max_bytes {
        return Err(BootstrapError::Contract(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    if let Some(exact) = exact_bytes {
        if byte_len != exact {
            return Err(BootstrapError::Contract(format!(
                "{field} must be exactly {exact} bytes"
            )));
        }
    }

    let mut bytes = Vec::with_capacity(byte_len);
    for pair in value.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0])
            .ok_or_else(|| BootstrapError::Contract(format!("{field} must be lowercase hex")))?;
        let low = hex_nibble(pair[1])
            .ok_or_else(|| BootstrapError::Contract(format!("{field} must be lowercase hex")))?;
        bytes.push((high << 4) | low);
    }
    Ok(bytes)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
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

// ---------------------------------------------------------------------------
// Endpoint and credentials
// ---------------------------------------------------------------------------

fn validate_endpoint(value: &str) -> Result<String> {
    if value.is_empty() || value.len() > MAX_ENDPOINT_BYTES {
        return Err(BootstrapError::Refuse(format!(
            "endpoint must be 1..={MAX_ENDPOINT_BYTES} bytes"
        )));
    }
    let url = Url::parse(value)
        .map_err(|error| BootstrapError::Refuse(format!("invalid endpoint: {error}")))?;
    if url.scheme() != "http" {
        return Err(BootstrapError::Refuse(
            "endpoint must use the plaintext HTTP scheme for the local disposable service".into(),
        ));
    }
    if url.port().is_none() {
        return Err(BootstrapError::Refuse(
            "endpoint must include an explicit port".into(),
        ));
    }
    if url.port() == Some(0) {
        return Err(BootstrapError::Refuse(
            "endpoint port must not be zero".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(BootstrapError::Refuse(
            "endpoint must not contain user information".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(BootstrapError::Refuse(
            "endpoint must not contain a query or fragment".into(),
        ));
    }
    if !matches!(url.path(), "" | "/") {
        return Err(BootstrapError::Refuse(
            "endpoint must not contain a path".into(),
        ));
    }

    let loopback = match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !loopback {
        return Err(BootstrapError::Refuse(
            "endpoint must be loopback (localhost, 127.0.0.1 or ::1); production or remote hosts are not accepted"
                .into(),
        ));
    }

    Ok(value.to_string())
}

fn validate_env_name(name: &str, flag: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_ENV_NAME_BYTES
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(BootstrapError::Usage(format!(
            "{flag} must name an environment variable using ASCII letters, digits or underscore"
        )));
    }
    Ok(())
}

fn read_credential(override_name: Option<&str>) -> Result<MetadataValue<Ascii>> {
    let name = override_name.unwrap_or(DEFAULT_CREDENTIAL_ENV);
    validate_env_name(name, "--credential-env")?;
    let value = match env::var(name) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => {
            return Err(BootstrapError::Refuse(format!(
                "dedicated authority credential environment variable {name} is not set"
            )));
        }
        Err(env::VarError::NotUnicode(_)) => {
            return Err(BootstrapError::Refuse(format!(
                "dedicated authority credential environment variable {name} is not valid Unicode"
            )));
        }
    };
    if value.is_empty() {
        return Err(BootstrapError::Refuse(format!(
            "dedicated authority credential environment variable {name} is empty"
        )));
    }
    if value.len() > MAX_SECRET_BYTES || !value.is_ascii() {
        return Err(BootstrapError::Refuse(format!(
            "dedicated authority credential in {name} is not bounded ASCII"
        )));
    }
    value.parse::<MetadataValue<Ascii>>().map_err(|_| {
        BootstrapError::Refuse(format!(
            "dedicated authority credential in {name} is not a valid gRPC metadata value"
        ))
    })
}

fn read_optional_shared_secret(
    override_name: Option<&str>,
) -> Result<Option<MetadataValue<Ascii>>> {
    let name = override_name.unwrap_or(DEFAULT_SHARED_SECRET_ENV);
    validate_env_name(name, "--shared-secret-env")?;
    match env::var(name) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => {
            if value.len() > MAX_SECRET_BYTES || !value.is_ascii() {
                return Err(BootstrapError::Refuse(format!(
                    "generic service secret in {name} is not bounded ASCII"
                )));
            }
            let header = format!("Bearer {value}");
            let header = header.parse::<MetadataValue<Ascii>>().map_err(|_| {
                BootstrapError::Refuse(format!(
                    "generic service secret in {name} is not a valid gRPC metadata value"
                ))
            })?;
            Ok(Some(header))
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(BootstrapError::Refuse(format!(
            "generic service secret in {name} is not valid Unicode"
        ))),
    }
}

// ---------------------------------------------------------------------------
// RPC
// ---------------------------------------------------------------------------

async fn send_batch(
    client: &mut ChatServiceClient<Channel>,
    manifest: &Manifest,
    batch: Vec<DirectSyncBatchEntry>,
    credential: &MetadataValue<Ascii>,
    shared_secret: Option<&MetadataValue<Ascii>>,
) -> Result<i64> {
    let mut request = tonic::Request::new(PublishDirectSyncRequest {
        project_id: manifest.project_id.clone(),
        dataset_epoch: manifest.dataset_epoch,
        batch,
    });
    request
        .metadata_mut()
        .insert(AUTHORITY_CREDENTIAL_HEADER, (*credential).clone());
    if let Some(shared_secret) = shared_secret {
        request
            .metadata_mut()
            .insert(AUTH_HEADER, (*shared_secret).clone());
    }

    let response = client
        .publish_direct_sync(request)
        .await
        .map_err(|status| {
            BootstrapError::Rpc(format!(
                "PublishDirectSync failed: {:?}: {}",
                status.code(),
                status.message()
            ))
        })?;
    let head = response.into_inner().published_through_seq;
    if head < 0 {
        return Err(BootstrapError::Rpc(format!(
            "PublishDirectSync returned a negative published_through_seq {head}"
        )));
    }
    Ok(head)
}

// ---------------------------------------------------------------------------
// NDJSON output
// ---------------------------------------------------------------------------

struct Inputs<'a> {
    manifest_path: &'a Path,
    data_path: &'a Path,
    manifest: &'a Manifest,
    summary: &'a ScanSummary,
}

fn base_fields(inputs: &Inputs<'_>, command: Command) -> Vec<(&'static str, String)> {
    vec![
        ("tool", json_str("local_sync_bootstrap")),
        ("version", json_str(TOOL_VERSION)),
        ("command", json_str(command.name())),
        (
            "manifest",
            json_str(&inputs.manifest_path.display().to_string()),
        ),
        (
            "manifest_sha256",
            json_str(&hex_encode(&inputs.manifest.raw_sha256)),
        ),
        ("data", json_str(&inputs.data_path.display().to_string())),
        (
            "data_sha256",
            json_str(&hex_encode(&inputs.summary.data_sha256)),
        ),
        ("data_bytes", json_num(inputs.summary.file_bytes)),
        ("project_id", json_str(&inputs.manifest.project_id)),
        ("dataset_epoch", json_num(inputs.manifest.dataset_epoch)),
        ("snapshot_id", json_str(&inputs.manifest.snapshot_id)),
        ("expected_count", json_num(inputs.manifest.expected_count)),
        (
            "expected_digest",
            json_str(&hex_encode(&inputs.manifest.expected_digest)),
        ),
        (
            "export_digest",
            json_str(&hex_encode(&inputs.summary.digest)),
        ),
        ("pairs_total", json_num(inputs.summary.pair_count)),
        (
            "max_line_bytes_seen",
            json_num(inputs.summary.max_line_seen),
        ),
        ("deployment", json_str(MANIFEST_DEPLOYMENT)),
        ("target_epoch_state", json_str(MANIFEST_TARGET_EPOCH_STATE)),
        ("offline_actor", json_str(MANIFEST_OFFLINE_ACTOR)),
        (
            "bootstrap_scope",
            json_str("supplied_direct_message_rows_only"),
        ),
        ("route_activation_ready", json_bool(false)),
        ("activation", json_str("not_performed")),
    ]
}

fn emit_plan(
    inputs: &Inputs<'_>,
    command: Command,
    batch_size: Option<usize>,
    endpoint: Option<&str>,
) {
    let mut fields = base_fields(inputs, command);
    fields.push(("event", json_str("plan")));
    if let Some(batch_size) = batch_size {
        fields.push(("batch_size", json_num(batch_size)));
    }
    if let Some(endpoint) = endpoint {
        fields.push(("endpoint", json_str(endpoint)));
    }
    fields.push((
        "attestation",
        json_str("target_epoch_inactive_and_offline_actor_stopped_are_operator_attestations"),
    ));
    println!("{}", json_obj(fields));
}

fn emit_verify_result(inputs: &Inputs<'_>, args: &Args) {
    let mut fields = base_fields(inputs, Command::Verify);
    fields.push(("event", json_str("result")));
    fields.push(("state", json_str("export_verified")));
    fields.push(("projection_verified", json_bool(false)));
    fields.push(("rows_scanned", json_num(inputs.summary.row_count)));
    fields.push(("rows_verified", json_num(0)));
    fields.push(("pairs_completed", json_num(0)));
    fields.push((
        "target_epoch_attested_inactive",
        json_bool(args.target_epoch_inactive),
    ));
    fields.push((
        "offline_actor_attested_stopped",
        json_bool(args.offline_actor_stopped),
    ));
    fields.push(("not_claimed", not_claimed()));
    println!("{}", json_obj(fields));
}

fn emit_complete(inputs: &Inputs<'_>, args: &Args, progress: &PublishProgress) {
    let mut fields = base_fields(inputs, Command::Publish);
    fields.push(("event", json_str("result")));
    fields.push(("state", json_str("supplied_export_complete")));
    fields.push(("projection_verified", json_bool(true)));
    fields.push(("rows_verified", json_num(progress.rows_verified)));
    fields.push(("rows_attempted", json_num(progress.rows_attempted)));
    fields.push(("pairs_completed", json_num(progress.pairs_completed)));
    fields.push(("batches_sent", json_num(progress.batches_sent)));
    fields.push((
        "target_epoch_attested_inactive",
        json_bool(args.target_epoch_inactive),
    ));
    fields.push((
        "offline_actor_attested_stopped",
        json_bool(args.offline_actor_stopped),
    ));
    fields.push(("not_claimed", not_claimed()));
    println!("{}", json_obj(fields));
}

fn emit_partial(
    inputs: &Inputs<'_>,
    args: &Args,
    progress: &PublishProgress,
    error: &BootstrapError,
) {
    let mut fields = base_fields(inputs, Command::Publish);
    fields.push(("event", json_str("result")));
    fields.push(("state", json_str("supplied_export_partial")));
    fields.push(("projection_verified", json_bool(false)));
    fields.push(("rows_verified", json_num(progress.rows_verified)));
    fields.push(("rows_attempted", json_num(progress.rows_attempted)));
    fields.push(("pairs_completed", json_num(progress.pairs_completed)));
    fields.push(("batches_sent", json_num(progress.batches_sent)));
    fields.push(("last_pair_index", json_num(progress.current_pair_index)));
    if let Some((pair_a, pair_b)) = &progress.current_pair {
        fields.push(("last_pair_a", json_str(pair_a)));
        fields.push(("last_pair_b", json_str(pair_b)));
    }
    fields.push(("last_seq", json_num(progress.current_seq)));
    fields.push((
        "last_batch_first_seq",
        json_num(progress.last_batch_first_seq),
    ));
    fields.push((
        "last_batch_last_seq",
        json_num(progress.last_batch_last_seq),
    ));
    fields.push((
        "target_epoch_attested_inactive",
        json_bool(args.target_epoch_inactive),
    ));
    fields.push((
        "offline_actor_attested_stopped",
        json_bool(args.offline_actor_stopped),
    ));
    fields.push(("error", json_str(&error.to_string())));
    fields.push(("not_claimed", not_claimed()));
    println!("{}", json_obj(fields));
}

fn not_claimed() -> String {
    json_array(vec![
        json_str("production authority"),
        json_str("route activation"),
        json_str("HEADS_INSTALLED install"),
        json_str("empty-stream zero-head install"),
        json_str("cursor reset or mutation"),
        json_str("legacy data mutation"),
        json_str("identity claim import"),
        json_str("conversation membership backfill"),
        json_str("backup or restore"),
        json_str("inactive-epoch proof"),
        json_str("migration or cutover"),
        json_str("performance or acceptance"),
    ])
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

fn json_num<T: fmt::Display>(value: T) -> String {
    value.to_string()
}

fn json_bool(value: bool) -> String {
    if value { "true".into() } else { "false".into() }
}

// ---------------------------------------------------------------------------
// SHA-256
// ---------------------------------------------------------------------------

const SHA256_INITIAL: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_INITIAL,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            let take = need.min(data.len());
            let start = self.buffer_len;
            let end = start + take;
            self.buffer[start..end].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64]
                .try_into()
                .expect("a 64-byte slice fits the block");
            self.compress(block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; DIGEST_BYTES] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0x00]);
        }
        self.update(&bit_len.to_be_bytes());

        let mut output = [0u8; DIGEST_BYTES];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&(*word).to_be_bytes());
        }
        output
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut words = [0u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            let offset = index * 4;
            *word = u32::from_be_bytes([
                block[offset],
                block[offset + 1],
                block[offset + 2],
                block[offset + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }

        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];

        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn sha256(bytes: &[u8]) -> [u8; DIGEST_BYTES] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize()
}
