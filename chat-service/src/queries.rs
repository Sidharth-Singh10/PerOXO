use std::sync::Arc;

use crate::conversation_isolation::{
    PairVerdict, StoredPair, canonical_pair, legacy_conversation_id, mint_conversation_id,
    verify_pair_mapping,
};
use scylla::{
    client::session::Session,
    statement::batch::{Batch, BatchType},
    statement::{SerialConsistency, Statement},
    value::{CqlTimestamp, CqlTimeuuid, CqlValue, Row},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use uuid::{Variant, Version};

use crate::{
    Queries,
    utils::{DbMessage, DbRoomMessage, DbRoomMessageEx},
};

pub struct DirectMessage {
    pub project_id: String,
    pub conversation_id: String,
    pub message_id: Uuid,
    pub sender_id: String,
    pub recipient_id: String,
    pub message_text: String,
    pub created_at: CqlTimestamp,
    /// The request's claim key, stored on the row so a client can reconcile a
    /// locally pending send with the message it became. `None` is only for
    /// legacy writers; the claimed path always has one.
    pub client_message_id: Option<Uuid>,
}

/// One user-conversation row's projection inputs.
///
/// The frozen `last_message` column has no message id and therefore cannot be
/// proven to belong to the conversation; the RPC treats it as an unknown
/// projection rather than exposing it. `last_message_id` can be validated
/// against the exact pair before its timestamp is exposed.
pub struct ConversationProjection {
    pub conversation_id: String,
    #[cfg(test)]
    pub frozen_last_message: Option<CqlTimestamp>,
    pub last_message_id: Option<Uuid>,
}

#[cfg(test)]
pub async fn fetch_user_conversations(
    session: &Session,
    project_id: &str,
    user_id: &str,
) -> Result<Vec<(String, CqlTimestamp)>, Box<dyn std::error::Error>> {
    fetch_user_conversations_after(session, project_id, user_id, None, 50).await
}

/// One keyset page of raw projection inputs. Containment and projection
/// validation happen in the RPC layer, so a hidden or unverifiable row cannot
/// consume the whole window or leak a timestamp.
pub async fn fetch_user_conversation_page(
    session: &Session,
    project_id: &str,
    user_id: &str,
    after: Option<&str>,
    limit: i32,
) -> Result<Vec<ConversationProjection>, Box<dyn std::error::Error>> {
    let query = "SELECT conversation_id, last_message, last_message_id \
                 FROM affinity.user_conversations \
                 WHERE project_id = ? AND user_id = ? AND conversation_id > ? LIMIT ?";
    let after = after.unwrap_or("");
    let limit = limit.clamp(1, 200);

    let result = session
        .query_unpaged(query, (project_id, user_id, after, limit))
        .await?;

    let rows_result = result.into_rows_result()?;
    // `timeuuid` must be read as `CqlTimeuuid`: the driver's `Uuid` impl is a
    // strict type match and rejects a `timeuuid` column.
    let typed_rows = rows_result.rows::<(String, Option<CqlTimestamp>, Option<CqlTimeuuid>)>()?;

    let mut conversations = Vec::new();
    for row_result in typed_rows {
        let (conversation_id, _frozen_last_message, last_message_id) = row_result?;
        conversations.push(ConversationProjection {
            conversation_id,
            #[cfg(test)]
            frozen_last_message: _frozen_last_message,
            last_message_id: last_message_id.map(Uuid::from),
        });
    }

    Ok(conversations)
}

/// Storage-helper view used by the tests. It keeps
/// the historical `max(frozen, id)` behaviour; the RPC deliberately does not
/// expose an unvalidated projection.
#[cfg(test)]
pub async fn fetch_user_conversations_after(
    session: &Session,
    project_id: &str,
    user_id: &str,
    after: Option<&str>,
    limit: i32,
) -> Result<Vec<(String, CqlTimestamp)>, Box<dyn std::error::Error>> {
    Ok(
        fetch_user_conversation_page(session, project_id, user_id, after, limit)
            .await?
            .into_iter()
            .map(|row| {
                let effective =
                    effective_last_message(row.frozen_last_message, row.last_message_id);
                (row.conversation_id, CqlTimestamp(effective))
            })
            .collect(),
    )
}

pub async fn fetch_conversation_history(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
) -> Result<
    Vec<(Uuid, String, String, String, CqlTimestamp, Option<Uuid>)>,
    Box<dyn std::error::Error>,
> {
    // Bounded: an unbounded conversation must not be materialized in memory.
    // Cap at 100 rows; clients should use the paginated RPC for more.
    let query = r#"
        SELECT message_id, message_text, sender_id, recipient_id, created_at, client_message_id
        FROM affinity.direct_messages 
        WHERE project_id = ? AND conversation_id = ?
        LIMIT 100
    "#;

    let result = session
        .query_unpaged(query, (project_id, conversation_id))
        .await?;

    let rows_result = result.into_rows_result()?;

    // `timeuuid` must be deserialized as `CqlTimeuuid`: the driver's `Uuid`
    // impl is a strict type match and rejects a `timeuuid` column. The
    // nullable `client_message_id` is a plain `uuid`, which `Uuid` decodes.
    let typed_rows = rows_result.rows::<(
        CqlTimeuuid,
        String,
        String,
        String,
        CqlTimestamp,
        Option<Uuid>,
    )>()?;

    let mut messages = Vec::new();
    for row_result in typed_rows {
        let (message_id, message_text, sender_id, recipient_id, created_at, client_message_id) =
            row_result?;
        messages.push((
            Uuid::from(message_id),
            message_text,
            sender_id,
            recipient_id,
            created_at,
            client_message_id,
        ));
    }

    Ok(messages)
}

/// Reads one already-persisted canonical direct message by exact id.
///
/// The P2 publisher uses this as its only source of projection content: a
/// batch entry supplies a position and an identity, never message text or a
/// timestamp. Missing, foreign, or mismatched rows are handled by the caller
/// (the canonical row must already exist before it can be projected).
pub async fn fetch_direct_message_by_id(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    message_id: Uuid,
) -> Result<Option<DirectMessage>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT sender_id, recipient_id, message_text, created_at, client_message_id \
             FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ? AND message_id = ?",
            (project_id, conversation_id, CqlTimeuuid::from(message_id)),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let mut rows = rows_result.rows::<(String, String, String, CqlTimestamp, Option<Uuid>)>()?;

    let Some(row) = rows.next() else {
        return Ok(None);
    };

    let (sender_id, recipient_id, message_text, created_at, client_message_id) = row?;
    Ok(Some(DirectMessage {
        project_id: project_id.to_string(),
        conversation_id: conversation_id.to_string(),
        message_id,
        sender_id,
        recipient_id,
        message_text,
        created_at,
        client_message_id,
    }))
}

pub async fn fetch_paginated_messages(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    cursor: Option<Uuid>,
) -> Result<Vec<DbMessage>, Box<dyn std::error::Error>> {
    // Query 1: Initial fetch (no cursor)
    // Filter by project_id AND conversation_id
    let query_without_cursor = r#"
        SELECT conversation_id, message_id, sender_id, recipient_id, message_text, created_at,
               client_message_id
        FROM affinity.direct_messages 
        WHERE project_id = ? AND conversation_id = ? 
        ORDER BY message_id DESC 
        LIMIT 50
    "#;

    // Query 2: Pagination fetch (with cursor)
    // Filter by project_id AND conversation_id AND message_id < cursor
    let query_with_cursor = r#"
        SELECT conversation_id, message_id, sender_id, recipient_id, message_text, created_at,
               client_message_id
        FROM affinity.direct_messages 
        WHERE project_id = ? AND conversation_id = ? AND message_id < ? 
        ORDER BY message_id DESC 
        LIMIT 50
    "#;

    let result = match cursor {
        Some(message_id) => {
            session
                .query_unpaged(
                    query_with_cursor,
                    (project_id, conversation_id, CqlTimeuuid::from(message_id)),
                )
                .await?
        }
        None => {
            session
                .query_unpaged(query_without_cursor, (project_id, conversation_id))
                .await?
        }
    };

    let rows_result = result.into_rows_result()?;

    let typed_rows = rows_result.rows::<(
        String,
        CqlTimeuuid,
        String,
        String,
        String,
        CqlTimestamp,
        Option<Uuid>,
    )>()?;

    let mut messages = Vec::new();
    for row_result in typed_rows {
        let (conv_id, msg_id, sender_id, recipient_id, msg_text, created_at, client_message_id) =
            row_result?;
        messages.push(DbMessage {
            conversation_id: conv_id,
            message_id: Uuid::from(msg_id),
            sender_id,
            recipient_id,
            message_text: msg_text,
            created_at,
            client_message_id,
        });
    }

    Ok(messages)
}

