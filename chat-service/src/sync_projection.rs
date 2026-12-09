//! P2 Scylla projection store for guaranteed catch-up sync.
//!
//! This module is the storage half of the ordered per-stream publisher
//! described in `docs/wal/SYNC_DESIGN.md` section 6. It owns exactly two
//! tables, created by the isolated CQL migration in
//! `migrations/sync_projection.cql`:
//!
//! * `conversation_sync` -- immutable rows keyed by typed stream, bucket and
//!   dense `stream_seq`.
//! * `sync_state` -- one mutable contiguous published head per typed stream.
//!
//! It deliberately exposes no RPC, no authorization decision and no read of
//! the canonical message tables. A caller (the WAL publisher / gateway) must
//! authorize the stream before calling in, select the contiguous effects-
//! complete interval, and durably record its own `last_published_seq`. This
//! module only guarantees what Scylla can prove:
//!
//! 1. a `(stream, seq)` position is bound to one canonical message id by an
//!    idempotent conditional insert followed by an authoritative read-back; a
//!    differing row is a conflict and is never overwritten;
//! 2. the head advances by a conditional update from the head that was read,
//!    only after every row in `[H+1, H']` has been written and read back at
//!    the projection quorum;
//! 3. a page read never looks past the head captured for that call, and a
//!    missing dense position at or below that head is an invariant failure.
//!
//! Consistency: every projection data write, verification read, head read and
//! head CAS uses [`projection_consistency`], which is the repository's
//! `write_consistency()` (production default `LocalQuorum`; a single-node RF=1
//! test cluster may set `One`). Conditional statements additionally use
//! `LOCAL_SERIAL`. Keeping one resolved level for both writes and reads is what
//! makes `W + R > RF` hold in production.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use scylla::client::session::Session;
use scylla::errors::{ExecutionError, PrepareError, SchemaAgreementError};
use scylla::response::query_result::QueryResult;
use scylla::statement::prepared::PreparedStatement;
use scylla::statement::{Consistency, SerialConsistency};
use scylla::value::{CqlTimestamp, CqlTimeuuid, CqlValue, Row};
use uuid::{Uuid, Variant, Version};

/// Version of the exact stream-key framing below.
///
/// This value is part of the dataset identity. It is recorded here so a
/// manifest can compare it; the bytes themselves are the v1 framing.
pub const STREAM_KEY_VERSION: u8 = 1;

/// Version of the bucket derivation and the `K` below.
///
/// Also part of the dataset identity. Changing it is a dataset replacement,
/// never a runtime tuning change.
pub const BUCKET_ENCODING_VERSION: u8 = 1;

/// Dense positive stream positions per `conversation_sync` partition.
///
/// `bucket(s) = floor((s - 1) / K)` for `s > 0`. A partition can never grow
/// beyond this many rows.
pub const SEQUENCES_PER_BUCKET: i64 = 1024;

/// Maximum rows one publication batch may bind. The publisher owns the
/// interval choice; this is only a hard upper bound so a single call cannot
/// materialize an unbounded verification loop.
pub const MAX_PUBLISH_BATCH_ROWS: usize = 500;

/// Maximum rows one sync page may return.
pub const MAX_PAGE_ROWS: usize = 200;

/// Maximum buckets one sync page may scan. Bounds an empty/short page when the
/// row budget is not reached.
pub const MAX_BUCKETS_PER_PAGE: usize = 32;

/// How many times an indeterminate or not-applied head CAS is retried before
/// the stream is reported as not advanced.
const CAS_MAX_ATTEMPTS: usize = 3;

/// The two typed stream families. The discriminator is part of the partition
/// key, so a room id cannot alias a DM stream even when the text looks alike.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum StreamKind {
    Direct = 1,
    Room = 2,
}

impl StreamKind {
    pub fn as_i8(self) -> i8 {
        self as i8
    }

    pub fn from_i8(value: i8) -> Option<Self> {
        match value {
            1 => Some(Self::Direct),
            2 => Some(Self::Room),
            _ => None,
        }
    }
}

/// A typed projection stream: dataset epoch, tenant, kind and exact framed key.
///
/// The tenant (`project_id`) appears in the partition key and also inside the
/// exact key, matching `SYNC_DESIGN.md`. The key is deliberately bytes rather
/// than a delimiter-joined string: the framing below is injective, so
/// `(a, b|c)` and `(a|b, c)` cannot alias.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct StreamKey {
    epoch: i64,
    project_id: String,
    kind: StreamKind,
    bytes: Vec<u8>,
}

impl StreamKey {
    /// Builds a DM stream for an already-authorized participant pair.
    ///
    /// Parties are byte-sorted so both callers derive the same key. A pair
    /// with equal or empty members is rejected; the framing is not repaired.
    pub fn direct(
        epoch: i64,
        project_id: &str,
        party_a: &str,
        party_b: &str,
    ) -> Result<Self, ProjectionError> {
        let (party_a, party_b) = if party_a.as_bytes() <= party_b.as_bytes() {
            (party_a, party_b)
        } else {
            (party_b, party_a)
        };
        let bytes = encode_stream_key(project_id, StreamKind::Direct, party_a, party_b)?;
        Ok(Self {
            epoch: validate_epoch(epoch)?,
            project_id: project_id.to_owned(),
            kind: StreamKind::Direct,
            bytes,
        })
    }

    /// Builds a room stream.
    ///
    /// Reserved for the next slice: this service exposes no room-sync RPC yet,
    /// so no caller constructs a room stream.
    #[allow(dead_code)]
    pub fn room(epoch: i64, project_id: &str, room_id: &str) -> Result<Self, ProjectionError> {
        let bytes = encode_stream_key(project_id, StreamKind::Room, room_id, "")?;
        Ok(Self {
            epoch: validate_epoch(epoch)?,
            project_id: project_id.to_owned(),
            kind: StreamKind::Room,
            bytes,
        })
    }

