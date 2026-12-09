use std::sync::Arc;

use scylla::client::session::Session;
use tonic::{Request, Response, Status};

use crate::chat_service::CheckMirrorAuthorityRequest;
use crate::chat_service::CheckMirrorAuthorityResponse;
use crate::chat_service::ClaimMessageIdentityRequest;
use crate::chat_service::ClaimMessageIdentityResponse;
use crate::chat_service::GetPaginatedMessagesRequest;
use crate::chat_service::GetPaginatedMessagesResponse;
use crate::chat_service::GetPaginatedRoomMessagesRequest;
use crate::chat_service::GetPaginatedRoomMessagesResponse;
use crate::chat_service::GetSertConversationRequest;
use crate::chat_service::GetSertConversationResponse;
use crate::chat_service::MarkConversationReadRequest;
use crate::chat_service::MarkConversationReadResponse;
use crate::chat_service::MessageKind;
use crate::chat_service::MirrorClaimIdentityRequest;
use crate::chat_service::MirrorClaimIdentityResponse;
use crate::chat_service::PublishDirectSyncRequest;
use crate::chat_service::PublishDirectSyncResponse;
use crate::chat_service::PublishRoomSyncRequest;
use crate::chat_service::PublishRoomSyncResponse;
use crate::chat_service::ReadCursor as ProtoReadCursor;
use crate::chat_service::ReadDirectSyncRequest;
use crate::chat_service::ReadDirectSyncResponse;
use crate::chat_service::ReadRoomSyncRequest;
use crate::chat_service::ReadRoomSyncResponse;
use crate::chat_service::RoomMessage;
use crate::chat_service::SyncMessagesRequest;
use crate::chat_service::SyncMessagesResponse;
use crate::chat_service::ValidateReadReceiptRequest;
use crate::chat_service::ValidateReadReceiptResponse;
use crate::chat_service::WriteRoomMessageRequest;
use crate::chat_service::WriteRoomMessageResponse;
use crate::conversation_isolation::canonical_pair;
use crate::errors::backend_status;
use crate::queries::Membership;
use crate::queries::ReadCursor as StoredReadCursor;
use crate::queries::ReadReceiptTarget;
use crate::queries::advance_read_cursor;
use crate::queries::conversation_membership_pair;
use crate::queries::fetch_direct_message_by_id;
use crate::queries::fetch_dm_lookup_for_pair;
use crate::queries::fetch_messages_after;
use crate::queries::fetch_paginated_room_messages;
use crate::queries::fetch_read_cursors;
use crate::queries::fetch_read_receipt_target;
use crate::queries::fetch_room_message_by_id;
use crate::queries::getsert_conversation_id;
use crate::queries::message_write_timestamp;
use crate::queries::ms_from_timeuuid;
use crate::queries::verify_conversation_pair;
use crate::queries::write_direct_message;
use crate::queries::write_room_message;
use crate::queries::{
    ClaimError, ClaimOutcome, ClaimScope, KIND_DIRECT, KIND_ROOM, claim_message_identity,
    event_time_within_bounds, is_timeuuid, lookup_claim, mirror_claim_identity,
    payload_fingerprint,
};
use crate::queries::{MirrorClaimError, SuppliedIdentity};
use crate::sync_projection::{
    MAX_BUCKETS_PER_PAGE, MAX_PAGE_ROWS, MAX_PUBLISH_BATCH_ROWS, ProjectedMessage, ProjectionError,
    StreamKey, decode_sync_cursor, encode_sync_cursor,
};
use crate::utils::{DbMessage, DbRoomMessage, DbRoomMessageEx};
use crate::{
    chat_service::{
        ConversationMessage, FetchConversationHistoryRequest, FetchConversationHistoryResponse,
        FetchUserConversationsRequest, FetchUserConversationsResponse, UserConversation,
        WriteDmRequest, WriteDmResponse, chat_service_server::ChatService,
    },
    queries::{fetch_conversation_history, fetch_paginated_messages, fetch_user_conversation_page},
};
use scylla::value::CqlTimestamp;
use uuid::Uuid;

/// Explicit, local enrolment for the supplied-canonical mirror RPC.
///
/// The mirror is disabled unless both the disposable authority project and its
/// dedicated credential are provisioned. The generic service bearer secret is
/// deliberately not reused: it authenticates every business RPC and therefore
/// cannot grant this trust level. `ALLOW_INSECURE_GRPC` cannot grant it either.
///
/// If the project is set without the credential, the mirror stays disabled and
/// legacy minting is still blocked for that project: a partial enrolment must
/// fail closed, not silently fall back to the LWT mint.
struct MirrorAuthorityConfig {
    project_id: Option<String>,
    secret: Option<String>,
}

impl MirrorAuthorityConfig {
    fn from_env() -> Self {
        let project_id = std::env::var("CHAT_MIRROR_AUTHORITY_PROJECT")
            .ok()
            .filter(|value| !value.is_empty());
        let secret = std::env::var("CHAT_MIRROR_AUTHORITY_SECRET")
            .ok()
            .filter(|value| !value.is_empty());

        match (&project_id, &secret) {
            (Some(project), Some(_)) => tracing::info!(
                authority_project = %project,
                "supplied-canonical mirror authority enrolment enabled"
            ),
            (Some(project), None) => tracing::warn!(
                authority_project = %project,
                "CHAT_MIRROR_AUTHORITY_SECRET is unset: mirror RPC disabled and legacy minting \
                 blocked for this authority project"
            ),
            (None, Some(_)) => tracing::warn!(
                "CHAT_MIRROR_AUTHORITY_SECRET is set without CHAT_MIRROR_AUTHORITY_PROJECT: \
                 mirror RPC stays disabled"
            ),
            (None, None) => {}
        }

        Self { project_id, secret }
    }

    fn credential(&self) -> Option<&str> {
        match (&self.project_id, &self.secret) {
            (Some(project), Some(secret)) if !project.is_empty() && !secret.is_empty() => {
                Some(secret)
            }
            _ => None,
        }
    }

    /// True for the exact project whose legacy mint is fenced.
    ///
    /// Deliberately independent of `credential()`: a half-provisioned enrolment
    /// must not leave the LWT mint available for the authority namespace.
    fn is_authority_project(&self, project_id: &str) -> bool {
        self.project_id.as_deref() == Some(project_id)
    }
}

/// Header carrying the authority-specific credential.
///
/// This is separate from `authorization: Bearer <service secret>`: the shared
/// service secret authenticates every business RPC and must not be sufficient
/// to write supplied canonical identities.
const AUTHORITY_CREDENTIAL_HEADER: &str = "x-authority-credential";

pub struct ChatServiceImpl {
    session: Arc<Session>,
    queries: Arc<crate::Queries>,
    mirror_authority: MirrorAuthorityConfig,
    sync_projection: Option<Arc<crate::sync_projection::SyncProjection>>,
}

impl ChatServiceImpl {
    pub fn new(session: Arc<Session>, queries: Arc<crate::Queries>) -> Self {
        Self {
            session,
            queries,
            mirror_authority: MirrorAuthorityConfig::from_env(),
            sync_projection: None,
        }
    }

    /// Installs the optional P2 projection store.
    ///
    /// Startup builds it only when the dedicated authority credential is
    /// configured, so a disabled mirror does not run the projection CQL or
    /// prepare its statements. The RPCs independently require that credential.
    pub(crate) fn with_sync_projection(
        mut self,
        projection: Option<Arc<crate::sync_projection::SyncProjection>>,
    ) -> Self {
        self.sync_projection = projection;
        self
    }

    /// Whether the same authority enrolment that guards the mirror RPCs is
    /// present. Used by startup to decide whether to create/prepare the
    /// projection store.
    pub(crate) fn sync_projection_configured(&self) -> bool {
        self.mirror_authority.credential().is_some()
    }

    fn sync_projection(&self) -> Result<&crate::sync_projection::SyncProjection, Status> {
        self.sync_projection
            .as_deref()
            .ok_or_else(|| Status::unavailable("direct sync projection is not enabled"))
    }

    /// Validates the dedicated authority credential for the mirror RPC.
    ///
    /// The generic gRPC interceptor has already checked the shared service
    /// secret. This adds the second, authority-specific factor required by the
    /// mirror trust boundary, and works the same when `ALLOW_INSECURE_GRPC=1`.
    fn authorize_authority<T>(
        &self,
        request: &Request<T>,
    ) -> Result<&MirrorAuthorityConfig, Status> {
        let Some(expected) = self.mirror_authority.credential() else {
            return Err(Status::permission_denied(
                "authority operations are not enabled on this service",
            ));
        };

        let presented = request
            .metadata()
            .get(AUTHORITY_CREDENTIAL_HEADER)
            .map(|value| value.as_bytes())
            .ok_or_else(|| Status::unauthenticated("missing authority credentials"))?;

        if constant_time_eq(expected.as_bytes(), presented) {
            Ok(&self.mirror_authority)
        } else {
            Err(Status::unauthenticated("invalid authority credentials"))
        }
    }
}

/// Constant-time byte comparison for a credential, with no early exit on a
/// differing byte. The length check is not secret-dependent.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }

    difference == 0
}

/// Bounds enforced again here, not only at the gateway: a caller holding the
/// service secret must not be able to write unbounded rows either.
const MAX_ID_LEN: usize = 128;
const MAX_CONTENT_CHARS: usize = 4_000;
/// A stream key is bounded by two ids plus framing; 4 KiB leaves ample room
/// while rejecting a hostile oversized cursor before decoding.
const MAX_SYNC_CURSOR_BYTES: usize = 4_096;

fn within_id_bound(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_ID_LEN
}

fn within_content_bound(value: &str) -> bool {
    value.chars().count() <= MAX_CONTENT_CHARS
}

/// A conversation belongs to exactly two users; the caller must be one of them.
fn caller_is_participant(caller_user_id: &str, user_id_1: &str, user_id_2: &str) -> bool {
    !caller_user_id.is_empty() && (caller_user_id == user_id_1 || caller_user_id == user_id_2)
}

/// The exact pair that owns an authorised conversation. Read paths filter
/// every row and cursor against it, so a partition that somehow contains a
/// foreign row cannot expose it even after authorization.
struct PairScope {
    caller: String,
    other: String,
}

impl PairScope {
    fn contains(&self, sender_id: &str, recipient_id: &str) -> bool {
        (sender_id == self.caller && recipient_id == self.other)
            || (sender_id == self.other && recipient_id == self.caller)
    }

    fn is_member(&self, user_id: &str) -> bool {
        user_id == self.caller || user_id == self.other
    }
}

/// Whether a conversation-list scan stopped while rows may still be unexamined.
///
/// This is what makes budget exhaustion explicit instead of a successful but
/// silently partial list:
///
/// * if the 50-row target was reached, the scan is truncated when the current
///   page had unexamined rows, or when the page was full (the next row may sit
///   on the following page);
/// * if the target was not reached, the scan is truncated only when the page
///   budget ended on a full page.
fn list_scan_truncated(
    target_reached: bool,
    consumed: usize,
    page_len: usize,
    page_size: usize,
    last_allowed_page: bool,
) -> bool {
    if target_reached {
        consumed < page_len || page_len == page_size
    } else {
        last_allowed_page && page_len == page_size
    }
}