/// Reads one already-persisted canonical room message by exact id.
///
/// The P2 room publisher uses this as its only source of projection content:
/// a batch entry supplies a dense position, sender and identity, never body
/// text or a timestamp. Missing, foreign, or mismatched rows are handled by
/// the caller (the canonical room row must already exist before projection).
pub async fn fetch_room_message_by_id(
    session: &Session,
    project_id: &str,
    room_id: &str,
    message_id: Uuid,
) -> Result<Option<DbRoomMessage>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT sender_id, content, created_at, client_message_id \
             FROM affinity.room_messages \
             WHERE project_id = ? AND room_id = ? AND message_id = ?",
            (project_id, room_id, CqlTimeuuid::from(message_id)),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let mut rows = rows_result.rows::<(String, String, CqlTimestamp, Option<Uuid>)>()?;

    let Some(row) = rows.next() else {
        return Ok(None);
    };

    let (sender_id, content, created_at, client_message_id) = row?;
    Ok(Some(DbRoomMessage {
        room_id: room_id.to_string(),
        message_id,
        sender_id,
        content,
        created_at,
        client_message_id,
    }))
}

pub async fn fetch_paginated_room_messages(
    session: &Session,
    project_id: &str,
    room_id: &str,
    cursor: Option<Uuid>,
) -> Result<Vec<DbRoomMessage>, Box<dyn std::error::Error>> {
    // Query 1: Initial fetch (no cursor)
    // Filter by project_id AND room_id
    let query_without_cursor = r#"
        SELECT room_id, message_id, sender_id, content, created_at, client_message_id
        FROM affinity.room_messages 
        WHERE project_id = ? AND room_id = ? 
        ORDER BY message_id DESC 
        LIMIT 50
    "#;

    // Query 2: Pagination fetch (with cursor)
    // Filter by project_id AND room_id AND message_id < cursor
    let query_with_cursor = r#"
        SELECT room_id, message_id, sender_id, content, created_at, client_message_id
        FROM affinity.room_messages 
        WHERE project_id = ? AND room_id = ? AND message_id < ? 
        ORDER BY message_id DESC 
        LIMIT 50
    "#;

    let result = match cursor {
        Some(message_id) => {
            session
                .query_unpaged(
                    query_with_cursor,
                    (project_id, room_id, CqlTimeuuid::from(message_id)),
                )
                .await?
        }
        None => {
            session
                .query_unpaged(query_without_cursor, (project_id, room_id))
                .await?
        }
    };

    let rows_result = result.into_rows_result()?;

    let typed_rows = rows_result.rows::<(
        String,
        CqlTimeuuid,
        String,
        String,
        CqlTimestamp,
        Option<Uuid>,
    )>()?;

    let mut messages = Vec::new();
    for row_result in typed_rows {
        let (rm_id, msg_id, sender_id, content, created_at, client_message_id) = row_result?;
        messages.push(DbRoomMessage {
            room_id: rm_id,
            message_id: Uuid::from(msg_id),
            sender_id,
            content,
            created_at,
            client_message_id,
        });
    }

    Ok(messages)
}

/// Highest number of rows one sync page returns.
///
/// `fetch_messages_after` asks the database for `SYNC_PAGE_LIMIT + 1` rows and
/// reports `has_more` when the extra row exists, so the page size a client sees
/// is unchanged while the truncation stops being silent.
pub const SYNC_PAGE_LIMIT: usize = 200;

/// One sync page: the rows above the cursor, plus whether the database had
/// more rows than the page could hold.
///
/// `has_more` answers "was the LIMIT hit", not "which rows exist". It is the
/// only way a client can tell a complete catch-up from a truncated one; see
/// docs/RELIABILITY_FOUNDATIONS.md §9.
pub struct SyncPage {
    pub messages: Vec<DbMessage>,
    pub has_more: bool,
}

/// Splits the raw rows returned by the sync query into a page plus a truncation
/// flag.
///
/// The query asks for [`SYNC_PAGE_LIMIT`] + 1 rows. Seeing the extra row means
/// at least one more row exists above the cursor, so the page is truncated back
/// to [`SYNC_PAGE_LIMIT`] and `has_more` is set. The visible page size is
/// therefore unchanged from the pre-`has_more` behaviour, and no row is
/// returned twice or dropped inside the page.
///
/// Pure, so the boundary (exactly full vs. one beyond) is unit-testable without
/// a database.
pub fn split_sync_page(mut rows: Vec<DbMessage>) -> SyncPage {
    let has_more = rows.len() > SYNC_PAGE_LIMIT;
    if has_more {
        rows.truncate(SYNC_PAGE_LIMIT);
    }
    SyncPage {
        messages: rows,
        has_more,
    }
}

pub async fn fetch_messages_after(
    session: &Session,
    queries: Arc<Queries>,
    project_id: &str,
    conversation_id: &str,
    after_message_id: Uuid,
) -> Result<SyncPage, Box<dyn std::error::Error>> {
    // OPTIMIZED: We skip the timestamp lookup.
    // We directly query 'message_id > ?' because TimeUUIDs are naturally sortable.

    let res = session
        .execute_unpaged(
            &queries.q_fetch_after_message_id, // Renamed for clarity
            (
                project_id,
                conversation_id,
                CqlTimeuuid::from(after_message_id),
            ),
        )
        .await?;

    let rows_result = res.into_rows_result()?;
    let typed_rows = rows_result.rows::<(
        String,
        CqlTimeuuid,
        String,
        String,
        String,
        CqlTimestamp,
        Option<Uuid>,
    )>()?;

    let mut messages = Vec::new();
    for row_result in typed_rows {
        let (conv_id, msg_id, sender_id, recipient_id, msg_text, created_at, client_message_id) =
            row_result?;
        messages.push(DbMessage {
            conversation_id: conv_id,
            message_id: Uuid::from(msg_id),
            sender_id,
            recipient_id,
            message_text: msg_text,
            created_at,
            client_message_id,
        });
    }

    Ok(split_sync_page(messages))
}

pub async fn write_direct_message(
    session: &Session,
    message: DirectMessage,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Every metadata update is timestamped from the message's own timeuuid, so
    // last-write-wins rejects a replay of an older event and treats a replay of
    // the same event as a no-op. A non-v1 id has no embedded time and therefore
    // cannot order a conversation.
    let write_timestamp = message_write_timestamp(message.message_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "message_id must be a timeuuid",
        )
    })?;

    let mut batch = Batch::new(BatchType::Logged);

    // 1. Insert into direct_messages
    // PK: ((project_id, conversation_id), message_id)
    //
    // `client_message_id` is the request's claim key, stored so a client can
    // reconcile a pending local send with the row it became. It is nullable:
    // rows written before the column existed have none.
    batch.append_statement(
        "INSERT INTO affinity.direct_messages \
        (project_id, conversation_id, message_id, sender_id, recipient_id, message_text, \
         created_at, client_message_id) \
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    );

    // 2. Sender's conversation list.
    //
    // Only the new `last_message_id` cell is written. The old `last_message`
    // column is intentionally left untouched from now on: it carries
    // coordinator-assigned write timestamps, so writing it here would let a
    // delayed replay lower it (newer write timestamp, older value) and no
    // read-side rule could tell that apart from a legitimate value.
    //
    // `UPDATE` is an upsert in CQL, so it also creates the row for a
    // conversation that has no activity row yet. `USING TIMESTAMP` must precede
    // `SET`.
    batch.append_statement(
        "UPDATE affinity.user_conversations USING TIMESTAMP ? \
        SET last_message_id = ? \
        WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
    );

    // 3. Recipient's conversation list (same rules).
    batch.append_statement(
        "UPDATE affinity.user_conversations USING TIMESTAMP ? \
        SET last_message_id = ? \
        WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
    );

    // Durability: default to LocalQuorum so a write is acknowledged only
    // after at least one replica besides the coordinator has it. Dev
    // single-node setups can override with SCYLLA_CONSISTENCY=One.
    batch.set_consistency(crate::utils::write_consistency());

    let message_timeuuid = CqlTimeuuid::from(message.message_id);

    let batch_values = (
        // Statement 1: direct_messages
        (
            &message.project_id,
            &message.conversation_id,
            message_timeuuid,
            &message.sender_id,
            &message.recipient_id,
            &message.message_text,
            message.created_at,
            message.client_message_id,
        ),
        // Statement 2: user_conversations (Sender)
        (
            write_timestamp,
            message_timeuuid,
            &message.project_id,
            &message.sender_id,
            &message.conversation_id,
        ),
        // Statement 3: user_conversations (Recipient)
        (
            write_timestamp,
            message_timeuuid,
            &message.project_id,
            &message.recipient_id,
            &message.conversation_id,
        ),
    );

    session.batch(&batch, batch_values).await?;

    Ok(())
}

