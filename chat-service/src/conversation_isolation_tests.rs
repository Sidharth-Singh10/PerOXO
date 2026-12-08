//! Conversation-isolation regression tests against a disposable Scylla node.
//!
//! These mirror `tests_scylla.rs`: `#[ignore]` so plain `cargo test` never
//! touches a cluster. Run with `SCYLLA_TEST_HOST=<disposable node>` and
//! `SCYLLA_CONSISTENCY=One`.
//!
//! The unit tests in `conversation_isolation.rs` cover the algebra and the
//! total containment decision. These tests exercise the RPC paths the unit
//! tests cannot: minting, pair lookup, membership rows, the exact-pair read
//! gate, list filtering, and the fail-closed behaviour on a malformed
//! partition.
//!
//! Every test uses a unique project id and deletes only the exact partitions
//! and keys it created. Cleanup failures are test failures, not ignored: an
//! ignored delete is how stale rows survive from one run into the next.

use std::sync::Arc;

use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::statement::Consistency;
use scylla::value::{CqlTimestamp, CqlTimeuuid};
use tonic::Request;
use uuid::v1::Timestamp as V1Timestamp;
use uuid::{ContextV1, Uuid};

use crate::chat_service::{
    ClaimMessageIdentityRequest, FetchConversationHistoryRequest, FetchUserConversationsRequest,
    GetPaginatedMessagesRequest, MarkConversationReadRequest, MessageKind, SyncMessagesRequest,
    TenantUserId, ValidateReadReceiptRequest, WriteDmRequest, chat_service_server::ChatService,
};
use crate::chat_services::ChatServiceImpl;
use crate::conversation_isolation::{PairVerdict, legacy_conversation_id};
use crate::queries::{
    KIND_DIRECT, conversation_membership, getsert_conversation_id, verify_conversation_pair,
};

static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCHEMA_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

const NODE: [u8; 6] = [7, 7, 7, 7, 7, 7];

fn host() -> String {
    std::env::var("SCYLLA_TEST_HOST").expect(
        "SCYLLA_TEST_HOST must name the disposable test node (e.g. 127.0.0.1:19043); \
         it has no default so a shared cluster can never be touched",
    )
}

async fn ensure_schema() {
    SCHEMA_READY
        .get_or_init(|| async {
            let _guard = MIGRATION_LOCK.lock().await;
            crate::migrations::migration::run_database_migrations(&host())
                .await
                .expect("run affinity migrations");
        })
        .await;
}

async fn test_session() -> Session {
    assert_eq!(
        crate::utils::write_consistency(),
        Consistency::One,
        "run the integration tests with SCYLLA_CONSISTENCY=One on a single-node test cluster"
    );
    ensure_schema().await;

    let profile = ExecutionProfile::builder()
        .consistency(Consistency::One)
        .build();

    SessionBuilder::new()
        .known_node(host())
        .default_execution_profile_handle(profile.into_handle())
        .build()
        .await
        .expect("connect to the disposable Scylla node")
}

fn project() -> String {
    format!("proj_isolation_{}", Uuid::new_v4().simple())
}

/// A v1 uuid at `millis`, offset by `extra_100ns` inside the same millisecond.
fn v1_at(millis: i64, extra_100ns: u32) -> Uuid {
    assert!(extra_100ns < 1_000_000);
    let context = ContextV1::new(0);
    let seconds = (millis / 1_000) as u64;
    let nanos = ((millis % 1_000) * 1_000_000) as u32 + extra_100ns;
    Uuid::new_v1(V1Timestamp::from_unix(&context, seconds, nanos), &NODE)
}

async fn service(session: &Arc<Session>) -> ChatServiceImpl {
    let queries = crate::prepare_queries(session)
        .await
        .expect("prepare queries");
    ChatServiceImpl::new(Arc::clone(session), queries)
}

// --- exact-key seeding ------------------------------------------------------

async fn seed_pair(
    session: &Session,
    project: &str,
    user_a: &str,
    user_b: &str,
    conversation: &str,
) {
    let (user_id_1, user_id_2) = if user_a < user_b {
        (user_a, user_b)
    } else {
        (user_b, user_a)
    };
    session
        .query_unpaged(
            "INSERT INTO affinity.dm_lookup \
             (project_id, user_id_1, user_id_2, conversation_id, created_at) \
             VALUES (?, ?, ?, ?, toTimestamp(now()))",
            (project, user_id_1, user_id_2, conversation),
        )
        .await
        .expect("seed dm_lookup");
}

async fn seed_member(session: &Session, project: &str, conversation: &str, user: &str) {
    session
        .query_unpaged(
            "INSERT INTO affinity.conversation_members \
             (project_id, conversation_id, user_id) VALUES (?, ?, ?)",
            (project, conversation, user),
        )
        .await
        .expect("seed member");
}

async fn seed_list_row(session: &Session, project: &str, user: &str, conversation: &str) {
    session
        .query_unpaged(
            "INSERT INTO affinity.user_conversations \
             (project_id, user_id, conversation_id, last_message, last_message_id) \
             VALUES (?, ?, ?, null, null)",
            (project, user, conversation),
        )
        .await
        .expect("seed user conversation");
}

async fn seed_list_row_with_projection(
    session: &Session,
    project: &str,
    user: &str,
    conversation: &str,
    last_message: Option<CqlTimestamp>,
    last_message_id: Option<Uuid>,
) {
    session
        .query_unpaged(
            "INSERT INTO affinity.user_conversations \
             (project_id, user_id, conversation_id, last_message, last_message_id) \
             VALUES (?, ?, ?, ?, ?)",
            (
                project,
                user,
                conversation,
                last_message,
                last_message_id.map(CqlTimeuuid::from),
            ),
        )
        .await
        .expect("seed user conversation projection");
}

async fn insert_message(
    session: &Session,
    project: &str,
    conversation: &str,
    message_id: Uuid,
    sender: &str,
    recipient: &str,
    text: &str,
    created_at_ms: i64,
) {
    session
        .query_unpaged(
            "INSERT INTO affinity.direct_messages \
             (project_id, conversation_id, message_id, sender_id, recipient_id, \
              message_text, created_at, client_message_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, null)",
            (
                project,
                conversation,
                CqlTimeuuid::from(message_id),
                sender,
                recipient,
                text,
                CqlTimestamp(created_at_ms),
            ),
        )
        .await
        .expect("seed direct message");
}

