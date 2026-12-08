//! Integration tests against a disposable Scylla node.
//!
//! Run them explicitly; they are `#[ignore]` so a plain `cargo test` stays
//! offline and can never touch a shared cluster:
//!
//! ```text
//! SCYLLA_TEST_HOST=127.0.0.1:19043 \
//! SCYLLA_CONSISTENCY=One \
//! SCYLLA_REPLICATION_FACTOR=1 \
//!     cargo test -- --ignored --test-threads=4
//! ```
//!
//! `SCYLLA_TEST_HOST` is required and deliberately has no default: 9042 and
//! 19042 belong to other sessions. Every test uses a unique project id and
//! deletes only the partitions it created.

use std::sync::Arc;

use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::statement::Consistency;
use scylla::value::{CqlTimestamp, CqlTimeuuid};
use uuid::v1::Timestamp as V1Timestamp;
use uuid::{ContextV1, Uuid};

use crate::queries::{
    DirectMessage, advance_read_cursor, fetch_conversation_history, fetch_messages_after,
    fetch_paginated_messages, fetch_paginated_room_messages, fetch_read_cursors,
    fetch_read_receipt_target, fetch_user_conversations, message_write_timestamp, ms_from_timeuuid,
    write_direct_message, write_room_message,
};
use crate::utils::DbRoomMessageEx;

const NODE: [u8; 6] = [9, 8, 7, 6, 5, 4];
const SENDER: &str = "alice";
const RECIPIENT: &str = "bob";

/// Serializes schema creation and makes it happen at most once per process.
static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCHEMA_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn host() -> String {
    std::env::var("SCYLLA_TEST_HOST").expect(
        "SCYLLA_TEST_HOST must name the disposable test node (e.g. 127.0.0.1:19043); \
         it has no default so a shared cluster can never be touched",
    )
}

/// Ensures the keyspace and columns exist before a test touches them.
///
/// The migration is idempotent and safe to race (guarded `ADD`, concurrent
/// winner re-check, schema agreement), so a second test process is harmless.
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
    // `write_direct_message` takes the batch consistency from this helper, and
    // a single-node RF1 cluster cannot satisfy LocalQuorum.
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
        .use_keyspace("affinity", true)
        .default_execution_profile_handle(profile.into_handle())
        .build()
        .await
        .expect("open the disposable test database")
}

fn unique_project(test: &str) -> String {
    format!("test-{test}-{}", Uuid::new_v4())
}

/// A v1 uuid at `millis`, offset by `extra_100ns` inside the same millisecond.
fn v1_at(millis: i64, extra_100ns: u32) -> Uuid {
    v1_with_node(millis, extra_100ns, &NODE)
}

fn v1_with_node(millis: i64, extra_100ns: u32, node: &[u8; 6]) -> Uuid {
    assert!(extra_100ns < 1_000_000);
    let context = ContextV1::new(0);
    let seconds = (millis / 1_000) as u64;
    let nanos = ((millis % 1_000) * 1_000_000) as u32 + extra_100ns;
    Uuid::new_v1(V1Timestamp::from_unix(&context, seconds, nanos), node)
}

fn dm(project: &str, conversation: &str, id: Uuid, text: &str, created_at: i64) -> DirectMessage {
    DirectMessage {
        project_id: project.to_string(),
        conversation_id: conversation.to_string(),
        message_id: id,
        sender_id: SENDER.to_string(),
        recipient_id: RECIPIENT.to_string(),
        message_text: text.to_string(),
        created_at: CqlTimestamp(created_at),
        client_message_id: None,
    }
}

async fn last_message_for(session: &Session, project: &str, user: &str) -> Option<i64> {
    fetch_user_conversations(session, project, user)
        .await
        .expect("read the conversation list")
        .into_iter()
        .map(|(_, last_message)| last_message.0)
        .max()
}