/// A participant's durable read cursor.
pub struct ReadCursor {
    pub user_id: String,
    pub through_message_id: Uuid,
    pub through_timestamp: CqlTimestamp,
    pub read_at: CqlTimestamp,
}

/// The endpoints of the message a receipt points at.
pub struct ReadReceiptTarget {
    pub sender_id: String,
    pub recipient_id: String,
    pub created_at: CqlTimestamp,
}

/// True only for an RFC 4122 variant, version 1 (time-based) UUID.
///
/// This is intentionally stricter than `Uuid::get_timestamp().is_some()`:
/// `get_timestamp` also returns a value for v6 and v7, while a CQL `timeuuid`
/// is v1 by definition. Using it alone would let a v6/v7 id into a `timeuuid`
/// column and into the ordering maths.
pub fn is_timeuuid(message_id: Uuid) -> bool {
    message_id.get_variant() == Variant::RFC4122 && message_id.get_version() == Some(Version::Mac)
}

/// Unix seconds plus nanoseconds inside the second, without unchecked casts.
///
/// A v1 timestamp is a 60-bit count of 100ns intervals, so the seconds value
/// cannot overflow an i64 in practice; the checked conversions below are a
/// belt-and-braces guard against a hand-crafted id.
fn unix_parts(message_id: Uuid) -> Option<(i64, u32)> {
    let (seconds, nanos) = message_id.get_timestamp()?.to_unix();
    Some((i64::try_from(seconds).ok()?, nanos))
}

/// Converts a timeuuid's embedded timestamp into the microsecond write
/// timestamp Scylla needs for `USING TIMESTAMP`.
///
/// Returns `None` for identifiers that are not v1: those cannot be ordered as
/// conversation cursors.
pub fn message_write_timestamp(message_id: Uuid) -> Option<i64> {
    if !is_timeuuid(message_id) {
        return None;
    }

    let (seconds, nanos) = unix_parts(message_id)?;
    seconds
        .checked_mul(1_000_000)?
        .checked_add(i64::from(nanos / 1_000))
}

/// Milliseconds since the Unix epoch encoded in a timeuuid.
///
/// Computed straight from the uuid's 100ns timestamp. Going through
/// [`message_write_timestamp`] and dividing would floor to microseconds first
/// and could lose the final millisecond on a boundary.
///
/// Returns `None` for identifiers that are not v1.
pub fn ms_from_timeuuid(message_id: Uuid) -> Option<i64> {
    if !is_timeuuid(message_id) {
        return None;
    }

    let (seconds, nanos) = unix_parts(message_id)?;
    seconds
        .checked_mul(1_000)?
        .checked_add(i64::from(nanos / 1_000_000))
}

/// How far a message event time may lead the server clock.
///
/// A client or caller cannot be trusted with an id whose timestamp is far in
/// the future: writing it would pin the conversation's ordering at a time that
/// has not happened yet, and every real message would then sort behind it.
/// Old times are deliberately allowed, because a legitimate retry or replay
/// carries the original event time.
pub const MAX_EVENT_SKEW_MILLIS: i64 = 5 * 60 * 1_000;

/// Whether a message id's event time is safe to write at `now_ms`.
///
/// Rejects non-v1 ids as well, so a caller cannot bypass the check by
/// supplying a version without a timestamp.
pub fn event_time_within_bounds(message_id: Uuid, now_ms: i64) -> bool {
    match ms_from_timeuuid(message_id) {
        Some(event_ms) => event_ms <= now_ms.saturating_add(MAX_EVENT_SKEW_MILLIS),
        None => false,
    }
}

/// The conversation's last-message time in milliseconds: the later of the two
/// independent stores on the row.
///
/// `last_message` is the pre-existing column. It is **frozen** from this
/// version onwards: it was written with coordinator-assigned write timestamps,
/// so keeping it as a write target would let one straggling replay lower it
/// (newer write timestamp, older value) in a way no reader could detect.
///
/// `last_message_id` is the versioned cell, written with the message's own
/// timeuuid as the write timestamp, so last-write-wins makes it non-decreasing
/// over event time. A tie on the same microsecond is harmless: both candidates
/// then encode the same millisecond, so the visible value is unchanged
/// whichever id the server's deterministic tie-break keeps.
///
/// `max(a frozen constant, a non-decreasing sequence)` is non-decreasing, which
/// is the entire ordering guarantee the read path needs. Rows written before
/// this version have no `last_message_id` and keep their stored value.
///
/// Historical caveat: if a pre-cutover `last_message` value is itself in the
/// future (a bad or hostile write under the old scheme), it pins the fallback
/// until a message's event time passes it. This function does not "repair" it
/// and must not be read as claiming the newest real message; repair is a
/// deliberate data fix, not a read-time invention.
#[cfg(test)]
pub fn effective_last_message(
    last_message: Option<CqlTimestamp>,
    last_message_id: Option<Uuid>,
) -> i64 {
    let frozen = last_message.map(|timestamp| timestamp.0);
    let from_id = last_message_id.and_then(ms_from_timeuuid);

    match (frozen, from_id) {
        (Some(frozen), Some(from_id)) => frozen.max(from_id),
        (Some(frozen), None) => frozen,
        (None, Some(from_id)) => from_id,
        (None, None) => 0,
    }
}

/// Fetches the message a read receipt points at, scoped to its conversation.
pub async fn fetch_read_receipt_target(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    message_id: Uuid,
) -> Result<Option<ReadReceiptTarget>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT sender_id, recipient_id, created_at FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ? AND message_id = ?",
            (project_id, conversation_id, CqlTimeuuid::from(message_id)),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let mut rows = rows_result.rows::<(String, String, CqlTimestamp)>()?;

    match rows.next() {
        Some(row) => {
            let (sender_id, recipient_id, created_at) = row?;
            Ok(Some(ReadReceiptTarget {
                sender_id,
                recipient_id,
                created_at,
            }))
        }
        None => Ok(None),
    }
}

/// Advances a reader's cursor.
///
/// The write is timestamped from the message's own timeuuid, so Scylla's
/// last-write-wins rule keeps the newest cursor: an older or duplicate
/// receipt is a harmless no-op. That makes the update monotonic without a
/// read-modify-write or a lightweight transaction.
pub async fn advance_read_cursor(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    reader_id: &str,
    through_message_id: Uuid,
    through_timestamp: CqlTimestamp,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let write_timestamp = message_write_timestamp(through_message_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "through_message_id must be a timeuuid",
        )
    })?;

    session
        .query_unpaged(
            "INSERT INTO affinity.conversation_read_state \
             (project_id, conversation_id, reader_id, through_message_id, through_timestamp, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) USING TIMESTAMP ?",
            (
                project_id,
                conversation_id,
                reader_id,
                CqlTimeuuid::from(through_message_id),
                through_timestamp,
                CqlTimestamp(chrono::Utc::now().timestamp_millis()),
                write_timestamp,
            ),
        )
        .await?;

    Ok(())
}

/// Returns every participant's durable cursor for a conversation.
///
/// Bounded to ten rows. A healthy conversation has two; the bound keeps a
/// corrupted partition from materializing an unbounded reader set. A caller
/// whose cursor falls outside the bound is withheld by the read path rather
/// than served without target validation.
pub async fn fetch_read_cursors(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
) -> Result<Vec<ReadCursor>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT reader_id, through_message_id, through_timestamp, updated_at \
             FROM affinity.conversation_read_state \
             WHERE project_id = ? AND conversation_id = ? LIMIT 10",
            (project_id, conversation_id),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let rows = rows_result.rows::<(
        String,
        Option<CqlTimeuuid>,
        Option<CqlTimestamp>,
        Option<CqlTimestamp>,
    )>()?;

    let mut cursors = Vec::new();
    for row in rows {
        let (user_id, through_message_id, through_timestamp, read_at) = row?;

        // A row without a cursor means nothing is confirmed read, so skip it.
        if let (Some(through_message_id), Some(through_timestamp)) =
            (through_message_id, through_timestamp)
        {
            cursors.push(ReadCursor {
                user_id,
                through_message_id: Uuid::from(through_message_id),
                through_timestamp,
                read_at: read_at.unwrap_or(through_timestamp),
            });
        }
    }

    Ok(cursors)
}