async fn seed_read_state(
    session: &Session,
    project: &str,
    conversation: &str,
    reader: &str,
    through: Uuid,
) {
    session
        .query_unpaged(
            "INSERT INTO affinity.conversation_read_state \
             (project_id, conversation_id, reader_id, through_message_id, \
              through_timestamp, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            (
                project,
                conversation,
                reader,
                CqlTimeuuid::from(through),
                CqlTimestamp(1_700_000_000_000),
                CqlTimestamp(1_700_000_000_000),
            ),
        )
        .await
        .expect("seed read state");
}

// --- exact-key cleanup ------------------------------------------------------

async fn delete_pair(session: &Session, project: &str, user_a: &str, user_b: &str) {
    let (user_id_1, user_id_2) = if user_a < user_b {
        (user_a, user_b)
    } else {
        (user_b, user_a)
    };
    session
        .query_unpaged(
            "DELETE FROM affinity.dm_lookup \
             WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?",
            (project, user_id_1, user_id_2),
        )
        .await
        .expect("delete dm_lookup row");
}

async fn delete_member(session: &Session, project: &str, conversation: &str, user: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.conversation_members \
             WHERE project_id = ? AND conversation_id = ? AND user_id = ?",
            (project, conversation, user),
        )
        .await
        .expect("delete member row");
}

async fn delete_messages(session: &Session, project: &str, conversation: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ?",
            (project, conversation),
        )
        .await
        .expect("delete message partition");
}

async fn delete_list_row(session: &Session, project: &str, user: &str, conversation: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.user_conversations \
             WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
            (project, user, conversation),
        )
        .await
        .expect("delete user conversation row");
}

async fn delete_read_state(session: &Session, project: &str, conversation: &str, reader: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.conversation_read_state \
             WHERE project_id = ? AND conversation_id = ? AND reader_id = ?",
            (project, conversation, reader),
        )
        .await
        .expect("delete read state row");
}

async fn delete_claim(
    session: &Session,
    project: &str,
    sender: &str,
    kind: i8,
    destination: &str,
    client_message_id: Uuid,
) {
    session
        .query_unpaged(
            "DELETE FROM affinity.message_identity \
             WHERE project_id = ? AND sender_id = ? AND kind = ? \
             AND destination_id = ? AND client_message_id = ?",
            (project, sender, kind, destination, client_message_id),
        )
        .await
        .expect("delete message identity row");
}

// --- RPC helpers ------------------------------------------------------------

async fn fetch_list(
    service: &ChatServiceImpl,
    project: &str,
    user: &str,
) -> crate::chat_service::FetchUserConversationsResponse {
    ChatService::fetch_user_conversations(
        service,
        Request::new(FetchUserConversationsRequest {
            tenant_user_id: Some(TenantUserId {
                project_id: project.to_string(),
                user_id: user.to_string(),
            }),
        }),
    )
    .await
    .expect("FetchUserConversations RPC")
    .into_inner()
}

async fn fetch_history(
    service: &ChatServiceImpl,
    project: &str,
    conversation: &str,
    caller: &str,
) -> Result<crate::chat_service::FetchConversationHistoryResponse, tonic::Status> {
    ChatService::fetch_conversation_history(
        service,
        Request::new(FetchConversationHistoryRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            caller_user_id: caller.to_string(),
        }),
    )
    .await
    .map(|response| response.into_inner())
}

async fn fetch_page(
    service: &ChatServiceImpl,
    project: &str,
    conversation: &str,
    caller: &str,
) -> Result<crate::chat_service::GetPaginatedMessagesResponse, tonic::Status> {
    ChatService::get_paginated_messages(
        service,
        Request::new(GetPaginatedMessagesRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            cursor_message_id: String::new(),
            caller_user_id: caller.to_string(),
        }),
    )
    .await
    .map(|response| response.into_inner())
}

async fn sync(
    service: &ChatServiceImpl,
    project: &str,
    conversation: &str,
    caller: &str,
    last_message_id: Uuid,
) -> Result<crate::chat_service::SyncMessagesResponse, tonic::Status> {
    ChatService::sync_messages(
        service,
        Request::new(SyncMessagesRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            last_message_id: last_message_id.to_string(),
            caller_user_id: caller.to_string(),
        }),
    )
    .await
    .map(|response| response.into_inner())
}

async fn validate_receipt(
    service: &ChatServiceImpl,
    project: &str,
    conversation: &str,
    reader: &str,
    through: Uuid,
) -> crate::chat_service::ValidateReadReceiptResponse {
    ChatService::validate_read_receipt(
        service,
        Request::new(ValidateReadReceiptRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            reader_user_id: reader.to_string(),
            through_message_id: through.to_string(),
        }),
    )
    .await
    .expect("ValidateReadReceipt RPC")
    .into_inner()
}

async fn mark_read(
    service: &ChatServiceImpl,
    project: &str,
    conversation: &str,
    reader: &str,
    through: Uuid,
) -> crate::chat_service::MarkConversationReadResponse {
    ChatService::mark_conversation_read(
        service,
        Request::new(MarkConversationReadRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            reader_user_id: reader.to_string(),
            through_message_id: through.to_string(),
        }),
    )
    .await
    .expect("MarkConversationRead RPC")
    .into_inner()
}

async fn claim_identity(
    service: &ChatServiceImpl,
    project: &str,
    sender: &str,
    destination: &str,
    client_message_id: &str,
) -> crate::chat_service::ClaimMessageIdentityResponse {
    ChatService::claim_message_identity(
        service,
        Request::new(ClaimMessageIdentityRequest {
            project_id: project.to_string(),
            sender_id: sender.to_string(),
            kind: MessageKind::Direct as i32,
            destination_id: destination.to_string(),
            client_message_id: client_message_id.to_string(),
            content: "isolation regression".to_string(),
        }),
    )
    .await
    .expect("ClaimMessageIdentity RPC")
    .into_inner()
}

async fn count_members(session: &Session, project: &str, conversation: &str) -> usize {
    crate::queries::fetch_conversation_members(session, project, conversation)
        .await
        .expect("fetch members")
        .len()
}