/// Rejects reads from callers who are not participants of the conversation.
///
/// The gateway identifies the caller from the verified token; chat-service
/// enforces the rule again so that a direct gRPC call cannot bypass it.
async fn authorize_conversation(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    caller_user_id: &str,
) -> Result<PairScope, Status> {
    if caller_user_id.is_empty() {
        return Err(Status::invalid_argument("caller_user_id is required"));
    }

    // Containment, not just membership. A legacy delimiter collision can put
    // two unrelated pairs in one `conversation_members` partition, so
    // "the caller is a member" is not enough: the presented id must map back
    // to exactly the caller's pair.
    match verify_conversation_pair(session, project_id, conversation_id, caller_user_id).await {
        Ok((verdict, Some(other))) if verdict.is_exact() => Ok(PairScope {
            caller: caller_user_id.to_string(),
            other,
        }),
        Ok((verdict, _)) => {
            tracing::warn!(
                project_id,
                conversation_id,
                caller_user_id,
                ?verdict,
                "refusing conversation access: pair mapping is not exact"
            );
            Err(Status::permission_denied(
                "not a participant of this conversation",
            ))
        }
        Err(e) => Err(backend_status("conversation pair verification failed", &*e)),
    }
}

/// Rejects an event time that leads the server clock by more than the allowed
/// skew. Runs before any conversation is resolved or any row is written, so a
/// rejected message has no side effects.
fn ensure_event_time_within_bounds(message_id: Uuid) -> Result<(), Status> {
    if event_time_within_bounds(message_id, chrono::Utc::now().timestamp_millis()) {
        Ok(())
    } else {
        Err(Status::invalid_argument(
            "message_id timestamp is too far in the future",
        ))
    }
}

/// Validates the client idempotency key before any database access.
///
/// Whitespace-only, malformed, and nil ids carry no identity and must be
/// rejected before a lookup, so a bad key never reaches the database.
fn parse_client_message_id(value: &str) -> Result<Uuid, Status> {
    if value.trim().is_empty() {
        return Err(Status::invalid_argument("client_message_id is required"));
    }

    let client_message_id = Uuid::parse_str(value.trim())
        .map_err(|_| Status::invalid_argument("client_message_id must be a UUID"))?;

    if client_message_id.is_nil() {
        return Err(Status::invalid_argument(
            "client_message_id must not be nil",
        ));
    }

    Ok(client_message_id)
}

/// Enforces that a message matches the claim it was issued for: same canonical
/// id, same canonical timestamp, same payload fingerprint.
///
/// Claim-first is **mandatory**. A request without a client id has no identity
/// to enforce, and allowing it would leave a path that can mutate an existing
/// message row's payload — exactly the duplicate the claim exists to prevent.
/// There is no opt-out flag: every business write goes through a claim.
///
/// Returns the parsed claim key so the caller can store it on the row. It is
/// the only place the key is validated, so persisting the returned value keeps
/// the stored key byte-identical (as a UUID) to the one the claim was made
/// under.
#[allow(clippy::too_many_arguments)]
async fn enforce_claimed_identity(
    session: &Session,
    queries: &crate::Queries,
    project_id: &str,
    sender_id: &str,
    kind: i8,
    destination_id: &str,
    client_message_id: &str,
    message_id: Uuid,
    timestamp: i64,
    content: &str,
) -> Result<Uuid, Status> {
    let client_message_id = parse_client_message_id(client_message_id)?;

    let scope = ClaimScope {
        project_id,
        sender_id,
        kind,
        destination_id,
        client_message_id,
    };

    let claimed = lookup_claim(session, queries, &scope)
        .await
        .map_err(|e| backend_status("claimed identity lookup failed", &*e))?
        .ok_or_else(|| Status::failed_precondition("message identity has not been claimed"))?;

    if claimed.message_id != message_id {
        return Err(Status::invalid_argument(
            "message_id does not match the claimed identity",
        ));
    }

    if claimed.created_at.0 != timestamp {
        return Err(Status::invalid_argument(
            "timestamp does not match the claimed identity",
        ));
    }

    if claimed.payload_fingerprint != payload_fingerprint(&scope, content) {
        return Err(Status::already_exists(
            "message identity is already claimed with different content",
        ));
    }

    Ok(client_message_id)
}

/// A read receipt that cannot be accepted, classified so the gateway knows
/// whether retrying the same receipt could ever succeed.
enum ReceiptRejection {
    /// The request may succeed later (for example the message is still being
    /// persisted, or the database is temporarily unavailable).
    Retryable(String),
    /// The request is invalid and retrying it changes nothing.
    Rejected(String),
}

impl ReceiptRejection {
    fn retryable(&self) -> bool {
        matches!(self, ReceiptRejection::Retryable(_))
    }

    fn message(&self) -> &str {
        match self {
            ReceiptRejection::Retryable(message) | ReceiptRejection::Rejected(message) => message,
        }
    }
}

/// Pure input checks for a read receipt, split out so they are testable
/// without a database.
fn parse_receipt_input(
    project_id: &str,
    conversation_id: &str,
    reader_user_id: &str,
    through_message_id: &str,
) -> Result<Uuid, ReceiptRejection> {
    if !within_id_bound(project_id) || !within_id_bound(reader_user_id) {
        return Err(ReceiptRejection::Rejected(
            "project_id and reader_user_id are required".to_string(),
        ));
    }

    if !within_id_bound(conversation_id) {
        return Err(ReceiptRejection::Rejected(
            "conversation_id is required".to_string(),
        ));
    }

    let message_id = Uuid::parse_str(through_message_id)
        .map_err(|_| ReceiptRejection::Rejected("Invalid through_message_id".to_string()))?;

    // A cursor is ordered by the uuid's embedded timestamp, so only a
    // server-issued v1 message id can be one.
    if message_write_timestamp(message_id).is_none() {
        return Err(ReceiptRejection::Rejected(
            "through_message_id must be a server message id".to_string(),
        ));
    }

    Ok(message_id)
}

/// Returns the user to notify for a receipt pointing at `target`.
///
/// A cursor may point at either participant's message: reporting the newest
/// displayed message is the natural client behaviour, and reading your own
/// message still implies you read everything before it. The notification
/// always goes to the *other* participant, never to whoever the reader picks.
fn notification_recipient<'a>(
    target: &'a ReadReceiptTarget,
    reader_user_id: &str,
) -> Result<&'a str, ReceiptRejection> {
    if target.sender_id == reader_user_id && target.recipient_id != reader_user_id {
        return Ok(&target.recipient_id);
    }

    if target.recipient_id == reader_user_id && target.sender_id != reader_user_id {
        return Ok(&target.sender_id);
    }

    Err(ReceiptRejection::Rejected(
        "message does not belong to this reader".to_string(),
    ))
}

/// Validates a receipt without writing anything.
///
/// A receipt is only meaningful when the reader is a participant of the
/// conversation and the cursor message is one of that conversation's two
/// endpoints. A reader cannot acknowledge a message from another conversation
/// or tenant, and cannot claim to have read a message they never received.
async fn validate_read_target(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    reader_user_id: &str,
    through_message_id: Uuid,
) -> Result<ReadReceiptTarget, ReceiptRejection> {
    // Membership is not enough: the reader must be one of exactly two owners
    // and the other owner is needed to check the cursor message's parties.
    let other =
        match conversation_membership_pair(session, project_id, conversation_id, reader_user_id)
            .await
        {
            Ok((Membership::Participant, Some(other))) => other,
            // An exact pair always yields the peer; treat anything else as a
            // malformed mapping and fail closed.
            Ok((Membership::Participant, None)) => {
                return Err(ReceiptRejection::Rejected(
                    "conversation mapping is incomplete".to_string(),
                ));
            }
            // No membership rows yet. A first message can be visible before its
            // write has created the index, and a legacy conversation may not be
            // backfilled. This is a pending state, not an authorization failure:
            // the client retries. Nothing is authorized or notified here.
            Ok((Membership::Unknown, _)) => {
                return Err(ReceiptRejection::Retryable(
                    "conversation membership is not available yet".to_string(),
                ));
            }
            // The index exists and does not represent this reader's exact pair: a
            // real denial (including members without a mapping).
            Ok((Membership::Other, _)) => {
                return Err(ReceiptRejection::Rejected(
                    "Not a participant of this conversation".to_string(),
                ));
            }
            Err(e) => {
                tracing::error!("conversation membership lookup failed: {e}");
                return Err(ReceiptRejection::Retryable("Internal error".to_string()));
            }
        };

    match fetch_read_receipt_target(session, project_id, conversation_id, through_message_id).await
    {
        Ok(Some(target)) => {
            // The cursor message must belong to the same exact pair as the
            // authorised conversation. A corrupted partition could hold a row
            // whose recipient is a third user; notifying that user would leak
            // the read event across pairs, so fail closed instead.
            let belongs_to_pair = (target.sender_id == reader_user_id
                && target.recipient_id == other)
                || (target.sender_id == other && target.recipient_id == reader_user_id);
            if !belongs_to_pair {
                tracing::error!(
                    project_id,
                    conversation_id,
                    reader_user_id,
                    message_id = %through_message_id,
                    "refusing receipt: cursor message is outside the authorised pair"
                );
                return Err(ReceiptRejection::Rejected(
                    "message does not belong to this conversation".to_string(),
                ));
            }

            // Loading the message and checking its endpoints in the same
            // request keeps a guessed conversation id from vouching for a
            // message that lives somewhere else.
            notification_recipient(&target, reader_user_id)?;
            Ok(target)
        }
        // The client can see a live message before its write is durable.
        // Rejecting with a retryable error lets the client retry instead of
        // losing the receipt.
        Ok(None) => Err(ReceiptRejection::Retryable(
            "message is not persisted yet".to_string(),
        )),
        Err(e) => {
            tracing::error!("read receipt target lookup failed: {e}");
            Err(ReceiptRejection::Retryable("Internal error".to_string()))
        }
    }
}

fn to_proto_cursor(cursor: StoredReadCursor) -> ProtoReadCursor {
    ProtoReadCursor {
        user_id: cursor.user_id,
        through_message_id: cursor.through_message_id.to_string(),
        through_timestamp: cursor.through_timestamp.0,
        read_at: cursor.read_at.0,
    }
}

/// Proto form of a stored claim key.
///
/// Rows written before the column existed have none; proto3 has no presence for
/// a plain `string`, so absence is the empty string. A real key is never empty
/// (the write path rejects an empty one), so the two cannot be confused.
fn proto_client_message_id(client_message_id: Option<Uuid>) -> String {
    client_message_id
        .map(|client_message_id| client_message_id.to_string())
        .unwrap_or_default()
}

fn direct_message_to_proto(message: DbMessage) -> crate::chat_service::DirectMessage {
    crate::chat_service::DirectMessage {
        conversation_id: message.conversation_id,
        message_id: message.message_id.to_string(),
        sender_id: message.sender_id,
        recipient_id: message.recipient_id,
        message_text: message.message_text,
        created_at: message.created_at.0,
        client_message_id: proto_client_message_id(message.client_message_id),
    }
}