pub async fn write_room_message(
    session: &Session,
    message: DbRoomMessageEx,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // A `timeuuid` column only accepts a v1 id; reject anything else before
    // the batch is built rather than letting the server reject it opaquely.
    if !is_timeuuid(message.message_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "message_id must be a timeuuid",
        )
        .into());
    }

    // Same ordering contract as a direct message: the room's activity is
    // timestamped from the message's own timeuuid, so a delayed or duplicate
    // room message cannot move `last_activity_id` backwards.
    let write_timestamp = message_write_timestamp(message.message_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "message_id must be a timeuuid",
        )
    })?;

    let mut batch = Batch::new(BatchType::Logged);

    // 1. Insert into room_messages
    // PK: ((project_id, room_id), message_id)
    batch.append_statement(
        "INSERT INTO affinity.room_messages \
        (project_id, room_id, message_id, sender_id, content, created_at, client_message_id) \
        VALUES (?, ?, ?, ?, ?, ?, ?)",
    );

    // 2. Room activity.
    //
    // Only the versioned `last_activity_id` cell is written. The old
    // `last_activity` column is frozen: it carries coordinator-assigned write
    // timestamps, so writing it here would let a straggler lower it. There is
    // no reader today; when a room-list RPC is added it must use
    // `max(frozen last_activity, millis(last_activity_id))`, exactly like
    // conversations.
    //
    // `UPDATE` is an upsert, so it also creates the metadata row for a room
    // that has no activity row yet. `USING TIMESTAMP` must precede `SET`.
    batch.append_statement(
        "UPDATE affinity.project_rooms USING TIMESTAMP ? \
        SET last_activity_id = ? \
        WHERE project_id = ? AND room_id = ?",
    );

    batch.set_consistency(crate::utils::write_consistency());

    let message_timeuuid = CqlTimeuuid::from(message.message_id);

    let batch_values = (
        // Statement 1: room_messages
        (
            &message.project_id,
            &message.room_id,
            message_timeuuid,
            &message.sender_id,
            &message.content,
            message.created_at,
            message.client_message_id,
        ),
        // Statement 2: project_rooms
        (
            write_timestamp,
            message_timeuuid,
            &message.project_id,
            &message.room_id,
        ),
    );

    session.batch(&batch, batch_values).await?;

    Ok(())
}

/// Test-only failpoint: runs after the mapping SELECT misses and before the
/// conditional create. Integration tests install a one-shot hook that inserts a
/// legacy/operator mapping at exactly that point, making the differing-candidate
/// race deterministic.
#[cfg(test)]
pub(crate) type BeforeCreateHook =
    Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

#[cfg(test)]
pub(crate) static BEFORE_CREATE_HOOK: std::sync::Mutex<Option<(String, BeforeCreateHook)>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
async fn run_before_create_hook(project_id: &str) {
    let hook = {
        let mut guard = BEFORE_CREATE_HOOK.lock().expect("failpoint mutex");
        match guard.as_ref() {
            Some((hook_project, _)) if hook_project == project_id => {
                guard.take().map(|(_, hook)| hook)
            }
            // A hook installed for another test's project must not fire here.
            _ => None,
        }
    };
    if let Some(hook) = hook {
        hook().await;
    }
}

#[cfg(not(test))]
async fn run_before_create_hook(_project_id: &str) {}

pub async fn getsert_conversation_id(
    session: &Session,
    project_id: &str,
    user_a: &str,
    user_b: &str,
) -> Result<(String, bool), Box<dyn std::error::Error + Send + Sync>> {
    let (user_id_1, user_id_2) = if user_a < user_b {
        (user_a, user_b)
    } else {
        (user_b, user_a)
    };

    let select_query = r#"
        SELECT conversation_id 
        FROM affinity.dm_lookup 
        WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?
    "#;

    let result = session
        .query_unpaged(select_query, (project_id, user_id_1, user_id_2))
        .await?;

    // A lookup that cannot be decoded is not "no mapping": treating it as one
    // would mint a second id over a malformed row. Fail closed instead.
    let rows_result = result.into_rows_result()?;
    let mut typed_rows = rows_result.rows::<(String,)>()?;

    if let Some(row_result) = typed_rows.next() {
        let (existing_conv_id,) = row_result?;
        // Do NOT insert membership here. An existing row may be a merged
        // legacy conversation; inserting this pair's members before the
        // containment check mutates the shared partition and can revoke
        // another participant's access. Membership is written exactly once
        // when the conversation is created; a conversation that predates
        // the index is repaired by the explicit backfill, not by a read.
        return Ok((existing_conv_id, false));
    }

    let new_conversation_id = deterministic_conversation_id(project_id, user_id_1, user_id_2);

    // Do not silently rekey a pre-index conversation. If either derivation the
    // pair can own already holds messages, minting/rewriting a mapping here
    // would create a second thread or repair data behind the operator's back.
    // Fail closed and leave it for an explicit backfill; this path never
    // rewrites an existing partition.
    //
    // The legacy check covers a pre-index id. The canonical check covers a v2
    // partition whose mapping row was lost: even though the id is
    // deterministic, recreating the row is a repair and is not done on a read.
    // A randomly minted legacy id cannot be discovered from the pair, so that
    // older shape remains a documented backfill gap rather than being guessed
    // at here.
    let legacy_id = legacy_conversation_id(project_id, user_id_1, user_id_2);
    if conversation_has_messages(session, project_id, &legacy_id).await?
        || conversation_has_messages(session, project_id, &new_conversation_id).await?
    {
        return Err(std::io::Error::other(
            "a pre-index conversation exists for this pair; operator backfill required",
        )
        .into());
    }

    // Deterministic failpoint for the differing-candidate race test (test-only;
    // a no-op in production builds).
    run_before_create_hook(project_id).await;

    // Creation-only mapping insert. A plain upsert here would let two racing
    // candidates overwrite each other, and would let a concurrent legacy or
    // operator mapping be replaced. `IF NOT EXISTS` makes the first row win;
    // the loser resolves whatever is stored instead of reminting or rekeying.
    //
    // This is the only new LWT in this branch. Existing message-claim LWTs are
    // unchanged. LocalSerial is correct for this single-datacenter deployment;
    // the write consistency is the configured business consistency (LocalQuorum
    // in production, One in the single-node test suite).
    let mut create = Statement::new(
        "INSERT INTO affinity.dm_lookup \
         (project_id, user_id_1, user_id_2, conversation_id, created_at) \
         VALUES (?, ?, ?, ?, toTimestamp(now())) IF NOT EXISTS"
            .to_string(),
    );
    create.set_consistency(crate::utils::write_consistency());
    create.set_serial_consistency(Some(SerialConsistency::LocalSerial));

    let result = session
        .query_unpaged(
            create,
            (project_id, user_id_1, user_id_2, &new_conversation_id),
        )
        .await?;

    // Read `[applied]` and ignore whatever columns follow it: ScyllaDB sends
    // `[applied]` plus the existing row, Cassandra sends only `[applied]`.
    // A decode failure is not "not applied"; fail closed rather than falling
    // back to an upsert.
    let rows = result.into_rows_result()?;
    let row = rows.first_row::<Row>()?;
    let applied = match row.columns.first() {
        Some(Some(CqlValue::Boolean(applied))) => *applied,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unexpected conditional-insert result: {other:?}"),
            )
            .into());
        }
    };

    if applied {
        insert_conversation_members(
            session,
            project_id,
            &new_conversation_id,
            user_id_1,
            user_id_2,
        )
        .await?;
        return Ok((new_conversation_id, true));
    }

    // Lost the conditional insert. The stored mapping is authoritative; it may
    // be the same v2 candidate (another same-pair writer) or a legacy/operator
    // id inserted between our SELECT and the LWT. Never overwrite it.
    let stored = fetch_dm_lookup_for_pair(session, project_id, user_id_1, user_id_2)
        .await?
        .ok_or_else(|| {
            std::io::Error::other(
                "conditional mapping insert was not applied but no stored mapping is readable",
            )
        })?;
    Ok((stored.conversation_id, false))
}