async fn count_messages(session: &Session, project: &str, conversation: &str) -> usize {
    let rows = session
        .query_unpaged(
            "SELECT message_id FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ?",
            (project, conversation),
        )
        .await
        .expect("count messages");
    rows.into_rows_result()
        .expect("message rows")
        .rows::<(CqlTimeuuid,)>()
        .expect("typed rows")
        .count()
}

async fn count_user_conversations(
    session: &Session,
    project: &str,
    user: &str,
    conversation: &str,
) -> usize {
    let rows = session
        .query_unpaged(
            "SELECT conversation_id FROM affinity.user_conversations \
             WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
            (project, user, conversation),
        )
        .await
        .expect("count user conversations");
    rows.into_rows_result()
        .expect("user conversation rows")
        .rows::<(String,)>()
        .expect("typed rows")
        .count()
}

/// A read receipt must point at a message whose parties are exactly the
/// authorised pair. A corrupted partition could hold a row whose recipient is a
/// third user; notifying that user would leak the read event across pairs.
#[tokio::test]
#[ignore]
async fn read_receipt_rejects_a_cursor_message_outside_the_pair() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let conversation = legacy_conversation_id(&project, "alice", "bob");
    let foreign_message = v1_at(1_700_000_700_000, 0);

    seed_pair(&session, &project, "alice", "bob", &conversation).await;
    seed_member(&session, &project, &conversation, "alice").await;
    seed_member(&session, &project, &conversation, "bob").await;
    insert_message(
        &session,
        &project,
        &conversation,
        foreign_message,
        "alice",
        "eve",
        "foreign",
        1_700_000_700_000,
    )
    .await;

    let receipt =
        validate_receipt(&service, &project, &conversation, "alice", foreign_message).await;
    assert!(
        !receipt.success,
        "a cursor message outside the pair must be refused"
    );
    assert!(!receipt.retryable);
    assert!(
        receipt.notify_user_id.is_empty(),
        "no user outside the pair may be notified"
    );

    let cursor = mark_read(&service, &project, &conversation, "alice", foreign_message).await;
    assert!(!cursor.success);
    assert!(!cursor.retryable);

    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "alice").await;
    delete_member(&session, &project, &conversation, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
}

/// A mark-read acknowledgement must not return an older foreign cursor that won
/// last-write-wins. The stored cursor is target-validated before its id is
/// serialized.
#[tokio::test]
#[ignore]
async fn mark_read_withholds_a_foreign_stored_cursor() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let conversation = legacy_conversation_id(&project, "alice", "bob");
    let own = v1_at(1_700_001_000_000, 0);
    let foreign = v1_at(1_700_001_000_500, 0);

    seed_pair(&session, &project, "alice", "bob", &conversation).await;
    seed_member(&session, &project, &conversation, "alice").await;
    seed_member(&session, &project, &conversation, "bob").await;
    insert_message(
        &session,
        &project,
        &conversation,
        own,
        "alice",
        "bob",
        "own",
        1_700_001_000_000,
    )
    .await;
    insert_message(
        &session,
        &project,
        &conversation,
        foreign,
        "carol",
        "dave",
        "foreign",
        1_700_001_000_500,
    )
    .await;

    // Server-timestamped row: its write time is newer than the `USING
    // TIMESTAMP` derived from `own`, so the valid advance loses.
    seed_read_state(&session, &project, &conversation, "alice", foreign).await;

    let response = mark_read(&service, &project, &conversation, "alice", own).await;
    assert!(!response.success);
    assert!(response.retryable);
    assert!(
        response.through_message_id.is_empty(),
        "a foreign stored cursor id must not be returned"
    );

    delete_read_state(&session, &project, &conversation, "alice").await;
    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "alice").await;
    delete_member(&session, &project, &conversation, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
}

/// A mapping with no member rows no longer self-heals on read or write. The
/// write is denied and the missing membership stays missing until an operator
/// backfills it.
#[tokio::test]
#[ignore]
async fn zero_member_mapping_denies_writes_without_self_healing() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let stored = Uuid::new_v4().to_string();

    seed_pair(&session, &project, "zero-a", "zero-b", &stored).await;

    let client_message_id = Uuid::new_v4();
    let claimed = claim_identity(
        &service,
        &project,
        "zero-a",
        "zero-b",
        &client_message_id.to_string(),
    )
    .await;
    assert!(claimed.created);

    let error = ChatService::write_dm(
        &service,
        Request::new(WriteDmRequest {
            project_id: project.clone(),
            sender_id: "zero-a".to_string(),
            receiver_id: "zero-b".to_string(),
            message: "isolation regression".to_string(),
            message_id: claimed.message_id.clone(),
            timestamp: claimed.timestamp,
            client_message_id: client_message_id.to_string(),
        }),
    )
    .await
    .expect_err("a mapping with no members must deny the write");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);

    assert_eq!(count_messages(&session, &project, &stored).await, 0);
    assert_eq!(
        count_members(&session, &project, &stored).await,
        0,
        "the write path must not self-heal membership"
    );
    for user in ["zero-a", "zero-b"] {
        assert_eq!(
            count_user_conversations(&session, &project, user, &stored).await,
            0
        );
    }

    delete_claim(
        &session,
        &project,
        "zero-a",
        KIND_DIRECT,
        "zero-b",
        client_message_id,
    )
    .await;
    delete_pair(&session, &project, "zero-a", "zero-b").await;
}

// --- tests ------------------------------------------------------------------