fn room_message_to_proto(message: DbRoomMessage) -> RoomMessage {
    RoomMessage {
        room_id: message.room_id,
        message_id: message.message_id.to_string(),
        sender_id: message.sender_id,
        content: message.content,
        created_at: message.created_at.0,
        client_message_id: proto_client_message_id(message.client_message_id),
    }
}

fn projected_message_to_proto(message: ProjectedMessage) -> crate::chat_service::DirectMessage {
    crate::chat_service::DirectMessage {
        conversation_id: message.conversation_id,
        message_id: message.message_id.to_string(),
        sender_id: message.sender_id,
        recipient_id: message.recipient_id,
        message_text: message.message_text,
        created_at: message.created_at.0,
        client_message_id: proto_client_message_id(message.client_message_id),
    }
}

fn projected_room_message_to_proto(message: ProjectedMessage) -> RoomMessage {
    RoomMessage {
        room_id: message.conversation_id,
        message_id: message.message_id.to_string(),
        sender_id: message.sender_id,
        content: message.message_text,
        created_at: message.created_at.0,
        client_message_id: proto_client_message_id(message.client_message_id),
    }
}

/// Maps a publication failure onto the private RPC's status surface.
///
/// Conflicts and missing dense positions are permanent for this batch; an
/// indeterminate LWT outcome is retryable. Backend errors keep the repository's
/// transient/permanent classification.
fn publish_projection_status(context: &str, error: ProjectionError) -> Status {
    match error {
        ProjectionError::Backend(error) => backend_status(context, &*error),
        ProjectionError::InvalidStream(detail) | ProjectionError::InvalidBatch(detail) => {
            tracing::warn!(detail = %detail, "{context}");
            Status::invalid_argument("sync publication batch is not valid")
        }
        ProjectionError::Indeterminate(detail) => {
            tracing::warn!(detail = %detail, "{context}");
            Status::unavailable("sync projection is indeterminate; retry")
        }
        other => {
            tracing::error!(error = ?other, "{context}");
            Status::failed_precondition("sync projection is inconsistent")
        }
    }
}

/// Maps a projection read failure. Every integrity failure is fail-closed.
fn read_projection_status(context: &str, error: ProjectionError) -> Status {
    match error {
        ProjectionError::Backend(error) => backend_status(context, &*error),
        ProjectionError::Indeterminate(detail) => {
            tracing::warn!(detail = %detail, "{context}");
            Status::unavailable("sync projection is indeterminate; retry")
        }
        other => {
            tracing::error!(error = ?other, "{context}");
            Status::failed_precondition("sync projection is unavailable or inconsistent")
        }
    }
}

/// Read state is secondary to the messages themselves: a failed lookup must
/// not fail a history or sync request, so callers degrade to "nothing known".
async fn read_state_or_empty(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    scope: &PairScope,
) -> Vec<ProtoReadCursor> {
    let cursors = match fetch_read_cursors(session, project_id, conversation_id).await {
        Ok(cursors) => cursors,
        Err(e) => {
            tracing::error!("read cursor lookup failed: {e}");
            return Vec::new();
        }
    };

    let mut visible = Vec::new();
    for cursor in cursors {
        // A cursor row only records a reader. Its target must be proven to
        // belong to the authorised exact pair before any id or timestamp is
        // returned: a historical cursor for a member can point at a foreign
        // message in the same corrupted partition, and the write-time receipt
        // check never ran for that row.
        if !scope.is_member(&cursor.user_id) {
            continue;
        }
        match fetch_read_receipt_target(
            session,
            project_id,
            conversation_id,
            cursor.through_message_id,
        )
        .await
        {
            Ok(Some(target)) if scope.contains(&target.sender_id, &target.recipient_id) => {
                visible.push(to_proto_cursor(cursor));
            }
            Ok(Some(target)) => {
                tracing::warn!(
                    project_id,
                    conversation_id,
                    reader_user_id = %cursor.user_id,
                    through_message_id = %cursor.through_message_id,
                    sender_id = %target.sender_id,
                    recipient_id = %target.recipient_id,
                    "withholding read cursor: target is outside the authorised pair"
                );
            }
            Ok(None) => {
                tracing::warn!(
                    project_id,
                    conversation_id,
                    reader_user_id = %cursor.user_id,
                    through_message_id = %cursor.through_message_id,
                    "withholding read cursor: target message is missing"
                );
            }
            Err(e) => {
                tracing::error!(
                    project_id,
                    conversation_id,
                    reader_user_id = %cursor.user_id,
                    through_message_id = %cursor.through_message_id,
                    error = %e,
                    "withholding read cursor: target lookup failed"
                );
            }
        }
    }
    visible
}

/// Returns a conversation-list timestamp only when the stored
/// `last_message_id` is a message of the exact authorised pair.
///
/// The legacy frozen `last_message` column has no message id, so its target
/// cannot be proven; it is treated as an unknown projection and omitted (0)
/// rather than exposed. A missing, foreign, non-timeuuid, or unreadable target
/// is also omitted. This keeps a corrupted projection from leaking a foreign
/// timestamp through an otherwise exact pair.
async fn validated_list_timestamp(
    session: &Session,
    project_id: &str,
    conversation_id: &str,
    scope: &PairScope,
    last_message_id: Option<Uuid>,
) -> i64 {
    let Some(last_message_id) = last_message_id else {
        tracing::warn!(
            project_id,
            conversation_id,
            "omitting list projection: legacy frozen timestamp has no target proof"
        );
        return 0;
    };
    let Some(millis) = ms_from_timeuuid(last_message_id) else {
        tracing::warn!(
            project_id,
            conversation_id,
            %last_message_id,
            "omitting list projection: last_message_id is not a timeuuid"
        );
        return 0;
    };
    match fetch_read_receipt_target(session, project_id, conversation_id, last_message_id).await {
        Ok(Some(target)) if scope.contains(&target.sender_id, &target.recipient_id) => millis,
        Ok(Some(target)) => {
            tracing::warn!(
                project_id,
                conversation_id,
                %last_message_id,
                sender_id = %target.sender_id,
                recipient_id = %target.recipient_id,
                "omitting list projection: target is outside the authorised pair"
            );
            0
        }
        Ok(None) => {
            tracing::warn!(
                project_id,
                conversation_id,
                %last_message_id,
                "omitting list projection: target message is missing"
            );
            0
        }
        Err(e) => {
            tracing::error!(
                project_id,
                conversation_id,
                %last_message_id,
                error = %e,
                "omitting list projection: target lookup failed"
            );
            0
        }
    }
}

#[tonic::async_trait]
impl ChatService for ChatServiceImpl {
    async fn get_sert_conversation(
        &self,
        request: Request<GetSertConversationRequest>,
    ) -> Result<Response<GetSertConversationResponse>, Status> {
        let req = request.into_inner();

        // 1. Validation
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.user_id_1)
            || !within_id_bound(&req.user_id_2)
        {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "project_id, user_id_1, and user_id_2 are required".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        if req.user_id_1 == req.user_id_2 {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "Cannot create conversation with self".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        // Only a participant may ask for (or create) the conversation. Without
        // this, any tenant member could enumerate the conversation ids of any
        // other pair in the project.
        if !caller_is_participant(&req.caller_user_id, &req.user_id_1, &req.user_id_2) {
            return Ok(Response::new(GetSertConversationResponse {
                success: false,
                error_message: "Not a participant of this conversation".to_string(),
                conversation_id: String::new(),
                created_new: false,
            }));
        }

        match getsert_conversation_id(
            &self.session,
            &req.project_id,
            &req.user_id_1,
            &req.user_id_2,
        )
        .await
        {
            Ok((conversation_id, created_new)) => Ok(Response::new(GetSertConversationResponse {
                success: true,
                error_message: String::new(),
                conversation_id,
                created_new,
            })),
            Err(e) => {
                // A conditional-create timeout is ambiguous: the mapping may
                // or may not have been written. Surface it as the transient
                // status so the caller retries and re-resolves the same key;
                // never downgrade to an upsert. Other failures keep the
                // business envelope.
                let status = backend_status("get_sert_conversation failed", &*e);
                if status.code() == tonic::Code::Unavailable {
                    Err(status)
                } else {
                    Ok(Response::new(GetSertConversationResponse {
                        success: false,
                        error_message: status.message().to_string(),
                        conversation_id: String::new(),
                        created_new: false,
                    }))
                }
            }
        }
    }

    async fn write_dm(
        &self,
        request: Request<WriteDmRequest>,
    ) -> Result<Response<WriteDmResponse>, Status> {
        let req = request.into_inner();

        // 1. Input Validation
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.sender_id)
            || !within_id_bound(&req.receiver_id)
        {
            return Err(Status::invalid_argument(
                "project_id, sender_id and receiver_id are required",
            ));
        }

        if !within_content_bound(&req.message) {
            return Err(Status::invalid_argument("message is too long"));
        }

        // 2. Parse UUID
        let message_id = Uuid::parse_str(&req.message_id)
            .map_err(|_| Status::invalid_argument("message_id must be a UUID"))?;

        // The `timeuuid` clustering key and the conversation ordering key both
        // require v1. `get_timestamp().is_some()` would also accept v6/v7.
        if !is_timeuuid(message_id) {
            return Err(Status::invalid_argument(
                "message_id must be an RFC 4122 v1 (time) UUID",
            ));
        }

        // A self-conversation is not a meaningful thread and the lookup would
        // record the same user twice.
        if req.sender_id == req.receiver_id {
            return Err(Status::invalid_argument("cannot message yourself"));
        }

        // Ordering safety: a far-future event time would pin the conversation
        // ahead of real messages, and every later write would sort behind it.
        // Old event times are still accepted (a retry carries the original).
        ensure_event_time_within_bounds(message_id)?;

        // A claimed message may only be persisted under its claim: same id,
        // same canonical timestamp, same payload. Runs before the conversation
        // is resolved, so a mismatch writes nothing.
        let client_message_id = enforce_claimed_identity(
            &self.session,
            &self.queries,
            &req.project_id,
            &req.sender_id,
            KIND_DIRECT,
            &req.receiver_id,
            &req.client_message_id,
            message_id,
            req.timestamp,
            &req.message,
        )
        .await?;

        // 3. Resolve the conversation server-side from the authenticated
        //    sender and the recipient. The client no longer supplies a
        //    conversation id, so it cannot write into a thread it is not part
        //    of. Existing conversations keep their id via `dm_lookup`, so
        //    older threads are not split.
        let conversation_id = getsert_conversation_id(
            &self.session,
            &req.project_id,
            &req.sender_id,
            &req.receiver_id,
        )
        .await
        .map(|(conversation_id, _)| conversation_id)
        .map_err(|e| backend_status("failed to resolve conversation for write", &*e))?;

        // A write must not land in a partition that is not provably this
        // exact pair. `getsert` returns an existing row before it mints, so
        // this is the only place that can stop a new message from joining a
        // pre-existing merged thread. The identity claim above is already
        // written (that is the claim's own semantics); no message row is.
        match verify_conversation_pair(
            &self.session,
            &req.project_id,
            &conversation_id,
            &req.sender_id,
        )
        .await
        {
            // The verified peer must be the requested recipient. A corrupted
            // shared id can resolve a mapping for (sender, receiver) whose
            // member rows belong to (sender, victim); "some pair containing the
            // sender" must never authorise a write to the receiver.
            Ok((verdict, Some(other))) if verdict.is_exact() && other == req.receiver_id => {}
            Ok((verdict, other)) => {
                tracing::error!(
                    project_id = %req.project_id,
                    conversation_id = %conversation_id,
                    sender_id = %req.sender_id,
                    receiver_id = %req.receiver_id,
                    ?verdict,
                    ?other,
                    "refusing DM write: verified peer is not the requested recipient"
                );
                return Err(Status::failed_precondition(
                    "conversation identity does not match the requested recipient; message not written",
                ));
            }
            Err(e) => {
                return Err(backend_status("conversation pair verification failed", &*e));
            }
        }

        // 4. Construct the internal struct
        let message = crate::queries::DirectMessage {
            project_id: req.project_id,
            conversation_id,
            message_id,
            sender_id: req.sender_id,
            recipient_id: req.receiver_id, // Map receiver_id (proto) to recipient_id (db)
            message_text: req.message,
            created_at: CqlTimestamp(req.timestamp),
            client_message_id: Some(client_message_id),
        };

        // 5. Execute Batch Write. Idempotent on `message_id`, so a caller
        //    retry after a lost reply cannot duplicate the row.
        write_direct_message(&self.session, message)
            .await
            .map_err(|e| backend_status("failed to write direct message", &*e))?;

        Ok(Response::new(WriteDmResponse {
            success: true,
            error_message: String::new(),
        }))
    }