    /// Decodes and validates exact key bytes against the canonical v1 framing.
    ///
    /// Used when a caller presents a key (for example inside a signed cursor).
    /// A non-canonical encoding is rejected rather than normalized, so two byte
    /// strings can never name the same stream.
    pub fn decode(epoch: i64, bytes: &[u8]) -> Result<Self, ProjectionError> {
        let epoch = validate_epoch(epoch)?;
        let mut cursor = 0usize;

        let project = take_lp(bytes, &mut cursor)?;
        let project = std::str::from_utf8(project)
            .map_err(|_| ProjectionError::InvalidStream("project id is not UTF-8".into()))?;

        let kind_byte = *bytes
            .get(cursor)
            .ok_or_else(|| ProjectionError::InvalidStream("missing stream kind".into()))?;
        cursor += 1;
        let kind = i8::try_from(kind_byte)
            .ok()
            .and_then(StreamKind::from_i8)
            .ok_or_else(|| {
                ProjectionError::InvalidStream(format!("unknown stream kind {kind_byte}"))
            })?;

        let party_a = take_lp(bytes, &mut cursor)?;
        let party_b = take_lp(bytes, &mut cursor)?;
        let party_a = std::str::from_utf8(party_a)
            .map_err(|_| ProjectionError::InvalidStream("first party is not UTF-8".into()))?;
        let party_b = std::str::from_utf8(party_b)
            .map_err(|_| ProjectionError::InvalidStream("second party is not UTF-8".into()))?;

        if cursor != bytes.len() {
            return Err(ProjectionError::InvalidStream(
                "trailing bytes after the stream key".into(),
            ));
        }

        let canonical = encode_stream_key(project, kind, party_a, party_b)?;
        if canonical.as_slice() != bytes {
            return Err(ProjectionError::InvalidStream(
                "stream key is not canonical".into(),
            ));
        }

        Ok(Self {
            epoch,
            project_id: project.to_owned(),
            kind,
            bytes: canonical,
        })
    }

    pub fn epoch(&self) -> i64 {
        self.epoch
    }

    pub fn kind(&self) -> StreamKind {
        self.kind
    }

    /// The exact framed key bytes stored in `conversation_sync.stream_key` and
    /// `sync_state.stream_key`.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// One immutable projection row, before it is placed in its bucket.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProjectedMessage {
    /// Dense `stream_seq`, never a global `admission_seq` or a message id.
    pub seq: i64,
    /// Display/routing metadata, not the projection identity.
    pub conversation_id: String,
    pub message_id: Uuid,
    pub sender_id: String,
    pub recipient_id: String,
    pub message_text: String,
    pub created_at: CqlTimestamp,
    pub client_message_id: Option<Uuid>,
}

/// One sync page bounded by the head captured at the start of the call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SyncPage {
    /// `sync_state.published_seq` read once for this call.
    pub published_seq: i64,
    pub rows: Vec<ProjectedMessage>,
    /// The last delivered/proven position. Feed this back as the next cursor.
    pub next_seq: i64,
    /// True while `next_seq < published_seq`.
    pub has_more: bool,
}

/// Result of a successful contiguous publication.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PublishedInterval {
    pub previous_head: i64,
    pub published_seq: i64,
}

/// Typed failures. Backend errors stay boxed so callers can apply their usual
/// transient/permanent classification without this module deciding policy.
#[derive(Debug)]
pub enum ProjectionError {
    Backend(Box<dyn Error + Send + Sync>),
    InvalidStream(String),
    InvalidBatch(String),
    InvalidData(String),
    InvalidCursor {
        cursor: i64,
        published_seq: i64,
    },
    HeadAbsent,
    HeadConflict {
        expected: i64,
        observed: i64,
    },
    MissingPosition {
        expected: i64,
    },
    RowConflict {
        seq: i64,
        expected_message_id: Uuid,
        stored_message_id: Uuid,
    },
    Indeterminate(&'static str),
}

impl fmt::Display for ProjectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(error) => write!(formatter, "projection backend error: {error}"),
            Self::InvalidStream(detail) => write!(formatter, "invalid sync stream: {detail}"),
            Self::InvalidBatch(detail) => write!(formatter, "invalid publication batch: {detail}"),
            Self::InvalidData(detail) => write!(formatter, "invalid projection data: {detail}"),
            Self::InvalidCursor {
                cursor,
                published_seq,
            } => write!(
                formatter,
                "cursor {cursor} is outside the published prefix 0..={published_seq}"
            ),
            Self::HeadAbsent => formatter.write_str("published head is absent"),
            Self::HeadConflict { expected, observed } => write!(
                formatter,
                "published head conflict: expected {expected}, observed {observed}"
            ),
            Self::MissingPosition { expected } => write!(
                formatter,
                "dense projection position {expected} is missing at or below the published head"
            ),
            Self::RowConflict {
                seq,
                expected_message_id,
                stored_message_id,
            } => write!(
                formatter,
                "projection position {seq} is bound to a different canonical message id \
                 (expected {expected_message_id}, stored {stored_message_id})"
            ),
            Self::Indeterminate(detail) => {
                write!(formatter, "projection outcome is indeterminate: {detail}")
            }
        }
    }
}

impl Error for ProjectionError {}

impl From<ExecutionError> for ProjectionError {
    fn from(error: ExecutionError) -> Self {
        Self::Backend(Box::new(error))
    }
}

impl From<PrepareError> for ProjectionError {
    fn from(error: PrepareError) -> Self {
        Self::Backend(Box::new(error))
    }
}

impl From<SchemaAgreementError> for ProjectionError {
    fn from(error: SchemaAgreementError) -> Self {
        Self::Backend(Box::new(error))
    }
}