/// Two pairs that collide under the legacy delimiter encoding must receive
/// different ids, separate `dm_lookup` rows, and separate membership pairs.
#[tokio::test]
#[ignore]
async fn colliding_pairs_get_distinct_canonical_ids() {
    let session = Arc::new(test_session().await);
    let project = project();

    let (first, created_first) = getsert_conversation_id(&session, &project, "a", "b|c")
        .await
        .expect("mint first pair");
    let (second, created_second) = getsert_conversation_id(&session, &project, "a|b", "c")
        .await
        .expect("mint second pair");

    assert!(created_first && created_second);
    assert_ne!(
        first, second,
        "delimiter-ambiguous pairs must not share a conversation id"
    );
    assert_ne!(first, legacy_conversation_id(&project, "a", "b|c"));

    assert_eq!(count_members(&session, &project, &first).await, 2);
    assert_eq!(count_members(&session, &project, &second).await, 2);

    let first_members = crate::queries::fetch_conversation_members(&session, &project, &first)
        .await
        .expect("members of first");
    assert!(!first_members.contains(&"a|b".to_string()));

    for (pair, id) in [("a", first.as_str()), ("a|b", second.as_str())] {
        let (verdict, _) = verify_conversation_pair(&session, &project, id, pair)
            .await
            .expect("verify pair");
        assert!(
            verdict.is_exact(),
            "legitimate pair must verify: {verdict:?}"
        );
    }

    delete_pair(&session, &project, "a", "b|c").await;
    delete_pair(&session, &project, "a|b", "c").await;
    for (conversation, members) in [(&first, ["a", "b|c"]), (&second, ["a|b", "c"])] {
        for member in members {
            delete_member(&session, &project, conversation, member).await;
        }
    }
}

/// A conversation that already contains a legacy merged id keeps its rows, but
/// every read and list entry fails closed for both pairs. This is the
/// containment property that protects history when all four member rows are
/// still present.
#[tokio::test]
#[ignore]
async fn merged_legacy_conversation_is_denied_to_both_pairs() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let merged = legacy_conversation_id(&project, "a", "b|c");
    assert_eq!(merged, legacy_conversation_id(&project, "a|b", "c"));

    for (user_id_1, user_id_2) in [("a", "b|c"), ("a|b", "c")] {
        seed_pair(&session, &project, user_id_1, user_id_2, &merged).await;
    }
    for member in ["a", "b|c", "a|b", "c"] {
        seed_member(&session, &project, &merged, member).await;
    }
    seed_list_row(&session, &project, "a", &merged).await;

    for caller in ["a", "b|c", "a|b", "c"] {
        let (verdict, _) = verify_conversation_pair(&session, &project, &merged, caller)
            .await
            .expect("verify merged pair");
        assert_eq!(
            verdict,
            PairVerdict::MembershipCardinality { members: 3 },
            "shared legacy id must fail closed for {caller} (bounded fetch reports at least three)"
        );
        let membership = conversation_membership(&session, &project, &merged, caller)
            .await
            .expect("membership");
        assert_eq!(
            membership,
            crate::queries::Membership::Other,
            "a member of a merged id is not a participant for authorization"
        );
    }

    // The list RPC, not the raw storage helper, owns list filtering.
    for user in ["a", "a|b"] {
        let listed = fetch_list(&service, &project, user).await;
        assert!(listed.success);
        assert!(
            listed
                .conversations
                .iter()
                .all(|conversation| conversation.conversation_id != merged),
            "merged conversation must not appear in {user}'s list"
        );
        assert!(!listed.truncated);
    }

    delete_messages(&session, &project, &merged).await;
    delete_list_row(&session, &project, "a", &merged).await;
    for member in ["a", "b|c", "a|b", "c"] {
        delete_member(&session, &project, &merged, member).await;
    }
    delete_pair(&session, &project, "a", "b|c").await;
    delete_pair(&session, &project, "a|b", "c").await;
}

/// The counterexample that cardinality alone cannot catch: an interrupted
/// backfill left only one pair's member rows, so the member set looks exactly
/// like a healthy pair, yet the presented id is the ambiguous legacy derivation
/// and the partition may contain the other pair's messages. The derivation must
/// deny on its own, at every RPC, and a rejected resolution must not mutate
/// membership.
#[tokio::test]
#[ignore]
async fn interrupted_backfill_merged_legacy_id_is_denied_at_every_rpc() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let merged = legacy_conversation_id(&project, "a", "b|c");
    assert_eq!(merged, legacy_conversation_id(&project, "a|b", "c"));

    // Both pairs are mapped to the merged id, but only the (a, b|c) member rows
    // survived. The partition holds messages from both pairs.
    seed_pair(&session, &project, "a", "b|c", &merged).await;
    seed_pair(&session, &project, "a|b", "c", &merged).await;
    seed_member(&session, &project, &merged, "a").await;
    seed_member(&session, &project, &merged, "b|c").await;
    seed_list_row(&session, &project, "a", &merged).await;
    seed_list_row(&session, &project, "a|b", &merged).await;

    let own_message = v1_at(1_700_000_100_000, 0);
    let foreign_message = v1_at(1_700_000_100_500, 0);
    insert_message(
        &session,
        &project,
        &merged,
        own_message,
        "a",
        "b|c",
        "own",
        1_700_000_100_000,
    )
    .await;
    insert_message(
        &session,
        &project,
        &merged,
        foreign_message,
        "a|b",
        "c",
        "foreign",
        1_700_000_100_500,
    )
    .await;

    // Both pairs are denied, and the two surviving members are denied by the
    // legacy-derivation rule (not merely by member cardinality).
    for caller in ["a", "b|c"] {
        let (verdict, _) = verify_conversation_pair(&session, &project, &merged, caller)
            .await
            .expect("verify interrupted pair");
        assert_eq!(verdict, PairVerdict::AmbiguousLegacyPair, "caller {caller}");
        assert!(verdict.requires_operator_quarantine());
        assert_eq!(
            conversation_membership(&session, &project, &merged, caller)
                .await
                .expect("membership"),
            crate::queries::Membership::Other
        );
    }
    for caller in ["a|b", "c"] {
        let (verdict, _) = verify_conversation_pair(&session, &project, &merged, caller)
            .await
            .expect("verify missing caller");
        assert!(!verdict.is_exact());
    }

    // History, pagination, and sync all refuse the id.
    for caller in ["a", "b|c"] {
        let history = fetch_history(&service, &project, &merged, caller)
            .await
            .expect_err("history must be denied");
        assert_eq!(history.code(), tonic::Code::PermissionDenied);

        let page = fetch_page(&service, &project, &merged, caller)
            .await
            .expect_err("pagination must be denied");
        assert_eq!(page.code(), tonic::Code::PermissionDenied);

        let sync = sync(
            &service,
            &project,
            &merged,
            caller,
            v1_at(1_700_000_000_000, 0),
        )
        .await
        .expect_err("sync must be denied");
        assert_eq!(sync.code(), tonic::Code::PermissionDenied);
    }

    // Receipts and cursors are refused permanently (the data is not pending).
    let receipt = validate_receipt(&service, &project, &merged, "a", own_message).await;
    assert!(!receipt.success);
    assert!(
        !receipt.retryable,
        "a malformed mapping is a permanent quarantine, not a retryable gap"
    );
    let cursor = mark_read(&service, &project, &merged, "a", own_message).await;
    assert!(!cursor.success);
    assert!(!cursor.retryable);

    // List RPC hides the merged id for both listed users.
    for user in ["a", "a|b"] {
        let listed = fetch_list(&service, &project, user).await;
        assert!(listed.success);
        assert!(
            listed
                .conversations
                .iter()
                .all(|conversation| conversation.conversation_id != merged),
            "merged id must not be listed for {user}"
        );
    }

    // A write is refused after resolution. The identity claim exists (that is
    // the claim's own semantics) but no message row is written.
    let client_message_id = Uuid::new_v4();
    let claimed = claim_identity(
        &service,
        &project,
        "a",
        "b|c",
        &client_message_id.to_string(),
    )
    .await;
    assert!(claimed.created);
    let write = ChatService::write_dm(
        &service,
        Request::new(WriteDmRequest {
            project_id: project.clone(),
            sender_id: "a".to_string(),
            receiver_id: "b|c".to_string(),
            message: "isolation regression".to_string(),
            message_id: claimed.message_id.clone(),
            timestamp: claimed.timestamp,
            client_message_id: client_message_id.to_string(),
        }),
    )
    .await
    .expect_err("write into an ambiguous legacy id must be refused");
    assert_eq!(write.code(), tonic::Code::FailedPrecondition);

    // Existing-row resolution must not add membership or messages.
    let (resolved, created_new) = getsert_conversation_id(&session, &project, "a", "b|c")
        .await
        .expect("resolve existing row");
    assert_eq!(resolved, merged);
    assert!(!created_new);
    assert_eq!(
        count_members(&session, &project, &merged).await,
        2,
        "rejected resolution must not write membership"
    );
    assert_eq!(
        count_messages(&session, &project, &merged).await,
        2,
        "rejected write must not add a message"
    );

    delete_claim(
        &session,
        &project,
        "a",
        KIND_DIRECT,
        "b|c",
        client_message_id,
    )
    .await;
    delete_messages(&session, &project, &merged).await;
    delete_list_row(&session, &project, "a", &merged).await;
    delete_list_row(&session, &project, "a|b", &merged).await;
    delete_member(&session, &project, &merged, "a").await;
    delete_member(&session, &project, &merged, "b|c").await;
    delete_pair(&session, &project, "a", "b|c").await;
    delete_pair(&session, &project, "a|b", "c").await;
}

