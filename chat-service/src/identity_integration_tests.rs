//! End-to-end identity-claim coverage against a real Scylla node.
//!
//! These tests exercise the generated tonic trait directly on the real
//! [`ChatServiceImpl`], so they cover the service and database together without
//! a mock or a call-sequence assertion.
//!
//! They are intentionally ignored and have **no defaults**:
//!
//! ```text
//! SCYLLA_TEST_HOST=127.0.0.1:19043 \
//! SCYLLA_CONSISTENCY=One \
//! SCYLLA_REPLICATION_FACTOR=1 \
//! cargo test --locked identity_integration_tests -- --ignored
//! ```
//!
//! `127.0.0.1:19043` is the disposable test node. The shared 9042/19042 node is
//! deliberately refused.
//!
//! This module depends on the upcoming `ClaimMessageIdentity` proto/service
//! API. Until that lands, compiling the crate with this module produces the
//! expected RED (missing request/response/enum/method) rather than a test
//! failure.

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use scylla::client::execution_profile::ExecutionProfile;
    use scylla::client::session::Session;
    use scylla::client::session_builder::SessionBuilder;
    use scylla::statement::Consistency;
    use scylla::value::{CqlTimestamp, CqlTimeuuid};
    use tonic::{Code, Request};
    use uuid::Uuid;

    use crate::chat_service::chat_service_server::ChatService;
    use crate::chat_service::{
        ClaimMessageIdentityRequest, ClaimMessageIdentityResponse, MessageKind, WriteDmRequest,
        WriteRoomMessageRequest,
    };
    use crate::chat_services::ChatServiceImpl;
    use crate::migrations::migration::run_database_migrations;
    use crate::queries::{getsert_conversation_id, ms_from_timeuuid};

    /// Serializes schema creation; tests then run against isolated projects in
    /// parallel. DDL is idempotent, but concurrent `CREATE`/`ALTER` is not a
    /// useful thing to race in a test suite.
    static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// The disposable node is mandatory and fixed: a default here could write
    /// to the shared dev node.
    fn test_node() -> String {
        let node = std::env::var("SCYLLA_TEST_HOST").expect(
            "set SCYLLA_TEST_HOST=127.0.0.1:19043 (the disposable test node); \
             this suite has no default",
        );

        assert_eq!(
            node, "127.0.0.1:19043",
            "identity integration tests refuse any node except the disposable 19043 instance"
        );

        assert_eq!(
            std::env::var("SCYLLA_REPLICATION_FACTOR").as_deref(),
            Ok("1"),
            "set SCYLLA_REPLICATION_FACTOR=1 for the single-node test instance"
        );

        assert_eq!(
            std::env::var("SCYLLA_CONSISTENCY").as_deref(),
            Ok("One"),
            "set SCYLLA_CONSISTENCY=One; WriteDM/WriteRoomMessage take batch \
             consistency from this variable, and RF1 cannot satisfy LocalQuorum"
        );

        node
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", Uuid::new_v4())
    }

    /// `client_message_id` is a UUID on the wire, not a free-form id.
    fn unique_client_message_id() -> String {
        Uuid::new_v4().to_string()
    }

    async fn session_at(node: &str) -> Arc<Session> {
        // The test always talks to the database at Consistency::One; the
        // single-node fixture has no second replica to reach.
        let profile = ExecutionProfile::builder()
            .consistency(Consistency::One)
            .build();

        let session = SessionBuilder::new()
            .known_node(node)
            .default_execution_profile_handle(profile.into_handle())
            .build()
            .await
            .expect("build Scylla session");

        Arc::new(session)
    }

    async fn setup() -> (Arc<Session>, ChatServiceImpl) {
        let node = test_node();

        {
            let _guard = MIGRATION_LOCK.lock().await;
            run_database_migrations(&node)
                .await
                .expect("run affinity migrations");
        }

        let session = session_at(&node).await;
        let queries = crate::prepare_queries(&session)
            .await
            .expect("prepare service queries");
        let service = ChatServiceImpl::new(Arc::clone(&session), queries);

        (session, service)
    }

    fn claim_request(
        project: &str,
        sender: &str,
        kind: MessageKind,
        destination: &str,
        client_message_id: &str,
        content: &str,
    ) -> ClaimMessageIdentityRequest {
        ClaimMessageIdentityRequest {
            project_id: project.to_string(),
            sender_id: sender.to_string(),
            kind: kind as i32,
            destination_id: destination.to_string(),
            client_message_id: client_message_id.to_string(),
            content: content.to_string(),
        }
    }

    async fn claim(
        service: &ChatServiceImpl,
        request: ClaimMessageIdentityRequest,
    ) -> Result<ClaimMessageIdentityResponse, tonic::Status> {
        ChatService::claim_message_identity(service, Request::new(request))
            .await
            .map(|response| response.into_inner())
    }

    /// A claimed identity is a server-issued v1 timeuuid, and the response
    /// timestamp is that uuid's Unix-millisecond event time (the unit the
    /// gateway puts on the wire).
    fn assert_canonical_identity(message_id: &str, timestamp: i64) {
        let uuid = Uuid::parse_str(message_id).expect("claim message_id must be a UUID");

        assert_eq!(
            uuid.get_version_num(),
            1,
            "claimed message_id must be a v1 timeuuid, got {uuid}"
        );
        assert_eq!(
            ms_from_timeuuid(uuid),
            Some(timestamp),
            "claim timestamp must be the v1 uuid's Unix-millisecond timestamp"
        );
        assert!(timestamp > 0, "claim timestamp must be a real event time");
    }

    async fn direct_message_rows(
        session: &Session,
        project: &str,
        conversation_id: &str,
    ) -> Vec<(CqlTimeuuid, String, CqlTimestamp)> {
        let result = session
            .query_unpaged(
                "SELECT message_id, message_text, created_at \
                 FROM affinity.direct_messages \
                 WHERE project_id = ? AND conversation_id = ?",
                (project, conversation_id),
            )
            .await
            .expect("read direct_messages");

        result
            .into_rows_result()
            .expect("direct_messages rows result")
            .rows::<(CqlTimeuuid, String, CqlTimestamp)>()
            .expect("direct_messages row types")
            .collect::<Result<Vec<_>, _>>()
            .expect("decode direct_messages rows")
    }

    async fn room_message_rows(
        session: &Session,
        project: &str,
        room_id: &str,
    ) -> Vec<(CqlTimeuuid, String, CqlTimestamp)> {
        let result = session
            .query_unpaged(
                "SELECT message_id, content, created_at \
                 FROM affinity.room_messages \
                 WHERE project_id = ? AND room_id = ?",
                (project, room_id),
            )
            .await
            .expect("read room_messages");

        result
            .into_rows_result()
            .expect("room_messages rows result")
            .rows::<(CqlTimeuuid, String, CqlTimestamp)>()
            .expect("room_messages row types")
            .collect::<Result<Vec<_>, _>>()
            .expect("decode room_messages rows")
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn concurrent_identical_claims_share_one_identity() {
        let (_session, service) = setup().await;

        let project = unique("project");
        let sender = unique("sender");
        let destination = unique("destination");
        let client_message_id = unique_client_message_id();
        let content = "concurrent identical claim";

        let first = claim_request(
            &project,
            &sender,
            MessageKind::Direct,
            &destination,
            &client_message_id,
            content,
        );
        let second = first.clone();

        let (first, second) = tokio::join!(claim(&service, first), claim(&service, second),);

        let first = first.expect("first concurrent claim");
        let second = second.expect("second concurrent claim");

        assert_eq!(
            first.message_id, second.message_id,
            "both callers must converge on one canonical message id"
        );
        assert_eq!(
            first.timestamp, second.timestamp,
            "both callers must converge on one canonical timestamp"
        );
        assert_canonical_identity(&first.message_id, first.timestamp);

        assert_eq!(
            u8::from(first.created) + u8::from(second.created),
            1,
            "exactly one concurrent caller creates the identity; the other reads it"
        );
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn same_key_different_content_is_already_exists() {
        let (_session, service) = setup().await;

        let project = unique("project");
        let sender = unique("sender");
        let destination = unique("destination");
        let client_message_id = unique_client_message_id();

        let original = claim_request(
            &project,
            &sender,
            MessageKind::Direct,
            &destination,
            &client_message_id,
            "first content",
        );

        let created = claim(&service, original.clone())
            .await
            .expect("initial claim");
        assert!(created.created, "the first claim must create the identity");

        let conflict = claim_request(
            &project,
            &sender,
            MessageKind::Direct,
            &destination,
            &client_message_id,
            "different content",
        );

        let error = claim(&service, conflict)
            .await
            .expect_err("same claim key with different content must be rejected");
        assert_eq!(
            error.code(),
            Code::AlreadyExists,
            "a conflicting reuse of the idempotency key is a gRPC AlreadyExists"
        );

        let replay = claim(&service, original)
            .await
            .expect("replaying the original content after a conflict");
        assert_eq!(replay.message_id, created.message_id);
        assert_eq!(replay.timestamp, created.timestamp);
        assert!(
            !replay.created,
            "the rejected conflict must not replace the original identity"
        );
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn claim_identity_is_scoped_by_tenant_sender_and_destination() {
        let (_session, service) = setup().await;

        // One tuple, deliberately reused; only the scope field changes.
        let client_message_id = unique_client_message_id();
        let content = "same content, different scope";

        let tenant_a = unique("project");
        let tenant_b = unique("project");

        let sender_scope_project = unique("project");
        let sender_a = unique("sender");
        let sender_b = unique("sender");
        let sender_scope_destination = unique("destination");

        let destination_scope_project = unique("project");
        let destination_scope_sender = unique("sender");
        let destination_a = unique("destination");
        let destination_b = unique("destination");

        let requests = vec![
            // Same project, sender and destination; different tenant.
            claim_request(
                &tenant_a,
                "shared-sender",
                MessageKind::Direct,
                "shared-destination",
                &client_message_id,
                content,
            ),
            claim_request(
                &tenant_b,
                "shared-sender",
                MessageKind::Direct,
                "shared-destination",
                &client_message_id,
                content,
            ),
            // Same project/destination/key; different sender.
            claim_request(
                &sender_scope_project,
                &sender_a,
                MessageKind::Direct,
                &sender_scope_destination,
                &client_message_id,
                content,
            ),
            claim_request(
                &sender_scope_project,
                &sender_b,
                MessageKind::Direct,
                &sender_scope_destination,
                &client_message_id,
                content,
            ),
            // Same project/sender/key; different destination.
            claim_request(
                &destination_scope_project,
                &destination_scope_sender,
                MessageKind::Direct,
                &destination_a,
                &client_message_id,
                content,
            ),
            claim_request(
                &destination_scope_project,
                &destination_scope_sender,
                MessageKind::Direct,
                &destination_b,
                &client_message_id,
                content,
            ),
        ];

        let mut ids = HashSet::new();

        for request in requests {
            let claimed = claim(&service, request)
                .await
                .expect("scoped claim must not conflict with another scope");

            assert!(
                claimed.created,
                "each scope must create its own identity, not reuse another's"
            );
            assert_canonical_identity(&claimed.message_id, claimed.timestamp);
            assert!(
                ids.insert(claimed.message_id.clone()),
                "tenant/sender/destination isolation produced a duplicate canonical id"
            );
        }

        assert_eq!(ids.len(), 6);
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn identity_survives_service_restart() {
        let (session, service) = setup().await;

        let project = unique("project");
        let sender = unique("sender");
        let destination = unique("destination");
        let client_message_id = unique_client_message_id();
        let content = "survives a restart";

        let request = claim_request(
            &project,
            &sender,
            MessageKind::Direct,
            &destination,
            &client_message_id,
            content,
        );

        let before = claim(&service, request.clone())
            .await
            .expect("claim before restart");
        assert!(before.created);
        assert_canonical_identity(&before.message_id, before.timestamp);

        // Simulate a process restart: discard the service, its session and its
        // prepared statements, then reconnect to the same database.
        drop(service);
        drop(session);

        let node = test_node();
        let restarted_session = session_at(&node).await;
        let restarted_queries = crate::prepare_queries(&restarted_session)
            .await
            .expect("prepare queries after restart");
        let restarted_service =
            ChatServiceImpl::new(Arc::clone(&restarted_session), restarted_queries);

        let after = claim(&restarted_service, request)
            .await
            .expect("claim after restart");

        assert_eq!(
            after.message_id, before.message_id,
            "a restart must not mint a second identity for the same claim"
        );
        assert_eq!(
            after.timestamp, before.timestamp,
            "the canonical timestamp must be durable"
        );
        assert!(
            !after.created,
            "after a restart the identity is found, not created again"
        );
        assert_canonical_identity(&after.message_id, after.timestamp);
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn repeated_write_dm_with_claim_identity_stores_one_row() {
        let (session, service) = setup().await;

        let project = unique("project");
        let sender = unique("sender");
        let receiver = unique("receiver");
        let client_message_id = unique_client_message_id();
        let content = "dm written through the claimed identity";

        let claimed = claim(
            &service,
            claim_request(
                &project,
                &sender,
                MessageKind::Direct,
                &receiver,
                &client_message_id,
                content,
            ),
        )
        .await
        .expect("claim direct-message identity");
        assert!(claimed.created);
        assert_canonical_identity(&claimed.message_id, claimed.timestamp);

        let write = WriteDmRequest {
            project_id: project.clone(),
            sender_id: sender.clone(),
            receiver_id: receiver.clone(),
            message: content.to_string(),
            message_id: claimed.message_id.clone(),
            timestamp: claimed.timestamp,
            client_message_id: client_message_id.clone(),
        };

        let first = ChatService::write_dm(&service, Request::new(write.clone()))
            .await
            .expect("first WriteDM")
            .into_inner();
        assert!(
            first.success,
            "first WriteDM failed: {}",
            first.error_message
        );

        let second = ChatService::write_dm(&service, Request::new(write))
            .await
            .expect("replayed WriteDM")
            .into_inner();
        assert!(
            second.success,
            "replayed WriteDM failed: {}",
            second.error_message
        );

        let conversation_id = getsert_conversation_id(&session, &project, &sender, &receiver)
            .await
            .expect("resolve conversation")
            .0;

        let rows = direct_message_rows(&session, &project, &conversation_id).await;

        assert_eq!(
            rows.len(),
            1,
            "replaying the same claim/id/timestamp must leave one direct message row"
        );
        assert_eq!(
            Uuid::from(rows[0].0),
            Uuid::parse_str(&claimed.message_id).unwrap()
        );
        assert_eq!(rows[0].1, content);
        assert_eq!(rows[0].2.0, claimed.timestamp);
    }

    #[tokio::test]
    #[ignore = "requires explicit SCYLLA_TEST_HOST=127.0.0.1:19043 (disposable node)"]
    async fn repeated_write_room_message_with_claim_identity_stores_one_row() {
        let (session, service) = setup().await;

        let project = unique("project");
        let room = unique("room");
        let sender = unique("sender");
        let client_message_id = unique_client_message_id();
        let content = "room message written through the claimed identity";

        // Room claims are not gated on durable room membership; this suite
        // deliberately never joins the room.
        let claimed = claim(
            &service,
            claim_request(
                &project,
                &sender,
                MessageKind::Room,
                &room,
                &client_message_id,
                content,
            ),
        )
        .await
        .expect("claim room-message identity");
        assert!(claimed.created);
        assert_canonical_identity(&claimed.message_id, claimed.timestamp);

        let write = WriteRoomMessageRequest {
            project_id: project.clone(),
            room_id: room.clone(),
            sender_id: sender.clone(),
            content: content.to_string(),
            message_id: claimed.message_id.clone(),
            timestamp: claimed.timestamp,
            client_message_id: client_message_id.clone(),
        };

        let first = ChatService::write_room_message(&service, Request::new(write.clone()))
            .await
            .expect("first WriteRoomMessage")
            .into_inner();
        assert!(
            first.success,
            "first WriteRoomMessage failed: {}",
            first.error_message
        );

        let second = ChatService::write_room_message(&service, Request::new(write))
            .await
            .expect("replayed WriteRoomMessage")
            .into_inner();
        assert!(
            second.success,
            "replayed WriteRoomMessage failed: {}",
            second.error_message
        );

        let rows = room_message_rows(&session, &project, &room).await;

        assert_eq!(
            rows.len(),
            1,
            "replaying the same claim/id/timestamp must leave one room message row"
        );
        assert_eq!(
            Uuid::from(rows[0].0),
            Uuid::parse_str(&claimed.message_id).unwrap()
        );
        assert_eq!(rows[0].1, content);
        assert_eq!(rows[0].2.0, claimed.timestamp);
    }
}