/// Records both participants for a conversation.
///
/// Writing these rows is what makes the read path's authorization check
/// possible: without them there is no way to answer "does this caller belong
/// to this conversation" from a conversation id alone.
async fn insert_conversation_members(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    user_a: &str,
    user_b: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut batch = Batch::new(BatchType::Unlogged);

    batch.append_statement(
        "INSERT INTO affinity.conversation_members (project_id, conversation_id, user_id) \
         VALUES (?, ?, ?)",
    );
    batch.append_statement(
        "INSERT INTO affinity.conversation_members (project_id, conversation_id, user_id) \
         VALUES (?, ?, ?)",
    );

    let values = (
        (project_id, conversation_id, user_a),
        (project_id, conversation_id, user_b),
    );

    session.batch(&batch, values).await?;

    Ok(())
}

/// Returns the recorded participants for a conversation.
///
/// Bounded to three rows. `user_id` is the clustering key, so three rows prove
/// "at least three" and exactly two rows prove exactly two; a larger
/// partition can never make a three-member set look like a pair. This avoids
/// materializing an unbounded corrupted partition just to count it. The query
/// uses the session's default consistency (the same as the other point reads);
/// in production that is the configured write consistency, and the test suite
/// runs at `One`.
pub async fn fetch_conversation_members(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT user_id FROM affinity.conversation_members \
             WHERE project_id = ? AND conversation_id = ? LIMIT 3",
            (project_id, conversation_id),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let rows = rows_result.rows::<(String,)>()?;

    let mut members = Vec::new();
    for row in rows {
        members.push(row?.0);
    }

    Ok(members)
}

/// Pure helper, split out so the authorization rule is unit-testable without a
/// database.
pub fn membership_contains(members: &[String], user_id: &str) -> bool {
    members.iter().any(|member| member == user_id)
}

/// Result of looking up a caller against a conversation's member index.
///
/// `Unknown` is distinct from `Other`: an empty index means the membership
/// rows do not exist yet (a first message can be visible before its write has
/// created them, or a legacy conversation has not been backfilled), whereas a
/// non-empty index that lacks the caller is a real authorization failure.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Membership {
    Unknown,
    Participant,
    Other,
}

/// Classifies the caller against `conversation_members` **and** the exact-pair
/// reverse mapping. `Participant` therefore means "provably one of the two
/// owners of this id", not merely "a row exists in the shared partition".
///
/// The `Participant` variant also carries the other owner, so callers that
/// inspect a message row (read receipts) can require that the row's parties are
/// exactly this pair instead of merely containing the reader.
pub async fn conversation_membership_pair(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    user_id: &str,
) -> Result<(Membership, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let members = fetch_conversation_members(session, project_id, conversation_id).await?;
    match classify_membership(&members, user_id) {
        Membership::Participant => {
            // A member set with more than two rows, or a pair that maps to a
            // different id, is not a legitimate conversation for this caller.
            let (verdict, other) =
                verify_conversation_pair(session, project_id, conversation_id, user_id).await?;
            if verdict.is_exact() {
                Ok((Membership::Participant, other))
            } else {
                tracing::warn!(
                    project_id,
                    conversation_id,
                    user_id,
                    ?verdict,
                    "conversation membership is not an exact pair"
                );
                Ok((Membership::Other, None))
            }
        }
        other => Ok((other, None)),
    }
}

/// Classification-only wrapper for callers that do not need the peer id.
#[cfg(test)]
pub async fn conversation_membership(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    user_id: &str,
) -> Result<Membership, Box<dyn std::error::Error + Send + Sync>> {
    Ok(
        conversation_membership_pair(session, project_id, conversation_id, user_id)
            .await?
            .0,
    )
}

/// Pure classification, split out so the three-state rule is unit-testable.
pub fn classify_membership(members: &[String], user_id: &str) -> Membership {
    if members.is_empty() {
        return Membership::Unknown;
    }

    if membership_contains(members, user_id) {
        Membership::Participant
    } else {
        Membership::Other
    }
}

/// Whether a conversation partition already holds at least one message.
///
/// Used only on the mint path, to refuse rekeying a pre-index legacy
/// conversation. One bounded point read on an existing primary key; no scan,
/// no `ALLOW FILTERING`.
async fn conversation_has_messages(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .query_unpaged(
            "SELECT message_id FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ? LIMIT 1",
            (project_id, conversation_id),
        )
        .await?;
    let rows = result.into_rows_result()?;
    let mut rows = rows.rows::<(CqlTimeuuid,)>()?;
    Ok(rows.next().is_some())
}

/// Derives a conversation id from the (already sorted) user pair instead of a
/// random UUID. Two callers racing between the SELECT and the INSERT for the
/// same pair always converge on the same id, so a conversation can never be
/// split across differently-id'd rows. Existing rows created with random ids
/// are still returned by the SELECT, keeping them consistent.
///
/// The derivation is the unambiguous v2 encoding (length-prefixed components
/// under a separate namespace). The legacy `project|user1|user2` form is kept
/// only in [`crate::conversation_isolation`] for classifying stored ids; it is
/// unsafe to mint with because `|` is a legal id character and aliases
/// distinct participant pairs onto one thread.
fn deterministic_conversation_id(project_id: &str, user_id_1: &str, user_id_2: &str) -> String {
    mint_conversation_id(project_id, user_id_1, user_id_2)
}

/// Reads the stored mapping for an exact participant pair, if any.
pub async fn fetch_dm_lookup_for_pair(
    session: &Session,
    project_id: &str,
    user_a: &str,
    user_b: &str,
) -> Result<Option<StoredPair>, Box<dyn std::error::Error + Send + Sync>> {
    let (user_id_1, user_id_2) = canonical_pair(user_a, user_b);
    let result = session
        .query_unpaged(
            "SELECT user_id_1, user_id_2, conversation_id \
             FROM affinity.dm_lookup \
             WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?",
            (project_id, user_id_1, user_id_2),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let mut rows = rows_result.rows::<(String, String, String)>()?;

    match rows.next() {
        Some(row) => {
            let (user_id_1, user_id_2, conversation_id) = row?;
            Ok(Some(StoredPair {
                user_id_1,
                user_id_2,
                conversation_id,
            }))
        }
        None => Ok(None),
    }
}

/// Containment check for a conversation id presented by a caller.
///
/// The legacy id is not trusted on its own: the caller must be one of exactly
/// two recorded members and the exact pair must map back to the presented id.
/// This refuses a merged legacy conversation (three or four members) even for
/// a caller who legitimately owns one of the merged pairs, and it refuses an
/// id that no pair maps to. Read paths, write paths and the conversation list
/// all share this rule.
pub async fn verify_conversation_pair(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    caller_user_id: &str,
) -> Result<(PairVerdict, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let members = fetch_conversation_members(session, project_id, conversation_id).await?;
    let mut unique = members.clone();
    unique.sort();
    unique.dedup();

    // Fail before the extra lookup when the member set cannot possibly be one
    // pair; the pure function owns the exact verdict.
    if unique.len() != 2 || !unique.iter().any(|member| member == caller_user_id) {
        return Ok((
            verify_pair_mapping(project_id, &members, caller_user_id, None, conversation_id),
            None,
        ));
    }

    let other = unique
        .iter()
        .find(|member| *member != caller_user_id)
        .expect("two unique members and the caller is one of them")
        .clone();

    let mapping = fetch_dm_lookup_for_pair(session, project_id, caller_user_id, &other).await?;
    let verdict = verify_pair_mapping(
        project_id,
        &members,
        caller_user_id,
        mapping.as_ref(),
        conversation_id,
    );
    Ok((verdict, Some(other)))
}

// --- Message identity claims -------------------------------------------------

/// `kind` discriminator stored in `message_identity`.
pub const KIND_DIRECT: i8 = 1;
/// `kind` discriminator stored in `message_identity`.
pub const KIND_ROOM: i8 = 2;

/// The exact claim scope. This tuple is the table's primary key: the scope is
/// never hashed, so two different scopes cannot alias through a digest.
pub struct ClaimScope<'a> {
    pub project_id: &'a str,
    pub sender_id: &'a str,
    pub kind: i8,
    pub destination_id: &'a str,
    pub client_message_id: Uuid,
}