/// A unique legacy id with two members and a correct pair row is not collateral
/// damage: it verifies and its history is readable over the RPC.
#[tokio::test]
#[ignore]
async fn legitimate_unique_legacy_conversation_still_verifies_and_reads() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let unique = legacy_conversation_id(&project, "carol", "dave");
    let message_id = v1_at(1_700_000_200_000, 0);

    seed_pair(&session, &project, "carol", "dave", &unique).await;
    seed_member(&session, &project, &unique, "carol").await;
    seed_member(&session, &project, &unique, "dave").await;
    insert_message(
        &session,
        &project,
        &unique,
        message_id,
        "carol",
        "dave",
        "hello",
        1_700_000_200_000,
    )
    .await;

    let (verdict, other) = verify_conversation_pair(&session, &project, &unique, "carol")
        .await
        .expect("verify");
    assert_eq!(verdict, PairVerdict::Exact);
    assert_eq!(other.as_deref(), Some("dave"));

    let history = fetch_history(&service, &project, &unique, "carol")
        .await
        .expect("history must be allowed");
    assert!(history.success);
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].message_id, message_id.to_string());

    // The reverse-mapping check is not satisfied by a different id.
    let forged = Uuid::new_v4().to_string();
    let (wrong_id, _) = verify_conversation_pair(&session, &project, &forged, "carol")
        .await
        .expect("verify forged");
    assert_eq!(
        wrong_id,
        PairVerdict::MembershipCardinality { members: 0 },
        "an id with no members is not this pair's conversation"
    );

    delete_messages(&session, &project, &unique).await;
    delete_member(&session, &project, &unique, "carol").await;
    delete_member(&session, &project, &unique, "dave").await;
    delete_pair(&session, &project, "carol", "dave").await;
}

/// The canonical v2 id for a pair is unaffected by the legacy containment
/// rules, including a pair whose ids contain `|`.
#[tokio::test]
#[ignore]
async fn canonical_v2_conversation_reads_succeed() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let (conversation, created) = getsert_conversation_id(&session, &project, "v2|a", "v2b")
        .await
        .expect("mint v2");
    assert!(created);
    let message_id = v1_at(1_700_000_300_000, 0);
    insert_message(
        &session,
        &project,
        &conversation,
        message_id,
        "v2|a",
        "v2b",
        "canonical",
        1_700_000_300_000,
    )
    .await;

    let (verdict, _) = verify_conversation_pair(&session, &project, &conversation, "v2|a")
        .await
        .expect("verify v2");
    assert_eq!(verdict, PairVerdict::Exact);

    let history = fetch_history(&service, &project, &conversation, "v2|a")
        .await
        .expect("v2 history");
    assert_eq!(history.messages.len(), 1);

    let page = fetch_page(&service, &project, &conversation, "v2|a")
        .await
        .expect("v2 page");
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.next_cursor, message_id.to_string());

    let synced = sync(
        &service,
        &project,
        &conversation,
        "v2|a",
        v1_at(1_700_000_000_000, 0),
    )
    .await
    .expect("v2 sync");
    assert_eq!(synced.messages.len(), 1);
    assert!(!synced.has_more);

    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "v2|a").await;
    delete_member(&session, &project, &conversation, "v2b").await;
    delete_pair(&session, &project, "v2|a", "v2b").await;
}