fn decode_error(error: impl fmt::Display) -> ProjectionError {
    ProjectionError::InvalidData(format!("projection row decode failed: {error}"))
}

/// Consistency for projection writes, verification reads, head reads and the
/// head CAS. The repository default is `LocalQuorum`; RF=1 dev may set `One`.
pub fn projection_consistency() -> Consistency {
    crate::utils::write_consistency()
}

/// Serial consistency for the conditional statements. Always `LOCAL_SERIAL`
/// for this single-datacenter deployment, independent of the data CL.
pub fn projection_serial_consistency() -> SerialConsistency {
    SerialConsistency::LocalSerial
}

/// Version byte of the opaque direct-sync cursor.
pub const SYNC_CURSOR_VERSION: u8 = 1;

/// The cursor is deliberately exact-stream-bound: it carries the dataset epoch
/// and the full framed stream key, and the server compares both against the
/// stream re-derived from the authenticated caller/peer before reading.
const SYNC_CURSOR_MAGIC: [u8; 4] = *b"PDC1";

/// A decoded direct-sync cursor.
///
/// This MVP cursor is versioned and exact-stream-bound but not HMAC-signed.
/// The private gateway must treat it as opaque and must not accept a
/// client-mutated cursor; signing remains a later hardening step.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SyncCursor {
    pub epoch: i64,
    pub stream_kind: StreamKind,
    pub stream_key: Vec<u8>,
    pub seq: i64,
}