async fn clean_conversation(session: &Session, project: &str, conversation: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.direct_messages WHERE project_id = ? AND conversation_id = ?",
            (project, conversation),
        )
        .await
        .expect("delete direct messages");

    for user in [SENDER, RECIPIENT] {
        session
            .query_unpaged(
                "DELETE FROM affinity.user_conversations \
                 WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
                (project, user, conversation),
            )
            .await
            .expect("delete user conversation row");
        session
            .query_unpaged(
                "DELETE FROM affinity.conversation_members \
                 WHERE project_id = ? AND conversation_id = ? AND user_id = ?",
                (project, conversation, user),
            )
            .await
            .expect("delete conversation member row");
    }

    // The exact pair key, not the project alone: `dm_lookup` is partitioned by
    // `(project_id, user_id_1, user_id_2)` and a project-only DELETE is invalid.
    session
        .query_unpaged(
            "DELETE FROM affinity.dm_lookup \
             WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?",
            (project, SENDER, RECIPIENT),
        )
        .await
        .expect("delete dm_lookup row");

    session
        .query_unpaged(
            "DELETE FROM affinity.conversation_read_state \
             WHERE project_id = ? AND conversation_id = ?",
            (project, conversation),
        )
        .await
        .expect("delete read state partition");
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn last_message_follows_order_and_survives_replay() {
    let session = test_session().await;
    let project = unique_project("monotone");
    let conversation = "conv-monotone";

    let first = v1_at(1_700_000_000_000, 0);
    let second = v1_at(1_700_000_000_500, 0);

    write_direct_message(
        &session,
        dm(&project, conversation, first, "one", 1_700_000_000_000),
    )
    .await
    .expect("write first");
    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(1_700_000_000_000)
    );

    write_direct_message(
        &session,
        dm(&project, conversation, second, "two", 1_700_000_000_500),
    )
    .await
    .expect("write second");
    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(1_700_000_000_500)
    );

    // Replaying the older message (same id then a fresh id with an older
    // timestamp) must not move the conversation backwards.
    write_direct_message(
        &session,
        dm(&project, conversation, first, "one", 1_700_000_000_000),
    )
    .await
    .expect("replay first");
    let older = v1_at(1_700_000_000_100, 0);
    write_direct_message(
        &session,
        dm(
            &project,
            conversation,
            older,
            "straggler",
            1_700_000_000_100,
        ),
    )
    .await
    .expect("straggler");

    for user in [SENDER, RECIPIENT] {
        assert_eq!(
            last_message_for(&session, &project, user).await,
            Some(1_700_000_000_500),
            "last_message regressed for {user}"
        );
    }

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn legacy_last_message_is_frozen_and_still_read() {
    let session = test_session().await;
    let project = unique_project("legacy");
    let conversation = "conv-legacy";
    let legacy_value = 1_700_000_000_900_i64;

    // Seed the row the way the old code did: only `last_message`, written with
    // the coordinator's timestamp.
    session
        .query_unpaged(
            "INSERT INTO affinity.user_conversations \
             (project_id, user_id, conversation_id, last_message) VALUES (?, ?, ?, ?)",
            (&project, SENDER, conversation, CqlTimestamp(legacy_value)),
        )
        .await
        .expect("seed legacy row");

    // A message whose event time is older than the frozen value cannot lower
    // it, even though this write is newer in arrival order.
    let older = v1_at(1_700_000_000_400, 0);
    write_direct_message(
        &session,
        dm(&project, conversation, older, "older", 1_700_000_000_400),
    )
    .await
    .expect("write older");
    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(legacy_value)
    );

    // A newer message does move forward, and the legacy cell is untouched.
    let newer = v1_at(1_700_000_001_200, 0);
    write_direct_message(
        &session,
        dm(&project, conversation, newer, "newer", 1_700_000_001_200),
    )
    .await
    .expect("write newer");
    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(1_700_000_001_200)
    );

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn equal_millisecond_writes_do_not_regress() {
    let session = test_session().await;
    let project = unique_project("equal-ms");
    let conversation = "conv-equal-ms";
    let millis = 1_700_000_002_000_i64;

    let earlier_tick = v1_at(millis, 100);
    let later_tick = v1_at(millis, 900);

    write_direct_message(
        &session,
        dm(&project, conversation, later_tick, "later tick", millis),
    )
    .await
    .expect("write later tick");

    // Same millisecond, earlier 100ns tick: the value must stay put.
    write_direct_message(
        &session,
        dm(&project, conversation, earlier_tick, "earlier tick", millis),
    )
    .await
    .expect("write earlier tick");

    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(millis)
    );

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn concurrent_writes_converge_on_the_newest_message() {
    let session = Arc::new(test_session().await);
    let project = unique_project("concurrent");
    let conversation = "conv-concurrent";
    let base = 1_700_000_003_000_i64;

    let mut handles = Vec::new();
    for step in 0..8_u32 {
        let session = Arc::clone(&session);
        let project = project.clone();
        let id = v1_at(base + i64::from(step), 0);
        handles.push(tokio::spawn(async move {
            write_direct_message(
                &session,
                dm(
                    &project,
                    conversation,
                    id,
                    "concurrent",
                    base + i64::from(step),
                ),
            )
            .await
        }));
    }

    for handle in handles {
        handle.await.expect("task").expect("write");
    }

    // Then replay every message in reverse order; nothing may move backwards.
    for step in (0..8_u32).rev() {
        let id = v1_at(base + i64::from(step), 0);
        write_direct_message(
            &session,
            dm(
                &project,
                conversation,
                id,
                "concurrent",
                base + i64::from(step),
            ),
        )
        .await
        .expect("replay");
    }

    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(base + 7)
    );

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn conversation_row_is_created_on_first_message() {
    let session = test_session().await;
    let project = unique_project("upsert");
    let conversation = "conv-fresh";

    let id = v1_at(1_700_000_004_000, 0);
    write_direct_message(
        &session,
        dm(&project, conversation, id, "first", 1_700_000_004_000),
    )
    .await
    .expect("write first");

    // The `UPDATE ... SET last_message_id` upsert must have created the row.
    let rows = fetch_user_conversations(&session, &project, SENDER)
        .await
        .expect("read");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.0, 1_700_000_004_000);

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn history_paging_and_sync_round_trip() {
    let session = test_session().await;
    let project = unique_project("history");
    let conversation = "conv-history";
    let base = 1_700_000_005_000_i64;

    let ids: Vec<Uuid> = (0..5).map(|i| v1_at(base + i, 0)).collect();
    for (index, id) in ids.iter().enumerate() {
        write_direct_message(
            &session,
            dm(
                &project,
                conversation,
                *id,
                &format!("message {index}"),
                base + index as i64,
            ),
        )
        .await
        .expect("write");
    }

    // History: every message must deserialize from `timeuuid`.
    let history = fetch_conversation_history(&session, &project, conversation)
        .await
        .expect("history");
    assert_eq!(history.len(), 5);
    let history_ids: Vec<Uuid> = history.into_iter().map(|row| row.0).collect();
    for id in &ids {
        assert!(history_ids.contains(id));
    }

    // Paginated read: newest first, then the page below the cursor.
    let newest = fetch_paginated_messages(&session, &project, conversation, None)
        .await
        .expect("page 1");
    assert_eq!(newest.len(), 5);
    assert_eq!(newest[0].message_id, ids[4]);

    let older = fetch_paginated_messages(&session, &project, conversation, Some(ids[2]))
        .await
        .expect("page 2");
    assert_eq!(
        older.iter().map(|row| row.message_id).collect::<Vec<_>>(),
        vec![ids[1], ids[0]]
    );

    // Sync after a cursor: strictly newer ids, ascending, and a complete page
    // (no truncation) so `has_more` must be false.
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let after = fetch_messages_after(&session, queries, &project, conversation, ids[1])
        .await
        .expect("sync");
    assert!(!after.has_more, "three of five rows cannot fill a page");
    assert_eq!(
        after
            .messages
            .iter()
            .map(|row| row.message_id)
            .collect::<Vec<_>>(),
        vec![ids[2], ids[3], ids[4]]
    );

    clean_conversation(&session, &project, conversation).await;
}

/// Proves the documented late-arrival hole in `sync_messages`.
///
/// This test asserts the CURRENT, KNOWN-LIMITED behaviour on purpose. Sync
/// reads `message_id > cursor` over a timeuuid clustering column, so a message
/// whose id sorts *below* a cursor that has already been advanced past is
/// invisible to every later sync. It has to stay green as a recorded
/// limitation, not as an endorsement: the fix needs a store-order ordinal or an
/// ordered log, which this change does not add. See
/// `docs/RELIABILITY_FOUNDATIONS.md` §9, "Sync is best-effort catch-up".
#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn sync_cannot_return_a_message_stored_after_a_later_id() {
    let session = test_session().await;
    let project = unique_project("late-arrival");
    let conversation = "conv-late-arrival";
    let base = 1_700_000_020_000_i64;

    let m0 = v1_at(base, 0);
    let m1 = v1_at(base + 1_000, 0);
    let m2 = v1_at(base + 2_000, 0);
    assert!(m0 < m1 && m1 < m2, "ids must order m0 < m1 < m2");

    // m0 and m2 reach storage; m1's write is still being retried elsewhere.
    // No client misbehaviour is involved: an idempotent retry reuses m1's id,
    // it just stores it later.
    write_direct_message(&session, dm(&project, conversation, m0, "m0", base))
        .await
        .expect("write m0");
    write_direct_message(&session, dm(&project, conversation, m2, "m2", base + 2_000))
        .await
        .expect("write m2");

    let queries = crate::prepare_queries(&session).await.expect("prepare");

    // The reader syncs from m0 and correctly receives only m2. Nothing in the
    // response says a row with an id in between might still arrive.
    let first = fetch_messages_after(&session, Arc::clone(&queries), &project, conversation, m0)
        .await
        .expect("sync after m0");
    assert_eq!(
        first
            .messages
            .iter()
            .map(|row| row.message_id)
            .collect::<Vec<_>>(),
        vec![m2],
        "sync returns the later id that is stored, not the one still in flight"
    );
    assert!(!first.has_more, "one row cannot fill a page");

    // m1 now lands, with its own (older) id.
    write_direct_message(&session, dm(&project, conversation, m1, "m1", base + 1_000))
        .await
        .expect("write m1 late");

    // The client advances to m2 — the newest id it has, which is exactly what
    // the documented cursor rule says. m1 sits behind that cursor and is never
    // returned again: the row exists, but no sync can see it.
    let after_m2 = fetch_messages_after(&session, Arc::clone(&queries), &project, conversation, m2)
        .await
        .expect("sync after m2");
    assert!(
        after_m2.messages.is_empty(),
        "the late row must be invisible above the advanced cursor"
    );
    assert!(!after_m2.has_more);
    assert!(
        !after_m2.messages.iter().any(|row| row.message_id == m1),
        "m1 must not appear above m2"
    );

    // This is not a read bug: asked from below the hole, the same row is
    // visible. The information is stored; the cursor has simply passed it.
    let from_below = fetch_messages_after(&session, queries, &project, conversation, m0)
        .await
        .expect("sync from below the hole");
    assert_eq!(
        from_below
            .messages
            .iter()
            .map(|row| row.message_id)
            .collect::<Vec<_>>(),
        vec![m1, m2],
        "a cursor below the hole sees the late row, which is why the loss is a cursor-order effect"
    );

    clean_conversation(&session, &project, conversation).await;
}