/// Tenant isolation: the same pair and id string in a different project must
/// not verify, because every lookup is project-scoped.
#[tokio::test]
#[ignore]
async fn pair_verification_is_tenant_scoped() {
    let session = Arc::new(test_session().await);
    let project_a = project();
    let project_b = project();

    let (id, _) = getsert_conversation_id(&session, &project_a, "erin", "frank")
        .await
        .expect("mint");
    let (verdict, _) = verify_conversation_pair(&session, &project_b, &id, "erin")
        .await
        .expect("verify in other tenant");
    assert_eq!(verdict, PairVerdict::MembershipCardinality { members: 0 });

    delete_pair(&session, &project_a, "erin", "frank").await;
    delete_member(&session, &project_a, &id, "erin").await;
    delete_member(&session, &project_a, &id, "frank").await;
}

/// Existing-row resolution must not write membership. A pair whose `dm_lookup`
/// row points at an id with no member rows (a malformed or half-backfilled
/// conversation) stays exactly that way until an operator backfills it.
#[tokio::test]
#[ignore]
async fn existing_row_resolution_does_not_write_membership() {
    let session = Arc::new(test_session().await);
    let project = project();
    let stored = Uuid::new_v4().to_string();

    seed_pair(&session, &project, "a", "b", &stored).await;

    let (resolved, created_new) = getsert_conversation_id(&session, &project, "a", "b")
        .await
        .expect("resolve existing");
    assert_eq!(resolved, stored);
    assert!(!created_new);
    assert_eq!(
        count_members(&session, &project, &stored).await,
        0,
        "resolving an existing row must not create membership"
    );

    delete_pair(&session, &project, "a", "b").await;
}

/// The differing-candidate race: a legacy/operator writer inserts a mapping for
/// the same pair between `getsert`'s SELECT miss and its conditional create.
/// The conditional create must lose without overwriting the legacy row, and
/// the loser must return the stored mapping rather than reminting or rekeying.
#[tokio::test]
#[ignore]
async fn concurrent_legacy_insert_during_getsert_preserves_the_stored_mapping() {
    let session = Arc::new(test_session().await);
    let project = project();
    let legacy = legacy_conversation_id(&project, "race-a", "race-b");

    {
        let hook_session = Arc::clone(&session);
        let hook_project = project.clone();
        let hook_legacy = legacy.clone();
        crate::queries::BEFORE_CREATE_HOOK
            .lock()
            .expect("failpoint mutex")
            .replace((
                project.clone(),
                Box::new(move || {
                    let session = Arc::clone(&hook_session);
                    let project = hook_project.clone();
                    let legacy = hook_legacy.clone();
                    Box::pin(async move {
                        session
                            .query_unpaged(
                                "INSERT INTO affinity.dm_lookup \
                                 (project_id, user_id_1, user_id_2, conversation_id, created_at) \
                                 VALUES (?, ?, ?, ?, toTimestamp(now()))",
                                (&project, "race-a", "race-b", &legacy),
                            )
                            .await
                            .expect("legacy mapping insert");
                    })
                }),
            ));
    }

    let (resolved, created_new) = getsert_conversation_id(&session, &project, "race-a", "race-b")
        .await
        .expect("getsert under the race");

    // If the SELECT had unexpectedly found a row, the hook would not fire;
    // clear it so it cannot leak into another project's test.
    let _ = crate::queries::BEFORE_CREATE_HOOK
        .lock()
        .expect("failpoint mutex")
        .take();

    assert_eq!(
        resolved, legacy,
        "the stored legacy mapping must be preserved, not replaced by the v2 candidate"
    );
    assert!(!created_new, "the conditional create must report a loss");
    let stored = crate::queries::fetch_dm_lookup_for_pair(&session, &project, "race-a", "race-b")
        .await
        .expect("read mapping")
        .expect("stored mapping");
    assert_eq!(stored.conversation_id, legacy);
    assert_eq!(
        count_members(&session, &project, &legacy).await,
        0,
        "the loser must not write membership for an existing mapping"
    );

    delete_pair(&session, &project, "race-a", "race-b").await;
}

/// A corrupted shared random id can resolve a `dm_lookup` for (sender,
/// receiver) while its member rows belong to (sender, victim). The write path
/// must require the verified peer to be the requested receiver, not merely
/// some pair containing the sender.
#[tokio::test]
#[ignore]
async fn write_dm_rejects_a_shared_id_whose_verified_peer_is_not_the_receiver() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let shared = Uuid::new_v4().to_string();
    let sender = "sender";
    let receiver = "receiver";
    let victim = "victim";

    seed_pair(&session, &project, sender, victim, &shared).await;
    seed_pair(&session, &project, sender, receiver, &shared).await;
    seed_member(&session, &project, &shared, sender).await;
    seed_member(&session, &project, &shared, victim).await;

    let client_message_id = Uuid::new_v4();
    let claimed = claim_identity(
        &service,
        &project,
        sender,
        receiver,
        &client_message_id.to_string(),
    )
    .await;
    assert!(claimed.created);

    let error = ChatService::write_dm(
        &service,
        Request::new(WriteDmRequest {
            project_id: project.clone(),
            sender_id: sender.to_string(),
            receiver_id: receiver.to_string(),
            message: "isolation regression".to_string(),
            message_id: claimed.message_id.clone(),
            timestamp: claimed.timestamp,
            client_message_id: client_message_id.to_string(),
        }),
    )
    .await
    .expect_err("a verified peer that is not the receiver must refuse the write");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);

    assert_eq!(
        count_messages(&session, &project, &shared).await,
        0,
        "refused write must not add a message"
    );
    for user in [sender, receiver, victim] {
        assert_eq!(
            count_user_conversations(&session, &project, user, &shared).await,
            0,
            "refused write must not add a conversation-list row for {user}"
        );
    }

    // The identity claim may remain; it is not a message row.
    delete_claim(
        &session,
        &project,
        sender,
        KIND_DIRECT,
        receiver,
        client_message_id,
    )
    .await;
    delete_messages(&session, &project, &shared).await;
    delete_member(&session, &project, &shared, sender).await;
    delete_member(&session, &project, &shared, victim).await;
    delete_pair(&session, &project, sender, victim).await;
    delete_pair(&session, &project, sender, receiver).await;
}