/// Encodes a cursor for exactly this stream and dense position.
pub fn encode_sync_cursor(stream: &StreamKey, seq: i64) -> Result<Vec<u8>, ProjectionError> {
    if seq < 0 {
        return Err(ProjectionError::InvalidData(format!(
            "cursor seq must be non-negative, got {seq}"
        )));
    }
    let key_len = u32::try_from(stream.bytes().len())
        .map_err(|_| ProjectionError::InvalidData("stream key is too long for a cursor".into()))?;

    let mut out = Vec::with_capacity(4 + 1 + 1 + 1 + 8 + 1 + 4 + stream.bytes().len() + 8);
    out.extend_from_slice(&SYNC_CURSOR_MAGIC);
    out.push(SYNC_CURSOR_VERSION);
    out.push(STREAM_KEY_VERSION);
    out.push(BUCKET_ENCODING_VERSION);
    out.extend_from_slice(&stream.epoch().to_be_bytes());
    out.push(stream.kind().as_i8() as u8);
    out.extend_from_slice(&key_len.to_be_bytes());
    out.extend_from_slice(stream.bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    Ok(out)
}

/// Decodes a cursor and rejects any unknown version, truncation, trailing
/// bytes, negative epoch/seq, or unknown stream kind.
pub fn decode_sync_cursor(bytes: &[u8]) -> Result<SyncCursor, ProjectionError> {
    const HEADER_LEN: usize = 4 + 1 + 1 + 1 + 8 + 1 + 4;

    if bytes.len() < HEADER_LEN + 8 {
        return Err(ProjectionError::InvalidData(
            "sync cursor is truncated".into(),
        ));
    }
    if !bytes.starts_with(&SYNC_CURSOR_MAGIC) {
        return Err(ProjectionError::InvalidData(
            "sync cursor magic does not match".into(),
        ));
    }
    if bytes[4] != SYNC_CURSOR_VERSION {
        return Err(ProjectionError::InvalidData(format!(
            "unsupported sync cursor version {}",
            bytes[4]
        )));
    }
    if bytes[5] != STREAM_KEY_VERSION {
        return Err(ProjectionError::InvalidData(format!(
            "unsupported stream key version {}",
            bytes[5]
        )));
    }
    if bytes[6] != BUCKET_ENCODING_VERSION {
        return Err(ProjectionError::InvalidData(format!(
            "unsupported bucket encoding version {}",
            bytes[6]
        )));
    }

    let epoch = i64::from_be_bytes(
        bytes[7..15]
            .try_into()
            .expect("the length check above covers the epoch"),
    );
    if epoch < 0 {
        return Err(ProjectionError::InvalidData(
            "sync cursor epoch is negative".into(),
        ));
    }

    let kind = i8::try_from(bytes[15])
        .ok()
        .and_then(StreamKind::from_i8)
        .ok_or_else(|| ProjectionError::InvalidData("unknown cursor stream kind".into()))?;

    let key_len = u32::from_be_bytes(
        bytes[16..20]
            .try_into()
            .expect("the length check above covers the key length"),
    ) as usize;
    let key_start = HEADER_LEN;
    let key_end = key_start
        .checked_add(key_len)
        .ok_or_else(|| ProjectionError::InvalidData("sync cursor key length overflows".into()))?;
    let seq_end = key_end
        .checked_add(8)
        .ok_or_else(|| ProjectionError::InvalidData("sync cursor seq offset overflows".into()))?;
    if bytes.len() != seq_end {
        return Err(ProjectionError::InvalidData(
            "sync cursor has a trailing or missing byte".into(),
        ));
    }

    let stream_key = bytes[key_start..key_end].to_vec();
    let seq = i64::from_be_bytes(
        bytes[key_end..seq_end]
            .try_into()
            .expect("the bounds check above covers the seq"),
    );
    if seq < 0 {
        return Err(ProjectionError::InvalidData(
            "sync cursor seq is negative".into(),
        ));
    }

    Ok(SyncCursor {
        epoch,
        stream_kind: kind,
        stream_key,
        seq,
    })
}

/// `bucket(s) = floor((s - 1) / K)` for positive dense sequences.
pub fn bucket_of(seq: i64) -> Option<i64> {
    if seq <= 0 {
        None
    } else {
        Some((seq - 1) / SEQUENCES_PER_BUCKET)
    }
}

/// RFC 4122 v1 only: a CQL `timeuuid` is v1 by definition. Matching the
/// repository's canonical-id rule here turns a bad id into a typed batch
/// rejection instead of an opaque server-side type error.
fn is_timeuuid(message_id: Uuid) -> bool {
    message_id.get_variant() == Variant::RFC4122 && message_id.get_version() == Some(Version::Mac)
}

/// Inclusive `[start, end]` sequence bounds of a bucket.
///
/// The upper bound saturates at `i64::MAX`: the last bucket's mathematical end
/// is one past the representable maximum, and the contract says to cap at the
/// sequence ceiling instead of overflowing.
fn bucket_bounds(bucket: i64) -> Result<(i64, i64), ProjectionError> {
    if bucket < 0 {
        return Err(ProjectionError::InvalidData(format!(
            "negative bucket {bucket}"
        )));
    }

    let start = bucket
        .checked_mul(SEQUENCES_PER_BUCKET)
        .and_then(|base| base.checked_add(1))
        .ok_or_else(|| ProjectionError::InvalidData(format!("bucket {bucket} start overflow")))?;

    let end = bucket
        .checked_add(1)
        .and_then(|next| next.checked_mul(SEQUENCES_PER_BUCKET))
        .unwrap_or(i64::MAX);

    Ok((start, end))
}

fn validate_epoch(epoch: i64) -> Result<i64, ProjectionError> {
    if epoch < 0 {
        Err(ProjectionError::InvalidStream(format!(
            "dataset epoch must be non-negative, got {epoch}"
        )))
    } else {
        Ok(epoch)
    }
}

fn push_lp(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ProjectionError> {
    let length = u32::try_from(bytes.len())
        .map_err(|_| ProjectionError::InvalidStream("stream-key component is too long".into()))?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_lp<'a>(bytes: &'a [u8], cursor: &mut usize) -> Result<&'a [u8], ProjectionError> {
    let after_length = cursor
        .checked_add(4)
        .ok_or_else(|| ProjectionError::InvalidStream("stream-key length overflow".into()))?;
    let length_bytes = bytes.get(*cursor..after_length).ok_or_else(|| {
        ProjectionError::InvalidStream("truncated stream-key length prefix".into())
    })?;
    let length = u32::from_be_bytes(
        length_bytes
            .try_into()
            .expect("the slice above is exactly four bytes"),
    ) as usize;

    let end = after_length
        .checked_add(length)
        .ok_or_else(|| ProjectionError::InvalidStream("stream-key component overflow".into()))?;
    let value = bytes
        .get(after_length..end)
        .ok_or_else(|| ProjectionError::InvalidStream("truncated stream-key component".into()))?;
    *cursor = end;
    Ok(value)
}

/// Exact v1 framing: `LP(project) || kind || LP(party_a) || LP(party_b)`.
///
/// For DM, parties are byte-sorted and distinct; for ROOM, `party_b` is empty.
fn encode_stream_key(
    project_id: &str,
    kind: StreamKind,
    party_a: &str,
    party_b: &str,
) -> Result<Vec<u8>, ProjectionError> {
    if project_id.is_empty() {
        return Err(ProjectionError::InvalidStream(
            "project id must not be empty".into(),
        ));
    }
    if party_a.is_empty() {
        return Err(ProjectionError::InvalidStream(
            "first stream party must not be empty".into(),
        ));
    }

    match kind {
        StreamKind::Direct => {
            if party_b.is_empty() {
                return Err(ProjectionError::InvalidStream(
                    "DM stream needs two parties".into(),
                ));
            }
            if party_a.as_bytes() == party_b.as_bytes() {
                return Err(ProjectionError::InvalidStream(
                    "DM parties must be distinct".into(),
                ));
            }
            if party_a.as_bytes() > party_b.as_bytes() {
                return Err(ProjectionError::InvalidStream(
                    "DM parties must be byte-sorted".into(),
                ));
            }
        }
        StreamKind::Room => {
            if !party_b.is_empty() {
                return Err(ProjectionError::InvalidStream(
                    "room stream must not have a second party".into(),
                ));
            }
        }
    }

    let mut out =
        Vec::with_capacity(4 + project_id.len() + 1 + 4 + party_a.len() + 4 + party_b.len());
    push_lp(&mut out, project_id.as_bytes())?;
    out.push(kind.as_i8() as u8);
    push_lp(&mut out, party_a.as_bytes())?;
    push_lp(&mut out, party_b.as_bytes())?;
    Ok(out)
}

const INSERT_ROW: &str = r#"
    INSERT INTO affinity.conversation_sync
        (epoch, project_id, stream_kind, stream_key, bucket, seq,
         conversation_id, message_id, sender_id, recipient_id, message_text,
         created_at, client_message_id)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    IF NOT EXISTS
"#;

const SELECT_ROW: &str = r#"
    SELECT conversation_id, message_id, sender_id, recipient_id, message_text,
           created_at, client_message_id
    FROM affinity.conversation_sync
    WHERE epoch = ? AND project_id = ? AND stream_kind = ? AND stream_key = ?
      AND bucket = ? AND seq = ?
"#;

const SELECT_PAGE: &str = r#"
    SELECT seq, conversation_id, message_id, sender_id, recipient_id,
           message_text, created_at, client_message_id
    FROM affinity.conversation_sync
    WHERE epoch = ? AND project_id = ? AND stream_kind = ? AND stream_key = ?
      AND bucket = ? AND seq > ? AND seq <= ?
    LIMIT ?
"#;

const CREATE_ZERO_HEAD: &str = r#"
    INSERT INTO affinity.sync_state
        (epoch, project_id, stream_kind, stream_key, published_seq)
    VALUES (?, ?, ?, ?, 0)
    IF NOT EXISTS
"#;

const ADVANCE_HEAD: &str = r#"
    UPDATE affinity.sync_state
    SET published_seq = ?
    WHERE epoch = ? AND project_id = ? AND stream_kind = ? AND stream_key = ?
    IF published_seq = ?
"#;

const SELECT_HEAD: &str = r#"
    SELECT published_seq
    FROM affinity.sync_state
    WHERE epoch = ? AND project_id = ? AND stream_kind = ? AND stream_key = ?
"#;

/// Prepared projection store.
///
/// Construction is cheap after the first call and safe to share: every method
/// takes `&self`, and all statements carry their own consistency, so the
/// session's default cannot silently change the publication proof.
pub struct SyncProjection {
    session: Arc<Session>,
    q_insert_row: PreparedStatement,
    q_select_row: PreparedStatement,
    q_select_page: PreparedStatement,
    q_create_zero_head: PreparedStatement,
    q_advance_head: PreparedStatement,
    q_select_head: PreparedStatement,
    q_select_head_serial: PreparedStatement,
}

impl SyncProjection {
    /// Prepares every projection statement on the provided application session.
    ///
    /// The session must use the `affinity` keyspace (the statements are
    /// qualified, so either form works). Call
    /// [`run_sync_projection_migration`] first.
    pub async fn new(session: Arc<Session>) -> Result<Self, ProjectionError> {
        let consistency = projection_consistency();
        let serial = projection_serial_consistency();

        let mut q_insert_row = prepare_statement(&session, INSERT_ROW).await?;
        q_insert_row.set_consistency(consistency);
        q_insert_row.set_serial_consistency(Some(serial));

        let mut q_select_row = prepare_statement(&session, SELECT_ROW).await?;
        q_select_row.set_consistency(consistency);

        let mut q_select_page = prepare_statement(&session, SELECT_PAGE).await?;
        q_select_page.set_consistency(consistency);

        let mut q_create_zero_head = prepare_statement(&session, CREATE_ZERO_HEAD).await?;
        q_create_zero_head.set_consistency(consistency);
        q_create_zero_head.set_serial_consistency(Some(serial));

        let mut q_advance_head = prepare_statement(&session, ADVANCE_HEAD).await?;
        q_advance_head.set_consistency(consistency);
        q_advance_head.set_serial_consistency(Some(serial));

        let mut q_select_head = prepare_statement(&session, SELECT_HEAD).await?;
        q_select_head.set_consistency(consistency);

        let mut q_select_head_serial = prepare_statement(&session, SELECT_HEAD).await?;
        q_select_head_serial.set_consistency(consistency);
        q_select_head_serial.set_serial_consistency(Some(serial));

        Ok(Self {
            session,
            q_insert_row,
            q_select_row,
            q_select_page,
            q_create_zero_head,
            q_advance_head,
            q_select_head,
            q_select_head_serial,
        })
    }

    /// Reads the current published head, if the stream has one.
    ///
    /// `None` is not "zero": the caller must consult its durable local
    /// `last_published_seq` before treating an absent head as an empty stream.
    pub async fn read_head(&self, stream: &StreamKey) -> Result<Option<i64>, ProjectionError> {
        self.read_head_with(&self.q_select_head, stream).await
    }

    /// Creates a new stream's zero head, or adopts an existing head only when
    /// it matches the caller's locally justified head.
    ///
    /// This is the only path that may turn an absent head into zero. It is
    /// distinct from [`Self::publish_interval`], which requires a head to
    /// already exist. The read-back is serial and authoritative, so an
    /// ambiguous conditional create is resolved rather than guessed.
    pub async fn create_zero_head(
        &self,
        stream: &StreamKey,
        justified_head: i64,
    ) -> Result<i64, ProjectionError> {
        if justified_head < 0 {
            return Err(ProjectionError::InvalidBatch(format!(
                "justified head must be non-negative, got {justified_head}"
            )));
        }

        let write_result = self
            .session
            .execute_unpaged(
                &self.q_create_zero_head,
                (
                    stream.epoch,
                    stream.project_id.as_str(),
                    stream.kind.as_i8(),
                    stream.bytes.as_slice(),
                ),
            )
            .await;

        match self.read_head_serial(stream).await {
            Ok(Some(observed)) if observed == justified_head => Ok(observed),
            Ok(Some(observed)) => Err(ProjectionError::HeadConflict {
                expected: justified_head,
                observed,
            }),
            Ok(None) => match write_result {
                Ok(_) => Err(ProjectionError::Indeterminate(
                    "head create returned but no head is visible",
                )),
                Err(error) => Err(ProjectionError::Backend(Box::new(error))),
            },
            Err(error) => Err(error),
        }
    }

    /// Publishes a contiguous batch that covers the stream's unpublished
    /// positions, verifying every already-covered row before advancing.
    ///
    /// The batch may start at or below the current published head and may end
    /// at or below it. That is the idempotent retry shape: a lost reply, or a
    /// retry of a batch that another attempt already committed, is checked
    /// row by row and never overwrites a differing binding. A batch that ends
    /// above the head must cover every position from `head + 1`; a gap is
    /// rejected.
    ///
    /// Every new position is created with `INSERT ... IF NOT EXISTS` and read
    /// back at the projection quorum. An existing row with the same binding is
    /// a successful idempotent replay; an existing row with a different
    /// canonical message id is [`ProjectionError::RowConflict`] and is never
    /// overwritten. The head CAS runs only after the entire new interval has
    /// been verified.
    pub async fn publish_interval(
        &self,
        stream: &StreamKey,
        batch: &[ProjectedMessage],
    ) -> Result<PublishedInterval, ProjectionError> {
        if batch.is_empty() {
            return Err(ProjectionError::InvalidBatch(
                "a publication batch must not be empty".into(),
            ));
        }
        if batch.len() > MAX_PUBLISH_BATCH_ROWS {
            return Err(ProjectionError::InvalidBatch(format!(
                "batch has {} rows, maximum is {MAX_PUBLISH_BATCH_ROWS}",
                batch.len()
            )));
        }

        let previous_head = self
            .read_head(stream)
            .await?
            .ok_or(ProjectionError::HeadAbsent)?;
        if previous_head < 0 {
            return Err(ProjectionError::InvalidData(format!(
                "published head must be non-negative, got {previous_head}"
            )));
        }

        // Validate the batch's own contiguity, independent of the head. This
        // is also what makes the covered-prefix partition below safe.
        let mut expected = batch[0].seq;
        for (index, row) in batch.iter().enumerate() {
            if index > 0 && row.seq != expected {
                return Err(ProjectionError::InvalidBatch(format!(
                    "expected contiguous seq {expected}, got {}",
                    row.seq
                )));
            }
            bucket_of(row.seq).ok_or_else(|| {
                ProjectionError::InvalidBatch(format!("seq {} is not a positive position", row.seq))
            })?;
            if !is_timeuuid(row.message_id) {
                return Err(ProjectionError::InvalidBatch(format!(
                    "seq {} is not bound to a timeuuid",
                    row.seq
                )));
            }
            if index + 1 < batch.len() {
                expected = expected.checked_add(1).ok_or_else(|| {
                    ProjectionError::InvalidBatch("batch reaches the sequence ceiling".into())
                })?;
            }
        }

        let new_head = batch
            .last()
            .map(|row| row.seq)
            .ok_or_else(|| ProjectionError::InvalidBatch("batch must not be empty".into()))?;

        // A batch that extends the head must begin at or before head + 1, so
        // no unpublished position is skipped.
        if new_head > previous_head {
            let first_unpublished = previous_head.checked_add(1).ok_or_else(|| {
                ProjectionError::InvalidBatch("published head is at the sequence ceiling".into())
            })?;
            if batch[0].seq > first_unpublished {
                return Err(ProjectionError::InvalidBatch(format!(
                    "batch starts at seq {}, but the first unpublished position is {first_unpublished}",
                    batch[0].seq
                )));
            }
        }

        // Positions at or below the head are already published proof. Verify
        // them exactly instead of rewriting or blindly trusting the retry.
        let covered = batch
            .iter()
            .take_while(|row| row.seq <= previous_head)
            .count();
        for row in &batch[..covered] {
            match self.read_row(stream, row.seq).await? {
                Some(stored) if stored == *row => {}
                Some(stored) => return Err(row_conflict(row, &stored)),
                None => {
                    return Err(ProjectionError::MissingPosition { expected: row.seq });
                }
            }
        }

        if new_head <= previous_head {
            return Ok(PublishedInterval {
                previous_head,
                published_seq: previous_head,
            });
        }

        // The covered prefix ends at the head, so the first uncovered row is
        // exactly head + 1 (validated above).
        for row in &batch[covered..] {
            self.write_row_verified(stream, row).await?;
        }

        self.advance_head(stream, previous_head, new_head).await?;

        Ok(PublishedInterval {
            previous_head,
            published_seq: new_head,
        })
    }

    /// Reads one bounded page at or below the head captured for this call.
    ///
    /// Positions are dense and deletion is not allowed. A successful query
    /// that returns fewer rows than the remaining budget proves the bucket is
    /// exhausted; if the next expected position is still at or below the head,
    /// that is [`ProjectionError::MissingPosition`], never "caught up".
    ///
    /// `next_seq` is the last delivered/proven position. `has_more` is true
    /// while `next_seq < published_seq`. The caller must validate the cursor's
    /// tenant/stream scope and `0 <= cursor <= published_seq` outside this
    /// module; this method only rejects a cursor outside the head it read.
    pub async fn read_page(
        &self,
        stream: &StreamKey,
        cursor_seq: i64,
        row_limit: usize,
        bucket_limit: usize,
    ) -> Result<SyncPage, ProjectionError> {
        let published_seq = self
            .read_head(stream)
            .await?
            .ok_or(ProjectionError::HeadAbsent)?;

        if published_seq < 0 {
            return Err(ProjectionError::InvalidData(format!(
                "published head must be non-negative, got {published_seq}"
            )));
        }
        if cursor_seq < 0 || cursor_seq > published_seq {
            return Err(ProjectionError::InvalidCursor {
                cursor: cursor_seq,
                published_seq,
            });
        }

        let row_limit = row_limit.clamp(1, MAX_PAGE_ROWS);
        let bucket_limit = bucket_limit.clamp(1, MAX_BUCKETS_PER_PAGE);

        let mut position = cursor_seq;
        let mut rows = Vec::with_capacity(row_limit.min(64));
        let mut buckets_scanned = 0usize;

        while position < published_seq {
            if buckets_scanned >= bucket_limit {
                return Ok(SyncPage {
                    published_seq,
                    rows,
                    next_seq: position,
                    has_more: true,
                });
            }

            let expected = position.checked_add(1).ok_or_else(|| {
                ProjectionError::InvalidData("cursor overflow inside the published prefix".into())
            })?;
            let bucket = bucket_of(expected).ok_or_else(|| {
                ProjectionError::InvalidData(format!("seq {expected} has no bucket"))
            })?;
            let (bucket_start, bucket_end) = bucket_bounds(bucket)?;
            let through = bucket_end.min(published_seq);
            let remaining = row_limit - rows.len();
            if remaining == 0 {
                return Ok(SyncPage {
                    published_seq,
                    rows,
                    next_seq: position,
                    has_more: position < published_seq,
                });
            }

            let bucket_rows = self
                .select_bucket(stream, bucket, position, through, remaining)
                .await?;
            buckets_scanned += 1;

            if bucket_rows.is_empty() {
                // The expected position is in this bucket and at or below the
                // head, so an empty in-range bucket is corruption, not progress.
                return Err(ProjectionError::MissingPosition { expected });
            }

            for row in bucket_rows {
                if row.seq < bucket_start
                    || row.seq > bucket_end
                    || bucket_of(row.seq) != Some(bucket)
                {
                    return Err(ProjectionError::InvalidData(format!(
                        "projection row {} is outside bucket {bucket}",
                        row.seq
                    )));
                }

                let next_expected = position.checked_add(1).ok_or_else(|| {
                    ProjectionError::InvalidData("position overflow inside a bucket".into())
                })?;
                if row.seq != next_expected {
                    return Err(ProjectionError::MissingPosition {
                        expected: next_expected,
                    });
                }

                position = row.seq;
                rows.push(row);

                if rows.len() == row_limit {
                    return Ok(SyncPage {
                        published_seq,
                        rows,
                        next_seq: position,
                        has_more: position < published_seq,
                    });
                }
                if position == published_seq {
                    return Ok(SyncPage {
                        published_seq,
                        rows,
                        next_seq: position,
                        has_more: false,
                    });
                }
                if position == bucket_end {
                    break;
                }
            }

            // A query with spare budget returning fewer rows proved this
            // bucket exhausted. If the interval inside the bucket is not
            // complete, the next expected position is missing.
            if position < through {
                let expected = position.checked_add(1).ok_or_else(|| {
                    ProjectionError::InvalidData("position overflow after a bucket".into())
                })?;
                return Err(ProjectionError::MissingPosition { expected });
            }
        }

        Ok(SyncPage {
            published_seq,
            rows,
            next_seq: position,
            has_more: false,
        })
    }

    async fn read_head_with(
        &self,
        statement: &PreparedStatement,
        stream: &StreamKey,
    ) -> Result<Option<i64>, ProjectionError> {
        let result = self
            .session
            .execute_unpaged(
                statement,
                (
                    stream.epoch,
                    stream.project_id.as_str(),
                    stream.kind.as_i8(),
                    stream.bytes.as_slice(),
                ),
            )
            .await?;

        let rows = result.into_rows_result().map_err(decode_error)?;
        let row = rows.maybe_first_row::<(i64,)>().map_err(decode_error)?;
        Ok(row.map(|(published_seq,)| published_seq))
    }

    async fn read_head_serial(&self, stream: &StreamKey) -> Result<Option<i64>, ProjectionError> {
        // A serial read resolves an indeterminate conditional outcome; it does
        // not authorize a head the caller's local evidence cannot justify.
        self.read_head_with(&self.q_select_head_serial, stream)
            .await
    }

    async fn select_bucket(
        &self,
        stream: &StreamKey,
        bucket: i64,
        after_seq: i64,
        through_seq: i64,
        limit: usize,
    ) -> Result<Vec<ProjectedMessage>, ProjectionError> {
        let limit = i32::try_from(limit)
            .map_err(|_| ProjectionError::InvalidData("page limit overflow".into()))?;

        let result = self
            .session
            .execute_unpaged(
                &self.q_select_page,
                (
                    stream.epoch,
                    stream.project_id.as_str(),
                    stream.kind.as_i8(),
                    stream.bytes.as_slice(),
                    bucket,
                    after_seq,
                    through_seq,
                    limit,
                ),
            )
            .await?;

        let rows_result = result.into_rows_result().map_err(decode_error)?;
        let typed_rows = rows_result
            .rows::<(
                i64,
                String,
                CqlTimeuuid,
                String,
                String,
                String,
                CqlTimestamp,
                Option<Uuid>,
            )>()
            .map_err(decode_error)?;

        let mut rows = Vec::new();
        for row in typed_rows {
            let (
                seq,
                conversation_id,
                message_id,
                sender_id,
                recipient_id,
                message_text,
                created_at,
                client_message_id,
            ) = row.map_err(decode_error)?;
            rows.push(ProjectedMessage {
                seq,
                conversation_id,
                message_id: Uuid::from(message_id),
                sender_id,
                recipient_id,
                message_text,
                created_at,
                client_message_id,
            });
        }
        Ok(rows)
    }

    async fn read_row(
        &self,
        stream: &StreamKey,
        seq: i64,
    ) -> Result<Option<ProjectedMessage>, ProjectionError> {
        let bucket = bucket_of(seq).ok_or_else(|| {
            ProjectionError::InvalidData(format!("seq {seq} is not a positive position"))
        })?;

        let result = self
            .session
            .execute_unpaged(
                &self.q_select_row,
                (
                    stream.epoch,
                    stream.project_id.as_str(),
                    stream.kind.as_i8(),
                    stream.bytes.as_slice(),
                    bucket,
                    seq,
                ),
            )
            .await?;

        let rows = result.into_rows_result().map_err(decode_error)?;
        let row = rows
            .maybe_first_row::<(
                String,
                CqlTimeuuid,
                String,
                String,
                String,
                CqlTimestamp,
                Option<Uuid>,
            )>()
            .map_err(decode_error)?;

        Ok(row.map(
            |(
                conversation_id,
                message_id,
                sender_id,
                recipient_id,
                message_text,
                created_at,
                client_message_id,
            )| ProjectedMessage {
                seq,
                conversation_id,
                message_id: Uuid::from(message_id),
                sender_id,
                recipient_id,
                message_text,
                created_at,
                client_message_id,
            },
        ))
    }

    async fn write_row_verified(
        &self,
        stream: &StreamKey,
        row: &ProjectedMessage,
    ) -> Result<(), ProjectionError> {
        let bucket = bucket_of(row.seq).ok_or_else(|| {
            ProjectionError::InvalidBatch(format!("seq {} is not a positive position", row.seq))
        })?;

        let write_result = self
            .session
            .execute_unpaged(
                &self.q_insert_row,
                (
                    stream.epoch,
                    stream.project_id.as_str(),
                    stream.kind.as_i8(),
                    stream.bytes.as_slice(),
                    bucket,
                    row.seq,
                    row.conversation_id.as_str(),
                    CqlTimeuuid::from(row.message_id),
                    row.sender_id.as_str(),
                    row.recipient_id.as_str(),
                    row.message_text.as_str(),
                    row.created_at,
                    row.client_message_id,
                ),
            )
            .await;

        let applied = match write_result {
            Ok(result) => conditional_applied(result)?,
            Err(error) => {
                // The conditional may have committed despite the error. The
                // row is immutable, so an exact read-back resolves it. A
                // differing row is a conflict; an absent row stays an error.
                return match self.read_row(stream, row.seq).await {
                    Ok(Some(stored)) if stored == *row => Ok(()),
                    Ok(Some(stored)) => Err(row_conflict(row, &stored)),
                    Ok(None) => Err(ProjectionError::Backend(Box::new(error))),
                    Err(read_error) => Err(read_error),
                };
            }
        };

        // Verify every position at the projection quorum, including when the
        // conditional reported that it applied. This is the evidence the head
        // CAS is allowed to rely on.
        match self.read_row(stream, row.seq).await {
            Ok(Some(stored)) if stored == *row => Ok(()),
            Ok(Some(stored)) => Err(row_conflict(row, &stored)),
            Ok(None) if applied => Err(ProjectionError::Indeterminate(
                "conditional row create applied but the row is not visible at quorum",
            )),
            Ok(None) => Err(ProjectionError::Indeterminate(
                "conditional row create was not applied and no row is visible",
            )),
            Err(error) => Err(error),
        }
    }

    async fn advance_head(
        &self,
        stream: &StreamKey,
        expected: i64,
        new_head: i64,
    ) -> Result<(), ProjectionError> {
        for attempt in 0..CAS_MAX_ATTEMPTS {
            let applied = match self
                .session
                .execute_unpaged(
                    &self.q_advance_head,
                    (
                        new_head,
                        stream.epoch,
                        stream.project_id.as_str(),
                        stream.kind.as_i8(),
                        stream.bytes.as_slice(),
                        expected,
                    ),
                )
                .await
            {
                Ok(result) => conditional_applied(result)?,
                Err(error) => {
                    // Indeterminate: resolve the same partition with the
                    // supported serial read before deciding anything.
                    match self.read_head_serial(stream).await {
                        Ok(Some(observed)) if observed == new_head => return Ok(()),
                        Ok(Some(observed)) if observed == expected => {
                            if attempt + 1 < CAS_MAX_ATTEMPTS {
                                continue;
                            }
                            return Err(ProjectionError::Backend(Box::new(error)));
                        }
                        Ok(Some(observed)) => {
                            return Err(ProjectionError::HeadConflict { expected, observed });
                        }
                        Ok(None) => {
                            return Err(ProjectionError::Indeterminate(
                                "conditional head advance failed and no head is visible",
                            ));
                        }
                        Err(_) => return Err(ProjectionError::Backend(Box::new(error))),
                    }
                }
            };

            if applied {
                return Ok(());
            }

            // Deterministic not-applied: the stored head is authoritative.
            match self.read_head_serial(stream).await? {
                Some(observed) if observed == new_head => return Ok(()),
                Some(observed) if observed == expected => {
                    if attempt + 1 < CAS_MAX_ATTEMPTS {
                        continue;
                    }
                    return Err(ProjectionError::Indeterminate(
                        "conditional head advance reported not applied at the expected head",
                    ));
                }
                Some(observed) => {
                    return Err(ProjectionError::HeadConflict { expected, observed });
                }
                None => {
                    return Err(ProjectionError::Indeterminate(
                        "head row vanished after a failed conditional advance",
                    ));
                }
            }
        }

        Err(ProjectionError::Indeterminate(
            "conditional head advance did not converge",
        ))
    }
}

fn row_conflict(expected: &ProjectedMessage, stored: &ProjectedMessage) -> ProjectionError {
    ProjectionError::RowConflict {
        seq: expected.seq,
        expected_message_id: expected.message_id,
        stored_message_id: stored.message_id,
    }
}

fn conditional_applied(result: QueryResult) -> Result<bool, ProjectionError> {
    let rows = result.into_rows_result().map_err(decode_error)?;
    let row = rows.first_row::<Row>().map_err(decode_error)?;

    match row.columns.first() {
        Some(Some(CqlValue::Boolean(applied))) => Ok(*applied),
        other => Err(ProjectionError::InvalidData(format!(
            "unexpected conditional result: {other:?}"
        ))),
    }
}

async fn prepare_statement(
    session: &Session,
    cql: &str,
) -> Result<PreparedStatement, ProjectionError> {
    Ok(session.prepare(cql).await?)
}

/// The isolated CQL migration, loaded from `migrations/sync_projection.cql`.
const SYNC_PROJECTION_SCHEMA: &str = include_str!("migrations/sync_projection.cql");

/// Creates the two projection tables idempotently and awaits schema agreement.
///
/// This is intentionally separate from the existing `migrations::migration`
/// module: the projection is not part of the current production lifecycle until
/// the lead wires it. Call it once at startup after the keyspace exists.
pub async fn run_sync_projection_migration(session: &Session) -> Result<(), ProjectionError> {
    for statement in schema_statements() {
        let prepared = session.prepare(statement.as_str()).await?;
        session.execute_unpaged(&prepared, &[]).await?;
    }
    session.await_schema_agreement().await?;
    Ok(())
}

fn schema_statements() -> impl Iterator<Item = String> {
    SYNC_PROJECTION_SCHEMA.split(';').filter_map(|chunk| {
        let statement = chunk
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let statement = statement.trim().to_string();
        (!statement.is_empty()).then_some(statement)
    })
}