/// The mitigation this change can actually deliver: truncation is reported
/// instead of silent.
///
/// Writes one row more than a page holds, so the first sync must say
/// `has_more` and the second must return exactly the leftover row and clear it.
#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn sync_reports_has_more_when_the_page_limit_is_hit() {
    let session = test_session().await;
    let project = unique_project("sync-pages");
    let conversation = "conv-sync-pages";
    let base = 1_700_000_030_000_i64;
    let limit = crate::queries::SYNC_PAGE_LIMIT;
    let written = limit + 1;

    for index in 0..written {
        let millis = base + index as i64;
        write_direct_message(
            &session,
            dm(
                &project,
                conversation,
                v1_at(millis, 0),
                &format!("message {index}"),
                millis,
            ),
        )
        .await
        .expect("write page row");
    }

    let queries = crate::prepare_queries(&session).await.expect("prepare");

    // A cursor below every row, so the first page starts at the oldest one.
    let first = fetch_messages_after(
        &session,
        Arc::clone(&queries),
        &project,
        conversation,
        v1_at(base - 1_000, 0),
    )
    .await
    .expect("page 1");

    assert_eq!(first.messages.len(), limit);
    assert!(
        first.has_more,
        "{written} rows above the cursor cannot be one complete page of {limit}"
    );

    // Page again from the last id of the first page: one row left, and the
    // server says so by clearing `has_more`.
    let last = first
        .messages
        .last()
        .expect("a full page has a last row")
        .message_id;
    let second = fetch_messages_after(&session, queries, &project, conversation, last)
        .await
        .expect("page 2");
    assert_eq!(second.messages.len(), written - limit);
    assert!(
        !second.has_more,
        "the leftover row is the end of the backlog"
    );

    clean_conversation(&session, &project, conversation).await;
}