/// Concurrent `getsert` calls for one pair converge on one id and one mapping,
/// and the member set is exactly the pair (no duplicate rows).
#[tokio::test]
#[ignore]
async fn concurrent_getsert_for_one_pair_converges() {
    let session = Arc::new(test_session().await);
    let project = project();

    let mut handles = Vec::new();
    for _ in 0..8 {
        let session = Arc::clone(&session);
        let project = project.clone();
        handles.push(tokio::spawn(async move {
            getsert_conversation_id(&session, &project, "concurrent-a", "concurrent-b")
                .await
                .expect("concurrent getsert")
                .0
        }));
    }

    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.expect("join getsert"));
    }
    let first = ids[0].clone();
    assert!(
        ids.iter().all(|id| id == &first),
        "concurrent getsert must converge on one id: {ids:?}"
    );
    assert_eq!(count_members(&session, &project, &first).await, 2);

    let mapping = crate::queries::fetch_dm_lookup_for_pair(
        &session,
        &project,
        "concurrent-a",
        "concurrent-b",
    )
    .await
    .expect("read mapping")
    .expect("mapping exists");
    assert_eq!(mapping.conversation_id, first);

    delete_member(&session, &project, &first, "concurrent-a").await;
    delete_member(&session, &project, &first, "concurrent-b").await;
    delete_pair(&session, &project, "concurrent-a", "concurrent-b").await;
}

/// A pair with **no** mapping but a legacy partition that already holds
/// messages must not be rekeyed. `getsert` fails closed instead of minting a
/// second, empty v2 thread and abandoning the history.
#[tokio::test]
#[ignore]
async fn getsert_does_not_rekey_a_pre_index_legacy_conversation() {
    let session = Arc::new(test_session().await);
    let project = project();
    let legacy = legacy_conversation_id(&project, "old", "pair");
    let message_id = v1_at(1_700_000_600_000, 0);

    insert_message(
        &session,
        &project,
        &legacy,
        message_id,
        "old",
        "pair",
        "pre-index",
        1_700_000_600_000,
    )
    .await;

    let error = getsert_conversation_id(&session, &project, "old", "pair")
        .await
        .expect_err("a pre-index conversation must not be silently rekeyed");
    assert!(
        error.to_string().contains("backfill"),
        "the failure must name the operator action: {error}"
    );

    // No v2 mapping was written for the pair.
    assert!(
        crate::queries::fetch_dm_lookup_for_pair(&session, &project, "old", "pair")
            .await
            .expect("read mapping")
            .is_none(),
        "refused rekey must not create a dm_lookup row"
    );

    delete_messages(&session, &project, &legacy).await;
}

/// A foreign row in an otherwise authorised partition must fail the whole page
/// rather than be filtered: filtering would either leak the raw last id as
/// `next_cursor` or trap the client on a page it can never advance past. History
/// may withhold the row (it has no cursor), and the withheld id must not appear.
#[tokio::test]
#[ignore]
async fn pagination_and_sync_fail_closed_on_a_foreign_row() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let conversation = legacy_conversation_id(&project, "alice", "bob");
    let own_message = v1_at(1_700_000_400_000, 0);
    let foreign_message = v1_at(1_700_000_400_500, 0);

    seed_pair(&session, &project, "alice", "bob", &conversation).await;
    seed_member(&session, &project, &conversation, "alice").await;
    seed_member(&session, &project, &conversation, "bob").await;
    insert_message(
        &session,
        &project,
        &conversation,
        own_message,
        "alice",
        "bob",
        "own",
        1_700_000_400_000,
    )
    .await;
    insert_message(
        &session,
        &project,
        &conversation,
        foreign_message,
        "mallory",
        "alice",
        "foreign",
        1_700_000_400_500,
    )
    .await;

    let page = fetch_page(&service, &project, &conversation, "alice")
        .await
        .expect_err("pagination must fail closed on a foreign row");
    assert_eq!(page.code(), tonic::Code::FailedPrecondition);
    assert!(
        !page.message().contains(&foreign_message.to_string()),
        "the error must not leak a foreign message id"
    );

    let sync = sync(
        &service,
        &project,
        &conversation,
        "alice",
        v1_at(1_700_000_000_000, 0),
    )
    .await
    .expect_err("sync must fail closed on a foreign row");
    assert_eq!(sync.code(), tonic::Code::FailedPrecondition);

    // History has no cursor, so it withholds the foreign row instead of
    // failing. The caller sees only its own pair's message.
    let history = fetch_history(&service, &project, &conversation, "alice")
        .await
        .expect("history");
    assert!(history.success);
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].message_id, own_message.to_string());
    assert!(
        !history
            .messages
            .iter()
            .any(|message| message.message_id == foreign_message.to_string())
    );

    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "alice").await;
    delete_member(&session, &project, &conversation, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
}

/// Read cursors are filtered to the authorised pair. A cursor row for a foreign
/// reader must not be returned, even when it exists in the partition.
#[tokio::test]
#[ignore]
async fn read_state_excludes_a_foreign_reader() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let conversation = legacy_conversation_id(&project, "alice", "bob");
    let message_id = v1_at(1_700_000_500_000, 0);

    seed_pair(&session, &project, "alice", "bob", &conversation).await;
    seed_member(&session, &project, &conversation, "alice").await;
    seed_member(&session, &project, &conversation, "bob").await;
    insert_message(
        &session,
        &project,
        &conversation,
        message_id,
        "alice",
        "bob",
        "hello",
        1_700_000_500_000,
    )
    .await;
    seed_read_state(&session, &project, &conversation, "alice", message_id).await;
    seed_read_state(&session, &project, &conversation, "eve", message_id).await;

    let page = fetch_page(&service, &project, &conversation, "alice")
        .await
        .expect("page");
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.read_state.len(), 1);
    assert_eq!(page.read_state[0].user_id, "alice");
    assert!(
        page.read_state.iter().all(|cursor| cursor.user_id != "eve"),
        "a foreign reader's cursor must not be returned"
    );

    delete_read_state(&session, &project, &conversation, "alice").await;
    delete_read_state(&session, &project, &conversation, "eve").await;
    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "alice").await;
    delete_member(&session, &project, &conversation, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
}