/// The canonical identity of a claimed message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ClaimedIdentity {
    pub message_id: Uuid,
    pub created_at: CqlTimestamp,
    pub payload_fingerprint: [u8; 32],
}

/// Whether this call inserted the claim or read back an existing one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClaimOutcome {
    Created(ClaimedIdentity),
    Existing(ClaimedIdentity),
}

/// Why a claim could not be completed. Backend errors stay boxed so the
/// handler can classify them with the same rules as every other query.
pub enum ClaimError {
    /// The scope exists with a different payload fingerprint.
    Conflict,
    /// The claim was written but cannot be read back yet (transient).
    NotVisible,
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl std::fmt::Debug for ClaimError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimError::Conflict => formatter.write_str("ClaimError::Conflict"),
            ClaimError::NotVisible => formatter.write_str("ClaimError::NotVisible"),
            ClaimError::Backend(error) => write!(formatter, "ClaimError::Backend({error})"),
        }
    }
}

/// Domain-separated, length-prefixed SHA-256 of the claim payload.
///
/// Length prefixes make the framing unambiguous, so the delimiter-collision
/// class that affects `format!`-joined keys cannot reappear here: `("a|b","c")`
/// and `("a","b|c")` hash differently. The scope is bound into the digest as
/// well, so a fingerprint is only ever valid for the identity it was made for.
pub fn payload_fingerprint(scope: &ClaimScope<'_>, content: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"peroxo.message-identity.v1");

    for field in [
        scope.project_id.as_bytes(),
        scope.sender_id.as_bytes(),
        scope.destination_id.as_bytes(),
        content.as_bytes(),
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }

    hasher.update([scope.kind as u8]);
    hasher.update(scope.client_message_id.as_bytes());

    hasher.finalize().into()
}

/// Process-unique v1 node id, with no extra configuration.
///
/// Same shape as the gateway's `uuid_util::NODE_ID`: hostname, pid and a
/// time-based salt, with the multicast bit set so it can never collide with a
/// real MAC address. The gateway and chat-service therefore use distinct node
/// id spaces while both mint v1 ids.
fn node_id() -> [u8; 6] {
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::OnceLock;

    static NODE_ID: OnceLock<[u8; 6]> = OnceLock::new();

    *NODE_ID.get_or_init(|| {
        let mut hasher = DefaultHasher::new();
        std::env::var("HOSTNAME")
            .unwrap_or_default()
            .hash(&mut hasher);
        std::process::id().hash(&mut hasher);
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or_default()
            .hash(&mut hasher);

        let hash = hasher.finish();
        let mut node = [0u8; 6];
        node.copy_from_slice(&hash.to_be_bytes()[2..]);
        node[0] |= 0x01; // multicast bit: distinct from real MAC addresses
        node
    })
}

/// Reads the canonical identity for a scope, if it exists.
pub async fn lookup_claim(
    session: &Session,
    queries: &crate::Queries,
    scope: &ClaimScope<'_>,
) -> Result<Option<ClaimedIdentity>, Box<dyn std::error::Error + Send + Sync>> {
    let result = session
        .execute_unpaged(
            &queries.q_lookup_claim,
            (
                scope.project_id,
                scope.sender_id,
                scope.kind,
                scope.destination_id,
                scope.client_message_id,
            ),
        )
        .await?;

    let rows_result = result.into_rows_result()?;
    let mut rows = rows_result.rows::<(CqlTimeuuid, CqlTimestamp, Vec<u8>)>()?;

    let Some(row) = rows.next() else {
        return Ok(None);
    };

    let (message_id, created_at, fingerprint) = row?;
    let payload_fingerprint: [u8; 32] = fingerprint.try_into().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stored payload fingerprint is not 32 bytes",
        )
    })?;

    Ok(Some(ClaimedIdentity {
        message_id: Uuid::from(message_id),
        created_at,
        payload_fingerprint,
    }))
}

/// Claims the canonical identity for a message, or reads back the existing one.
///
/// The write is an `INSERT ... IF NOT EXISTS`, so at most one concurrent
/// caller creates the row; the rest converge on its value. The claim result
/// shape depends on the database (ScyllaDB returns `[applied]` plus the row's
/// columns, Cassandra only `[applied]`), so the authoritative row is read back
/// with a separate lookup instead of decoding a dynamic row. That costs a
/// second round trip and buys portable, typed correctness.
///
/// `created` is true only for the caller whose insert won. A loser still gets
/// the canonical identity, which is what lets a caller retry an unfinished
/// write without minting a second message.
pub async fn claim_message_identity(
    session: &Session,
    queries: &crate::Queries,
    scope: &ClaimScope<'_>,
    content: &str,
) -> Result<ClaimOutcome, ClaimError> {
    let fingerprint = payload_fingerprint(scope, content);

    let message_id = Uuid::now_v1(&node_id());
    let created_at = CqlTimestamp(
        ms_from_timeuuid(message_id).expect("a freshly generated v1 uuid has a timestamp"),
    );

    session
        .execute_unpaged(
            &queries.q_claim_identity,
            (
                scope.project_id,
                scope.sender_id,
                scope.kind,
                scope.destination_id,
                scope.client_message_id,
                CqlTimeuuid::from(message_id),
                created_at,
                fingerprint.as_slice(),
            ),
        )
        .await
        .map_err(|error| ClaimError::Backend(Box::new(error)))?;

    let stored = lookup_claim(session, queries, scope)
        .await
        .map_err(ClaimError::Backend)?
        .ok_or(ClaimError::NotVisible)?;

    // The stored id equals ours only when our insert was the one that applied.
    if stored.message_id == message_id && stored.created_at == created_at {
        return Ok(ClaimOutcome::Created(ClaimedIdentity {
            message_id,
            created_at,
            payload_fingerprint: fingerprint,
        }));
    }

    if stored.payload_fingerprint != fingerprint {
        return Err(ClaimError::Conflict);
    }

    Ok(ClaimOutcome::Existing(stored))
}

/// A canonical identity supplied by an enrolled authority for create-or-verify.
///
/// Unlike [`claim_message_identity`], the server does not mint this id: it must
/// be an RFC 4122 v1 UUID whose embedded milliseconds equal `timestamp`, and
/// `payload_fingerprint` must be the production-exact digest of the exact scope
/// and content.
pub struct SuppliedIdentity<'a> {
    pub message_id: Uuid,
    pub timestamp: i64,
    pub payload_fingerprint: &'a [u8],
}

/// Why a supplied canonical identity could not be created or verified.
pub enum MirrorClaimError {
    /// The supplied id is not a v1 UUID, or its embedded time is not the
    /// supplied timestamp.
    InvalidIdentity,
    /// The supplied fingerprint is not the server's content-bound digest.
    FingerprintMismatch,
    /// The exact scope is already bound to a different id, timestamp, or
    /// fingerprint. This is a hard integrity conflict: never overwrite,
    /// round, or remap either side.
    Conflict,
    /// The conditional insert applied but the row cannot be read back yet.
    NotVisible,
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl std::fmt::Debug for MirrorClaimError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MirrorClaimError::InvalidIdentity => {
                formatter.write_str("MirrorClaimError::InvalidIdentity")
            }
            MirrorClaimError::FingerprintMismatch => {
                formatter.write_str("MirrorClaimError::FingerprintMismatch")
            }
            MirrorClaimError::Conflict => formatter.write_str("MirrorClaimError::Conflict"),
            MirrorClaimError::NotVisible => formatter.write_str("MirrorClaimError::NotVisible"),
            MirrorClaimError::Backend(error) => {
                write!(formatter, "MirrorClaimError::Backend({error})")
            }
        }
    }
}

