//! Conversation-isolation regression tests against a disposable Scylla node.
//!
//! These mirror `tests_scylla.rs`: `#[ignore]` so plain `cargo test` never
//! touches a cluster. Run with `SCYLLA_TEST_HOST=<disposable node>` and
//! `SCYLLA_CONSISTENCY=One`.
//!
//! The unit tests in `conversation_isolation.rs` cover the algebra and the
//! total containment decision. These tests exercise the database paths that
//! the unit tests cannot: minting, the pair lookup, membership rows, and the
//! exact-pair read gate.

use std::sync::Arc;

use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::statement::Consistency;
use uuid::Uuid;

use crate::conversation_isolation::{
    DmLookupRow, MemberRow, MessagePartyRow, PairVerdict, audit_inventory,
    legacy_conversation_id,
};
use crate::queries::{
    conversation_membership, fetch_user_conversations, getsert_conversation_id,
    verify_conversation_pair,
};

static MIGRATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SCHEMA_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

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

async fn cleanup(session: &Session, project: &str) {
    for statement in [
        "DELETE FROM affinity.dm_lookup WHERE project_id = ?",
        "DELETE FROM affinity.conversation_members WHERE project_id = ?",
        "DELETE FROM affinity.direct_messages WHERE project_id = ?",
        "DELETE FROM affinity.user_conversations WHERE project_id = ?",
        "DELETE FROM affinity.conversation_read_state WHERE project_id = ?",
    ] {
        let _ = session.query_unpaged(statement, (project,)).await;
    }
}

/// Two pairs that collide under the legacy delimiter encoding must receive
/// different ids, separate `dm_lookup` rows, and separate membership pairs.
#[tokio::test]
#[ignore]
async fn colliding_pairs_get_distinct_canonical_ids() {
    let session = Arc::new(test_session().await);
    let project = project();

    let (first, created_first) =
        getsert_conversation_id(&session, &project, "a", "b|c")
            .await
            .expect("mint first pair");
    let (second, created_second) =
        getsert_conversation_id(&session, &project, "a|b", "c")
            .await
            .expect("mint second pair");

    assert!(created_first && created_second);
    assert_ne!(
        first, second,
        "delimiter-ambiguous pairs must not share a conversation id"
    );
    assert_ne!(first, legacy_conversation_id(&project, "a", "b|c"));

    let first_members = crate::queries::fetch_conversation_members(&session, &project, &first)
        .await
        .expect("members of first");
    let second_members = crate::queries::fetch_conversation_members(&session, &project, &second)
        .await
        .expect("members of second");
    assert_eq!(first_members.len(), 2);
    assert_eq!(second_members.len(), 2);
    assert!(!first_members.contains(&"a|b".to_string()));

    for (pair, id) in [("a", first.as_str()), ("a|b", second.as_str())] {
        let caller = pair;
        let verdict = verify_conversation_pair(&session, &project, id, caller)
            .await
            .expect("verify pair");
        assert!(verdict.is_exact(), "legitimate pair must verify: {verdict:?}");
    }

    cleanup(&session, &project).await;
}