/// The stored claim key is readable on every read path, and a row written
/// without one stays `None` rather than gaining an invented value.
#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn stored_client_message_id_round_trips_through_direct_and_room_reads() {
    let session = test_session().await;
    let project = unique_project("client-id");
    let conversation = "conv-client-id";
    let room = "room-client-id";
    let base = 1_700_000_040_000_i64;

    let legacy_id = v1_at(base, 0);
    let claimed_id = v1_at(base + 1_000, 0);
    let room_message_id = v1_at(base + 2_000, 0);
    let direct_client_id = Uuid::new_v4();
    let room_client_id = Uuid::new_v4();

    // A legacy-shaped row: no claim key.
    write_direct_message(
        &session,
        dm(&project, conversation, legacy_id, "legacy", base),
    )
    .await
    .expect("write legacy row");

    // A row from the claim path: the key is stored verbatim.
    let mut claimed = dm(&project, conversation, claimed_id, "claimed", base + 1_000);
    claimed.client_message_id = Some(direct_client_id);
    write_direct_message(&session, claimed)
        .await
        .expect("write claimed row");

    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: room.to_string(),
            message_id: room_message_id,
            sender_id: SENDER.to_string(),
            content: "claimed room message".to_string(),
            created_at: CqlTimestamp(base + 2_000),
            client_message_id: Some(room_client_id),
        },
    )
    .await
    .expect("write room message");

    // History.
    let history = fetch_conversation_history(&session, &project, conversation)
        .await
        .expect("history");
    let claimed_history = history
        .iter()
        .find(|row| row.0 == claimed_id)
        .expect("claimed row in history");
    assert_eq!(claimed_history.5, Some(direct_client_id));
    let legacy_history = history
        .iter()
        .find(|row| row.0 == legacy_id)
        .expect("legacy row in history");
    assert_eq!(legacy_history.5, None, "a legacy row must not gain a key");

    // Newest-first pagination.
    let page = fetch_paginated_messages(&session, &project, conversation, None)
        .await
        .expect("paginated messages");
    let claimed_page = page
        .iter()
        .find(|row| row.message_id == claimed_id)
        .expect("claimed row in page");
    assert_eq!(claimed_page.client_message_id, Some(direct_client_id));
    let legacy_page = page
        .iter()
        .find(|row| row.message_id == legacy_id)
        .expect("legacy row in page");
    assert_eq!(legacy_page.client_message_id, None);

    // Sync.
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let sync = fetch_messages_after(
        &session,
        queries,
        &project,
        conversation,
        v1_at(base - 1_000, 0),
    )
    .await
    .expect("sync");
    let claimed_sync = sync
        .messages
        .iter()
        .find(|row| row.message_id == claimed_id)
        .expect("claimed row in sync");
    assert_eq!(claimed_sync.client_message_id, Some(direct_client_id));

    // Room pagination.
    let room_page = fetch_paginated_room_messages(&session, &project, room, None)
        .await
        .expect("paginated room messages");
    assert_eq!(room_page.len(), 1);
    assert_eq!(room_page[0].client_message_id, Some(room_client_id));

    clean_conversation(&session, &project, conversation).await;
    clean_room(&session, &project, room).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn read_receipt_and_cursor_round_trip() {
    let session = test_session().await;
    let project = unique_project("receipt");
    let conversation = "conv-receipt";
    let millis = 1_700_000_006_000_i64;
    let id = v1_at(millis, 0);

    write_direct_message(&session, dm(&project, conversation, id, "hello", millis))
        .await
        .expect("write");

    // Target lookup binds a timeuuid; it must find the row.
    let target = fetch_read_receipt_target(&session, &project, conversation, id)
        .await
        .expect("target lookup")
        .expect("target exists");
    assert_eq!(target.sender_id, SENDER);
    assert_eq!(target.recipient_id, RECIPIENT);

    advance_read_cursor(
        &session,
        &project,
        conversation,
        RECIPIENT,
        id,
        target.created_at,
    )
    .await
    .expect("advance cursor");

    // Reading the cursor back exercises the `through_message_id timeuuid`
    // deserialization path.
    let cursors = fetch_read_cursors(&session, &project, conversation)
        .await
        .expect("cursors");
    let stored = cursors
        .iter()
        .find(|cursor| cursor.user_id == RECIPIENT)
        .expect("cursor stored");
    assert_eq!(stored.through_message_id, id);
    assert_eq!(stored.through_timestamp.0, millis);

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn room_message_round_trip() {
    let session = test_session().await;
    let project = unique_project("room");
    let room = "room-1";
    let millis = 1_700_000_007_000_i64;
    let id = v1_at(millis, 0);

    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: room.to_string(),
            message_id: id,
            sender_id: SENDER.to_string(),
            content: "hello room".to_string(),
            created_at: CqlTimestamp(millis),
            client_message_id: None,
        },
    )
    .await
    .expect("write room message");

    let rows = fetch_paginated_room_messages(&session, &project, room, None)
        .await
        .expect("read room messages");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].message_id, id);
    assert_eq!(rows[0].content, "hello room");

    let _ = session
        .query_unpaged(
            "DELETE FROM affinity.room_messages WHERE project_id = ? AND room_id = ?",
            (&project, room),
        )
        .await;
    let _ = session
        .query_unpaged(
            "DELETE FROM affinity.project_rooms WHERE project_id = ? AND room_id = ?",
            (&project, room),
        )
        .await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn last_message_id_writetime_is_the_event_time_and_legacy_cell_is_never_written() {
    let session = test_session().await;
    let project = unique_project("writetime");
    let conversation = "conv-writetime";
    let millis = 1_700_000_008_000_i64;
    let id = v1_at(millis, 0);

    write_direct_message(&session, dm(&project, conversation, id, "hello", millis))
        .await
        .expect("write");

    let result = session
        .query_unpaged(
            "SELECT writetime(last_message_id), writetime(last_message) \
             FROM affinity.user_conversations \
             WHERE project_id = ? AND user_id = ? AND conversation_id = ?",
            (&project, SENDER, conversation),
        )
        .await
        .expect("read writetimes");

    let rows_result = result.into_rows_result().expect("rows");
    let mut rows = rows_result
        .rows::<(Option<i64>, Option<i64>)>()
        .expect("types");
    let (last_message_id_writetime, last_message_writetime) =
        rows.next().expect("row exists").expect("decode");

    // The versioned cell carries the message's own event time, which is what
    // makes last-write-wins order by event rather than by arrival.
    assert_eq!(
        last_message_id_writetime,
        message_write_timestamp(id),
        "last_message_id must be written at the timeuuid's microsecond timestamp"
    );

    // The legacy cell must not have been written at all by this version.
    assert_eq!(
        last_message_writetime, None,
        "frozen last_message must never be written by the new path"
    );

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn same_microsecond_distinct_ids_are_stable_and_a_later_event_wins() {
    let session = test_session().await;
    let project = unique_project("same-micro");
    let conversation = "conv-same-micro";
    let millis = 1_700_000_009_000_i64;

    // Same 100ns tick, different node bytes: distinct ids in one microsecond,
    // so they share a cell write timestamp.
    let first = v1_with_node(millis, 100, &[1, 1, 1, 1, 1, 1]);
    let second = v1_with_node(millis, 100, &[2, 2, 2, 2, 2, 2]);
    assert_ne!(first, second);
    assert_eq!(
        message_write_timestamp(first),
        message_write_timestamp(second)
    );

    write_direct_message(&session, dm(&project, conversation, first, "first", millis))
        .await
        .expect("write first");
    write_direct_message(
        &session,
        dm(&project, conversation, second, "second", millis),
    )
    .await
    .expect("write second");

    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(millis),
        "a same-microsecond tie cannot change the reported millisecond"
    );

    // Now in the opposite order: still the same millisecond.
    write_direct_message(
        &session,
        dm(&project, conversation, second, "second", millis),
    )
    .await
    .expect("rewrite second");
    write_direct_message(&session, dm(&project, conversation, first, "first", millis))
        .await
        .expect("rewrite first");

    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(millis)
    );

    // A strictly later event always wins.
    let later = v1_at(millis + 1, 0);
    write_direct_message(
        &session,
        dm(&project, conversation, later, "later", millis + 1),
    )
    .await
    .expect("write later");
    assert_eq!(
        last_message_for(&session, &project, SENDER).await,
        Some(millis + 1)
    );

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn future_message_id_is_rejected_before_any_effect() {
    use crate::chat_service::WriteDmRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use crate::chat_services::ChatServiceImpl;
    use tonic::{Code, Request};

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("future");
    let future = v1_at(
        chrono::Utc::now().timestamp_millis() + crate::queries::MAX_EVENT_SKEW_MILLIS + 60_000,
        0,
    );

    let error = ChatService::write_dm(
        &service,
        Request::new(WriteDmRequest {
            project_id: project.clone(),
            sender_id: SENDER.to_string(),
            receiver_id: RECIPIENT.to_string(),
            message: "too far in the future".to_string(),
            message_id: future.to_string(),
            timestamp: chrono::Utc::now().timestamp_millis(),
            // A real client id: this test is about the future bound, not the
            // mandatory-claim rule (which runs later).
            client_message_id: Uuid::new_v4().to_string(),
        }),
    )
    .await
    .expect_err("a future event time must be rejected");

    assert_eq!(error.code(), Code::InvalidArgument);

    // Validation runs before the conversation is resolved, so there is no
    // lookup row and no conversation row: the request had no side effects.
    let lookup = session
        .query_unpaged(
            "SELECT conversation_id FROM affinity.dm_lookup \
             WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?",
            (&project, SENDER, RECIPIENT),
        )
        .await
        .expect("read dm_lookup");
    assert_eq!(
        lookup
            .into_rows_result()
            .expect("rows")
            .rows::<(String,)>()
            .expect("types")
            .count(),
        0,
        "rejected write must not resolve or record a conversation"
    );

    let conversations = session
        .query_unpaged(
            "SELECT conversation_id FROM affinity.user_conversations \
             WHERE project_id = ? AND user_id = ?",
            (&project, SENDER),
        )
        .await
        .expect("read user_conversations");
    assert_eq!(
        conversations
            .into_rows_result()
            .expect("rows")
            .rows::<(String,)>()
            .expect("types")
            .count(),
        0,
        "rejected write must not touch the metadata"
    );
}

async fn room_activity(
    session: &Session,
    project: &str,
    room: &str,
) -> (Option<CqlTimestamp>, Option<CqlTimeuuid>) {
    let result = session
        .query_unpaged(
            "SELECT last_activity, last_activity_id FROM affinity.project_rooms \
             WHERE project_id = ? AND room_id = ?",
            (project, room),
        )
        .await
        .expect("read room activity");

    let rows_result = result.into_rows_result().expect("rows");
    let mut rows = rows_result
        .rows::<(Option<CqlTimestamp>, Option<CqlTimeuuid>)>()
        .expect("types");

    match rows.next() {
        Some(row) => row.expect("decode"),
        None => (None, None),
    }
}