/// Creates or verifies a canonical identity supplied by an enrolled authority.
///
/// This reuses the existing claim LWT (`q_claim_identity`, `LocalSerial`) and
/// typed lookup. The conditional insert supplies the authority's id instead of
/// minting one, so the write still has exactly one winner. The read-back then
/// proves the stored row is the supplied identity; any difference is
/// [`MirrorClaimError::Conflict`], never a remap onto the stored value.
pub async fn mirror_claim_identity(
    session: &Session,
    queries: &crate::Queries,
    scope: &ClaimScope<'_>,
    supplied: SuppliedIdentity<'_>,
    content: &str,
) -> Result<ClaimOutcome, MirrorClaimError> {
    if !is_timeuuid(supplied.message_id) {
        return Err(MirrorClaimError::InvalidIdentity);
    }

    let Some(event_ms) = ms_from_timeuuid(supplied.message_id) else {
        return Err(MirrorClaimError::InvalidIdentity);
    };

    if event_ms != supplied.timestamp {
        return Err(MirrorClaimError::InvalidIdentity);
    }

    let fingerprint = payload_fingerprint(scope, content);
    if supplied.payload_fingerprint != fingerprint.as_slice() {
        return Err(MirrorClaimError::FingerprintMismatch);
    }

    // The stored timestamp is derived from the id, not taken from the request,
    // even though the equality check above makes the two identical. That keeps
    // the canonical binding a function of the canonical id alone.
    let created_at = CqlTimestamp(event_ms);

    let result = session
        .execute_unpaged(
            &queries.q_claim_identity,
            (
                scope.project_id,
                scope.sender_id,
                scope.kind,
                scope.destination_id,
                scope.client_message_id,
                CqlTimeuuid::from(supplied.message_id),
                created_at,
                fingerprint.as_slice(),
            ),
        )
        .await
        .map_err(|error| MirrorClaimError::Backend(Box::new(error)))?;

    // `[applied]` is the one-winner decision. ScyllaDB sends `[applied]` plus
    // the existing row; Cassandra sends only `[applied]`. The authoritative row
    // is still read back separately below, so only the Boolean is decoded here.
    let rows = result
        .into_rows_result()
        .map_err(|error| MirrorClaimError::Backend(Box::new(error)))?;
    let row = rows
        .first_row::<Row>()
        .map_err(|error| MirrorClaimError::Backend(Box::new(error)))?;
    let applied = match row.columns.first() {
        Some(Some(CqlValue::Boolean(applied))) => *applied,
        other => {
            return Err(MirrorClaimError::Backend(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unexpected conditional-insert result: {other:?}"),
            ))));
        }
    };

    let stored = lookup_claim(session, queries, scope)
        .await
        .map_err(MirrorClaimError::Backend)?
        .ok_or(MirrorClaimError::NotVisible)?;

    if stored.message_id != supplied.message_id
        || stored.created_at.0 != event_ms
        || stored.payload_fingerprint != fingerprint
    {
        return Err(MirrorClaimError::Conflict);
    }

    if applied {
        Ok(ClaimOutcome::Created(stored))
    } else {
        Ok(ClaimOutcome::Existing(stored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::ContextV1;
    use uuid::v1::Timestamp;

    /// A v1 uuid whose embedded timestamp is exactly `millis`.
    fn timeuuid_at(millis: i64) -> Uuid {
        let context = ContextV1::new(0);
        let seconds = (millis / 1_000) as u64;
        let nanos = ((millis % 1_000) * 1_000_000) as u32;
        let timestamp = Timestamp::from_unix(&context, seconds, nanos);
        Uuid::new_v1(timestamp, &[1, 2, 3, 4, 5, 6])
    }

    fn page_row(index: usize) -> DbMessage {
        DbMessage {
            conversation_id: "conversation".to_string(),
            message_id: timeuuid_at(1_700_000_000_000 + index as i64),
            sender_id: "alice".to_string(),
            recipient_id: "bob".to_string(),
            message_text: format!("message {index}"),
            created_at: CqlTimestamp(1_700_000_000_000),
            client_message_id: None,
        }
    }

    #[test]
    fn sync_page_reports_has_more_only_when_the_limit_was_hit() {
        // The query asks for `SYNC_PAGE_LIMIT + 1` rows. Exactly a full page
        // does not prove there is another row.
        let full = split_sync_page((0..SYNC_PAGE_LIMIT).map(page_row).collect());
        assert_eq!(full.messages.len(), SYNC_PAGE_LIMIT);
        assert!(
            !full.has_more,
            "a page that exactly filled must not claim more"
        );

        // One beyond the limit is the proof, and the extra row must not leak
        // into the page.
        let truncated = split_sync_page((0..=SYNC_PAGE_LIMIT).map(page_row).collect());
        assert_eq!(truncated.messages.len(), SYNC_PAGE_LIMIT);
        assert!(truncated.has_more);
        // Order is preserved: the first row of the requested window stays
        // first, so the next page starts after the last returned id.
        assert_eq!(truncated.messages[0].message_id, page_row(0).message_id);
        assert_eq!(
            truncated.messages[SYNC_PAGE_LIMIT - 1].message_id,
            page_row(SYNC_PAGE_LIMIT - 1).message_id
        );

        // Fewer rows than the limit is an empty `has_more`, and an empty result
        // is a caught-up conversation, not a truncation.
        let short = split_sync_page((0..3).map(page_row).collect());
        assert!(!short.has_more);
        assert_eq!(short.messages.len(), 3);

        let empty = split_sync_page(Vec::new());
        assert!(empty.messages.is_empty());
        assert!(!empty.has_more);
    }

    #[test]
    fn conversation_id_is_deterministic() {
        let first = deterministic_conversation_id("proj", "alice", "bob");
        let second = deterministic_conversation_id("proj", "alice", "bob");
        assert_eq!(first, second);
        assert!(Uuid::parse_str(&first).is_ok());
    }

    #[test]
    fn conversation_id_is_scoped_to_project() {
        let a = deterministic_conversation_id("project-a", "alice", "bob");
        let b = deterministic_conversation_id("project-b", "alice", "bob");
        assert_ne!(a, b);
    }

    #[test]
    fn membership_requires_an_exact_match() {
        let members = vec!["alice".to_string(), "bob".to_string()];

        assert!(membership_contains(&members, "alice"));
        assert!(membership_contains(&members, "bob"));
        assert!(!membership_contains(&members, "carol"));
        assert!(!membership_contains(&members, ""));
        assert!(!membership_contains(&[], "alice"));
    }

    #[test]
    fn membership_classification_distinguishes_pending_from_denied() {
        let members = vec!["alice".to_string(), "bob".to_string()];

        assert_eq!(
            classify_membership(&members, "alice"),
            Membership::Participant
        );
        assert_eq!(
            classify_membership(&members, "bob"),
            Membership::Participant
        );
        // A non-empty index that lacks the caller is a real denial.
        assert_eq!(classify_membership(&members, "carol"), Membership::Other);
        // An empty index means the rows do not exist yet: pending, not denied.
        assert_eq!(classify_membership(&[], "alice"), Membership::Unknown);
    }

    #[test]
    fn cursor_write_timestamps_follow_message_order() {
        let node = [1, 2, 3, 4, 5, 6];
        let first = Uuid::now_v1(&node);

        std::thread::sleep(std::time::Duration::from_millis(2));

        let second = Uuid::now_v1(&node);

        let first_ts = message_write_timestamp(first).expect("v1 uuid has a timestamp");
        let second_ts = message_write_timestamp(second).expect("v1 uuid has a timestamp");

        // Ordering by write timestamp is what keeps the cursor monotonic; the
        // byte order of a v1 uuid is not the same thing as its time order.
        assert!(
            second_ts > first_ts,
            "later message must produce a later write timestamp"
        );

        // The conversion must be Unix-epoch microseconds, not 100ns since
        // 1582 (the uuid epoch), or Scylla would store timestamps ~390 years
        // in the future.
        let now_micros = chrono::Utc::now().timestamp_micros();
        assert!(
            (now_micros - second_ts).abs() < 5_000_000,
            "write timestamp must be Unix epoch microseconds"
        );
    }

    #[test]
    fn non_time_uuids_cannot_be_read_cursors() {
        assert!(message_write_timestamp(Uuid::new_v4()).is_none());
    }

    #[test]
    fn only_rfc4122_v1_ids_are_timeuuids() {
        let node = [1, 2, 3, 4, 5, 6];

        assert!(is_timeuuid(Uuid::now_v1(&node)));

        // Nil has version 0 and the NCS variant.
        assert!(!is_timeuuid(Uuid::nil()));

        // v4 has no timestamp at all.
        assert!(!is_timeuuid(Uuid::new_v4()));

        // v6 and v7 *do* carry a timestamp, so `get_timestamp().is_some()` is
        // not enough. They are still not CQL timeuuids.
        let v6 = Uuid::now_v6(&node);
        let v7 = Uuid::now_v7();
        assert!(v6.get_timestamp().is_some());
        assert!(v7.get_timestamp().is_some());
        assert!(!is_timeuuid(v6));
        assert!(!is_timeuuid(v7));
        assert!(message_write_timestamp(v6).is_none());
        assert!(message_write_timestamp(v7).is_none());
        assert!(ms_from_timeuuid(v6).is_none());
        assert!(ms_from_timeuuid(v7).is_none());

        // A v1-shaped uuid with a non-RFC4122 variant is also rejected: the
        // variant byte is what CQL's timeuuid comparator keys off.
        let mut bytes = *Uuid::now_v1(&node).as_bytes();
        bytes[8] = 0x00; // NCS variant
        assert!(!is_timeuuid(Uuid::from_bytes(bytes)));
    }

    #[test]
    fn ms_from_timeuuid_agrees_with_micro_flooring() {
        for millis in [0, 1, 1_700_000_000_123, 2_000_000_000_000] {
            let id = timeuuid_at(millis);

            assert_eq!(ms_from_timeuuid(id), Some(millis));
            assert_eq!(
                ms_from_timeuuid(id),
                message_write_timestamp(id).map(|micros| micros / 1_000)
            );
        }
    }

    #[test]
    fn non_time_uuids_have_no_millis() {
        assert!(ms_from_timeuuid(Uuid::new_v4()).is_none());
        assert!(ms_from_timeuuid(Uuid::nil()).is_none());
    }

    #[test]
    fn effective_last_message_prefers_the_later_source() {
        // A newer event id wins over an older frozen value.
        assert_eq!(
            effective_last_message(Some(CqlTimestamp(1_000)), Some(timeuuid_at(2_000))),
            2_000
        );

        // A frozen value newer than the id's event time must be kept: it is
        // the only evidence of that later message until the next one arrives.
        assert_eq!(
            effective_last_message(Some(CqlTimestamp(5_000)), Some(timeuuid_at(2_000))),
            5_000
        );
    }

    #[test]
    fn effective_last_message_handles_legacy_and_new_rows() {
        // Legacy row written before this version: only `last_message`.
        assert_eq!(
            effective_last_message(Some(CqlTimestamp(1_234)), None),
            1_234
        );

        // Row created after this version: only `last_message_id`.
        let id_only = effective_last_message(None, Some(timeuuid_at(7_000)));
        assert_eq!(id_only, 7_000);

        // Defensive: neither cell present.
        assert_eq!(effective_last_message(None, None), 0);
    }

    #[test]
    fn frozen_legacy_value_and_monotone_ids_never_regress() {
        // The old column is frozen at 5_000 ms. Later writes only move
        // `last_message_id`, and last-write-wins drops a straggler whose event
        // time is below the stored cell's timestamp.
        let frozen = Some(CqlTimestamp(5_000));
        let arrivals = [1_000_i64, 3_000, 2_000, 7_000, 6_000, 9_000, 8_000];

        let mut stored: Option<i64> = None;
        let mut previous = i64::MIN;

        for millis in arrivals {
            if stored.is_none_or(|current| millis >= current) {
                stored = Some(millis);
            }

            let effective = effective_last_message(frozen, stored.map(timeuuid_at));

            assert!(
                effective >= previous,
                "last_message regressed from {previous} to {effective} at {millis}"
            );
            previous = effective;
        }

        assert_eq!(previous, 9_000);
    }

    #[test]
    fn same_microsecond_tie_cannot_change_the_reported_millisecond() {
        // Two events inside one microsecond share the same millisecond, so a
        // tie in the cell write timestamp is invisible to readers regardless
        // of which id the server's deterministic tie-break keeps.
        let base_millis = 1_700_000_000_000_i64;
        let first = timeuuid_at(base_millis + 10);
        let second = first.as_u128() + 1; // same embedded timestamp, different bytes

        let second = Uuid::from_u128(second);
        // `from_u128` preserves the v1 timestamp bits, so both encode the same
        // millisecond even though the values differ.
        assert_eq!(ms_from_timeuuid(first), ms_from_timeuuid(second));
    }

    #[test]
    fn write_timestamp_rejects_non_time_uuids() {
        // `write_direct_message` refuses to build a batch without an ordering
        // key, rather than writing a conversation cell it cannot order.
        assert!(message_write_timestamp(Uuid::new_v4()).is_none());
        assert!(message_write_timestamp(Uuid::nil()).is_none());
    }

    #[test]
    fn event_time_bounds_reject_the_far_future_but_allow_replays() {
        let now = 1_700_000_000_000_i64;

        assert!(event_time_within_bounds(timeuuid_at(now), now));
        // A past replay is a legitimate retry, not a poison.
        assert!(event_time_within_bounds(timeuuid_at(now - 86_400_000), now));
        // Exactly at the skew limit is still accepted.
        assert!(event_time_within_bounds(
            timeuuid_at(now + MAX_EVENT_SKEW_MILLIS),
            now
        ));
        // One millisecond beyond it is not.
        assert!(!event_time_within_bounds(
            timeuuid_at(now + MAX_EVENT_SKEW_MILLIS + 1),
            now
        ));
        // Non-v1 ids cannot be checked and are rejected.
        assert!(!event_time_within_bounds(Uuid::new_v4(), now));
    }

    fn claim_scope<'a>(
        project: &'a str,
        sender: &'a str,
        destination: &'a str,
        client_message_id: Uuid,
    ) -> ClaimScope<'a> {
        ClaimScope {
            project_id: project,
            sender_id: sender,
            kind: KIND_DIRECT,
            destination_id: destination,
            client_message_id,
        }
    }

    #[test]
    fn payload_fingerprint_binds_every_scope_field() {
        let client = Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0);
        let base = claim_scope("project", "alice", "bob", client);
        let baseline = payload_fingerprint(&base, "hello");

        assert_eq!(baseline, payload_fingerprint(&base, "hello"));
        assert_ne!(baseline, payload_fingerprint(&base, "hello!"));

        // Every scope component changes the digest.
        let other_client = Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def1);
        assert_ne!(
            baseline,
            payload_fingerprint(
                &claim_scope("project", "alice", "bob", other_client),
                "hello"
            )
        );
        assert_ne!(
            baseline,
            payload_fingerprint(&claim_scope("other", "alice", "bob", client), "hello")
        );
        assert_ne!(
            baseline,
            payload_fingerprint(&claim_scope("project", "carol", "bob", client), "hello")
        );
        assert_ne!(
            baseline,
            payload_fingerprint(&claim_scope("project", "alice", "carol", client), "hello")
        );

        let mut room = claim_scope("project", "alice", "bob", client);
        room.kind = KIND_ROOM;
        assert_ne!(baseline, payload_fingerprint(&room, "hello"));
    }

    #[test]
    fn payload_fingerprint_framing_cannot_be_aliased_by_delimiters() {
        // The delimiter-collision class that affects `format!`-joined keys
        // must not reappear in the hash framing.
        let client = Uuid::from_u128(7);
        let first = claim_scope("a|b", "c", "d", client);
        let second = claim_scope("a", "b|c", "d", client);

        assert_ne!(
            payload_fingerprint(&first, "content"),
            payload_fingerprint(&second, "content")
        );

        let joined_first = claim_scope("a", "b", "c|d", client);
        let joined_second = claim_scope("a", "b|c", "d", client);
        assert_ne!(
            payload_fingerprint(&joined_first, "content"),
            payload_fingerprint(&joined_second, "content")
        );
    }
}

// pub fn create_dm(
//     sender_id: i32,
//     recipient_id: i32,
//     message_text: String,
//     message_id: &str,
//     timestamp: i64,
// ) -> Result<DirectMessage, Box<dyn std::error::Error>> {
//     // Sort user IDs to ensure consistent conversation_id format
//     let (first_id, second_id) = if sender_id < recipient_id {
//         (sender_id, recipient_id)
//     } else {
//         (recipient_id, sender_id)
//     };

//     let conversation_id = format!("{}_{}", first_id, second_id);

//     let message_id = match Uuid::parse_str(message_id) {
//         Ok(uuid) => uuid,
//         Err(e) => return Err(Box::new(e)),
//     };

//     // Think about possibility of managing timestamps in a more efficient way
//     let created_at = CqlTimestamp(timestamp);

//     Ok(DirectMessage {
//         conversation_id,
//         message_id,
//         sender_id,
//         recipient_id,
//         message_text,
//         created_at,
//     })
// }