/// A historical cursor for a member can point at a foreign message that is
/// older than the current page. The page itself contains only the pair's
/// messages, so the foreign row is never seen by the page filter; without
/// validating each cursor's target, its id and timestamp would leak through
/// `read_state`. Seed 51 authorized messages so the newest 50-row page excludes
/// the older foreign target.
#[tokio::test]
#[ignore]
async fn historical_cursor_to_a_foreign_message_is_withheld() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let conversation = legacy_conversation_id(&project, "alice", "bob");
    let base = 1_700_000_800_000_i64;
    let foreign_created_at = base - 1_000;
    let foreign_id = v1_at(foreign_created_at, 0);
    let latest_id = v1_at(base + 50 * 100, 0);

    seed_pair(&session, &project, "alice", "bob", &conversation).await;
    seed_member(&session, &project, &conversation, "alice").await;
    seed_member(&session, &project, &conversation, "bob").await;

    // The corrupt historical cursor points at this foreign row.
    insert_message(
        &session,
        &project,
        &conversation,
        foreign_id,
        "carol",
        "dave",
        "foreign",
        foreign_created_at,
    )
    .await;

    // Newest 51 authorized messages; the 50-row page excludes foreign_id.
    for index in 0..=50_i64 {
        let created_at = base + index * 100;
        insert_message(
            &session,
            &project,
            &conversation,
            v1_at(created_at, 0),
            "alice",
            "bob",
            "own",
            created_at,
        )
        .await;
    }

    seed_read_state(&session, &project, &conversation, "alice", foreign_id).await;
    seed_read_state(&session, &project, &conversation, "bob", latest_id).await;

    let page = fetch_page(&service, &project, &conversation, "alice")
        .await
        .expect("pagination page");
    assert_eq!(page.messages.len(), 50);
    // Alice's cursor is withheld; Bob's valid cursor remains.
    assert!(
        page.read_state
            .iter()
            .all(|cursor| cursor.user_id != "alice")
    );
    assert!(
        page.read_state
            .iter()
            .all(|cursor| cursor.through_message_id != foreign_id.to_string())
    );
    assert!(
        page.read_state
            .iter()
            .all(|cursor| cursor.through_timestamp != foreign_created_at)
    );
    assert!(page.read_state.iter().any(|cursor| cursor.user_id == "bob"));

    // Sync from just above the foreign row returns only authorized messages,
    // so the old cursor leak would be reachable here too.
    let synced = sync(&service, &project, &conversation, "alice", foreign_id)
        .await
        .expect("sync page");
    assert!(!synced.messages.is_empty());
    assert!(
        synced
            .read_state
            .iter()
            .all(|cursor| cursor.user_id != "alice")
    );
    assert!(
        synced
            .read_state
            .iter()
            .all(|cursor| cursor.through_message_id != foreign_id.to_string())
    );
    assert!(
        synced
            .read_state
            .iter()
            .all(|cursor| cursor.through_timestamp != foreign_created_at)
    );
    assert!(
        synced
            .read_state
            .iter()
            .any(|cursor| cursor.user_id == "bob")
    );

    delete_read_state(&session, &project, &conversation, "alice").await;
    delete_read_state(&session, &project, &conversation, "bob").await;
    delete_messages(&session, &project, &conversation).await;
    delete_member(&session, &project, &conversation, "alice").await;
    delete_member(&session, &project, &conversation, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
}

/// A corrupted `user_conversations` projection can point at a foreign message
/// in the same partition. The list must verify the projection target before
/// exposing its timestamp, and must omit a legacy frozen timestamp it cannot
/// prove.
#[tokio::test]
#[ignore]
async fn list_omits_a_foreign_or_unprovable_last_message_projection() {
    let session = Arc::new(test_session().await);
    let service = service(&session).await;
    let project = project();
    let corrupted = legacy_conversation_id(&project, "alice", "bob");
    let legacy = legacy_conversation_id(&project, "alice", "carol");

    // Corrupted conversation: a foreign project target is stored as the
    // newest projection even though the pair is exact.
    seed_pair(&session, &project, "alice", "bob", &corrupted).await;
    seed_member(&session, &project, &corrupted, "alice").await;
    seed_member(&session, &project, &corrupted, "bob").await;
    let foreign_id = v1_at(1_700_000_900_500, 0);
    insert_message(
        &session,
        &project,
        &corrupted,
        foreign_id,
        "carol",
        "dave",
        "foreign projection",
        1_700_000_900_500,
    )
    .await;
    seed_list_row_with_projection(
        &session,
        &project,
        "alice",
        &corrupted,
        Some(CqlTimestamp(1_700_000_900_500)),
        Some(foreign_id),
    )
    .await;

    // Legacy conversation: only the frozen timestamp exists, with no target id
    // that could prove it.
    seed_pair(&session, &project, "alice", "carol", &legacy).await;
    seed_member(&session, &project, &legacy, "alice").await;
    seed_member(&session, &project, &legacy, "carol").await;
    seed_list_row_with_projection(
        &session,
        &project,
        "alice",
        &legacy,
        Some(CqlTimestamp(1_700_000_777_000)),
        None,
    )
    .await;

    let listed = fetch_list(&service, &project, "alice").await;
    assert!(listed.success);
    let corrupted_row = listed
        .conversations
        .iter()
        .find(|conversation| conversation.conversation_id == corrupted)
        .expect("exact pair remains listed");
    assert_ne!(
        corrupted_row.last_message, 1_700_000_900_500,
        "a foreign projection timestamp must not be exposed"
    );
    assert_eq!(corrupted_row.last_message, 0);

    let legacy_row = listed
        .conversations
        .iter()
        .find(|conversation| conversation.conversation_id == legacy)
        .expect("legacy pair remains listed");
    assert_eq!(legacy_row.last_message, 0);

    delete_list_row(&session, &project, "alice", &corrupted).await;
    delete_list_row(&session, &project, "alice", &legacy).await;
    delete_messages(&session, &project, &corrupted).await;
    delete_member(&session, &project, &corrupted, "alice").await;
    delete_member(&session, &project, &corrupted, "bob").await;
    delete_pair(&session, &project, "alice", "bob").await;
    delete_member(&session, &project, &legacy, "alice").await;
    delete_member(&session, &project, &legacy, "carol").await;
    delete_pair(&session, &project, "alice", "carol").await;
}