    async fn fetch_user_conversations(
        &self,
        request: Request<FetchUserConversationsRequest>,
    ) -> Result<Response<FetchUserConversationsResponse>, Status> {
        let req = request.into_inner();

        let tenant_id = req
            .tenant_user_id
            .ok_or_else(|| Status::invalid_argument("tenant_user_id is required"))?;

        if !within_id_bound(&tenant_id.project_id) || !within_id_bound(&tenant_id.user_id) {
            return Err(Status::invalid_argument(
                "project_id and user_id are required",
            ));
        }

        // One keyset page is 100 raw rows; a hidden (non-exact) row must not
        // consume the whole window, so the loop pages until it has 50 verified
        // conversations or the partition is exhausted. If the page budget runs
        // out while the partition may still have rows, the response says so
        // explicitly (`truncated`) instead of pretending the list is complete.
        const LIST_PAGE_SIZE: i32 = 100;
        const LIST_MAX_PAGES: usize = 5;
        const LIST_TARGET: usize = 50;

        let mut conversations: Vec<UserConversation> = Vec::new();
        let mut after: Option<String> = None;
        let mut truncated = false;
        for page_index in 0..LIST_MAX_PAGES {
            let page = fetch_user_conversation_page(
                &self.session,
                &tenant_id.project_id,
                &tenant_id.user_id,
                after.as_deref(),
                LIST_PAGE_SIZE,
            )
            .await
            .map_err(|e| backend_status("fetch_user_conversations failed", &*e))?;
            if page.is_empty() {
                break;
            }
            let page_len = page.len();
            let mut consumed = 0usize;
            for row in page {
                consumed += 1;
                let conversation_id = row.conversation_id;
                after = Some(conversation_id.clone());
                match verify_conversation_pair(
                    &self.session,
                    &tenant_id.project_id,
                    &conversation_id,
                    &tenant_id.user_id,
                )
                .await
                {
                    Ok((verdict, Some(other))) if verdict.is_exact() => {
                        let scope = PairScope {
                            caller: tenant_id.user_id.clone(),
                            other,
                        };
                        let last_message = validated_list_timestamp(
                            &self.session,
                            &tenant_id.project_id,
                            &conversation_id,
                            &scope,
                            row.last_message_id,
                        )
                        .await;
                        conversations.push(UserConversation {
                            conversation_id,
                            last_message,
                        });
                    }
                    Ok((verdict, _)) => {
                        // Hidden, not failed: a merged or malformed row must
                        // not appear in the list, but one bad row must not hide
                        // the healthy rows behind it either.
                        tracing::warn!(
                            project_id = %tenant_id.project_id,
                            user_id = %tenant_id.user_id,
                            conversation_id = %conversation_id,
                            ?verdict,
                            "hiding conversation from list: pair mapping is not exact"
                        );
                    }
                    Err(error) => {
                        // A per-row lookup failure is never a silent truncation:
                        // the whole list fails so the caller can retry.
                        return Err(backend_status(
                            "conversation pair verification failed",
                            &*error,
                        ));
                    }
                }
                if conversations.len() >= LIST_TARGET {
                    break;
                }
            }
            if conversations.len() >= LIST_TARGET {
                truncated =
                    list_scan_truncated(true, consumed, page_len, LIST_PAGE_SIZE as usize, false);
                break;
            }
            if page_len < LIST_PAGE_SIZE as usize {
                // Short page: the partition is exhausted, not truncated.
                break;
            }
            if page_index + 1 == LIST_MAX_PAGES {
                // Full page on the last allowed iteration: more rows may exist.
                truncated =
                    list_scan_truncated(false, consumed, page_len, LIST_PAGE_SIZE as usize, true);
            }
        }

        Ok(Response::new(FetchUserConversationsResponse {
            success: true,
            error_message: String::new(),
            conversations,
            truncated,
        }))
    }

    async fn fetch_conversation_history(
        &self,
        request: Request<FetchConversationHistoryRequest>,
    ) -> Result<Response<FetchConversationHistoryResponse>, Status> {
        let req = request.into_inner();

        if req.project_id.is_empty() || req.conversation_id.is_empty() {
            return Ok(Response::new(FetchConversationHistoryResponse {
                success: false,
                error_message: "project_id and conversation_id are required".to_string(),
                messages: Vec::new(),
            }));
        }

        if !within_id_bound(&req.project_id) || !within_id_bound(&req.conversation_id) {
            return Err(Status::invalid_argument(
                "project_id and conversation_id are required",
            ));
        }

        let scope = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await?;

        let mut messages_data =
            fetch_conversation_history(&self.session, &req.project_id, &req.conversation_id)
                .await
                .map_err(|e| backend_status("fetch_conversation_history failed", &*e))?;
        let fetched = messages_data.len();
        messages_data.retain(|(_, _, sender_id, recipient_id, _, _)| {
            scope.contains(sender_id, recipient_id)
        });
        if messages_data.len() != fetched {
            // History has no cursor, so dropping a foreign row cannot strand a
            // client. It is still evidence of a malformed partition and is
            // logged for the inventory, never attributed to this pair.
            tracing::warn!(
                project_id = %req.project_id,
                conversation_id = %req.conversation_id,
                dropped = fetched - messages_data.len(),
                "history partition holds rows outside the authorised pair; withheld"
            );
        }

        let messages: Vec<ConversationMessage> = messages_data
            .into_iter()
            .map(
                |(
                    message_id,
                    message_text,
                    sender_id,
                    recipient_id,
                    created_at,
                    client_message_id,
                )| ConversationMessage {
                    message_id: message_id.to_string(),
                    message_text,
                    sender_id,
                    recipient_id,
                    created_at: created_at.0,
                    client_message_id: proto_client_message_id(client_message_id),
                },
            )
            .collect();

        Ok(Response::new(FetchConversationHistoryResponse {
            success: true,
            error_message: String::new(),
            messages,
        }))
    }

    async fn get_paginated_messages(
        &self,
        request: Request<GetPaginatedMessagesRequest>,
    ) -> Result<Response<GetPaginatedMessagesResponse>, Status> {
        let req = request.into_inner();

        let cursor = if req.cursor_message_id.trim().is_empty() {
            None
        } else {
            let cursor = Uuid::parse_str(&req.cursor_message_id)
                .map_err(|_| Status::invalid_argument("cursor_message_id must be a UUID"))?;
            if !is_timeuuid(cursor) {
                return Err(Status::invalid_argument(
                    "cursor_message_id must be an RFC 4122 v1 (time) UUID",
                ));
            }
            Some(cursor)
        };

        if !within_id_bound(&req.project_id) || !within_id_bound(&req.conversation_id) {
            return Err(Status::invalid_argument(
                "project_id and conversation_id are required",
            ));
        }

        let scope = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await?;

        let read_state =
            read_state_or_empty(&self.session, &req.project_id, &req.conversation_id, &scope).await;

        let messages_data =
            fetch_paginated_messages(&self.session, &req.project_id, &req.conversation_id, cursor)
                .await
                .map_err(|e| backend_status("get_paginated_messages failed", &*e))?;

        // Fail the whole page rather than filtering: the raw page's last id is
        // the cursor, so a foreign row would either leak a message id or trap
        // the client on a page it can never advance past. Authorization is
        // already proven; a foreign row here means the partition is malformed
        // and must go to quarantine, not be papered over.
        if let Some(foreign) = messages_data
            .iter()
            .find(|message| !scope.contains(&message.sender_id, &message.recipient_id))
        {
            tracing::error!(
                project_id = %req.project_id,
                conversation_id = %req.conversation_id,
                message_id = %foreign.message_id,
                "refusing paginated read: partition holds a row outside the authorised pair"
            );
            return Err(Status::failed_precondition(
                "conversation contains rows outside the authorised pair",
            ));
        }

        // Get next cursor from last message. Every row is now known to belong
        // to the authorised pair; a caller never sees another pair's id.
        let next_cursor = messages_data
            .last()
            .map(|m| m.message_id.to_string())
            .unwrap_or_default();

        // Map DB result to Proto message
        let messages: Vec<crate::chat_service::DirectMessage> = messages_data
            .into_iter()
            .map(direct_message_to_proto)
            .collect();

        Ok(Response::new(GetPaginatedMessagesResponse {
            success: true,
            error_message: String::new(),
            messages,
            next_cursor,
            read_state,
        }))
    }

    async fn write_room_message(
        &self,
        request: Request<WriteRoomMessageRequest>,
    ) -> Result<Response<WriteRoomMessageResponse>, Status> {
        let req = request.into_inner();

        // 1. Validate Inputs
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.room_id)
            || !within_id_bound(&req.sender_id)
        {
            return Err(Status::invalid_argument(
                "project_id, room_id and sender_id are required",
            ));
        }

        if !within_content_bound(&req.content) {
            return Err(Status::invalid_argument("message is too long"));
        }

        // 2. Parse UUID
        let message_id = Uuid::parse_str(&req.message_id)
            .map_err(|_| Status::invalid_argument("message_id must be a UUID"))?;
        if !is_timeuuid(message_id) {
            return Err(Status::invalid_argument(
                "message_id must be an RFC 4122 v1 (time) UUID",
            ));
        }

        ensure_event_time_within_bounds(message_id)?;

        let client_message_id = enforce_claimed_identity(
            &self.session,
            &self.queries,
            &req.project_id,
            &req.sender_id,
            KIND_ROOM,
            &req.room_id,
            &req.client_message_id,
            message_id,
            req.timestamp,
            &req.content,
        )
        .await?;

