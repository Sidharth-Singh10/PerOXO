//! Cross-engine equivalence tests: the same logical operations must produce
//! the same canonical coordinates and the same recovery-visible facts.

use std::path::PathBuf;

use wal_experiments::engine::{AdmitOutcome, Engine, EngineError, FLAG_SETTLED};
use wal_experiments::journal::{Journal, JournalConfig};
use wal_experiments::sqlite_engine::SqliteEngine;
use wal_experiments::workload::{
    canonical_scope, conflicting_request, request_for, stream_key,
};

fn root(name: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!("wal-experiments-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn journal(dir: &PathBuf) -> Journal {
    Journal::open(&JournalConfig {
        root: dir.clone(),
        authority_id: [3; 16],
        namespace: 1,
        writer_id: 1,
        authority_epoch: 5,
    })
    .unwrap()
}

#[test]
fn both_engines_assign_identical_canonical_coordinates() {
    let custom_dir = root("equivalence-custom");
    let sqlite_dir = root("equivalence-sqlite");
    let mut custom = journal(&custom_dir);
    let sqlite_path = sqlite_dir.join("scratch.db");
    let mut sqlite = SqliteEngine::open(&sqlite_path).unwrap();

    let mut accepted = Vec::new();
    for index in 0..240u64 {
        let request = request_for(index, 11);
        let key = stream_key(
            &request.project_id,
            request.kind,
            &canonical_scope(
                &request.project_id,
                request.kind,
                &request.sender_id,
                &request.destination_id,
            )
            .0,
            &canonical_scope(
                &request.project_id,
                request.kind,
                &request.sender_id,
                &request.destination_id,
            )
            .1,
        );
        let left = custom.admit(request.clone()).unwrap();
        let right = sqlite.admit(request.clone()).unwrap();
        match (&left, &right) {
            (AdmitOutcome::Accepted(a), AdmitOutcome::Accepted(b)) => {
                assert_eq!(a.admission_seq, b.admission_seq, "index {index}");
                assert_eq!(a.stream_seq, b.stream_seq, "index {index}");
                assert_eq!(
                    a.server_message_id, b.server_message_id,
                    "index {index}: canonical id must not depend on the engine"
                );
                assert_eq!(a.payload_fingerprint, b.payload_fingerprint);
                accepted.push((
                    a.admission_seq,
                    a.server_message_id,
                    a.payload_fingerprint,
                ));
            }
            (AdmitOutcome::Duplicate(a), AdmitOutcome::Duplicate(b)) => {
                assert_eq!(a.admission_seq, b.admission_seq, "duplicate {index}");
                assert_eq!(a.server_message_id, b.server_message_id);
            }
            other => panic!("engine outcomes diverged at {index}: {other:?}"),
        }
        assert_eq!(
            custom.lookup_client(&key, &request.client_message_id).map(|l| l.admission_seq),
            sqlite.lookup_client(&key, &request.client_message_id).map(|l| l.admission_seq),
        );
    }

    // Completion in identical batches.
    for batch in accepted.chunks(17) {
        custom.complete(batch, FLAG_SETTLED).unwrap();
        sqlite.complete(batch, FLAG_SETTLED).unwrap();
    }

    // Same conflict verdict and no overwrite.
    let conflicting = conflicting_request(24, 11);
    let key = stream_key(
        &conflicting.project_id,
        conflicting.kind,
        &canonical_scope(
            &conflicting.project_id,
            conflicting.kind,
            &conflicting.sender_id,
            &conflicting.destination_id,
        )
        .0,
        &canonical_scope(
            &conflicting.project_id,
            conflicting.kind,
            &conflicting.sender_id,
            &conflicting.destination_id,
        )
        .1,
    );
    assert!(matches!(
        custom.admit(conflicting.clone()),
        Err(EngineError::Conflict { .. })
    ));
    assert!(matches!(
        sqlite.admit(conflicting.clone()),
        Err(EngineError::Conflict { .. })
    ));
    let custom_lookup = custom
        .lookup_client(&key, &conflicting.client_message_id)
        .expect("original binding remains");
    let sqlite_lookup = sqlite
        .lookup_client(&key, &conflicting.client_message_id)
        .expect("original binding remains");
    assert_eq!(custom_lookup.payload_fingerprint, sqlite_lookup.payload_fingerprint);
    assert_eq!(custom_lookup.admission_seq, sqlite_lookup.admission_seq);

    // Both refuse a completion for a binding that does not exist.
    assert!(matches!(
        custom.complete(&[(999_999, [0; 16], [0; 32])], FLAG_SETTLED),
        Err(EngineError::UnknownCompletion { .. })
    ));
    assert!(matches!(
        sqlite.complete(&[(999_999, [0; 16], [0; 32])], FLAG_SETTLED),
        Err(EngineError::UnknownCompletion { .. })
    ));

    let custom_stats = custom.stats().clone();
    let sqlite_stats = sqlite.stats().clone();
    assert_eq!(custom_stats.admits, sqlite_stats.admits);
    assert_eq!(custom_stats.duplicates, sqlite_stats.duplicates);
    assert_eq!(custom_stats.completed, sqlite_stats.completed);
    assert_eq!(custom.durable_frame_count(), sqlite.durable_frame_count());

    drop(custom);
    drop(sqlite);

    // Reopen both: the same facts must be recovered.
    let custom = journal(&custom_dir);
    let sqlite = SqliteEngine::open(&sqlite_path).unwrap();
    for index in 0..240u64 {
        let request = request_for(index, 11);
        let key = stream_key(
            &request.project_id,
            request.kind,
            &canonical_scope(
                &request.project_id,
                request.kind,
                &request.sender_id,
                &request.destination_id,
            )
            .0,
            &canonical_scope(
                &request.project_id,
                request.kind,
                &request.sender_id,
                &request.destination_id,
            )
            .1,
        );
        let left = custom
            .lookup_client(&key, &request.client_message_id)
            .expect("custom recovers the client binding");
        let right = sqlite
            .lookup_client(&key, &request.client_message_id)
            .expect("sqlite recovers the client binding");
        assert_eq!(left.admission_seq, right.admission_seq);
        assert_eq!(left.server_message_id, right.server_message_id);
        assert_eq!(left.payload_fingerprint, right.payload_fingerprint);
        assert_eq!(left.flags, right.flags);
    }
    assert_eq!(custom.durable_frame_count(), sqlite.durable_frame_count());

    let _ = std::fs::remove_dir_all(&custom_dir);
    let _ = std::fs::remove_dir_all(&sqlite_dir);
}