async fn room_writetimes(
    session: &Session,
    project: &str,
    room: &str,
) -> (Option<i64>, Option<i64>) {
    let result = session
        .query_unpaged(
            "SELECT writetime(last_activity_id), writetime(last_activity) \
             FROM affinity.project_rooms WHERE project_id = ? AND room_id = ?",
            (project, room),
        )
        .await
        .expect("read room writetimes");

    let rows_result = result.into_rows_result().expect("rows");
    let mut rows = rows_result
        .rows::<(Option<i64>, Option<i64>)>()
        .expect("types");

    match rows.next() {
        Some(row) => row.expect("decode"),
        None => (None, None),
    }
}

/// The documented read rule for room metadata: max(frozen, id millis).
fn effective_room_activity(frozen: Option<CqlTimestamp>, id: Option<CqlTimeuuid>) -> Option<i64> {
    let frozen = frozen.map(|timestamp| timestamp.0);
    let from_id = id.and_then(|id| ms_from_timeuuid(Uuid::from(id)));

    match (frozen, from_id) {
        (Some(frozen), Some(from_id)) => Some(frozen.max(from_id)),
        (frozen, from_id) => frozen.or(from_id),
    }
}

async fn clean_room(session: &Session, project: &str, room: &str) {
    session
        .query_unpaged(
            "DELETE FROM affinity.room_messages WHERE project_id = ? AND room_id = ?",
            (project, room),
        )
        .await
        .expect("delete room messages");
    session
        .query_unpaged(
            "DELETE FROM affinity.project_rooms WHERE project_id = ? AND room_id = ?",
            (project, room),
        )
        .await
        .expect("delete project room row");
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn room_activity_writetime_is_event_time_and_legacy_is_frozen() {
    let session = test_session().await;
    let project = unique_project("room-writetime");
    let fresh_room = "room-fresh";
    let legacy_room = "room-legacy";
    let millis = 1_700_000_010_000_i64;

    // A room with no pre-existing metadata: only the versioned cell is written.
    let id = v1_at(millis, 0);
    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: fresh_room.to_string(),
            message_id: id,
            sender_id: SENDER.to_string(),
            content: "fresh".to_string(),
            created_at: CqlTimestamp(millis),
            client_message_id: None,
        },
    )
    .await
    .expect("write fresh room message");

    let (id_writetime, legacy_writetime) = room_writetimes(&session, &project, fresh_room).await;
    assert_eq!(
        id_writetime,
        message_write_timestamp(id),
        "last_activity_id must be written at the message's microsecond time"
    );
    assert_eq!(
        legacy_writetime, None,
        "frozen last_activity must never be written by the new path"
    );

    // Legacy room: seed old-style activity, then write an older message.
    let legacy_value = millis + 500;
    session
        .query_unpaged(
            "UPDATE affinity.project_rooms SET last_activity = ? \
             WHERE project_id = ? AND room_id = ?",
            (CqlTimestamp(legacy_value), &project, legacy_room),
        )
        .await
        .expect("seed legacy room activity");

    let before = room_writetimes(&session, &project, legacy_room).await;
    let older = v1_at(millis - 1_000, 0);
    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: legacy_room.to_string(),
            message_id: older,
            sender_id: SENDER.to_string(),
            content: "older".to_string(),
            created_at: CqlTimestamp(millis - 1_000),
            client_message_id: None,
        },
    )
    .await
    .expect("write older room message");

    let (frozen, id_cell) = room_activity(&session, &project, legacy_room).await;
    assert_eq!(
        frozen.map(|timestamp| timestamp.0),
        Some(legacy_value),
        "legacy activity must be frozen, not rewritten"
    );
    assert_eq!(
        effective_room_activity(frozen, id_cell),
        Some(legacy_value),
        "an older event must not move room activity backwards"
    );

    let after = room_writetimes(&session, &project, legacy_room).await;
    assert_eq!(after.0, message_write_timestamp(older));
    assert_eq!(
        after.1, before.1,
        "legacy last_activity writetime must not change"
    );

    // A newer event does move the room forward.
    let newer = v1_at(millis + 1_000, 0);
    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: legacy_room.to_string(),
            message_id: newer,
            sender_id: SENDER.to_string(),
            content: "newer".to_string(),
            created_at: CqlTimestamp(millis + 1_000),
            client_message_id: None,
        },
    )
    .await
    .expect("write newer room message");

    let (frozen, id_cell) = room_activity(&session, &project, legacy_room).await;
    assert_eq!(
        effective_room_activity(frozen, id_cell),
        Some(millis + 1_000)
    );

    clean_room(&session, &project, fresh_room).await;
    clean_room(&session, &project, legacy_room).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn room_activity_is_monotone_under_replay_concurrency_and_equal_micros() {
    let session = Arc::new(test_session().await);
    let project = unique_project("room-monotone");
    let room = "room-monotone";
    let base = 1_700_000_011_000_i64;

    let mut handles = Vec::new();
    for step in 0..6_u32 {
        let session = Arc::clone(&session);
        let project = project.clone();
        let id = v1_at(base + i64::from(step), 0);
        handles.push(tokio::spawn(async move {
            write_room_message(
                &session,
                DbRoomMessageEx {
                    project_id: project,
                    room_id: room.to_string(),
                    message_id: id,
                    sender_id: SENDER.to_string(),
                    content: "concurrent".to_string(),
                    created_at: CqlTimestamp(base + i64::from(step)),
                    client_message_id: None,
                },
            )
            .await
        }));
    }

    for handle in handles {
        handle.await.expect("task").expect("write");
    }

    let (frozen, id_cell) = room_activity(&session, &project, room).await;
    assert_eq!(effective_room_activity(frozen, id_cell), Some(base + 5));

    // Replay every message in reverse; nothing may move backwards.
    for step in (0..6_u32).rev() {
        let id = v1_at(base + i64::from(step), 0);
        write_room_message(
            &session,
            DbRoomMessageEx {
                project_id: project.clone(),
                room_id: room.to_string(),
                message_id: id,
                sender_id: SENDER.to_string(),
                content: "concurrent".to_string(),
                created_at: CqlTimestamp(base + i64::from(step)),
                client_message_id: None,
            },
        )
        .await
        .expect("replay");
    }

    let (frozen, id_cell) = room_activity(&session, &project, room).await;
    assert_eq!(effective_room_activity(frozen, id_cell), Some(base + 5));

    // Same microsecond, distinct ids (different node bytes): stable, whichever
    // id the server's deterministic tie-break keeps.
    let micros = base + 100;
    let first = v1_with_node(micros, 100, &[1, 1, 1, 1, 1, 1]);
    let second = v1_with_node(micros, 100, &[2, 2, 2, 2, 2, 2]);
    assert_ne!(first, second);
    assert_eq!(
        message_write_timestamp(first),
        message_write_timestamp(second)
    );

    for id in [first, second, second, first] {
        write_room_message(
            &session,
            DbRoomMessageEx {
                project_id: project.clone(),
                room_id: room.to_string(),
                message_id: id,
                sender_id: SENDER.to_string(),
                content: "tie".to_string(),
                created_at: CqlTimestamp(micros),
                client_message_id: None,
            },
        )
        .await
        .expect("write tie");
    }

    let (frozen, id_cell) = room_activity(&session, &project, room).await;
    assert_eq!(
        effective_room_activity(frozen, id_cell),
        Some(micros),
        "a same-microsecond tie cannot change the reported millisecond"
    );

    // A strictly later event always wins.
    let later = v1_at(micros + 1, 0);
    write_room_message(
        &session,
        DbRoomMessageEx {
            project_id: project.clone(),
            room_id: room.to_string(),
            message_id: later,
            sender_id: SENDER.to_string(),
            content: "later".to_string(),
            created_at: CqlTimestamp(micros + 1),
            client_message_id: None,
        },
    )
    .await
    .expect("write later");

    let (frozen, id_cell) = room_activity(&session, &project, room).await;
    assert_eq!(effective_room_activity(frozen, id_cell), Some(micros + 1));

    clean_room(&session, &project, room).await;
}