/// A conversation that already contains a legacy merged id keeps its rows, but
/// every read, write-adjacent verification and list entry fails closed for
/// both pairs. This is the containment property that protects history.
#[tokio::test]
#[ignore]
async fn merged_legacy_conversation_is_denied_to_both_pairs() {
    let session = Arc::new(test_session().await);
    let project = project();
    let merged = legacy_conversation_id(&project, "a", "b|c");
    assert_eq!(merged, legacy_conversation_id(&project, "a|b", "c"));

    for (user_id_1, user_id_2) in [("a", "b|c"), ("a|b", "c")] {
        session
            .query_unpaged(
                "INSERT INTO affinity.dm_lookup \
                 (project_id, user_id_1, user_id_2, conversation_id, created_at) \
                 VALUES (?, ?, ?, ?, toTimestamp(now()))",
                (&project, user_id_1, user_id_2, &merged),
            )
            .await
            .expect("seed dm_lookup");
    }
    for member in ["a", "b|c", "a|b", "c"] {
        session
            .query_unpaged(
                "INSERT INTO affinity.conversation_members \
                 (project_id, conversation_id, user_id) VALUES (?, ?, ?)",
                (&project, &merged, member),
            )
            .await
            .expect("seed member");
    }
    session
        .query_unpaged(
            "INSERT INTO affinity.user_conversations \
             (project_id, user_id, conversation_id, last_message, last_message_id) \
             VALUES (?, ?, ?, null, null)",
            (&project, "a", &merged),
        )
        .await
        .expect("seed user conversation");

    for caller in ["a", "b|c", "a|b", "c"] {
        let verdict = verify_conversation_pair(&session, &project, &merged, caller)
            .await
            .expect("verify merged pair");
        assert_eq!(
            verdict,
            PairVerdict::MembershipCardinality { members: 4 },
            "shared legacy id must fail closed for {caller}"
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

    let listed = fetch_user_conversations(&session, &project, "a")
        .await
        .expect("list conversations");
    assert!(
        listed.iter().all(|(id, _)| id != &merged),
        "merged conversation must not appear in a user's conversation list"
    );

    cleanup(&session, &project).await;
}

/// A legacy **random** id is not collateral damage: one pair maps to it, the
/// member set is exactly that pair, and reads keep working.
#[tokio::test]
#[ignore]
async fn legitimate_legacy_conversation_still_verifies() {
    let session = Arc::new(test_session().await);
    let project = project();
    let legacy_random = Uuid::new_v4().to_string();

    session
        .query_unpaged(
            "INSERT INTO affinity.dm_lookup \
             (project_id, user_id_1, user_id_2, conversation_id, created_at) \
             VALUES (?, ?, ?, ?, toTimestamp(now()))",
            (&project, "carol", "dave", &legacy_random),
        )
        .await
        .expect("seed dm_lookup");
    for member in ["carol", "dave"] {
        session
            .query_unpaged(
                "INSERT INTO affinity.conversation_members \
                 (project_id, conversation_id, user_id) VALUES (?, ?, ?)",
                (&project, &legacy_random, member),
            )
            .await
            .expect("seed member");
    }

    let verdict = verify_conversation_pair(&session, &project, &legacy_random, "carol")
        .await
        .expect("verify");
    assert_eq!(verdict, PairVerdict::Exact);

    // The reverse-mapping check is not satisfied by a different id.
    let forged = Uuid::new_v4().to_string();
    let wrong_id = verify_conversation_pair(&session, &project, &forged, "carol")
        .await
        .expect("verify forged");
    assert_eq!(
        wrong_id,
        PairVerdict::MembershipCardinality { members: 0 },
        "an id with no members is not this pair's conversation"
    );

    cleanup(&session, &project).await;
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
    let verdict = verify_conversation_pair(&session, &project_b, &id, "erin")
        .await
        .expect("verify in other tenant");
    assert_eq!(verdict, PairVerdict::MembershipCardinality { members: 0 });

    cleanup(&session, &project_a).await;
    cleanup(&session, &project_b).await;
}

/// Read-only inventory over whatever `SCYLLA_TEST_HOST` points at. It must be
/// run against a snapshot or a disposable copy, never a live cluster, and it
/// performs SELECTs only. Use `PROJECT_FILTER` to bound the scan to one
/// project; without it the four tables are scanned in full and the boundary
/// must be recorded in the report.
///
/// ```text
/// SCYLLA_TEST_HOST=127.0.0.1:19043 SCYLLA_CONSISTENCY=One PROJECT_FILTER=peroxo_pj_x \
///   cargo test inventory_snapshot_reports_findings -- --ignored --nocapture
/// ```
#[tokio::test]
#[ignore]
async fn inventory_snapshot_reports_findings() {
    let session = Arc::new(test_session().await);
    let filter = std::env::var("PROJECT_FILTER").ok();

    let mut dm_lookup = Vec::new();
    let dm_rows = session
        .query_unpaged(
            "SELECT project_id, user_id_1, user_id_2, conversation_id FROM affinity.dm_lookup",
            (),
        )
        .await
        .expect("read dm_lookup");
    for row in dm_rows
        .into_rows_result()
        .expect("dm_lookup rows")
        .rows::<(String, String, String, String)>()
        .expect("dm_lookup typed rows")
    {
        let (project_id, user_id_1, user_id_2, conversation_id) = row.expect("row");
        if filter.as_ref().map(|value| value == &project_id).unwrap_or(true) {
            dm_lookup.push(DmLookupRow {
                project_id,
                user_id_1,
                user_id_2,
                conversation_id,
            });
        }
    }

    let mut members = Vec::new();
    let member_rows = session
        .query_unpaged(
            "SELECT project_id, conversation_id, user_id FROM affinity.conversation_members",
            (),
        )
        .await
        .expect("read members");
    for row in member_rows
        .into_rows_result()
        .expect("member rows")
        .rows::<(String, String, String)>()
        .expect("member typed rows")
    {
        let (project_id, conversation_id, user_id) = row.expect("row");
        if filter.as_ref().map(|value| value == &project_id).unwrap_or(true) {
            members.push(MemberRow {
                project_id,
                conversation_id,
                user_id,
            });
        }
    }

    let mut messages = Vec::new();
    let message_rows = session
        .query_unpaged(
            "SELECT project_id, conversation_id, message_id, sender_id, recipient_id \
             FROM affinity.direct_messages",
            (),
        )
        .await
        .expect("read message parties");
    for row in message_rows
        .into_rows_result()
        .expect("message rows")
        .rows::<(String, String, scylla::value::CqlTimeuuid, String, String)>()
        .expect("message typed rows")
    {
        let (project_id, conversation_id, message_id, sender_id, recipient_id) =
            row.expect("row");
        if filter.as_ref().map(|value| value == &project_id).unwrap_or(true) {
            messages.push(MessagePartyRow {
                project_id,
                conversation_id,
                message_id: uuid::Uuid::from(message_id).to_string(),
                sender_id,
                recipient_id,
            });
        }
    }

    let report = audit_inventory(&dm_lookup, &members, &messages);
    println!(
        "inventory boundary: project_filter={:?} dm_lookup={} members={} messages={} findings={}",
        filter,
        report.dm_lookup_rows,
        report.member_rows,
        report.message_rows,
        report.findings.len()
    );
    for finding in &report.findings {
        println!("FINDING {finding:?}");
    }
}