        // 3. Construct DB Struct
        let message = DbRoomMessageEx {
            project_id: req.project_id,
            room_id: req.room_id,
            message_id,
            sender_id: req.sender_id,
            content: req.content,
            created_at: CqlTimestamp(req.timestamp),
            client_message_id: Some(client_message_id),
        };

        // 4. Execute Batch
        write_room_message(&self.session, message)
            .await
            .map_err(|e| backend_status("write_room_message failed", &*e))?;

        Ok(Response::new(WriteRoomMessageResponse {
            success: true,
            error_message: String::new(),
        }))
    }

    async fn get_paginated_room_messages(
        &self,
        request: Request<GetPaginatedRoomMessagesRequest>,
    ) -> Result<Response<GetPaginatedRoomMessagesResponse>, Status> {
        let req = request.into_inner();

        let cursor = if req.cursor_message_id.trim().is_empty() {
            None
        } else {
            let cursor = Uuid::parse_str(&req.cursor_message_id)
                .map_err(|_| Status::invalid_argument("cursor_message_id must be a UUID"))?;
            if !is_timeuuid(cursor) {
                return Err(Status::invalid_argument(
                    "cursor_message_id must be an RFC 4122 v1 (time) UUID",
                ));
            }
            Some(cursor)
        };

        if !within_id_bound(&req.project_id) || !within_id_bound(&req.room_id) {
            return Err(Status::invalid_argument(
                "project_id and room_id are required",
            ));
        }

        let messages_data =
            fetch_paginated_room_messages(&self.session, &req.project_id, &req.room_id, cursor)
                .await
                .map_err(|e| backend_status("get_paginated_room_messages failed", &*e))?;

        let next_cursor = messages_data
            .last()
            .map(|m| m.message_id.to_string())
            .unwrap_or_default();

        let messages: Vec<RoomMessage> = messages_data
            .into_iter()
            .map(room_message_to_proto)
            .collect();

        Ok(Response::new(GetPaginatedRoomMessagesResponse {
            success: true,
            error_message: String::new(),
            messages,
            next_cursor,
        }))
    }

    async fn sync_messages(
        &self,
        request: Request<SyncMessagesRequest>,
    ) -> Result<Response<SyncMessagesResponse>, Status> {
        let req = request.into_inner();

        // 1. Parse UUID
        let last_message_id = Uuid::parse_str(&req.last_message_id)
            .map_err(|_| Status::invalid_argument("last_message_id must be a UUID"))?;
        if !is_timeuuid(last_message_id) {
            return Err(Status::invalid_argument(
                "last_message_id must be an RFC 4122 v1 (time) UUID",
            ));
        }

        // 2. Validate Inputs
        if !within_id_bound(&req.project_id) || !within_id_bound(&req.conversation_id) {
            return Err(Status::invalid_argument(
                "project_id and conversation_id are required",
            ));
        }

        let scope = authorize_conversation(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.caller_user_id,
        )
        .await?;

        // Read state is fetched for both participants, including when there
        // are no new messages: that is how a sender restores seen ticks after
        // missing the live notification.
        let read_state =
            read_state_or_empty(&self.session, &req.project_id, &req.conversation_id, &scope).await;

        // 3. Fetch Messages. One bounded page: the caller pages again while
        //    `has_more` is true rather than silently losing the truncation.
        let page = fetch_messages_after(
            &self.session,
            Arc::clone(&self.queries),
            &req.project_id, // Pass project_id
            &req.conversation_id,
            last_message_id,
        )
        .await
        .map_err(|e| backend_status("sync_messages failed", &*e))?;

        // A foreign row above the cursor would be filtered out while
        // `has_more` kept saying there is work left, so the client would poll
        // the same window forever. Fail the whole page instead: no message id
        // is returned and no partial catch-up is mistaken for a complete one.
        if let Some(foreign) = page
            .messages
            .iter()
            .find(|message| !scope.contains(&message.sender_id, &message.recipient_id))
        {
            tracing::error!(
                project_id = %req.project_id,
                conversation_id = %req.conversation_id,
                message_id = %foreign.message_id,
                "refusing sync page: partition holds a row outside the authorised pair"
            );
            return Err(Status::failed_precondition(
                "conversation contains rows outside the authorised pair",
            ));
        }

        let messages: Vec<crate::chat_service::DirectMessage> = page
            .messages
            .into_iter()
            .map(direct_message_to_proto)
            .collect();

        Ok(Response::new(SyncMessagesResponse {
            success: true,
            error_message: String::new(),
            messages,
            read_state,
            has_more: page.has_more,
        }))
    }

    async fn validate_read_receipt(
        &self,
        request: Request<ValidateReadReceiptRequest>,
    ) -> Result<Response<ValidateReadReceiptResponse>, Status> {
        let req = request.into_inner();

        let message_id = match parse_receipt_input(
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            &req.through_message_id,
        ) {
            Ok(message_id) => message_id,
            Err(rejection) => {
                return Ok(Response::new(ValidateReadReceiptResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    notify_user_id: String::new(),
                    through_message_id: String::new(),
                    through_timestamp: 0,
                }));
            }
        };

        match validate_read_target(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
        )
        .await
        {
            Ok(target) => {
                let notify_user = notification_recipient(&target, &req.reader_user_id)
                    .map_err(|rejection| rejection.message().to_string());

                match notify_user {
                    Ok(notify_user_id) => Ok(Response::new(ValidateReadReceiptResponse {
                        success: true,
                        error_message: String::new(),
                        retryable: false,
                        // Only the other participant may be told about the
                        // read; the reader cannot choose the recipient.
                        notify_user_id: notify_user_id.to_string(),
                        through_message_id: message_id.to_string(),
                        through_timestamp: target.created_at.0,
                    })),
                    Err(error_message) => Ok(Response::new(ValidateReadReceiptResponse {
                        success: false,
                        error_message,
                        retryable: false,
                        notify_user_id: String::new(),
                        through_message_id: String::new(),
                        through_timestamp: 0,
                    })),
                }
            }
            Err(rejection) => Ok(Response::new(ValidateReadReceiptResponse {
                success: false,
                error_message: rejection.message().to_string(),
                retryable: rejection.retryable(),
                notify_user_id: String::new(),
                through_message_id: String::new(),
                through_timestamp: 0,
            })),
        }
    }

    async fn mark_conversation_read(
        &self,
        request: Request<MarkConversationReadRequest>,
    ) -> Result<Response<MarkConversationReadResponse>, Status> {
        let req = request.into_inner();

        let message_id = match parse_receipt_input(
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            &req.through_message_id,
        ) {
            Ok(message_id) => message_id,
            Err(rejection) => {
                return Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    through_message_id: String::new(),
                }));
            }
        };

        // Validation is repeated here so that a direct gRPC call cannot write
        // a cursor for a conversation or message the reader does not own.
        let target = match validate_read_target(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
        )
        .await
        {
            Ok(target) => target,
            Err(rejection) => {
                return Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: rejection.message().to_string(),
                    retryable: rejection.retryable(),
                    through_message_id: String::new(),
                }));
            }
        };

        if let Err(e) = advance_read_cursor(
            &self.session,
            &req.project_id,
            &req.conversation_id,
            &req.reader_user_id,
            message_id,
            target.created_at,
        )
        .await
        {
            tracing::error!("failed to advance read cursor: {e}");
            return Ok(Response::new(MarkConversationReadResponse {
                success: false,
                error_message: "Internal error".to_string(),
                retryable: true,
                through_message_id: String::new(),
            }));
        }

        // Acknowledge with the stored cursor, which can be ahead of this
        // receipt when receipts arrive out of order. The stored cursor may be
        // an older row that won last-write-wins; validate its target before
        // returning the id, or a foreign historical cursor would leak here.
        match fetch_read_cursors(&self.session, &req.project_id, &req.conversation_id).await {
            Ok(cursors) => {
                let stored = cursors
                    .into_iter()
                    .find(|cursor| cursor.user_id == req.reader_user_id);

                match stored {
                    Some(cursor) => {
                        let expected_pair = canonical_pair(&target.sender_id, &target.recipient_id);
                        let valid = match fetch_read_receipt_target(
                            &self.session,
                            &req.project_id,
                            &req.conversation_id,
                            cursor.through_message_id,
                        )
                        .await
                        {
                            Ok(Some(cursor_target)) => {
                                canonical_pair(
                                    &cursor_target.sender_id,
                                    &cursor_target.recipient_id,
                                ) == expected_pair
                            }
                            Ok(None) => false,
                            Err(e) => {
                                tracing::error!(
                                    project_id = %req.project_id,
                                    conversation_id = %req.conversation_id,
                                    reader_user_id = %req.reader_user_id,
                                    error = %e,
                                    "read-back cursor target lookup failed"
                                );
                                false
                            }
                        };

                        if valid {
                            Ok(Response::new(MarkConversationReadResponse {
                                success: true,
                                error_message: String::new(),
                                retryable: false,
                                through_message_id: cursor.through_message_id.to_string(),
                            }))
                        } else {
                            tracing::warn!(
                                project_id = %req.project_id,
                                conversation_id = %req.conversation_id,
                                reader_user_id = %req.reader_user_id,
                                through_message_id = %cursor.through_message_id,
                                "withholding read-back cursor: target is not the authorised pair"
                            );
                            Ok(Response::new(MarkConversationReadResponse {
                                success: false,
                                error_message: "read cursor is not visible yet".to_string(),
                                retryable: true,
                                through_message_id: String::new(),
                            }))
                        }
                    }
                    None => Ok(Response::new(MarkConversationReadResponse {
                        success: false,
                        error_message: "read cursor is not visible yet".to_string(),
                        retryable: true,
                        through_message_id: String::new(),
                    })),
                }
            }
            Err(e) => {
                tracing::error!("failed to read back cursor after write: {e}");
                Ok(Response::new(MarkConversationReadResponse {
                    success: false,
                    error_message: "Internal error".to_string(),
                    retryable: true,
                    through_message_id: String::new(),
                }))
            }
        }
    }

    async fn claim_message_identity(
        &self,
        request: Request<ClaimMessageIdentityRequest>,
    ) -> Result<Response<ClaimMessageIdentityResponse>, Status> {
        let req = request.into_inner();

        // Once an authority project is enrolled, the legacy minting path is
        // fenced for that exact project on this instance. A second minter here
        // would create a canonical id the enrolled authority does not know,
        // making parallel mixed authority possible for one namespace. Other
        // projects keep the unchanged path.
        if self.mirror_authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "legacy claim minting is disabled for the enrolled authority project",
            ));
        }

        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.sender_id)
            || !within_id_bound(&req.destination_id)
        {
            return Err(Status::invalid_argument(
                "project_id, sender_id and destination_id are required",
            ));
        }

        if !within_content_bound(&req.content) {
            return Err(Status::invalid_argument("content is too long"));
        }

        let kind = match MessageKind::try_from(req.kind) {
            Ok(MessageKind::Direct) => KIND_DIRECT,
            Ok(MessageKind::Room) => KIND_ROOM,
            Ok(MessageKind::Unspecified) | Err(_) => {
                return Err(Status::invalid_argument("kind must be DIRECT or ROOM"));
            }
        };

        // A direct message to yourself has no conversation and would mint an
        // identity no write can ever resolve. Reject it before the LWT so no
        // orphan claim row is created.
        if kind == KIND_DIRECT && req.sender_id == req.destination_id {
            return Err(Status::invalid_argument(
                "sender_id and destination_id must differ for a direct message",
            ));
        }

        // A client id may be any UUID version: it is not a server id and is
        // never used for ordering. Whitespace, malformed and nil ids carry no
        // identity and are rejected before any database access.
        let client_message_id = parse_client_message_id(&req.client_message_id)?;

        let scope = ClaimScope {
            project_id: &req.project_id,
            sender_id: &req.sender_id,
            kind,
            destination_id: &req.destination_id,
            client_message_id,
        };

        match claim_message_identity(&self.session, &self.queries, &scope, &req.content).await {
            Ok(outcome) => {
                let (identity, created) = match outcome {
                    ClaimOutcome::Created(identity) => (identity, true),
                    ClaimOutcome::Existing(identity) => (identity, false),
                };

                Ok(Response::new(ClaimMessageIdentityResponse {
                    message_id: identity.message_id.to_string(),
                    timestamp: identity.created_at.0,
                    created,
                }))
            }
            // The scope is taken with different content: permanent conflict,
            // the client must not retry this id with this payload.
            Err(ClaimError::Conflict) => Err(Status::already_exists(
                "message identity is already claimed with different content",
            )),
            // The write is applied but not readable yet; a retry converges on
            // the same identity instead of minting a second one.
            Err(ClaimError::NotVisible) => {
                Err(Status::unavailable("message identity is not readable yet"))
            }
            Err(ClaimError::Backend(error)) => {
                Err(backend_status("claim message identity failed", &*error))
            }
        }
    }

    async fn mirror_claim_identity(
        &self,
        request: Request<MirrorClaimIdentityRequest>,
    ) -> Result<Response<MirrorClaimIdentityResponse>, Status> {
        // The authority credential is checked before the request body is read,
        // so a disabled or unauthorised caller learns nothing about the
        // configured project or its stored claims.
        let authority = self.authorize_authority(&request)?;
        let req = request.into_inner();

        // This RPC can only write the one explicitly enrolled disposable
        // namespace. It is not a general write path for other projects.
        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }

        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.sender_id)
            || !within_id_bound(&req.destination_id)
        {
            return Err(Status::invalid_argument(
                "project_id, sender_id and destination_id are required",
            ));
        }

        if !within_content_bound(&req.content) {
            return Err(Status::invalid_argument("content is too long"));
        }

        let kind = match MessageKind::try_from(req.kind) {
            Ok(MessageKind::Direct) => KIND_DIRECT,
            Ok(MessageKind::Room) => KIND_ROOM,
            Ok(MessageKind::Unspecified) | Err(_) => {
                return Err(Status::invalid_argument("kind must be DIRECT or ROOM"));
            }
        };

        if kind == KIND_DIRECT && req.sender_id == req.destination_id {
            return Err(Status::invalid_argument(
                "sender_id and destination_id must differ for a direct message",
            ));
        }

        let client_message_id = parse_client_message_id(&req.client_message_id)?;

        let message_id = Uuid::parse_str(&req.message_id)
            .map_err(|_| Status::invalid_argument("message_id must be a UUID"))?;
        if !is_timeuuid(message_id) {
            return Err(Status::invalid_argument(
                "message_id must be an RFC 4122 v1 (time) UUID",
            ));
        }

        let embedded_timestamp = ms_from_timeuuid(message_id).ok_or_else(|| {
            Status::invalid_argument("message_id must be an RFC 4122 v1 (time) UUID")
        })?;
        if req.timestamp != embedded_timestamp {
            return Err(Status::invalid_argument(
                "timestamp does not match the canonical message_id",
            ));
        }

        // Keep the same event-time policy as the business writes. A historical
        // replay is allowed; a far-future supplied id is not.
        ensure_event_time_within_bounds(message_id)?;

        if req.payload_fingerprint.len() != 32 {
            return Err(Status::invalid_argument(
                "payload_fingerprint must be exactly 32 bytes",
            ));
        }

        let scope = ClaimScope {
            project_id: &req.project_id,
            sender_id: &req.sender_id,
            kind,
            destination_id: &req.destination_id,
            client_message_id,
        };

        let supplied = SuppliedIdentity {
            message_id,
            timestamp: req.timestamp,
            payload_fingerprint: &req.payload_fingerprint,
        };

        match mirror_claim_identity(&self.session, &self.queries, &scope, supplied, &req.content)
            .await
        {
            Ok(outcome) => {
                let (identity, created) = match outcome {
                    ClaimOutcome::Created(identity) => (identity, true),
                    ClaimOutcome::Existing(identity) => (identity, false),
                };

                Ok(Response::new(MirrorClaimIdentityResponse {
                    message_id: identity.message_id.to_string(),
                    timestamp: identity.created_at.0,
                    created,
                }))
            }
            Err(MirrorClaimError::InvalidIdentity) => Err(Status::invalid_argument(
                "message_id and timestamp are not a canonical v1 identity",
            )),
            Err(MirrorClaimError::FingerprintMismatch) => Err(Status::invalid_argument(
                "payload_fingerprint does not match the content and scope",
            )),
            // A hard integrity conflict. The stored row is retained unchanged;
            // the caller must stop and escalate, never retry with another id.
            Err(MirrorClaimError::Conflict) => {
                tracing::error!(
                    project_id = %req.project_id,
                    sender_id = %req.sender_id,
                    kind,
                    destination_id = %req.destination_id,
                    message_id = %message_id,
                    "canonical identity conflict: stored claim does not match supplied identity"
                );
                Err(Status::failed_precondition(
                    "canonical identity conflict: stored claim does not match the supplied id, \
                     timestamp and fingerprint",
                ))
            }
            Err(MirrorClaimError::NotVisible) => Err(Status::unavailable(
                "canonical identity is not readable yet",
            )),
            Err(MirrorClaimError::Backend(error)) => {
                Err(backend_status("mirror claim identity failed", &*error))
            }
        }
    }

    async fn check_mirror_authority(
        &self,
        request: Request<CheckMirrorAuthorityRequest>,
    ) -> Result<Response<CheckMirrorAuthorityResponse>, Status> {
        // Same credential gate and exact-project gate as MirrorClaimIdentity.
        // Read-only: no database access, no claim data, no credential echo.
        let authority = self.authorize_authority(&request)?;
        let req = request.into_inner();

        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }

        Ok(Response::new(CheckMirrorAuthorityResponse {
            project_id: req.project_id,
        }))
    }

    async fn publish_direct_sync(
        &self,
        request: Request<PublishDirectSyncRequest>,
    ) -> Result<Response<PublishDirectSyncResponse>, Status> {
        // The dedicated authority credential and exact configured project are
        // both required. The generic service secret cannot grant this RPC.
        let authority = self.authorize_authority(&request)?;
        let projection = self.sync_projection()?;
        let req = request.into_inner();

        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }
        if !within_id_bound(&req.project_id) {
            return Err(Status::invalid_argument("project_id is required"));
        }
        if req.dataset_epoch < 0 {
            return Err(Status::invalid_argument(
                "dataset_epoch must be non-negative",
            ));
        }
        if req.batch.is_empty() {
            return Err(Status::invalid_argument("batch must not be empty"));
        }
        if req.batch.len() > MAX_PUBLISH_BATCH_ROWS {
            return Err(Status::invalid_argument(format!(
                "batch exceeds the maximum of {MAX_PUBLISH_BATCH_ROWS} rows"
            )));
        }

        let first = &req.batch[0];
        if !within_id_bound(&first.sender_id) || !within_id_bound(&first.recipient_id) {
            return Err(Status::invalid_argument(
                "sender_id and recipient_id are required",
            ));
        }
        if first.sender_id == first.recipient_id {
            return Err(Status::invalid_argument(
                "sender_id and recipient_id must differ",
            ));
        }

        // One canonical pair per request. The server re-derives the exact
        // mapping; the caller's order is never used as identity.
        let (pair_a, pair_b) = canonical_pair(&first.sender_id, &first.recipient_id);

        let mut entries = Vec::with_capacity(req.batch.len());
        let mut seen_message_ids = std::collections::HashSet::with_capacity(req.batch.len());
        let mut previous_seq: Option<i64> = None;
        for entry in &req.batch {
            if !within_id_bound(&entry.sender_id) || !within_id_bound(&entry.recipient_id) {
                return Err(Status::invalid_argument(
                    "sender_id and recipient_id are required",
                ));
            }

            let (entry_a, entry_b) = canonical_pair(&entry.sender_id, &entry.recipient_id);
            if entry_a != pair_a || entry_b != pair_b {
                return Err(Status::invalid_argument(
                    "batch must contain exactly one canonical participant pair",
                ));
            }

            if entry.stream_seq <= 0 {
                return Err(Status::invalid_argument(
                    "stream_seq must be a positive dense position",
                ));
            }
            if let Some(previous) = previous_seq {
                let expected = previous.checked_add(1).ok_or_else(|| {
                    Status::invalid_argument("stream_seq is at the sequence ceiling")
                })?;
                if entry.stream_seq != expected {
                    return Err(Status::invalid_argument(
                        "batch stream_seq values must be contiguous and increasing",
                    ));
                }
            }

            let message_id = if !within_id_bound(&entry.message_id) {
                return Err(Status::invalid_argument("message_id is required"));
            } else {
                Uuid::parse_str(&entry.message_id)
                    .map_err(|_| Status::invalid_argument("message_id must be a UUID"))?
            };
            if !is_timeuuid(message_id) {
                return Err(Status::invalid_argument(
                    "message_id must be an RFC 4122 v1 (time) UUID",
                ));
            }
            if !seen_message_ids.insert(message_id) {
                return Err(Status::invalid_argument(
                    "batch must not repeat a canonical message id",
                ));
            }

            previous_seq = Some(entry.stream_seq);
            entries.push((entry.stream_seq, message_id));
        }

        // Existing authorized exact-mapping path. No minting here: a stream
        // must already have a conversation mapping and exactly two members.
        let stored_pair = fetch_dm_lookup_for_pair(&self.session, &req.project_id, pair_a, pair_b)
            .await
            .map_err(|e| backend_status("direct sync mapping lookup failed", &*e))?
            .ok_or_else(|| {
                Status::failed_precondition(
                    "no canonical conversation mapping exists for the supplied pair",
                )
            })?;
        if stored_pair.user_id_1.as_str() != pair_a || stored_pair.user_id_2.as_str() != pair_b {
            tracing::error!(
                project_id = %req.project_id,
                pair_a,
                pair_b,
                stored_user_1 = %stored_pair.user_id_1,
                stored_user_2 = %stored_pair.user_id_2,
                "refusing direct sync publish: stored mapping does not match the pair"
            );
            return Err(Status::failed_precondition(
                "stored canonical mapping does not match the requested pair",
            ));
        }
        let conversation_id = stored_pair.conversation_id;
        if conversation_id.is_empty() {
            return Err(Status::failed_precondition(
                "canonical conversation mapping is empty",
            ));
        }

        match verify_conversation_pair(&self.session, &req.project_id, &conversation_id, pair_a)
            .await
        {
            Ok((verdict, Some(other))) if verdict.is_exact() && other.as_str() == pair_b => {}
            Ok((verdict, other)) => {
                tracing::error!(
                    project_id = %req.project_id,
                    conversation_id,
                    pair_a,
                    pair_b,
                    ?verdict,
                    ?other,
                    "refusing direct sync publish: conversation pair is not exact"
                );
                return Err(Status::failed_precondition(
                    "conversation pair mapping is not exact",
                ));
            }
            Err(e) => {
                return Err(backend_status("conversation pair verification failed", &*e));
            }
        }

        // Read every already-persisted canonical row. The batch supplies only
        // the position and identity; content/timestamp come from Scylla.
        let mut batch = Vec::with_capacity(entries.len());
        for (stream_seq, message_id) in entries {
            let stored = fetch_direct_message_by_id(
                &self.session,
                &req.project_id,
                &conversation_id,
                message_id,
            )
            .await
            .map_err(|e| backend_status("canonical direct message lookup failed", &*e))?
            .ok_or_else(|| Status::unavailable("canonical direct message is not visible yet"))?;

            let (row_a, row_b) = canonical_pair(&stored.sender_id, &stored.recipient_id);
            if stored.message_id != message_id || row_a != pair_a || row_b != pair_b {
                tracing::error!(
                    project_id = %req.project_id,
                    conversation_id,
                    stream_seq,
                    message_id = %message_id,
                    stored_sender = %stored.sender_id,
                    stored_recipient = %stored.recipient_id,
                    "refusing direct sync publish: canonical row does not match the pair/id"
                );
                return Err(Status::failed_precondition(
                    "stored canonical row does not match the requested pair and id",
                ));
            }

            batch.push(ProjectedMessage {
                seq: stream_seq,
                conversation_id: stored.conversation_id,
                message_id: stored.message_id,
                sender_id: stored.sender_id,
                recipient_id: stored.recipient_id,
                message_text: stored.message_text,
                created_at: stored.created_at,
                client_message_id: stored.client_message_id,
            });
        }

        let stream = StreamKey::direct(req.dataset_epoch, &req.project_id, pair_a, pair_b)
            .map_err(|e| publish_projection_status("invalid direct sync stream", e))?;

        // A new stream starts at zero. An already-existing head is adopted by
        // publish_interval only through its exact-row verification and CAS; a
        // concurrent creator that advanced it is left to the normal conflict
        // path.
        match projection.read_head(&stream).await {
            Ok(None) => match projection.create_zero_head(&stream, 0).await {
                Ok(_) | Err(ProjectionError::HeadConflict { .. }) => {}
                Err(error) => {
                    return Err(publish_projection_status(
                        "could not create direct sync head",
                        error,
                    ));
                }
            },
            Ok(Some(_)) => {}
            Err(error) => {
                return Err(publish_projection_status(
                    "could not read direct sync head",
                    error,
                ));
            }
        }

        let published = projection
            .publish_interval(&stream, &batch)
            .await
            .map_err(|e| publish_projection_status("publish direct sync projection failed", e))?;

        Ok(Response::new(PublishDirectSyncResponse {
            published_through_seq: published.published_seq,
        }))
    }

    async fn read_direct_sync(
        &self,
        request: Request<ReadDirectSyncRequest>,
    ) -> Result<Response<ReadDirectSyncResponse>, Status> {
        let authority = self.authorize_authority(&request)?;
        let projection = self.sync_projection()?;
        let req = request.into_inner();

        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.caller_user_id)
            || !within_id_bound(&req.peer_user_id)
        {
            return Err(Status::invalid_argument(
                "project_id, caller_user_id and peer_user_id are required",
            ));
        }
        if req.caller_user_id == req.peer_user_id {
            return Err(Status::invalid_argument(
                "caller_user_id and peer_user_id must differ",
            ));
        }
        if req.dataset_epoch < 0 {
            return Err(Status::invalid_argument(
                "dataset_epoch must be non-negative",
            ));
        }

        // The gateway supplies the authenticated caller and the peer it
        // resolved from that session. This service derives the exact stream
        // itself; it never accepts a client-asserted conversation or peer.
        let stream = StreamKey::direct(
            req.dataset_epoch,
            &req.project_id,
            &req.caller_user_id,
            &req.peer_user_id,
        )
        .map_err(|e| read_projection_status("invalid direct sync stream", e))?;

        let start_seq = if req.cursor.is_empty() {
            0
        } else {
            if req.cursor.len() > MAX_SYNC_CURSOR_BYTES {
                return Err(Status::failed_precondition(
                    "sync cursor is too large for this stream",
                ));
            }
            let cursor = decode_sync_cursor(&req.cursor)
                .map_err(|e| read_projection_status("invalid direct sync cursor", e))?;

            // Re-validate the embedded key against the canonical v1 framing,
            // then require it to be exactly the stream derived from the
            // authenticated caller/peer and the requested epoch.
            let cursor_stream = StreamKey::decode(cursor.epoch, &cursor.stream_key)
                .map_err(|e| read_projection_status("invalid direct sync cursor stream", e))?;

            if cursor.epoch != req.dataset_epoch
                || cursor.stream_kind != stream.kind()
                || cursor_stream != stream
            {
                return Err(Status::failed_precondition(
                    "sync cursor does not belong to this dataset epoch and exact stream",
                ));
            }
            cursor.seq
        };

        let row_limit = if req.limit <= 0 {
            MAX_PAGE_ROWS
        } else {
            (req.limit as usize).min(MAX_PAGE_ROWS)
        };

        let page = projection
            .read_page(&stream, start_seq, row_limit, MAX_BUCKETS_PER_PAGE)
            .await
            .map_err(|e| read_projection_status("read direct sync projection failed", e))?;

        // Defence in depth: the partition key already binds the exact pair,
        // but a corrupt projected row must not leak a foreign participant.
        let (expected_a, expected_b) = canonical_pair(&req.caller_user_id, &req.peer_user_id);
        for row in &page.rows {
            let (row_a, row_b) = canonical_pair(&row.sender_id, &row.recipient_id);
            if row.conversation_id.is_empty() || row_a != expected_a || row_b != expected_b {
                tracing::error!(
                    project_id = %req.project_id,
                    caller_user_id = %req.caller_user_id,
                    peer_user_id = %req.peer_user_id,
                    stream_seq = row.seq,
                    conversation_id = %row.conversation_id,
                    sender_id = %row.sender_id,
                    recipient_id = %row.recipient_id,
                    "refusing direct sync read: projected row is outside the exact pair"
                );
                return Err(Status::failed_precondition(
                    "direct sync projection contains a row outside the exact pair",
                ));
            }
        }

        let messages: Vec<crate::chat_service::DirectMessage> = page
            .rows
            .into_iter()
            .map(projected_message_to_proto)
            .collect();

        // The returned cursor advances only through the rows delivered (or the
        // unchanged starting position when the page is empty).
        let next_cursor = encode_sync_cursor(&stream, page.next_seq)
            .map_err(|e| read_projection_status("encode direct sync cursor failed", e))?;

        Ok(Response::new(ReadDirectSyncResponse {
            messages,
            next_cursor,
            has_more: page.has_more,
        }))
    }

    async fn publish_room_sync(
        &self,
        request: Request<PublishRoomSyncRequest>,
    ) -> Result<Response<PublishRoomSyncResponse>, Status> {
        let authority = self.authorize_authority(&request)?;
        let projection = self.sync_projection()?;
        let req = request.into_inner();

        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }
        if !within_id_bound(&req.project_id) || !within_id_bound(&req.room_id) {
            return Err(Status::invalid_argument(
                "project_id and room_id are required",
            ));
        }
        if req.dataset_epoch < 0 {
            return Err(Status::invalid_argument(
                "dataset_epoch must be non-negative",
            ));
        }
        if req.batch.is_empty() {
            return Err(Status::invalid_argument("batch must not be empty"));
        }
        if req.batch.len() > MAX_PUBLISH_BATCH_ROWS {
            return Err(Status::invalid_argument(format!(
                "batch exceeds the maximum of {MAX_PUBLISH_BATCH_ROWS} rows"
            )));
        }

        // The top-level room_id fixes the typed stream. Batch entries may have
        // different senders, but no entry can name another room or body.
        let mut entries = Vec::with_capacity(req.batch.len());
        let mut seen_message_ids = std::collections::HashSet::with_capacity(req.batch.len());
        let mut previous_seq: Option<i64> = None;
        for entry in &req.batch {
            if !within_id_bound(&entry.sender_id) {
                return Err(Status::invalid_argument("sender_id is required"));
            }
            if entry.stream_seq <= 0 {
                return Err(Status::invalid_argument(
                    "stream_seq must be a positive dense position",
                ));
            }
            if let Some(previous) = previous_seq {
                let expected = previous.checked_add(1).ok_or_else(|| {
                    Status::invalid_argument("stream_seq is at the sequence ceiling")
                })?;
                if entry.stream_seq != expected {
                    return Err(Status::invalid_argument(
                        "batch stream_seq values must be contiguous and increasing",
                    ));
                }
            }

            let message_id = if !within_id_bound(&entry.message_id) {
                return Err(Status::invalid_argument("message_id is required"));
            } else {
                Uuid::parse_str(&entry.message_id)
                    .map_err(|_| Status::invalid_argument("message_id must be a UUID"))?
            };
            if !is_timeuuid(message_id) {
                return Err(Status::invalid_argument(
                    "message_id must be an RFC 4122 v1 (time) UUID",
                ));
            }
            if !seen_message_ids.insert(message_id) {
                return Err(Status::invalid_argument(
                    "batch must not repeat a canonical message id",
                ));
            }

            previous_seq = Some(entry.stream_seq);
            entries.push((entry.stream_seq, entry.sender_id.clone(), message_id));
        }

        // The only body/identity proof is the persisted room_messages row in
        // the exact project/room partition. No room ACL is evaluated here.
        let mut batch = Vec::with_capacity(entries.len());
        for (stream_seq, sender_id, message_id) in entries {
            let stored =
                fetch_room_message_by_id(&self.session, &req.project_id, &req.room_id, message_id)
                    .await
                    .map_err(|e| backend_status("canonical room message lookup failed", &*e))?
                    .ok_or_else(|| {
                        Status::unavailable("canonical room message is not visible yet")
                    })?;

            if stored.message_id != message_id
                || stored.room_id != req.room_id
                || stored.sender_id != sender_id
            {
                tracing::error!(
                    project_id = %req.project_id,
                    room_id = %req.room_id,
                    stream_seq,
                    message_id = %message_id,
                    requested_sender = %sender_id,
                    stored_sender = %stored.sender_id,
                    "refusing room sync publish: canonical row does not match the room/sender/id"
                );
                return Err(Status::failed_precondition(
                    "stored canonical room row does not match the requested room, sender and id",
                ));
            }

            batch.push(ProjectedMessage {
                seq: stream_seq,
                conversation_id: req.room_id.clone(),
                message_id: stored.message_id,
                sender_id: stored.sender_id,
                // Room projection rows carry no second participant.
                recipient_id: String::new(),
                message_text: stored.content,
                created_at: stored.created_at,
                client_message_id: stored.client_message_id,
            });
        }

        let stream = StreamKey::room(req.dataset_epoch, &req.project_id, &req.room_id)
            .map_err(|e| publish_projection_status("invalid room sync stream", e))?;

        match projection.read_head(&stream).await {
            Ok(None) => match projection.create_zero_head(&stream, 0).await {
                Ok(_) | Err(ProjectionError::HeadConflict { .. }) => {}
                Err(error) => {
                    return Err(publish_projection_status(
                        "could not create room sync head",
                        error,
                    ));
                }
            },
            Ok(Some(_)) => {}
            Err(error) => {
                return Err(publish_projection_status(
                    "could not read room sync head",
                    error,
                ));
            }
        }

        let published = projection
            .publish_interval(&stream, &batch)
            .await
            .map_err(|e| publish_projection_status("publish room sync projection failed", e))?;

        Ok(Response::new(PublishRoomSyncResponse {
            published_through_seq: published.published_seq,
        }))
    }

    async fn read_room_sync(
        &self,
        request: Request<ReadRoomSyncRequest>,
    ) -> Result<Response<ReadRoomSyncResponse>, Status> {
        let authority = self.authorize_authority(&request)?;
        let projection = self.sync_projection()?;
        let req = request.into_inner();

        if !authority.is_authority_project(&req.project_id) {
            return Err(Status::permission_denied(
                "project is not the enrolled authority scope",
            ));
        }
        if !within_id_bound(&req.project_id)
            || !within_id_bound(&req.caller_user_id)
            || !within_id_bound(&req.room_id)
        {
            return Err(Status::invalid_argument(
                "project_id, caller_user_id and room_id are required",
            ));
        }
        if req.dataset_epoch < 0 {
            return Err(Status::invalid_argument(
                "dataset_epoch must be non-negative",
            ));
        }

        // The gateway has already checked exact current live room membership.
        // This service binds the read to the exact typed room stream; it does
        // not evaluate or claim a durable room ACL.
        let stream = StreamKey::room(req.dataset_epoch, &req.project_id, &req.room_id)
            .map_err(|e| read_projection_status("invalid room sync stream", e))?;

        let start_seq = if req.cursor.is_empty() {
            0
        } else {
            if req.cursor.len() > MAX_SYNC_CURSOR_BYTES {
                return Err(Status::failed_precondition(
                    "sync cursor is too large for this stream",
                ));
            }
            let cursor = decode_sync_cursor(&req.cursor)
                .map_err(|e| read_projection_status("invalid room sync cursor", e))?;

            let cursor_stream = StreamKey::decode(cursor.epoch, &cursor.stream_key)
                .map_err(|e| read_projection_status("invalid room sync cursor stream", e))?;

            if cursor.epoch != req.dataset_epoch
                || cursor.stream_kind != stream.kind()
                || cursor_stream != stream
            {
                return Err(Status::failed_precondition(
                    "sync cursor does not belong to this dataset epoch and exact room",
                ));
            }
            cursor.seq
        };

        let row_limit = if req.limit <= 0 {
            MAX_PAGE_ROWS
        } else {
            (req.limit as usize).min(MAX_PAGE_ROWS)
        };

        let page = projection
            .read_page(&stream, start_seq, row_limit, MAX_BUCKETS_PER_PAGE)
            .await
            .map_err(|e| read_projection_status("read room sync projection failed", e))?;

        // The partition key already binds the exact room, but fail closed on a
        // row that does not carry the expected room-only shape.
        for row in &page.rows {
            if row.conversation_id != req.room_id
                || !row.recipient_id.is_empty()
                || !within_id_bound(&row.sender_id)
            {
                tracing::error!(
                    project_id = %req.project_id,
                    room_id = %req.room_id,
                    stream_seq = row.seq,
                    conversation_id = %row.conversation_id,
                    sender_id = %row.sender_id,
                    recipient_id = %row.recipient_id,
                    "refusing room sync read: projected row is inconsistent"
                );
                return Err(Status::failed_precondition(
                    "room sync projection contains an inconsistent row",
                ));
            }
        }

        let messages: Vec<RoomMessage> = page
            .rows
            .into_iter()
            .map(projected_room_message_to_proto)
            .collect();

        let next_cursor = encode_sync_cursor(&stream, page.next_seq)
            .map_err(|e| read_projection_status("encode room sync cursor failed", e))?;

        Ok(Response::new(ReadRoomSyncResponse {
            messages,
            next_cursor,
            has_more: page.has_more,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_dm(client_message_id: Option<Uuid>) -> DbMessage {
        DbMessage {
            conversation_id: "conversation".to_string(),
            message_id: Uuid::now_v1(&[1, 2, 3, 4, 5, 6]),
            sender_id: "alice".to_string(),
            recipient_id: "bob".to_string(),
            message_text: "hello".to_string(),
            created_at: CqlTimestamp(1_700_000_000_000),
            client_message_id,
        }
    }

    fn stored_room_message(client_message_id: Option<Uuid>) -> DbRoomMessage {
        DbRoomMessage {
            room_id: "room-1".to_string(),
            message_id: Uuid::now_v1(&[1, 2, 3, 4, 5, 6]),
            sender_id: "alice".to_string(),
            content: "hello room".to_string(),
            created_at: CqlTimestamp(1_700_000_000_000),
            client_message_id,
        }
    }

    #[test]
    fn direct_message_mapping_carries_the_stored_client_id() {
        let client_message_id = Uuid::new_v4();
        let proto = direct_message_to_proto(stored_dm(Some(client_message_id)));

        assert_eq!(proto.client_message_id, client_message_id.to_string());
        assert_eq!(proto.conversation_id, "conversation");
        assert_eq!(proto.sender_id, "alice");
        assert_eq!(proto.created_at, 1_700_000_000_000);
    }

    #[test]
    fn room_message_mapping_carries_the_stored_client_id() {
        let client_message_id = Uuid::new_v4();
        let proto = room_message_to_proto(stored_room_message(Some(client_message_id)));

        assert_eq!(proto.client_message_id, client_message_id.to_string());
        assert_eq!(proto.room_id, "room-1");
        assert_eq!(proto.content, "hello room");
    }

    #[test]
    fn legacy_rows_map_to_an_absent_client_id() {
        // Rows written before the column existed are NULL, not an empty uuid.
        // Proto3 has no presence for `string`, so absence is `""` — a value the
        // write path rejects, so it cannot be mistaken for a real key.
        assert_eq!(
            direct_message_to_proto(stored_dm(None)).client_message_id,
            ""
        );
        assert_eq!(
            room_message_to_proto(stored_room_message(None)).client_message_id,
            ""
        );
    }

    #[test]
    fn only_participants_may_resolve_a_conversation() {
        assert!(caller_is_participant("alice", "alice", "bob"));
        assert!(caller_is_participant("bob", "alice", "bob"));
    }

    #[test]
    fn list_truncation_is_explicit_not_silent() {
        const PAGE: usize = 100;
        // Target reached with rows left in the page: definitely more.
        assert!(list_scan_truncated(true, 50, PAGE, PAGE, false));
        // Target reached on the last row of a full page: the next row may be
        // on the following page, so the list is not provably complete.
        assert!(list_scan_truncated(true, PAGE, PAGE, PAGE, false));
        // Target reached on the last row of a short page: exhausted.
        assert!(!list_scan_truncated(true, 40, 40, PAGE, false));
        // Budget ended on a full page without reaching the target: truncated.
        assert!(list_scan_truncated(false, PAGE, PAGE, PAGE, true));
        // Budget ended on a short page without reaching the target: exhausted.
        assert!(!list_scan_truncated(false, 40, 40, PAGE, true));
        // A full page that is not the last allowed one is not itself truncation.
        assert!(!list_scan_truncated(false, PAGE, PAGE, PAGE, false));
    }

    #[test]
    fn third_parties_and_empty_callers_are_rejected() {
        assert!(!caller_is_participant("carol", "alice", "bob"));
        assert!(!caller_is_participant("", "alice", "bob"));
    }

    #[test]
    fn identifiers_and_content_are_bounded() {
        assert!(within_id_bound("user-1"));
        assert!(!within_id_bound(""));
        assert!(!within_id_bound(&"a".repeat(MAX_ID_LEN + 1)));

        assert!(within_content_bound("hello"));
        assert!(within_content_bound(&"a".repeat(MAX_CONTENT_CHARS)));
        assert!(!within_content_bound(&"a".repeat(MAX_CONTENT_CHARS + 1)));
    }

    fn receipt_target(sender: &str, recipient: &str) -> ReadReceiptTarget {
        ReadReceiptTarget {
            sender_id: sender.to_string(),
            recipient_id: recipient.to_string(),
            created_at: CqlTimestamp(0),
        }
    }

    #[test]
    fn read_receipts_notify_the_other_participant() {
        // Alice's message read by Bob: notify Alice.
        let from_alice = receipt_target("alice", "bob");
        assert_eq!(
            notification_recipient(&from_alice, "bob").ok(),
            Some("alice")
        );

        // Bob may report his own newest message as the cursor; Bob is still
        // the reader, so Alice is the one notified.
        assert_eq!(
            notification_recipient(&from_alice, "alice").ok(),
            Some("bob")
        );

        // Outsiders and self-conversations are invalid.
        assert!(notification_recipient(&from_alice, "carol").is_err());
        assert!(notification_recipient(&receipt_target("alice", "alice"), "alice").is_err());
    }

    #[test]
    fn receipt_input_requires_ids_and_a_server_message_uuid() {
        let node = [9, 8, 7, 6, 5, 4];
        let message_id = Uuid::now_v1(&node).to_string();

        assert!(parse_receipt_input("proj", "conv", "bob", &message_id).is_ok());

        assert!(matches!(
            parse_receipt_input("", "conv", "bob", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "", "bob", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "conv", "", &message_id),
            Err(ReceiptRejection::Rejected(_))
        ));
        assert!(matches!(
            parse_receipt_input("proj", "conv", "bob", "not-a-uuid"),
            Err(ReceiptRejection::Rejected(_))
        ));
        // A v4 id has no embedded time, so it cannot order a cursor.
        assert!(matches!(
            parse_receipt_input("proj", "conv", "bob", &Uuid::new_v4().to_string()),
            Err(ReceiptRejection::Rejected(_))
        ));
    }

    #[test]
    fn client_message_id_validation_rejects_bad_keys_before_any_lookup() {
        for bad in ["", "   ", "\n\t", "not-a-uuid", "{}"] {
            let error = parse_client_message_id(bad).expect_err(bad);
            assert_eq!(
                error.code(),
                tonic::Code::InvalidArgument,
                "client id {bad:?} must be rejected"
            );
        }

        let nil = Uuid::nil().to_string();
        assert_eq!(
            parse_client_message_id(&nil).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );

        let valid = Uuid::new_v4();
        assert_eq!(parse_client_message_id(&valid.to_string()).unwrap(), valid);
        // Surrounding whitespace is tolerated: the key is the UUID.
        assert_eq!(
            parse_client_message_id(&format!("  {valid}  ")).unwrap(),
            valid
        );
    }
}