async fn try_claim_identity(
    service: &crate::chat_services::ChatServiceImpl,
    project: &str,
    sender: &str,
    kind: crate::chat_service::MessageKind,
    destination: &str,
    client_message_id: &str,
    content: &str,
) -> Result<crate::chat_service::ClaimMessageIdentityResponse, tonic::Status> {
    use crate::chat_service::ClaimMessageIdentityRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::Request;

    ChatService::claim_message_identity(
        service,
        Request::new(ClaimMessageIdentityRequest {
            project_id: project.to_string(),
            sender_id: sender.to_string(),
            kind: kind as i32,
            destination_id: destination.to_string(),
            client_message_id: client_message_id.to_string(),
            content: content.to_string(),
        }),
    )
    .await
    .map(|response| response.into_inner())
}

async fn claim_identity(
    service: &crate::chat_services::ChatServiceImpl,
    project: &str,
    sender: &str,
    kind: crate::chat_service::MessageKind,
    destination: &str,
    client_message_id: &str,
    content: &str,
) -> crate::chat_service::ClaimMessageIdentityResponse {
    try_claim_identity(
        service,
        project,
        sender,
        kind,
        destination,
        client_message_id,
        content,
    )
    .await
    .expect("claim identity")
}

async fn direct_rows(
    session: &Session,
    project: &str,
    conversation: &str,
) -> Vec<(CqlTimeuuid, String, CqlTimestamp)> {
    let result = session
        .query_unpaged(
            "SELECT message_id, message_text, created_at FROM affinity.direct_messages \
             WHERE project_id = ? AND conversation_id = ?",
            (project, conversation),
        )
        .await
        .expect("read direct_messages");

    let rows_result = result.into_rows_result().expect("rows");
    rows_result
        .rows::<(CqlTimeuuid, String, CqlTimestamp)>()
        .expect("types")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode")
}

async fn room_rows(
    session: &Session,
    project: &str,
    room: &str,
) -> Vec<(CqlTimeuuid, String, CqlTimestamp)> {
    let result = session
        .query_unpaged(
            "SELECT message_id, content, created_at FROM affinity.room_messages \
             WHERE project_id = ? AND room_id = ?",
            (project, room),
        )
        .await
        .expect("read room_messages");

    let rows_result = result.into_rows_result().expect("rows");
    rows_result
        .rows::<(CqlTimeuuid, String, CqlTimestamp)>()
        .expect("types")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode")
}

async fn effect_counts(session: &Session, project: &str) -> (usize, usize) {
    // `dm_lookup` is keyed by the full (project, user_id_1, user_id_2) tuple;
    // a project-only read would need ALLOW FILTERING.
    let lookup = session
        .query_unpaged(
            "SELECT conversation_id FROM affinity.dm_lookup \
             WHERE project_id = ? AND user_id_1 = ? AND user_id_2 = ?",
            (project, SENDER, RECIPIENT),
        )
        .await
        .expect("read dm_lookup");
    let lookup = lookup
        .into_rows_result()
        .expect("rows")
        .rows::<(String,)>()
        .expect("types")
        .count();

    let conversations = session
        .query_unpaged(
            "SELECT conversation_id FROM affinity.user_conversations WHERE project_id = ? AND user_id = ?",
            (project, SENDER),
        )
        .await
        .expect("read user_conversations");
    let conversations = conversations
        .into_rows_result()
        .expect("rows")
        .rows::<(String,)>()
        .expect("types")
        .count();

    (lookup, conversations)
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn claimed_dm_cannot_be_overwritten_without_a_client_id() {
    use crate::chat_service::WriteDmRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::{Code, Request};

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("claim-first-dm");
    let client_message_id = Uuid::new_v4().to_string();
    let content = "original content";

    let claimed = claim_identity(
        &service,
        &project,
        SENDER,
        crate::chat_service::MessageKind::Direct,
        RECIPIENT,
        &client_message_id,
        content,
    )
    .await;
    assert!(claimed.created);

    let write = WriteDmRequest {
        project_id: project.clone(),
        sender_id: SENDER.to_string(),
        receiver_id: RECIPIENT.to_string(),
        message: content.to_string(),
        message_id: claimed.message_id.clone(),
        timestamp: claimed.timestamp,
        client_message_id: client_message_id.clone(),
    };

    let first = ChatService::write_dm(&service, Request::new(write.clone()))
        .await
        .expect("first write")
        .into_inner();
    assert!(first.success, "first write failed: {}", first.error_message);

    let conversation =
        crate::queries::getsert_conversation_id(&session, &project, SENDER, RECIPIENT)
            .await
            .expect("resolve conversation")
            .0;
    let stored = direct_rows(&session, &project, &conversation).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].1, content);

    // Missing client id: no claim to enforce, so the write must be rejected
    // rather than overwriting the stored payload.
    let bypass = WriteDmRequest {
        message: "tampered payload".to_string(),
        client_message_id: String::new(),
        ..write
    };
    let error = ChatService::write_dm(&service, Request::new(bypass))
        .await
        .expect_err("a write without a client id must be rejected");
    assert_eq!(error.code(), Code::InvalidArgument);

    let stored = direct_rows(&session, &project, &conversation).await;
    assert_eq!(stored.len(), 1, "rejected write must not add a row");
    assert_eq!(stored[0].1, content, "stored payload must be unchanged");

    clean_conversation(&session, &project, &conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn claimed_room_cannot_be_overwritten_without_a_client_id() {
    use crate::chat_service::WriteRoomMessageRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::{Code, Request};

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("claim-first-room");
    let room = "room-claim-first";
    let client_message_id = Uuid::new_v4().to_string();
    let content = "original room content";

    let claimed = claim_identity(
        &service,
        &project,
        SENDER,
        crate::chat_service::MessageKind::Room,
        room,
        &client_message_id,
        content,
    )
    .await;
    assert!(claimed.created);

    let write = WriteRoomMessageRequest {
        project_id: project.clone(),
        room_id: room.to_string(),
        sender_id: SENDER.to_string(),
        content: content.to_string(),
        message_id: claimed.message_id.clone(),
        timestamp: claimed.timestamp,
        client_message_id: client_message_id.clone(),
    };

    let first = ChatService::write_room_message(&service, Request::new(write.clone()))
        .await
        .expect("first write")
        .into_inner();
    assert!(first.success, "first write failed: {}", first.error_message);

    let stored = room_rows(&session, &project, room).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].1, content);

    let bypass = WriteRoomMessageRequest {
        content: "tampered room content".to_string(),
        client_message_id: String::new(),
        ..write
    };
    let error = ChatService::write_room_message(&service, Request::new(bypass))
        .await
        .expect_err("a write without a client id must be rejected");
    assert_eq!(error.code(), Code::InvalidArgument);

    let stored = room_rows(&session, &project, room).await;
    assert_eq!(stored.len(), 1, "rejected write must not add a row");
    assert_eq!(stored[0].1, content, "stored payload must be unchanged");

    clean_room(&session, &project, room).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn altered_claim_identity_is_rejected_without_effects() {
    use crate::chat_service::WriteDmRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::{Code, Request};

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("claim-altered");
    let client_message_id = Uuid::new_v4().to_string();
    let content = "original content";

    let claimed = claim_identity(
        &service,
        &project,
        SENDER,
        crate::chat_service::MessageKind::Direct,
        RECIPIENT,
        &client_message_id,
        content,
    )
    .await;

    let base = WriteDmRequest {
        project_id: project.clone(),
        sender_id: SENDER.to_string(),
        receiver_id: RECIPIENT.to_string(),
        message: content.to_string(),
        message_id: claimed.message_id.clone(),
        timestamp: claimed.timestamp,
        client_message_id: client_message_id.clone(),
    };

    assert_eq!(effect_counts(&session, &project).await, (0, 0));

    // Same key, altered content: permanent conflict, nothing written.
    let altered_content = WriteDmRequest {
        message: "different content".to_string(),
        ..base.clone()
    };
    let error = ChatService::write_dm(&service, Request::new(altered_content))
        .await
        .expect_err("altered content must be rejected");
    assert_eq!(error.code(), Code::AlreadyExists);
    assert_eq!(effect_counts(&session, &project).await, (0, 0));

    // Same key, a different (valid, past) message id.
    let altered_id = WriteDmRequest {
        message_id: v1_at(claimed.timestamp - 1_000, 0).to_string(),
        ..base.clone()
    };
    let error = ChatService::write_dm(&service, Request::new(altered_id))
        .await
        .expect_err("altered id must be rejected");
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(effect_counts(&session, &project).await, (0, 0));

    // Same key, altered canonical timestamp.
    let altered_timestamp = WriteDmRequest {
        timestamp: claimed.timestamp + 1,
        ..base.clone()
    };
    let error = ChatService::write_dm(&service, Request::new(altered_timestamp))
        .await
        .expect_err("altered timestamp must be rejected");
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(effect_counts(&session, &project).await, (0, 0));

    // The valid request still succeeds, and a replay leaves one row.
    for _ in 0..2 {
        let response = ChatService::write_dm(&service, Request::new(base.clone()))
            .await
            .expect("valid write")
            .into_inner();
        assert!(
            response.success,
            "valid write failed: {}",
            response.error_message
        );
    }

    let conversation =
        crate::queries::getsert_conversation_id(&session, &project, SENDER, RECIPIENT)
            .await
            .expect("resolve conversation")
            .0;
    let stored = direct_rows(&session, &project, &conversation).await;
    assert_eq!(stored.len(), 1, "a valid replay must not duplicate the row");
    assert_eq!(stored[0].1, content);

    clean_conversation(&session, &project, &conversation).await;
}

async fn identity_row_count(
    session: &Session,
    project: &str,
    sender: &str,
    kind: i8,
    destination: &str,
    client_message_id: Uuid,
) -> usize {
    let result = session
        .query_unpaged(
            "SELECT message_id FROM affinity.message_identity \
             WHERE project_id = ? AND sender_id = ? AND kind = ? \
             AND destination_id = ? AND client_message_id = ?",
            (project, sender, kind, destination, client_message_id),
        )
        .await
        .expect("read message_identity");

    result
        .into_rows_result()
        .expect("rows")
        .rows::<(CqlTimeuuid,)>()
        .expect("types")
        .count()
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn direct_claim_to_self_is_rejected_without_an_identity_row() {
    use crate::chat_service::MessageKind;
    use tonic::Code;

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("self-claim");
    let client_message_id = Uuid::new_v4();

    let error = try_claim_identity(
        &service,
        &project,
        SENDER,
        MessageKind::Direct,
        SENDER,
        &client_message_id.to_string(),
        "talking to myself",
    )
    .await
    .expect_err("a direct claim to self must be rejected");

    assert_eq!(error.code(), Code::InvalidArgument);

    // Rejected before the LWT: no orphan identity exists for the scope.
    assert_eq!(
        identity_row_count(
            &session,
            &project,
            SENDER,
            crate::queries::KIND_DIRECT,
            SENDER,
            client_message_id
        )
        .await,
        0,
        "self-claim must not create an identity row"
    );
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn concurrent_conflicting_claims_have_one_winner() {
    use crate::chat_service::MessageKind;
    use tonic::Code;

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("conflict");
    let client_message_id = Uuid::new_v4();
    let client_id = client_message_id.to_string();

    let (first, second) = tokio::join!(
        try_claim_identity(
            &service,
            &project,
            SENDER,
            MessageKind::Direct,
            RECIPIENT,
            &client_id,
            "first payload",
        ),
        try_claim_identity(
            &service,
            &project,
            SENDER,
            MessageKind::Direct,
            RECIPIENT,
            &client_id,
            "second payload",
        ),
    );

    // Exactly one writer wins; the other sees the permanent conflict.
    let (winner_payload, winner) = match (first, second) {
        (Ok(winner), Err(error)) => {
            assert_eq!(error.code(), Code::AlreadyExists);
            ("first payload", winner)
        }
        (Err(error), Ok(winner)) => {
            assert_eq!(error.code(), Code::AlreadyExists);
            ("second payload", winner)
        }
        other => panic!("expected exactly one winner, got {other:?}"),
    };

    assert!(winner.created);
    assert_eq!(
        Uuid::parse_str(&winner.message_id)
            .ok()
            .and_then(ms_from_timeuuid),
        Some(winner.timestamp)
    );

    // The persisted identity is the winner's: its payload replays as Existing,
    // the loser's payload still conflicts.
    let replay = claim_identity(
        &service,
        &project,
        SENDER,
        MessageKind::Direct,
        RECIPIENT,
        &client_id,
        winner_payload,
    )
    .await;
    assert_eq!(replay.message_id, winner.message_id);
    assert_eq!(replay.timestamp, winner.timestamp);
    assert!(!replay.created);

    let losing_payload = if winner_payload == "first payload" {
        "second payload"
    } else {
        "first payload"
    };
    let error = try_claim_identity(
        &service,
        &project,
        SENDER,
        MessageKind::Direct,
        RECIPIENT,
        &client_id,
        losing_payload,
    )
    .await
    .expect_err("the losing payload must never be accepted");
    assert_eq!(error.code(), Code::AlreadyExists);

    assert_eq!(
        identity_row_count(
            &session,
            &project,
            SENDER,
            crate::queries::KIND_DIRECT,
            RECIPIENT,
            client_message_id
        )
        .await,
        1,
        "a conflicting race must leave exactly one identity row"
    );
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn business_writes_reject_bad_client_ids_before_any_lookup() {
    use crate::chat_service::WriteDmRequest;
    use crate::chat_service::WriteRoomMessageRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::{Code, Request};

    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("bad-client-id");
    let room = "room-bad-client-id";
    let millis = 1_700_000_012_000_i64;
    let id = v1_at(millis, 0).to_string();

    let bad_ids = ["", "   ", "\n\t", "not-a-uuid", &Uuid::nil().to_string()];

    for bad in bad_ids {
        let dm = WriteDmRequest {
            project_id: project.clone(),
            sender_id: SENDER.to_string(),
            receiver_id: RECIPIENT.to_string(),
            message: "content".to_string(),
            message_id: id.clone(),
            timestamp: millis,
            client_message_id: bad.to_string(),
        };
        let error = ChatService::write_dm(&service, Request::new(dm))
            .await
            .expect_err("a bad client id must be rejected");
        assert_eq!(error.code(), Code::InvalidArgument, "client id {bad:?}");

        let room_write = WriteRoomMessageRequest {
            project_id: project.clone(),
            room_id: room.to_string(),
            sender_id: SENDER.to_string(),
            content: "content".to_string(),
            message_id: id.clone(),
            timestamp: millis,
            client_message_id: bad.to_string(),
        };
        let error = ChatService::write_room_message(&service, Request::new(room_write))
            .await
            .expect_err("a bad client id must be rejected");
        assert_eq!(error.code(), Code::InvalidArgument, "client id {bad:?}");
    }

    // The rejection happens before any lookup or write.
    assert_eq!(effect_counts(&session, &project).await, (0, 0));
    assert_eq!(room_rows(&session, &project, room).await.len(), 0);

    // A valid client id but no claim is a different, permanent error.
    let unclaimed = WriteDmRequest {
        project_id: project.clone(),
        sender_id: SENDER.to_string(),
        receiver_id: RECIPIENT.to_string(),
        message: "content".to_string(),
        message_id: id,
        timestamp: millis,
        client_message_id: Uuid::new_v4().to_string(),
    };
    let error = ChatService::write_dm(&service, Request::new(unclaimed))
        .await
        .expect_err("an unclaimed write must be rejected");
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(effect_counts(&session, &project).await, (0, 0));
}

async fn validate_receipt(
    service: &crate::chat_services::ChatServiceImpl,
    project: &str,
    conversation: &str,
    reader: &str,
    through_message_id: Uuid,
) -> crate::chat_service::ValidateReadReceiptResponse {
    use crate::chat_service::ValidateReadReceiptRequest;
    use crate::chat_service::chat_service_server::ChatService;
    use tonic::Request;

    ChatService::validate_read_receipt(
        service,
        Request::new(ValidateReadReceiptRequest {
            project_id: project.to_string(),
            conversation_id: conversation.to_string(),
            reader_user_id: reader.to_string(),
            through_message_id: through_message_id.to_string(),
        }),
    )
    .await
    .expect("ValidateReadReceipt RPC")
    .into_inner()
}

async fn add_conversation_members(
    session: &Session,
    project: &str,
    conversation: &str,
    members: &[&str],
) {
    for member in members {
        session
            .query_unpaged(
                "INSERT INTO affinity.conversation_members \
                 (project_id, conversation_id, user_id) VALUES (?, ?, ?)",
                (project, conversation, *member),
            )
            .await
            .expect("insert conversation member");
    }
}

/// Seeds the exact-pair reverse mapping. Membership alone is not ownership:
/// `conversation_membership` also requires this row to point at the presented
/// id, so a test that only inserts members is exercising the quarantine path.
async fn add_dm_lookup(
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
        .expect("insert dm_lookup");
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn read_receipt_is_retryable_until_membership_rows_exist() {
    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("receipt-pending");
    let conversation = "conv-receipt-pending";
    let millis = 1_700_000_013_000_i64;
    let id = v1_at(millis, 0);

    // The message is persisted before its write path created the membership
    // index: exactly the window a live message can open.
    write_direct_message(&session, dm(&project, conversation, id, "hello", millis))
        .await
        .expect("write message");

    let pending = validate_receipt(&service, &project, conversation, RECIPIENT, id).await;
    assert!(!pending.success);
    assert!(
        pending.retryable,
        "a missing membership index is a pending state, not a denial: {}",
        pending.error_message
    );
    assert!(pending.notify_user_id.is_empty());
    assert!(pending.through_message_id.is_empty());

    // Member rows without an exact-pair mapping are not ownership. The message
    // and its member set look plausible, but no `dm_lookup` row proves that
    // this id belongs to (alice, bob), so the receipt is permanently denied
    // and sent to quarantine rather than retried forever.
    add_conversation_members(&session, &project, conversation, &[SENDER, RECIPIENT]).await;
    let unmapped = validate_receipt(&service, &project, conversation, RECIPIENT, id).await;
    assert!(
        !unmapped.success,
        "membership without a mapping must not authorize a receipt"
    );
    assert!(
        !unmapped.retryable,
        "a missing mapping is a permanent quarantine, not a pending state"
    );

    // The exact-pair mapping appears; the same receipt now succeeds and
    // notifies the sender.
    add_dm_lookup(&session, &project, SENDER, RECIPIENT, conversation).await;

    let accepted = validate_receipt(&service, &project, conversation, RECIPIENT, id).await;
    assert!(
        accepted.success,
        "receipt should succeed once the exact mapping exists: {}",
        accepted.error_message
    );
    assert!(!accepted.retryable);
    assert_eq!(accepted.notify_user_id, SENDER);
    assert_eq!(accepted.through_message_id, id.to_string());
    assert_eq!(accepted.through_timestamp, millis);

    clean_conversation(&session, &project, conversation).await;
}

#[tokio::test]
#[ignore = "requires SCYLLA_TEST_HOST pointing at a disposable Scylla node"]
async fn read_receipt_from_non_participant_of_existing_conversation_is_rejected() {
    let session = Arc::new(test_session().await);
    let queries = crate::prepare_queries(&session).await.expect("prepare");
    let service = crate::chat_services::ChatServiceImpl::new(Arc::clone(&session), queries);

    let project = unique_project("receipt-denied");
    let conversation = "conv-receipt-denied";
    let millis = 1_700_000_014_000_i64;
    let id = v1_at(millis, 0);

    write_direct_message(&session, dm(&project, conversation, id, "hello", millis))
        .await
        .expect("write message");
    add_conversation_members(&session, &project, conversation, &[SENDER, RECIPIENT]).await;

    // The index exists and does not contain the caller: permanent denial.
    let denied = validate_receipt(&service, &project, conversation, "carol", id).await;
    assert!(!denied.success);
    assert!(
        !denied.retryable,
        "an existing index without the reader is a real denial, not pending"
    );
    assert!(denied.notify_user_id.is_empty());
    assert!(denied.through_message_id.is_empty());

    clean_conversation(&session, &project, conversation).await;
}
