//! Journal contract tests: explicit initialization, production-compatible
//! identity, durable canonical clock, exact completion transitions, contiguous
//! publication proof, reclamation, bounded discovery, storage policy and
//! checkpoint behaviour.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use sqlite_journal::checkpoint::CheckpointWorker;
use sqlite_journal::config::{
    ADMISSION_OVERSHOOT_BYTES, COMPLETION_RESERVE_BYTES, CheckpointPolicy, JournalConfig,
    MIN_SQLITE_VERSION, RESERVE_BYTES, RESERVE_FLOOR_BYTES,
};
use sqlite_journal::journal::{
    AdmissionRequest, AdmitOutcome, GREGORIAN_OFFSET_100NS, Journal, JournalError, KIND_DIRECT,
    KIND_ROOM, MAX_CONTENT_CHARS, MAX_SETTLE_BATCH, admission_resource_charge, is_valid_id,
    now_tick_100ns, payload_fingerprint, timeuuid_ms, timeuuid_tick,
};
use sqlite_journal::storage::free_disk_bytes;
use sqlite_journal::storage::total_storage_bytes;

fn directory(name: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let path = base.join(format!("sqlite-journal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config(directory: &Path) -> JournalConfig {
    let mut config = JournalConfig::new(directory.join("journal.db"), [7; 16], 3);
    config.start_checkpoint = false;
    // Keep the host free-space probe out of unit tests; the rev6 candidate defaults are
    // asserted separately. Completion reserve remains the candidate 32 MiB.
    config.disk_reserve_bytes = 0;
    config.admission_overshoot_bytes = 0;
    config.completion_reserve_bytes = COMPLETION_RESERVE_BYTES;
    config.storage_check_interval = 1;
    // Finite evaluation caps: no silent unlimited default at open.
    config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    config.max_identities = 10_000_000;
    config
}

fn open_new(name: &str) -> (PathBuf, Journal) {
    let dir = directory(name);
    let journal = Journal::initialize(config(&dir)).unwrap();
    (dir, journal)
}

fn reconnect(dir: &Path) -> Journal {
    Journal::open_existing(config(dir)).unwrap()
}

fn request(
    project: &str,
    sender: &str,
    destination: &str,
    index: u64,
    client: u8,
) -> AdmissionRequest {
    let content = format!("message-{index}-{client}").into_bytes();
    let client_message_id = [client; 16];
    let fingerprint = payload_fingerprint(
        project,
        sender,
        KIND_DIRECT,
        destination,
        &client_message_id,
        &content,
    );
    AdmissionRequest {
        project_id: project.to_string(),
        sender_id: sender.to_string(),
        destination_id: destination.to_string(),
        kind: KIND_DIRECT,
        client_message_id,
        tick_100ns: GREGORIAN_OFFSET_100NS + index * 10_000,
        received_at_ms: 0,
        content,
        payload_fingerprint: Some(fingerprint),
    }
}

fn room_request(
    project: &str,
    sender: &str,
    room: &str,
    index: u64,
    client: u8,
) -> AdmissionRequest {
    let mut request = request(project, sender, sender, index, client);
    request.kind = KIND_ROOM;
    request.destination_id = room.to_string();
    request.payload_fingerprint = Some(payload_fingerprint(
        project,
        sender,
        KIND_ROOM,
        room,
        &request.client_message_id,
        &request.content,
    ));
    request
}

fn bulk_request(index: u64) -> AdmissionRequest {
    let mut client = [0x40u8; 16];
    client[..8].copy_from_slice(&index.to_le_bytes());
    client[8..].copy_from_slice(&index.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    client[15] |= 0x7f;
    let content = format!("bulk-{index}").into_bytes();
    let fingerprint = payload_fingerprint("p", "alice", KIND_DIRECT, "bob", &client, &content);
    AdmissionRequest {
        project_id: "p".to_string(),
        sender_id: "alice".to_string(),
        destination_id: "bob".to_string(),
        kind: KIND_DIRECT,
        client_message_id: client,
        tick_100ns: GREGORIAN_OFFSET_100NS,
        received_at_ms: 0,
        content,
        payload_fingerprint: Some(fingerprint),
    }
}

fn reject_content(journal: &mut Journal, content: Vec<u8>) -> Result<AdmitOutcome, JournalError> {
    let mut request = request("p", "alice", "bob", 99, 9);
    request.content = content;
    request.payload_fingerprint = None;
    journal.admit(request)
}

fn identity_status(journal: &Journal, client: u8) -> i64 {
    journal
        .lookup_scope("p", "alice", KIND_DIRECT, "bob", &[client; 16])
        .unwrap()
        .unwrap()
        .status
}

fn admitted(outcome: AdmitOutcome) -> sqlite_journal::journal::Admission {
    match outcome {
        AdmitOutcome::Accepted(admission) | AdmitOutcome::Duplicate(admission) => admission,
    }
}

fn raw(dir: &Path) -> Connection {
    let connection =
        Connection::open_with_flags(dir.join("journal.db"), OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap();
    connection
        .pragma_update(None, "busy_timeout", 1_000)
        .unwrap();
    connection
}

#[test]
fn fingerprint_matches_the_production_message_identity_contract() {
    let client = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10,
    ];
    assert_eq!(
        hex(&payload_fingerprint(
            "project",
            "alice",
            KIND_DIRECT,
            "bob",
            &client,
            b"hello"
        )),
        "384476db73275c19ea4132af4e22b6c3c9f7a961902837dfab21d9b511edc655"
    );
    assert_eq!(
        hex(&payload_fingerprint(
            "p",
            "a|b",
            KIND_DIRECT,
            "c",
            &client,
            b"x"
        )),
        "f7bc3cc81d126fe305f9e6d91bb99f430938954bbc8c96badf0f375b2b60cbdb"
    );
    assert_eq!(
        hex(&payload_fingerprint(
            "p",
            "a",
            KIND_DIRECT,
            "b|c",
            &client,
            b"x"
        )),
        "b1a8ff3cc58d07c91fac7ad9000337f2be082e6032ba852495bad04921e3ddbb"
    );
    // Delimiter aliasing is impossible: the scope is exactly framed and the
    // client UUID is bound into the digest.
    assert_ne!(
        payload_fingerprint("p", "ab", KIND_DIRECT, "c", &client, b"x"),
        payload_fingerprint("p", "a", KIND_DIRECT, "b|c", &client, b"x")
    );
    assert_ne!(
        payload_fingerprint("p", "a", KIND_DIRECT, "b", &client, b"x"),
        payload_fingerprint("p", "a", KIND_DIRECT, "b", &[2; 16], b"x")
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn default_config_matches_the_rev6_candidate_reserve() {
    let config = JournalConfig::new("/tmp/rev6-default.db", [7; 16], 3);
    assert_eq!(config.completion_reserve_bytes, 128 * 1024 * 1024);
    assert_eq!(config.disk_reserve_bytes, 640 * 1024 * 1024);
    assert_eq!(config.admission_overshoot_bytes, 64 * 1024 * 1024);
    assert_eq!(
        config.disk_reserve_bytes,
        config.completion_reserve_bytes + 512 * 1024 * 1024
    );
    assert_eq!(config.max_retained_envelope_bytes, 64 * 1024 * 1024);
    assert_eq!(config.max_unsettled_charge_bytes, 64 * 1024 * 1024);
    assert_eq!(config.disk_reserve_bytes, RESERVE_BYTES);
    const {
        assert!(RESERVE_BYTES >= RESERVE_FLOOR_BYTES);
    }
    assert_eq!(config.admission_overshoot_bytes, ADMISSION_OVERSHOOT_BYTES);
}

#[test]
fn explicit_initialize_and_open_existing_never_create_a_database() {
    let dir = directory("explicit");
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::NotInitialized(_))
    ));
    assert!(!dir.join("journal.db").exists());

    let journal = Journal::initialize(config(&dir)).unwrap();
    let runtime = journal.runtime().expect("runtime info");
    assert!(
        runtime.sqlite_version_number >= MIN_SQLITE_VERSION,
        "runtime {} is older than 3.51.3",
        runtime.sqlite_version
    );
    assert_eq!(runtime.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(runtime.synchronous, 1, "synchronous=NORMAL");
    assert_eq!(runtime.auto_checkpoint, 0, "wal_autocheckpoint=0");
    assert_eq!(runtime.foreign_keys, 1);
    assert_eq!(runtime.temp_store, 2);
    assert_eq!(runtime.cache_size, -16 * 1024);
    assert_eq!(runtime.busy_timeout, 50);
    assert_eq!(runtime.mmap_size, 0);
    assert_eq!(runtime.journal_size_limit, 64 * 1024 * 1024);
    assert_eq!(runtime.page_size, 4096);
    assert_eq!(runtime.auto_vacuum, 2);
    assert_eq!(journal.meta().authority_id, [7; 16]);
    assert_eq!(journal.meta().dataset_epoch, 3);
    assert!(matches!(
        Journal::initialize(config(&dir)),
        Err(JournalError::AlreadyInitialized(_))
    ));
    journal.close().unwrap();

    let journal = reconnect(&dir);
    assert!(!journal.open_report().created);
    journal.close().unwrap();

    // An empty file is not an initialized authority.
    let empty = directory("empty");
    std::fs::write(empty.join("journal.db"), b"").unwrap();
    assert!(matches!(
        Journal::open_existing(config(&empty)),
        Err(JournalError::NotInitialized(_))
    ));

    // A stray WAL without a database is ambiguous and refused.
    let stray = directory("stray");
    std::fs::write(stray.join("journal.db-wal"), b"not a database").unwrap();
    assert!(matches!(
        Journal::open_existing(config(&stray)),
        Err(JournalError::NotInitialized(_))
    ));

    // Random bytes are never treated as an authority.
    let garbage = directory("garbage");
    std::fs::write(garbage.join("journal.db"), b"definitely not sqlite").unwrap();
    assert!(Journal::open_existing(config(&garbage)).is_err());
}

#[test]
fn mismatched_authority_dataset_and_schema_are_refused() {
    let dir = directory("mismatch");
    Journal::initialize(config(&dir)).unwrap().close().unwrap();

    let mut wrong_authority = config(&dir);
    wrong_authority.authority_id = [8; 16];
    assert!(matches!(
        Journal::open_existing(wrong_authority),
        Err(JournalError::AuthorityMismatch)
    ));

    let mut wrong_dataset = config(&dir);
    wrong_dataset.dataset_epoch = 99;
    assert!(matches!(
        Journal::open_existing(wrong_dataset),
        Err(JournalError::DatasetMismatch)
    ));

    let connection = raw(&dir);
    connection.pragma_update(None, "user_version", 1).unwrap();
    drop(connection);
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));
    let connection = raw(&dir);
    connection.pragma_update(None, "user_version", 99).unwrap();
    drop(connection);
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_database_paths_are_refused() {
    let dir = directory("symlink");
    let real = dir.join("real.db");
    let mut real_config = JournalConfig::new(&real, [7; 16], 3);
    real_config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    real_config.max_identities = 10_000_000;
    Journal::initialize(real_config).unwrap().close().unwrap();
    let link = dir.join("journal.db");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut link_config = JournalConfig::new(&link, [7; 16], 3);
    link_config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    link_config.max_identities = 10_000_000;
    assert!(matches!(
        Journal::open_existing(link_config),
        Err(JournalError::UnsafePath(_))
    ));
}

#[test]
fn one_stable_writer_lock_prevents_two_authorities() {
    let dir = directory("lock");
    let journal = Journal::initialize(config(&dir)).unwrap();
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::AuthorityBusy)
    ));
    journal.close().unwrap();
    reconnect(&dir).close().unwrap();
}

#[test]
fn canonical_timeuuid_is_durable_unique_and_millisecond_derived() {
    let (dir, mut journal) = open_new("clock");
    let mut ticks = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for index in 0..64u64 {
        let admission = admitted(
            journal
                .admit(request("p", "alice", "bob", index, (index + 1) as u8))
                .unwrap(),
        );
        let tick = timeuuid_tick(&admission.server_message_id).expect("v1 timeuuid");
        assert_eq!(
            timeuuid_ms(&admission.server_message_id),
            Some(admission.canonical_timestamp_ms)
        );
        assert!(seen.insert(admission.server_message_id));
        assert!(ticks.last().map(|last| tick >= *last).unwrap_or(true));
        ticks.push(tick);
    }

    // Durable high-water: a restart must not reuse a tick.
    let path = dir.join("journal.db");
    let last = *ticks.last().unwrap();
    let future = now_tick_100ns() + 100_000; // 10 ms ahead
    raw(&dir)
        .execute(
            "UPDATE clock_state SET last_tick_100ns = ?1, last_clock_seq = 0 WHERE id = 1",
            [future as i64],
        )
        .unwrap();
    journal.close().unwrap();
    let mut journal = reconnect(&dir);
    let admission = admitted(
        journal
            .admit(request("p", "alice", "bob", 100, 201))
            .unwrap(),
    );
    let tick = timeuuid_tick(&admission.server_message_id).unwrap();
    assert!(tick >= future && tick > last);

    // Sequence wrap within one tick must advance the tick instead of colliding.
    raw(&dir)
        .execute(
            "UPDATE clock_state SET last_tick_100ns = ?1, last_clock_seq = 16383 WHERE id = 1",
            [future as i64],
        )
        .unwrap();
    let first = admitted(
        journal
            .admit(request("p", "alice", "bob", 101, 202))
            .unwrap(),
    );
    let second = admitted(
        journal
            .admit(request("p", "alice", "bob", 102, 203))
            .unwrap(),
    );
    let first_tick = timeuuid_tick(&first.server_message_id).unwrap();
    let second_tick = timeuuid_tick(&second.server_message_id).unwrap();
    assert!(first_tick > future);
    assert!(second_tick >= first_tick);
    assert_ne!(first.server_message_id, second.server_message_id);

    // A durable clock leading wall time beyond the contract bound fails closed.
    let lead = now_tick_100ns() + 6_000_000_000; // 10 minutes
    raw(&dir)
        .execute(
            "UPDATE clock_state SET last_tick_100ns = ?1, last_clock_seq = 0 WHERE id = 1",
            [lead as i64],
        )
        .unwrap();
    let identities_before = journal.diagnostic().unwrap().identity_rows;
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 200, 204)),
        Err(JournalError::ClockLead { .. })
    ));
    assert_eq!(
        journal.diagnostic().unwrap().identity_rows,
        identities_before
    );
    let _ = path;
}

#[test]
fn identity_is_exact_scope_duplicate_and_conflict() {
    let (dir, mut journal) = open_new("identity");
    let first = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    assert_eq!(first.admission_seq, 1);
    assert_eq!(first.stream_seq, 1);

    let duplicate = journal.admit(request("p", "alice", "bob", 1, 1)).unwrap();
    let AdmitOutcome::Duplicate(duplicate) = duplicate else {
        panic!("expected duplicate");
    };
    assert_eq!(duplicate.admission_seq, first.admission_seq);
    assert_eq!(duplicate.stream_seq, first.stream_seq);

    let mut conflicting = request("p", "alice", "bob", 2, 1);
    conflicting.content = b"different".to_vec();
    conflicting.payload_fingerprint = Some(payload_fingerprint(
        "p",
        "alice",
        KIND_DIRECT,
        "bob",
        &conflicting.client_message_id,
        &conflicting.content,
    ));
    assert!(matches!(
        journal.admit(conflicting),
        Err(JournalError::Conflict { .. })
    ));

    // Same client key in a different scope is a different identity.
    let other_scope = admitted(journal.admit(request("p", "alice", "carol", 3, 1)).unwrap());
    assert_ne!(other_scope.admission_seq, first.admission_seq);
    // The reverse direction is the same stream but a different exact identity.
    let reverse = admitted(journal.admit(request("p", "bob", "alice", 4, 1)).unwrap());
    assert_eq!(reverse.stream_seq, first.stream_seq + 1);
    assert_ne!(reverse.admission_seq, first.admission_seq);
    // ROOM and DIRECT keys are distinct even with the same client UUID.
    let room = admitted(
        journal
            .admit(room_request("p", "alice", "bob", 5, 1))
            .unwrap(),
    );
    assert_ne!(room.admission_seq, first.admission_seq);

    // A reclaimed payload does not lose the exact identity or stream position.
    journal
        .mark_persisted(&[(
            first.admission_seq,
            first.server_message_id,
            first.payload_fingerprint,
        )])
        .unwrap();
    journal
        .simulate_publish_admissions(&[(
            first.admission_seq,
            first.server_message_id,
            first.payload_fingerprint,
        )])
        .unwrap();
    assert_eq!(journal.reclaim().unwrap(), 1);
    assert!(!journal.envelope_present(first.admission_seq).unwrap());
    let duplicate = journal.admit(request("p", "alice", "bob", 1, 1)).unwrap();
    let AdmitOutcome::Duplicate(duplicate) = duplicate else {
        panic!("expected duplicate after reclamation");
    };
    assert_eq!(duplicate.admission_seq, first.admission_seq);
    assert_eq!(duplicate.stream_seq, first.stream_seq);
    assert_eq!(duplicate.server_message_id, first.server_message_id);

    // A different payload under the same key is still a conflict.
    let mut conflicting = request("p", "alice", "bob", 6, 1);
    conflicting.content = b"changed after reclaim".to_vec();
    conflicting.payload_fingerprint = Some(payload_fingerprint(
        "p",
        "alice",
        KIND_DIRECT,
        "bob",
        &conflicting.client_message_id,
        &conflicting.content,
    ));
    assert!(matches!(
        journal.admit(conflicting),
        Err(JournalError::Conflict { .. })
    ));
    let _ = dir;
}

#[test]
fn completion_transitions_are_monotonic_and_quarantine_is_not_completion() {
    let (_dir, mut journal) = open_new("completion");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let two = admitted(journal.admit(request("p", "alice", "bob", 2, 2)).unwrap());
    let three = admitted(journal.admit(request("p", "alice", "bob", 3, 3)).unwrap());

    journal
        .mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    // Idempotent while still persisted.
    journal
        .mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    // Identity status is the projection; the pending row is a separate state.
    assert_eq!(identity_status(&journal, 1), 2);
    assert_eq!(
        journal
            .lookup_admission(one.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        2
    );

    // A bare publish accumulator publishes the contiguous prefix (sequence 1).
    journal
        .simulate_publish_admissions(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    assert_eq!(identity_status(&journal, 1), 3);
    assert_eq!(
        journal
            .lookup_admission(one.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        3
    );
    assert!(matches!(
        journal.mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint
        )]),
        Err(JournalError::InvalidTransition { from: 3, to: 2, .. })
    ));

    // Quarantine is terminal failure, never completion.
    journal
        .quarantine_batch(&[(
            two.admission_seq,
            two.server_message_id,
            two.payload_fingerprint,
        )])
        .unwrap();
    assert_eq!(identity_status(&journal, 2), 4);
    assert_eq!(
        journal
            .lookup_admission(two.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        4
    );
    assert_eq!(journal.pending_quarantined().unwrap(), 1);
    assert_eq!(journal.pending_incomplete().unwrap(), 1); // only `three` is admitted
    assert!(matches!(
        journal.simulate_publish_admissions(&[(
            two.admission_seq,
            two.server_message_id,
            two.payload_fingerprint
        )]),
        Err(JournalError::Quarantined { .. })
    ));
    assert!(matches!(
        journal.simulate_publish_admissions(&[(
            three.admission_seq,
            three.server_message_id,
            three.payload_fingerprint
        )]),
        Err(JournalError::NotPublished { .. })
    ));
    // `one` is legitimately published and reclaimable; the quarantined row is
    // not, and a second reclaim finds nothing.
    assert_eq!(journal.reclaim().unwrap(), 1);
    assert_eq!(journal.reclaim().unwrap(), 0);

    // The compatibility entry point cannot be used to complete with 4.
    assert!(matches!(
        journal.settle_batch(&[], 4),
        Err(JournalError::InvalidInput(_))
    ));
}

#[test]
fn publication_requires_a_contiguous_persisted_stream_prefix() {
    let (_dir, mut journal) = open_new("publication");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let two = admitted(journal.admit(request("p", "alice", "bob", 2, 2)).unwrap());
    let three = admitted(journal.admit(request("p", "alice", "bob", 3, 3)).unwrap());

    journal
        .mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    journal
        .mark_persisted(&[(
            three.admission_seq,
            three.server_message_id,
            three.payload_fingerprint,
        )])
        .unwrap();
    assert!(matches!(
        journal.simulate_publish_admissions(&[(
            three.admission_seq,
            three.server_message_id,
            three.payload_fingerprint
        )]),
        Err(JournalError::NotPublished { .. })
    ));
    assert_eq!(journal.reclaim().unwrap(), 0);
    assert!(journal.envelope_present(one.admission_seq).unwrap());

    journal
        .mark_persisted(&[(
            two.admission_seq,
            two.server_message_id,
            two.payload_fingerprint,
        )])
        .unwrap();
    let report = journal
        .simulate_publish_admissions(&[(
            three.admission_seq,
            three.server_message_id,
            three.payload_fingerprint,
        )])
        .unwrap();
    assert_eq!(report.published_rows, 3);
    for admission in [&one, &two, &three] {
        assert_eq!(
            journal
                .lookup_admission(admission.admission_seq)
                .unwrap()
                .unwrap()
                .status,
            3
        );
    }
    assert_eq!(journal.reclaim().unwrap(), 3);
    for (admission, client) in [(&one, 1u8), (&two, 2u8), (&three, 3u8)] {
        assert!(!journal.envelope_present(admission.admission_seq).unwrap());
        assert!(
            journal
                .lookup_scope("p", "alice", KIND_DIRECT, "bob", &[client; 16])
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn publication_advances_only_the_new_interval_and_replays_without_double_charge() {
    let (_dir, mut journal) = open_new("publication-interval");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let two = admitted(journal.admit(request("p", "alice", "bob", 2, 2)).unwrap());
    let three = admitted(journal.admit(request("p", "alice", "bob", 3, 3)).unwrap());
    let four = admitted(journal.admit(request("p", "alice", "bob", 4, 4)).unwrap());

    let binding = |admission: &sqlite_journal::journal::Admission| {
        (
            admission.admission_seq,
            admission.server_message_id,
            admission.payload_fingerprint,
        )
    };
    let publication = |through| sqlite_journal::journal::StreamPublication {
        project_id: "p".into(),
        kind: KIND_DIRECT,
        party_a: "alice".into(),
        party_b: "bob".into(),
        through_stream_seq: through,
    };

    journal
        .mark_persisted(&[binding(&one), binding(&two), binding(&three)])
        .unwrap();

    // First advance publishes only (0, 2].
    let first = journal.simulate_publish_streams(&[publication(2)]).unwrap();
    assert_eq!(first.streams, 1);
    assert_eq!(first.published_rows, 2);
    assert_eq!(identity_status(&journal, 1), 3);
    assert_eq!(identity_status(&journal, 2), 3);
    assert_eq!(journal.resource_state().unwrap().unsettled_records, 2);

    // Replaying an already covered watermark is a strict no-op: no row
    // transitions and no charge or identity projection is applied twice.
    let replay = journal.simulate_publish_streams(&[publication(2)]).unwrap();
    assert_eq!(replay.streams, 1);
    assert_eq!(replay.published_rows, 0);
    assert_eq!(journal.resource_state().unwrap().unsettled_records, 2);
    assert_eq!(identity_status(&journal, 1), 3);
    assert_eq!(identity_status(&journal, 2), 3);

    // `four` is not persisted, so the newly covered (2, 4] interval is rejected
    // without publishing its persisted row or moving the watermark.
    assert!(matches!(
        journal.simulate_publish_streams(&[publication(4)]),
        Err(JournalError::NotPublished { admission_seq, .. })
            if admission_seq == four.admission_seq
    ));
    assert_eq!(
        journal
            .lookup_admission(three.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        2
    );
    assert_eq!(journal.resource_state().unwrap().unsettled_records, 2);

    journal.mark_persisted(&[binding(&four)]).unwrap();
    let second = journal.simulate_publish_streams(&[publication(4)]).unwrap();
    assert_eq!(second.streams, 1);
    assert_eq!(second.published_rows, 2);
    assert_eq!(journal.resource_state().unwrap().unsettled_records, 0);
    for (admission, client) in [(&one, 1u8), (&two, 2u8), (&three, 3u8), (&four, 4u8)] {
        assert_eq!(identity_status(&journal, client), 3);
        assert_eq!(
            journal
                .lookup_admission(admission.admission_seq)
                .unwrap()
                .unwrap()
                .status,
            3
        );
    }
}

#[test]
fn a_bare_published_flag_never_authorizes_payload_deletion() {
    let (dir, mut journal) = open_new("bare-flag");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let two = admitted(journal.admit(request("p", "alice", "bob", 2, 2)).unwrap());
    journal
        .mark_persisted(&[
            (
                one.admission_seq,
                one.server_message_id,
                one.payload_fingerprint,
            ),
            (
                two.admission_seq,
                two.server_message_id,
                two.payload_fingerprint,
            ),
        ])
        .unwrap();
    // Simulate the old unconditional CTE: state 3 with no stream watermark.
    raw(&dir)
        .execute(
            "UPDATE pending SET state = 3 WHERE admission_seq IN (?1, ?2)",
            [one.admission_seq, two.admission_seq],
        )
        .unwrap();
    assert_eq!(journal.reclaim().unwrap(), 0);
    assert!(journal.envelope_present(one.admission_seq).unwrap());
    let diagnostic = journal.diagnostic().unwrap();
    assert_eq!(diagnostic.published_beyond_watermark, 2);

    // A real publication proof advances the watermark and only then reclaims.
    journal
        .simulate_publish_streams(&[sqlite_journal::journal::StreamPublication {
            project_id: "p".into(),
            kind: KIND_DIRECT,
            party_a: "alice".into(),
            party_b: "bob".into(),
            through_stream_seq: 2,
        }])
        .unwrap();
    assert_eq!(journal.reclaim().unwrap(), 2);
}

#[test]
fn known_key_resolves_before_capacity_rejection() {
    let dir = directory("known-at-cap");
    let first_request = request("p", "alice", "bob", 1, 1);
    let mut journal = Journal::initialize(config(&dir)).unwrap();
    let first = admitted(journal.admit(first_request.clone()).unwrap());
    journal.close().unwrap();

    let mut capped = config(&dir);
    capped.max_storage_bytes = 1;
    capped.completion_reserve_bytes = 0;
    let mut journal = Journal::open_existing(capped).unwrap();
    // A duplicate must resolve before the new-admission storage cap.
    let duplicate = journal.admit(first_request.clone()).unwrap();
    let AdmitOutcome::Duplicate(duplicate) = duplicate else {
        panic!("known key must resolve as a duplicate at the cap");
    };
    assert_eq!(duplicate.admission_seq, first.admission_seq);
    // Input/fingerprint validation still precedes resolution.
    let mut invalid = first_request.clone();
    invalid.payload_fingerprint = Some([0; 32]);
    assert!(matches!(
        journal.admit(invalid),
        Err(JournalError::InvalidInput(_))
    ));
    // A new key is rejected by the capacity check; the existing key stays.
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 2, 2)),
        Err(JournalError::StorageCap { .. })
    ));
    assert_eq!(journal.stats().duplicates, 1);
    assert!(
        journal
            .lookup_admission(first.admission_seq)
            .unwrap()
            .is_some()
    );
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 1);
}

#[test]
fn settle_batches_are_all_or_none_bounded_and_idempotent() {
    let (_dir, mut journal) = open_new("batch");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let two = admitted(journal.admit(request("p", "alice", "bob", 2, 2)).unwrap());
    let result = journal.settle_batch(
        &[
            (
                one.admission_seq,
                one.server_message_id,
                one.payload_fingerprint,
            ),
            (two.admission_seq, [0xAA; 16], two.payload_fingerprint),
        ],
        2,
    );
    assert!(matches!(result, Err(JournalError::BindingMismatch { .. })));
    assert_eq!(
        journal
            .lookup_admission(one.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        1
    );
    assert_eq!(
        journal
            .lookup_admission(two.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        1
    );

    // Duplicate entries with the same binding are idempotent; conflicting
    // duplicates are rejected before any write.
    let target = (
        one.admission_seq,
        one.server_message_id,
        one.payload_fingerprint,
    );
    let report = journal.mark_persisted(&[target, target]).unwrap();
    assert_eq!(report.transitioned, 1);
    assert!(matches!(
        journal.mark_persisted(&[
            target,
            (one.admission_seq, [0xBB; 16], one.payload_fingerprint)
        ]),
        Err(JournalError::InvalidInput(_))
    ));

    let oversized = vec![target; MAX_SETTLE_BATCH + 1];
    assert!(matches!(
        journal.mark_persisted(&oversized),
        Err(JournalError::BatchTooLarge { .. })
    ));
}

#[test]
fn pending_pages_are_bounded_keyset_and_do_not_require_a_full_scan() {
    let (_dir, mut journal) = open_new("pages");
    let mut expected = Vec::new();
    for index in 0..10u64 {
        let admission = admitted(
            journal
                .admit(request("p", "alice", "bob", index, (index + 1) as u8))
                .unwrap(),
        );
        expected.push(admission.admission_seq);
    }
    let mut after = 0i64;
    let mut seen = Vec::new();
    loop {
        let page = journal.pending_page(after, 3).unwrap();
        assert!(page.rows.len() <= 3);
        for row in &page.rows {
            seen.push(row.admission_seq);
        }
        match page.next_after_seq {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(seen, expected);
    assert!(matches!(
        journal.pending_page(0, 0),
        Err(JournalError::InvalidInput(_))
    ));
    assert!(matches!(
        journal.pending_page(0, 10_000),
        Err(JournalError::InvalidInput(_))
    ));

    // Publish and reclaim the first five; the full page still exposes the
    // retained row and its absent envelope, while the unsettled page excludes
    // published work.
    let targets: Vec<_> = expected
        .iter()
        .take(5)
        .map(|seq| {
            let lookup = journal.lookup_admission(*seq).unwrap().unwrap();
            (*seq, lookup.server_message_id, lookup.payload_fingerprint)
        })
        .collect();
    journal.mark_persisted(&targets).unwrap();
    journal.simulate_publish_admissions(&targets).unwrap();
    assert_eq!(journal.reclaim().unwrap(), 5);
    let page = journal.pending_page(0, 10).unwrap();
    assert_eq!(page.rows.len(), 10);
    assert!(page.rows[0].envelope.is_none());
    let unsettled = journal.pending_unsettled_page(0, 10).unwrap();
    assert_eq!(unsettled.rows.len(), 5);
    assert!(unsettled.rows.iter().all(|row| row.state < 3));
}

#[test]
fn malformed_blob_widths_are_errors_not_panics() {
    let (dir, mut journal) = open_new("blob-width");
    let admission = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let connection = raw(&dir);
    connection
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    connection
        .execute(
            "UPDATE pending SET server_message_id = x'000102030405060708090a0b0c0d0e'
             WHERE admission_seq = ?1",
            [admission.admission_seq],
        )
        .unwrap();
    assert!(matches!(
        journal.lookup_admission(admission.admission_seq),
        Err(JournalError::Corrupt(_))
    ));
}

#[test]
fn storage_pressure_is_sticky_fail_closed_and_identity_capped() {
    let dir = directory("pressure");
    let mut pressure_config = config(&dir);
    pressure_config.disk_reserve_bytes = u64::MAX / 2;
    pressure_config.storage_check_interval = 256;
    let mut journal = Journal::initialize(pressure_config).unwrap();
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 1, 1)),
        Err(JournalError::StoragePressure { .. })
    ));
    // Sticky: the next admission checks again instead of skipping the interval.
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 2, 2)),
        Err(JournalError::StoragePressure { .. })
    ));
    assert!(journal.stats().storage_pressure >= 2);
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 0);
    journal.close().unwrap();

    let cap_dir = directory("cap");
    let mut cap_config = config(&cap_dir);
    cap_config.max_storage_bytes = 1;
    cap_config.completion_reserve_bytes = 0;
    let mut journal = Journal::initialize(cap_config).unwrap();
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 1, 1)),
        Err(JournalError::StorageCap { .. })
    ));
    journal.close().unwrap();

    let identity_dir = directory("identity-cap");
    let mut identity_config = config(&identity_dir);
    identity_config.max_identities = 2;
    let mut journal = Journal::initialize(identity_config).unwrap();
    journal.admit(request("p", "alice", "bob", 1, 1)).unwrap();
    journal.admit(request("p", "alice", "bob", 2, 2)).unwrap();
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 3, 3)),
        Err(JournalError::IdentityCap { .. })
    ));
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 2);
    assert_eq!(journal.stats().identity_cap, 1);

    assert!(free_disk_bytes(Path::new("/definitely/not/a/real/path/x")).is_err());
}

#[test]
fn unbounded_defaults_are_rejected_unless_explicitly_opted_in() {
    let dir = directory("unbounded-default");
    let mut unbounded = config(&dir);
    unbounded.max_storage_bytes = 0;
    unbounded.max_identities = 0;
    assert!(matches!(
        Journal::initialize(unbounded),
        Err(JournalError::InvalidConfig(_))
    ));
    assert!(!dir.join("journal.db").exists());

    // The escape hatch is explicit and named; it is not the default.
    let mut opted_in = config(&dir);
    opted_in.max_storage_bytes = 0;
    opted_in.max_identities = 0;
    opted_in.unsafe_allow_unbounded = true;
    Journal::initialize(opted_in).unwrap().close().unwrap();

    let bad_cap_dir = directory("bad-cap");
    let mut bad_cap = config(&bad_cap_dir);
    bad_cap.completion_reserve_bytes = COMPLETION_RESERVE_BYTES;
    bad_cap.max_storage_bytes = COMPLETION_RESERVE_BYTES;
    assert!(matches!(
        Journal::initialize(bad_cap),
        Err(JournalError::InvalidConfig(_))
    ));

    let negative_cache_dir = directory("negative-cache");
    let mut negative_cache = config(&negative_cache_dir);
    negative_cache.cache_kib = -1;
    assert!(matches!(
        Journal::initialize(negative_cache),
        Err(JournalError::InvalidConfig(_))
    ));

    // open_existing enforces the same finite-cap contract.
    let reopen_dir = directory("unbounded-reopen");
    Journal::initialize(config(&reopen_dir))
        .unwrap()
        .close()
        .unwrap();
    let mut bad_reopen = config(&reopen_dir);
    bad_reopen.max_storage_bytes = 0;
    bad_reopen.max_identities = 0;
    assert!(matches!(
        Journal::open_existing(bad_reopen),
        Err(JournalError::InvalidConfig(_))
    ));
}

#[test]
fn content_validation_matches_the_production_gateway() {
    let dir = directory("content-gate");
    let mut journal = Journal::initialize(config(&dir)).unwrap();
    let mut index = 0u64;

    // 4000 scalar values is the production limit.
    let mut accepted = request("p", "alice", "bob", index, 1);
    accepted.content = "a".repeat(MAX_CONTENT_CHARS).into_bytes();
    accepted.payload_fingerprint = Some(payload_fingerprint(
        "p",
        "alice",
        KIND_DIRECT,
        "bob",
        &accepted.client_message_id,
        &accepted.content,
    ));
    journal.admit(accepted).unwrap();

    // 4000 four-byte characters are exactly 16 000 bytes and are accepted.
    index += 1;
    let mut multibyte = request("p", "alice", "bob", index, 2);
    multibyte.content = "😀".repeat(MAX_CONTENT_CHARS).into_bytes();
    assert_eq!(multibyte.content.len(), 16_000);
    multibyte.payload_fingerprint = Some(payload_fingerprint(
        "p",
        "alice",
        KIND_DIRECT,
        "bob",
        &multibyte.client_message_id,
        &multibyte.content,
    ));
    journal.admit(multibyte).unwrap();

    // Newline, tab and carriage return are allowed inside non-empty content.
    index += 1;
    let mut allowed_controls = request("p", "alice", "bob", index, 3);
    allowed_controls.content = b"a\r\n\tb".to_vec();
    allowed_controls.payload_fingerprint = Some(payload_fingerprint(
        "p",
        "alice",
        KIND_DIRECT,
        "bob",
        &allowed_controls.client_message_id,
        &allowed_controls.content,
    ));
    journal.admit(allowed_controls).unwrap();

    // 4001 ASCII characters exceeds the scalar limit even though it is only
    // 4001 bytes (far below 16 KiB).
    assert!(matches!(
        reject_content(&mut journal, "a".repeat(MAX_CONTENT_CHARS + 1).into_bytes()),
        Err(JournalError::InvalidInput(_))
    ));
    assert!(matches!(
        reject_content(&mut journal, b"   ".to_vec()),
        Err(JournalError::InvalidInput(_))
    ));
    assert!(matches!(
        reject_content(&mut journal, b"\n\t\r".to_vec()),
        Err(JournalError::InvalidInput(_))
    ));
    assert!(matches!(
        reject_content(&mut journal, vec![b'a', 0, b'b']),
        Err(JournalError::InvalidInput(_))
    ));
    assert!(matches!(
        reject_content(&mut journal, vec![b'a', 0x7f, b'b']),
        Err(JournalError::InvalidInput(_))
    ));
    // C1 control (U+0085) is also rejected by the production rule.
    assert!(matches!(
        reject_content(&mut journal, "a\u{85}b".as_bytes().to_vec()),
        Err(JournalError::InvalidInput(_))
    ));

    // ID rules are the production rules: bytes <=128 and ASCII graphic only.
    assert!(is_valid_id(&"a".repeat(128)));
    assert!(!is_valid_id(&"a".repeat(129)));
    assert!(!is_valid_id("has space"));
    assert!(!is_valid_id("line\nbreak"));
    assert!(is_valid_id("ok.id_1:2"));
    assert!(matches!(
        journal.admit({
            let mut bad = request("p", "alice", "bob", 100, 10);
            bad.destination_id = "bob with space".into();
            bad
        }),
        Err(JournalError::InvalidInput(_))
    ));
}

#[test]
fn resource_budgets_bound_unsettled_and_retained_work() {
    let dir = directory("resource-budget");
    let mut resource_config = config(&dir);
    let charge = admission_resource_charge(64);
    resource_config.max_unsettled_charge_bytes = charge;
    resource_config.max_retained_envelope_bytes = 64 * 1024 * 1024;
    let mut journal = Journal::initialize(resource_config).unwrap();

    let mut first_request = request("p", "alice", "bob", 1, 1);
    first_request.content = b"x".repeat(64).to_vec();
    first_request.payload_fingerprint = None;
    let first = admitted(journal.admit(first_request.clone()).unwrap());
    let state = journal.resource_state().unwrap();
    assert_eq!(state.retained_envelope_bytes, 64);
    assert_eq!(state.retained_envelope_records, 1);
    assert_eq!(state.unsettled_charge_bytes, charge);
    assert_eq!(state.unsettled_records, 1);

    // Known keys resolve before the resource budget, and a retry of an
    // already-admitted key does not increment resource counters.
    let before_retry = journal.resource_state().unwrap();
    assert!(matches!(
        journal.admit(first_request.clone()),
        Ok(AdmitOutcome::Duplicate(_))
    ));
    assert_eq!(journal.resource_state().unwrap(), before_retry);

    let mut second_request = request("p", "alice", "bob", 2, 2);
    second_request.content = b"y".repeat(64).to_vec();
    second_request.payload_fingerprint = None;
    assert!(matches!(
        journal.admit(second_request.clone()),
        Err(JournalError::ResourceCap { .. })
    ));

    // Proven completion releases the unsettled charge, not the retained bytes.
    let target = (
        first.admission_seq,
        first.server_message_id,
        first.payload_fingerprint,
    );
    journal.mark_persisted(&[target]).unwrap();
    assert_eq!(
        journal.resource_state().unwrap().unsettled_charge_bytes,
        charge
    );
    journal.simulate_publish_admissions(&[target]).unwrap();
    let state = journal.resource_state().unwrap();
    assert_eq!(state.unsettled_charge_bytes, 0);
    assert_eq!(state.retained_envelope_bytes, 64);

    // The second new key now fits.
    let second = admitted(journal.admit(second_request.clone()).unwrap());
    assert_eq!(
        journal.resource_state().unwrap().unsettled_charge_bytes,
        charge
    );

    // Quarantine is not completion and keeps its charge.
    journal
        .quarantine_batch(&[(
            second.admission_seq,
            second.server_message_id,
            second.payload_fingerprint,
        )])
        .unwrap();
    assert_eq!(
        journal.resource_state().unwrap().unsettled_charge_bytes,
        charge
    );
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 3, 3)),
        Err(JournalError::ResourceCap { .. })
    ));

    // Reclaim releases retained bytes only for eligible published rows.
    assert_eq!(journal.reclaim().unwrap(), 1);
    let state = journal.resource_state().unwrap();
    assert_eq!(state.retained_envelope_bytes, 64);
    assert_eq!(state.retained_envelope_records, 1);

    // Re-publishing the same proof is idempotent and must not double-decrement
    // unsettled counters.
    journal.simulate_publish_admissions(&[target]).unwrap();
    assert_eq!(journal.resource_state().unwrap(), state);

    // Counters survive restart.
    journal.close().unwrap();
    let mut reopen = config(&dir);
    reopen.max_unsettled_charge_bytes = charge;
    let journal = Journal::open_existing(reopen).unwrap();
    assert_eq!(journal.resource_state().unwrap(), state);
    assert_eq!(
        journal.diagnostic().unwrap().meta_unsettled_charge_bytes,
        state.unsettled_charge_bytes
    );
    let diagnostic = journal.diagnostic().unwrap();
    assert_eq!(
        diagnostic.meta_retained_envelope_bytes,
        diagnostic.retained_envelope_bytes
    );
    assert_eq!(
        diagnostic.meta_retained_envelope_records,
        diagnostic.retained_envelope_records
    );
    assert_eq!(
        diagnostic.meta_unsettled_charge_bytes,
        diagnostic.unsettled_charge_bytes
    );
    assert_eq!(
        diagnostic.meta_unsettled_records,
        diagnostic.unsettled_records
    );
}

#[test]
fn total_storage_pressure_does_not_block_completion_or_reclaim() {
    let dir = directory("cap-completion");
    let mut journal = Journal::initialize(config(&dir)).unwrap();
    let first_request = request("p", "alice", "bob", 1, 1);
    let first = admitted(journal.admit(first_request.clone()).unwrap());
    journal.close().unwrap();

    let used = total_storage_bytes(&dir.join("journal.db"));
    assert!(used > 0);
    let mut capped = config(&dir);
    capped.max_storage_bytes = used;
    capped.completion_reserve_bytes = 0;
    capped.admission_overshoot_bytes = 0;
    capped.storage_check_interval = 1;
    let mut journal = Journal::open_existing(capped).unwrap();
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 2, 2)),
        Err(JournalError::StorageCap { .. })
    ));

    let target = (
        first.admission_seq,
        first.server_message_id,
        first.payload_fingerprint,
    );
    journal.mark_persisted(&[target]).unwrap();
    journal.simulate_publish_admissions(&[target]).unwrap();
    assert_eq!(journal.reclaim().unwrap(), 1);
    assert!(matches!(
        journal.admit(first_request),
        Ok(AdmitOutcome::Duplicate(_))
    ));
    assert!(!journal.envelope_present(first.admission_seq).unwrap());
}

#[test]
fn maintenance_query_plans_use_the_bounded_indexes() {
    let (_dir, journal) = open_new("plans");
    let plans = journal.query_plans().unwrap();
    let reclaim = plans.reclaim.join(" | ");
    assert!(
        reclaim.contains("pending_published_eligible"),
        "reclaim plan: {reclaim}"
    );
    for part in reclaim.split(" | ") {
        if part.contains("SCAN p") {
            assert!(
                part.contains("pending_published_eligible"),
                "reclaim plan scanned pending without the bounded index: {reclaim}"
            );
        }
    }
    let identity = plans.identity_status.join(" | ");
    assert!(
        identity.contains("identities_by_admission"),
        "identity plan: {identity}"
    );
    assert!(
        !identity.contains("SCAN identities"),
        "identity plan: {identity}"
    );
    let publish = plans.publish_identity_status.join(" | ");
    assert!(
        publish.contains("identities_by_admission"),
        "publish identity plan: {publish}"
    );
    assert!(
        publish.contains("pending_stream"),
        "publish identity plan must scan the exact stream interval: {publish}"
    );
    assert!(
        publish.contains("stream_seq>") && publish.contains("stream_seq<"),
        "publish identity plan must use both interval bounds: {publish}"
    );

    let interval = plans.publish_interval_read.join(" | ");
    assert!(
        interval.contains("pending_stream"),
        "publish interval read plan: {interval}"
    );
    assert!(
        interval.contains("stream_seq>") && interval.contains("stream_seq<"),
        "publish interval read plan must use both interval bounds: {interval}"
    );

    let update = plans.publish_interval_update.join(" | ");
    assert!(
        update.contains("pending_stream"),
        "publish interval update plan: {update}"
    );
    assert!(
        update.contains("stream_seq>") && update.contains("stream_seq<"),
        "publish interval update plan must use both interval bounds: {update}"
    );
}

#[test]
#[ignore = "200k-row reclaim plan/timing diagnostic; run explicitly"]
fn reclaim_scale_diagnostic_200k() {
    let dir = directory("reclaim-200k");
    let mut config = config(&dir);
    config.reclaim_batch = 1;
    let mut journal = Journal::initialize(config).unwrap();

    let connection = raw(&dir);
    connection.execute_batch("BEGIN").unwrap();
    connection
        .execute(
            "INSERT INTO streams
                (project_id, kind, party_a, party_b, next_stream_seq, published_through_seq)
             VALUES ('p', 1, 'alice', 'bob', 200001, 200000)",
            [],
        )
        .unwrap();
    {
        let mut statement = connection
            .prepare(
                "INSERT INTO pending
                    (admission_seq, project_id, sender_id, kind, destination_id,
                     party_a, party_b, stream_seq, client_message_id, server_message_id,
                     canonical_timestamp_ms, payload_fingerprint, envelope, payload_bytes,
                     resource_charge_bytes, state, admitted_at_ms, settled_at_ms)
                 VALUES (?1, 'p', 'alice', 1, 'bob', 'alice', 'bob', ?1, ?2, ?2,
                         0, ?3, x'00', 64, 2048, 3, 0, 0)",
            )
            .unwrap();
        let client = vec![0u8; 16];
        let fingerprint = vec![0u8; 32];
        for index in 1..=200_000i64 {
            statement
                .execute(rusqlite::params![index, client, fingerprint])
                .unwrap();
        }
    }
    connection
        .execute(
            "UPDATE journal_meta SET retained_envelope_bytes = ?1,
                retained_envelope_records = ?2, unsettled_charge_bytes = 0,
                unsettled_records = 0 WHERE id = 1",
            rusqlite::params![200_000i64 * 64, 200_000i64],
        )
        .unwrap();
    connection.execute_batch("COMMIT").unwrap();
    drop(connection);

    let started = std::time::Instant::now();
    assert_eq!(journal.reclaim().unwrap(), 1);
    let elapsed = started.elapsed();
    println!("reclaim over 200k eligible rows took {elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(100),
        "reclaim scan was not bounded: {elapsed:?}"
    );
}

#[test]
fn schema_validation_rejects_dropped_indexes_and_columns() {
    let dir = directory("schema-drop-index");
    Journal::initialize(config(&dir)).unwrap().close().unwrap();
    raw(&dir).execute("DROP INDEX pending_stream", []).unwrap();
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));

    let dir = directory("schema-wrong-index");
    Journal::initialize(config(&dir)).unwrap().close().unwrap();
    let connection = raw(&dir);
    connection.execute("DROP INDEX pending_stream", []).unwrap();
    connection
        .execute(
            "CREATE INDEX pending_stream ON pending
                (project_id, kind, party_a, party_b, stream_seq)",
            [],
        )
        .unwrap();
    drop(connection);
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));

    let dir = directory("schema-server-uuid-index");
    Journal::initialize(config(&dir)).unwrap().close().unwrap();
    raw(&dir)
        .execute("DROP INDEX identities_server_uuid", [])
        .unwrap();
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));

    let dir = directory("schema-missing-column");
    Journal::initialize(config(&dir)).unwrap().close().unwrap();
    raw(&dir)
        .execute("ALTER TABLE pending DROP COLUMN resource_charge_bytes", [])
        .unwrap();
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::SchemaMismatch(_))
    ));

    // An index dropped while the authority is open is detected before admit.
    let (dir, mut journal) = open_new("schema-drop-live");
    raw(&dir)
        .execute("DROP INDEX identities_by_admission", [])
        .unwrap();
    assert!(matches!(
        journal.admit(request("p", "alice", "bob", 1, 1)),
        Err(JournalError::SchemaMismatch(_))
    ));
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 0);
}

#[test]
fn corrupt_clock_state_is_fatal_at_open() {
    let (dir, journal) = open_new("clock-corrupt");
    raw(&dir)
        .execute(
            "UPDATE clock_state SET last_tick_100ns = 1 WHERE id = 1",
            [],
        )
        .unwrap();
    journal.close().unwrap();
    assert!(matches!(
        Journal::open_existing(config(&dir)),
        Err(JournalError::Corrupt(_))
    ));
}

#[test]
fn sqlite_error_classes_are_typed() {
    let full =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL), None);
    assert!(matches!(
        JournalError::from(full),
        JournalError::DiskFull(_)
    ));
    let busy =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None);
    assert!(matches!(JournalError::from(busy), JournalError::Busy));
    let constraint = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
        None,
    );
    assert!(matches!(
        JournalError::from(constraint),
        JournalError::Corrupt(_)
    ));
    let corrupt = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        None,
    );
    assert!(matches!(
        JournalError::from(corrupt),
        JournalError::Corrupt(_)
    ));
}

#[cfg(unix)]
#[test]
fn sidecar_path_preserves_non_utf8_os_strings() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(OsStr::from_bytes(b"/tmp/raw\xff.db"));
    let sidecar = sqlite_journal::storage::sidecar_path(path, "-wal");
    assert_eq!(sidecar.as_os_str().as_bytes(), b"/tmp/raw\xff.db-wal");
}

#[test]
fn config_rejects_incoherent_caps_and_thresholds() {
    let dir = directory("config-coherence");
    let mut bad = config(&dir);
    bad.checkpoint.hard_backlog_bytes = 0;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.checkpoint.resume_backlog_bytes = bad.checkpoint.hard_backlog_bytes;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.checkpoint.soft_backlog_bytes = bad.checkpoint.hard_backlog_bytes + 1;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.checkpoint.physical_soft_bytes = bad.checkpoint.physical_hard_bytes + 1;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.storage_check_interval = 257;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.max_storage_bytes = bad.completion_reserve_bytes + bad.admission_overshoot_bytes;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));

    let mut bad = config(&dir);
    bad.clock_max_lead_ms = 6 * 60 * 1_000;
    assert!(matches!(
        Journal::initialize(bad),
        Err(JournalError::InvalidConfig(_))
    ));
}

#[test]
fn disk_full_maps_to_a_typed_capacity_error() {
    let error =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL), None);
    assert!(matches!(
        JournalError::from(error),
        JournalError::DiskFull(_)
    ));
}

#[test]
fn busy_attempts_increment_the_busy_metric() {
    let (dir, mut journal) = open_new("busy-metric");
    let identities_before = journal.diagnostic().unwrap().identity_rows;
    let blocker = raw(&dir);
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let result = journal.admit(request("p", "alice", "bob", 1, 1));
    let busy = journal.stats().busy;
    blocker.execute_batch("ROLLBACK;").unwrap();
    drop(blocker);
    assert!(matches!(
        result,
        Err(JournalError::Busy) | Err(JournalError::Io(_))
    ));
    assert!(busy >= 1, "busy metric did not increment: {result:?}");
    assert_eq!(
        journal.diagnostic().unwrap().identity_rows,
        identities_before,
        "a busy rejection must not create an identity"
    );
}

#[test]
fn input_bounds_are_enforced_before_any_write() {
    let (_dir, mut journal) = open_new("input");
    let mut bad = request("p", "alice", "bob", 1, 1);
    bad.content = vec![b'x'; 16_001];
    assert!(matches!(
        journal.admit(bad),
        Err(JournalError::InvalidInput(_))
    ));
    let mut bad = request("p", "alice", "bob", 1, 1);
    bad.project_id = "bad id".into();
    assert!(matches!(
        journal.admit(bad),
        Err(JournalError::InvalidInput(_))
    ));
    let bad = request("p", "alice", "alice", 1, 1);
    assert!(matches!(
        journal.admit(bad),
        Err(JournalError::InvalidInput(_))
    ));
    let mut bad = request("p", "alice", "bob", 1, 1);
    bad.client_message_id = [0; 16];
    assert!(matches!(
        journal.admit(bad),
        Err(JournalError::InvalidInput(_))
    ));
    let mut bad = request("p", "alice", "bob", 1, 1);
    bad.payload_fingerprint = Some([0; 32]);
    assert!(matches!(
        journal.admit(bad),
        Err(JournalError::InvalidInput(_))
    ));
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 0);
}

#[test]
fn storage_stat_failure_fails_closed() {
    let (dir, mut journal) = open_new("stat-failure");
    let moved = dir.with_extension("moved");
    let _ = std::fs::remove_dir_all(&moved);
    std::fs::rename(&dir, &moved).unwrap();
    let result = journal.admit(request("p", "alice", "bob", 1, 1));
    // A stat failure is sticky: the next admission re-measures instead of
    // skipping the configured number of writes.
    let second = journal.admit(request("p", "alice", "bob", 2, 2));
    std::fs::rename(&moved, &dir).unwrap();
    assert!(
        matches!(result, Err(JournalError::StorageStat { .. })),
        "a missing required database path must fail closed: {result:?}"
    );
    assert!(matches!(second, Err(JournalError::StorageStat { .. })));
    assert_eq!(journal.diagnostic().unwrap().identity_rows, 0);
    journal.close().unwrap();
}

#[test]
fn reopen_derives_counts_without_a_historical_identity_scan() {
    let (dir, mut journal) = open_new("reopen");
    for index in 0..20u64 {
        journal
            .admit(request("p", "alice", "bob", index, (index + 1) as u8))
            .unwrap();
    }
    journal.close().unwrap();
    let journal = reconnect(&dir);
    assert_eq!(journal.open_report().identities, 20);
    assert_eq!(journal.open_report().pending_total, 20);
    assert_eq!(journal.open_report().pending_incomplete, 20);
    assert_eq!(journal.open_report().pending_quarantined, 0);
    assert_eq!(journal.open_report().corrupt_pending, 0);
    let diagnostic = journal.diagnostic().unwrap();
    assert_eq!(diagnostic.identity_rows, 20);
    assert_eq!(diagnostic.pending_rows, 20);
    assert_eq!(diagnostic.published_beyond_watermark, 0);
    assert_eq!(diagnostic.stream_counter_mismatches, 0);
}

#[test]
fn maintenance_report_separates_reclaim_projection_and_vacuum() {
    let dir = directory("maintenance-report");
    let mut config = config(&dir);
    config.vacuum_after_reclaimed = 1;
    let mut journal = Journal::initialize(config).unwrap();
    let admission = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    let target = (
        admission.admission_seq,
        admission.server_message_id,
        admission.payload_fingerprint,
    );
    journal.mark_persisted(&[target]).unwrap();
    journal.simulate_publish_admissions(&[target]).unwrap();

    // Projection happened in the completion transaction, not in maintenance.
    assert_eq!(
        journal
            .lookup_scope("p", "alice", KIND_DIRECT, "bob", &[1; 16])
            .unwrap()
            .unwrap()
            .status,
        3
    );
    let report = journal.maintain_with_report().unwrap();
    assert_eq!(report.reclaimed_rows, 1);
    assert!(report.vacuum_ran);
    assert!(report.total_ns >= report.reclaim_ns + report.vacuum_ns);

    let stats = journal.stats();
    assert_eq!(stats.maintenance_runs, 1);
    assert_eq!(stats.maintenance_vacuum_runs, 1);
    assert_eq!(stats.last_maintenance_ns, report.total_ns);
    assert!(stats.maintenance_total_ns >= report.total_ns);
    assert!(stats.maintenance_reclaim_ns >= report.reclaim_ns);
    assert!(stats.maintenance_vacuum_ns >= report.vacuum_ns);

    // The compatibility wrapper still returns only the reclaimed count.
    assert_eq!(journal.maintain().unwrap(), 0);
    assert_eq!(journal.stats().maintenance_runs, 2);
}

#[test]
fn checkpoint_policy_is_passive_first_bounded_and_reports_backlog() {
    let dir = directory("checkpoint");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(10),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 8 * 1024 * 1024,
        hard_backlog_bytes: 64 * 1024 * 1024,
        resume_backlog_bytes: 32 * 1024 * 1024,
        physical_soft_bytes: 1024 * 1024,
        physical_hard_bytes: 256 * 1024 * 1024,
        journal_size_limit_bytes: 1024 * 1024,
        full_escalation_starvation: Duration::from_millis(50),
        full_min_interval: Duration::from_millis(100),
        restart_min_interval: Duration::from_millis(50),
        event_capacity: 64,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    assert_eq!(journal.checkpoint_stats().busy, 0);
    let worker_runtime = journal.runtime().expect("writer runtime");
    assert_eq!(worker_runtime.auto_checkpoint, 0);
    let checkpoint_runtime = journal.checkpoint_runtime().expect("checkpoint runtime");
    assert_eq!(
        checkpoint_runtime.sqlite_version_number,
        worker_runtime.sqlite_version_number
    );
    assert_eq!(checkpoint_runtime.journal_mode.to_ascii_lowercase(), "wal");
    assert_eq!(checkpoint_runtime.busy_timeout, 100);
    for index in 0..2_000u64 {
        journal.admit(bulk_request(index)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let stats = journal.checkpoint_stats();
    assert!(stats.work_passes > 0);
    assert!(stats.passive > 0);
    assert!(
        stats.reset_ok > 0,
        "physical soft threshold should trigger a controlled WAL reset: {stats:?}"
    );
    assert_eq!(stats.truncate, 0, "TRUNCATE must not run on the load path");
    assert!(journal.checkpoint_events().len() <= 64);
    assert!(stats.max_wal_bytes > 0);
    assert!(stats.last_backlog_bytes <= stats.max_backlog_bytes);
    journal.close().unwrap();
}

#[test]
fn passive_checkpoint_reports_starvation_as_done_less_than_log() {
    let dir = directory("starvation");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(10),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 32 * 1024,
        hard_backlog_bytes: 64 * 1024 * 1024,
        resume_backlog_bytes: 32 * 1024 * 1024,
        physical_soft_bytes: 8 * 1024 * 1024,
        physical_hard_bytes: 32 * 1024 * 1024,
        journal_size_limit_bytes: 1024 * 1024,
        full_escalation_starvation: Duration::from_secs(5),
        full_min_interval: Duration::from_secs(10),
        restart_min_interval: Duration::from_secs(5),
        event_capacity: 128,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    let reader =
        Connection::open_with_flags(journal.path(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM pending;")
        .unwrap();
    let hold = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        reader.execute_batch("COMMIT;").unwrap();
        reader
    });
    for index in 0..1_500u64 {
        let _ = journal.admit(bulk_request(index));
        std::thread::sleep(Duration::from_micros(100));
    }
    let stats = journal.checkpoint_stats();
    assert!(
        stats.stalled > 0,
        "PASSIVE starvation is done < log, not busy != 0: {stats:?}"
    );
    assert!(stats.max_backlog_bytes > 0);
    let _reader = hold.join().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let stats = journal.checkpoint_stats();
    assert!(stats.last_backlog_bytes <= stats.max_backlog_bytes);
    journal.close().unwrap();
}

#[test]
fn physical_wal_reset_stabilizes_size_under_load() {
    let dir = directory("wal-reset");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    config.max_unsettled_charge_bytes = 1024 * 1024 * 1024;
    config.max_retained_envelope_bytes = 256 * 1024 * 1024;
    config.storage_check_interval = 256;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(20),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 64 * 1024 * 1024,
        hard_backlog_bytes: 64 * 1024 * 1024,
        resume_backlog_bytes: 32 * 1024 * 1024,
        physical_soft_bytes: 2 * 1024 * 1024,
        physical_hard_bytes: 32 * 1024 * 1024,
        journal_size_limit_bytes: 32 * 1024 * 1024,
        full_escalation_starvation: Duration::from_millis(100),
        full_min_interval: Duration::from_millis(100),
        restart_min_interval: Duration::from_millis(50),
        event_capacity: 4_096,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    let mut accepted = Vec::new();
    for index in 0..12_000u64 {
        match journal.admit(bulk_request(index)) {
            Ok(AdmitOutcome::Accepted(admission)) => accepted.push(admission),
            Ok(AdmitOutcome::Duplicate(_)) => {}
            Err(error) => panic!("unexpected rejection under reset test: {error:?}"),
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    let stats = journal.checkpoint_stats();
    let wal_bytes = std::fs::metadata(dir.join("journal.db-wal"))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    assert!(
        stats.reset_ok > 0,
        "expected controlled RESTART resets: {stats:?}"
    );
    // TRUNCATE is permitted only through the hard/starved emergency path.
    if stats.truncate > 0 {
        assert!(
            stats.reset_busy > 0 && stats.truncate_attempts > 0,
            "TRUNCATE without a starved reset: {stats:?}"
        );
    }
    assert_eq!(journal.stats().storage_cap, 0);
    assert_eq!(journal.stats().backlog_pressure, 0);
    assert_eq!(journal.stats().wal_pressure, 0);
    assert!(
        stats.max_wal_bytes <= 32 * 1024 * 1024 + 8 * 1024 * 1024,
        "WAL grew past the hard margin: {} ({stats:?})",
        stats.max_wal_bytes
    );
    assert!(
        wal_bytes <= 32 * 1024 * 1024 + 8 * 1024 * 1024,
        "physical WAL grew past the hard margin: {wal_bytes}"
    );
    for admission in accepted.iter().take(16) {
        assert!(
            journal
                .lookup_admission(admission.admission_seq)
                .unwrap()
                .is_some()
        );
    }
    for admission in accepted.iter().rev().take(16) {
        assert!(
            journal
                .lookup_admission(admission.admission_seq)
                .unwrap()
                .is_some()
        );
    }

    // The file high-water can remain above soft after RESTART. With no new
    // logical frames, subsequent PASSIVE completes must not re-trigger reset.
    std::thread::sleep(Duration::from_millis(300));
    let idle_before = journal.checkpoint_stats();
    let idle_wal = std::fs::metadata(dir.join("journal.db-wal"))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    std::thread::sleep(Duration::from_millis(300));
    let idle_after = journal.checkpoint_stats();
    assert_eq!(
        idle_after.reset_attempts, idle_before.reset_attempts,
        "physical high-water alone retriggered RESTART (file={idle_wal}, soft=2MiB): {idle_after:?}"
    );

    // New logical frames reaching soft cause one further bounded reset cycle.
    let before_new = journal.checkpoint_stats();
    for index in 12_000..16_000u64 {
        journal.admit(bulk_request(index)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(400));
    let after_new = journal.checkpoint_stats();
    assert!(
        after_new.reset_ok > before_new.reset_ok,
        "new logical frames did not trigger a reset: {after_new:?}"
    );
    let attempts = after_new
        .reset_attempts
        .saturating_sub(before_new.reset_attempts);
    let passes = after_new.passes.saturating_sub(before_new.passes);
    // Frames the live WAL gained, not `frames_checkpointed`: a completed
    // reset returns backfill to zero, so `done` deltas lose a whole cycle and
    // collapse the denominator exactly when resets succeed. The soft-cycle
    // divisor and slack are unchanged.
    let frames = after_new
        .frames_appended
        .saturating_sub(before_new.frames_appended);
    let soft_frames = (2 * 1024 * 1024) / 4096;
    let expected_cycles = frames / soft_frames + 2;
    assert!(
        attempts >= 1 && attempts <= expected_cycles,
        "reset attempts exceeded one-per-logical-soft-cycle (attempts={attempts}, frames={frames}, expected<={expected_cycles}, passes={passes})"
    );
    assert!(
        attempts < passes,
        "reset ran on every pass (attempts={attempts}, passes={passes})"
    );
    journal.close().unwrap();
}

#[test]
fn local_writer_gap_keeps_reset_attempts_successful() {
    let dir = directory("wal-reset-gap");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(20),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 64 * 1024 * 1024,
        hard_backlog_bytes: 64 * 1024 * 1024,
        resume_backlog_bytes: 32 * 1024 * 1024,
        physical_soft_bytes: 512 * 1024,
        physical_hard_bytes: 8 * 1024 * 1024,
        journal_size_limit_bytes: 8 * 1024 * 1024,
        full_escalation_starvation: Duration::from_millis(100),
        full_min_interval: Duration::from_millis(100),
        restart_min_interval: Duration::from_millis(50),
        event_capacity: 4_096,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    for index in 0..3_000u64 {
        journal.admit(bulk_request(index)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(200));
    let stats = journal.checkpoint_stats();
    assert!(
        stats.reset_ok > 0,
        "no controlled reset under load: {stats:?}"
    );
    // The local writer offers a gap, so an attempt must not have to fall back
    // on the checkpoint busy handler and be recorded as starved.
    assert_eq!(
        stats.reset_attempts, stats.reset_ok,
        "a reset attempt was starved by the local writer: {stats:?}"
    );
    assert_eq!(stats.reset_busy, 0, "reset fell back to Busy: {stats:?}");
    assert_eq!(stats.truncate, 0, "TRUNCATE must not run on the load path");
    assert!(
        stats.max_wal_bytes <= 8 * 1024 * 1024 + 8 * 1024 * 1024,
        "WAL grew past the hard margin: {} ({stats:?})",
        stats.max_wal_bytes
    );
    journal.close().unwrap();
}

#[test]
fn held_reader_latches_logical_backlog_pressure_and_recovers() {
    let dir = directory("wal-reset-held-reader-pressure");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    config.storage_check_interval = 1;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(10),
        // The first worker wake runs on the post-init WAL and then sleeps; the
        // held-reader setup below runs inside that window, so the reader is
        // guaranteed to take a read mark instead of reading straight from the
        // database.
        idle_interval: Duration::from_secs(1),
        // Above the uncheckpointed setup burst, so only the held reader can
        // push the live backlog into pressure.
        soft_backlog_bytes: 4 * 1024 * 1024,
        hard_backlog_bytes: 8 * 1024 * 1024,
        resume_backlog_bytes: 4 * 1024 * 1024,
        // Keep the physical reset path out of this test: it covers the
        // logical-backlog pressure axis.
        physical_soft_bytes: 64 * 1024 * 1024,
        physical_hard_bytes: 256 * 1024 * 1024,
        journal_size_limit_bytes: 64 * 1024 * 1024,
        full_escalation_starvation: Duration::from_secs(5),
        full_min_interval: Duration::from_secs(5),
        restart_min_interval: Duration::from_secs(5),
        event_capacity: 4_096,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    // Let the worker finish its first pass; it then sleeps for `idle_interval`,
    // so the setup below runs before the next checkpoint and the reader is
    // guaranteed to take a read mark instead of reading straight from the
    // database.
    let worker_ready = (0..200).any(|_| {
        if journal.checkpoint_stats().passes > 0 {
            true
        } else {
            std::thread::sleep(Duration::from_millis(10));
            false
        }
    });
    assert!(worker_ready, "checkpoint worker did not take a first pass");
    let base = admitted(journal.admit(bulk_request(0)).unwrap());
    let settle = (
        base.admission_seq,
        base.server_message_id,
        base.payload_fingerprint,
    );
    for index in 1..64u64 {
        journal.admit(bulk_request(index)).unwrap();
    }

    let reader =
        Connection::open_with_flags(journal.path(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM pending;")
        .unwrap();

    let mut index = 64u64;
    let mut latched = false;
    while index < 20_000 {
        match journal.admit(bulk_request(index)) {
            Ok(_) => {}
            Err(JournalError::BacklogPressure { .. }) => {
                latched = true;
                break;
            }
            // Honest Busy from the concurrent checkpoint is retryable.
            Err(JournalError::Busy) => {}
            Err(other) => panic!("unexpected rejection under a held reader: {other:?}"),
        }
        index += 1;
    }
    assert!(
        latched,
        "a held reader must latch backlog pressure: {:?}",
        journal.stats()
    );
    assert!(journal.stats().backlog_pressure > 0);

    // M13: a known identity still resolves while fresh admissions are paused.
    match journal.admit(bulk_request(0)).unwrap() {
        AdmitOutcome::Duplicate(duplicate) => {
            assert_eq!(duplicate.admission_seq, base.admission_seq);
        }
        other => panic!("duplicate must resolve under pressure: {other:?}"),
    }
    // Completion is never gated by admission pressure.
    let settled = journal.mark_persisted(&[settle]).unwrap();
    assert_eq!(settled.transitioned, 1);

    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);

    let mut recovered = false;
    for _ in 0..200 {
        std::thread::sleep(Duration::from_millis(25));
        if journal.checkpoint_stats().last_backlog_bytes <= 4 * 1024 * 1024
            && journal.admit(bulk_request(index)).is_ok()
        {
            recovered = true;
            break;
        }
        index += 1;
    }
    assert!(
        recovered,
        "admission did not recover after the reader released: {:?}",
        journal.stats()
    );
    // Pressure came from live logical backlog, never from the retained file
    // or the physical WAL.
    assert_eq!(journal.stats().wal_pressure, 0);
    assert_eq!(journal.stats().storage_cap, 0);
    journal.close().unwrap();
}

#[test]
fn reader_held_restart_is_busy_then_recovers_without_loss() {
    let dir = directory("wal-reset-reader");
    let mut config = config(&dir);
    config.start_checkpoint = false;
    config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    config.max_unsettled_charge_bytes = 1024 * 1024 * 1024;
    config.max_retained_envelope_bytes = 256 * 1024 * 1024;
    config.storage_check_interval = 256;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(20),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 128 * 1024 * 1024,
        hard_backlog_bytes: 256 * 1024 * 1024,
        resume_backlog_bytes: 128 * 1024 * 1024,
        physical_soft_bytes: 1024 * 1024,
        physical_hard_bytes: 256 * 1024 * 1024,
        journal_size_limit_bytes: 64 * 1024 * 1024,
        full_escalation_starvation: Duration::from_millis(100),
        full_min_interval: Duration::from_millis(100),
        restart_min_interval: Duration::from_millis(50),
        event_capacity: 4_096,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config.clone()).unwrap();
    let mut first = None;
    for index in 0..4_000u64 {
        let admission = admitted(journal.admit(bulk_request(index)).unwrap());
        first.get_or_insert(admission);
    }
    let reader =
        Connection::open_with_flags(journal.path(), OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    reader
        .execute_batch("BEGIN; SELECT COUNT(*) FROM pending;")
        .unwrap();

    let worker = CheckpointWorker::start(&config).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let stats = worker.stats();
    assert!(
        stats.reset_attempts > 0,
        "reset was not attempted: {stats:?}"
    );
    assert!(stats.reset_busy > 0, "reader must block RESTART: {stats:?}");
    assert_eq!(stats.truncate, 0, "hard physical path was not reached");

    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);
    std::thread::sleep(Duration::from_millis(400));
    let stats = worker.stats();
    assert!(
        stats.reset_ok > 0,
        "reset did not recover after reader: {stats:?}"
    );
    assert!(
        stats.max_wal_bytes <= 256 * 1024 * 1024 + 8 * 1024 * 1024,
        "WAL exceeded hard margin: {stats:?}"
    );
    let first = first.unwrap();
    assert!(
        journal
            .lookup_admission(first.admission_seq)
            .unwrap()
            .is_some()
    );
    worker.stop();
    journal.close().unwrap();
}

#[test]
fn admissions_fail_closed_when_no_resetter_can_bound_the_wal() {
    let dir = directory("wal-pressure");
    let mut config = config(&dir);
    config.start_checkpoint = false;
    config.max_storage_bytes = 16 * 1024 * 1024 * 1024;
    config.max_unsettled_charge_bytes = 1024 * 1024 * 1024;
    config.max_retained_envelope_bytes = 256 * 1024 * 1024;
    config.storage_check_interval = 256;
    config.checkpoint = CheckpointPolicy {
        backlog_interval: Duration::from_millis(20),
        idle_interval: Duration::from_millis(20),
        soft_backlog_bytes: 64 * 1024 * 1024,
        hard_backlog_bytes: 64 * 1024 * 1024,
        resume_backlog_bytes: 32 * 1024 * 1024,
        physical_soft_bytes: 1024 * 1024,
        physical_hard_bytes: 2 * 1024 * 1024,
        journal_size_limit_bytes: 16 * 1024 * 1024,
        full_escalation_starvation: Duration::from_millis(100),
        full_min_interval: Duration::from_millis(100),
        restart_min_interval: Duration::from_millis(50),
        event_capacity: 1_024,
        page_size_bytes: 4096,
    };
    let mut journal = Journal::initialize(config).unwrap();
    let mut first = None;
    let mut blocked = false;
    for index in 0..40_000u64 {
        match journal.admit(bulk_request(index)) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                first.get_or_insert(admission);
            }
            Ok(AdmitOutcome::Duplicate(_)) => {}
            Err(JournalError::WalPressure { .. }) => {
                blocked = true;
                break;
            }
            Err(error) => panic!("unexpected rejection: {error:?}"),
        }
    }
    assert!(blocked, "admission never failed closed at physical hard");
    assert!(journal.stats().wal_pressure > 0);
    let first = first.expect("some work was accepted");
    assert!(
        journal
            .lookup_admission(first.admission_seq)
            .unwrap()
            .is_some()
    );
    journal.close().unwrap();
}

#[test]
fn checkpoint_initialization_errors_propagate() {
    let dir = directory("checkpoint-init");
    let config = JournalConfig::new(dir.join("missing.db"), [7; 16], 3);
    assert!(CheckpointWorker::start(&config).is_err());
}

#[test]
fn clean_close_does_not_wait_for_a_long_checkpoint_timeout() {
    let dir = directory("close");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    let journal = Journal::initialize(config).unwrap();
    let report = journal.close_with_report().unwrap();
    assert!(report.shutdown_ns < Duration::from_secs(2).as_nanos());
    assert!(report.checkpoint.last_stop_wait_ns > 0);
}

#[test]
fn m15_close_report_nests_final_checkpoint_inside_worker_join() {
    let dir = directory("close-report-components");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    let journal = Journal::initialize(config).unwrap();
    let report = journal.close_with_report().unwrap();

    // SQLite's own busy wait is not observable by the core; the field must stay
    // explicitly unknown rather than be reported as a measured zero.
    assert_eq!(report.checkpoint_busy_wait_ns, None);
    assert_eq!(
        report.checkpoint.last_stop_wait_ns,
        report.checkpoint_join_ns
    );
    assert!(report.checkpoint_join_ns > 0);

    // A healthy worker always runs its shutdown block, so the final checkpoint
    // call timing is present and nested inside the join interval.
    let final_ns = report
        .final_checkpoint_ns
        .expect("worker reports its final shutdown checkpoint");
    assert!(final_ns <= report.checkpoint_join_ns);
    assert!(report.checkpoint_join_ns <= report.shutdown_ns);
    assert!(report.connection_close_ns <= report.shutdown_ns);
}

#[test]
fn m15_final_shutdown_checkpoint_reports_real_free_space_evidence() {
    let dir = directory("close-final-free-space");
    let mut config = config(&dir);
    config.start_checkpoint = true;
    let journal = Journal::initialize(config).unwrap();

    // Precondition, not a performance threshold: the regression assertion is
    // only meaningful when the host really has available space. A genuinely
    // full disk may legitimately report zero.
    let available = free_disk_bytes(&dir).expect("statvfs before close");
    assert!(
        available > 0,
        "test requires an available-space test filesystem"
    );

    let report = journal.close_with_report().unwrap();

    // The final PASSIVE/TRUNCATE event feeds the same aggregates as a normal
    // pass. It must not inject a synthetic zero for free space or byte totals.
    assert!(
        report.checkpoint.min_free_bytes > 0,
        "final shutdown evidence must not force the certified free-space minimum to zero"
    );
    assert!(
        report.checkpoint.max_total_bytes > 0,
        "final shutdown evidence must include a real byte total"
    );
}

#[test]
fn maintenance_projects_status_without_regressing_published_rows() {
    let (_dir, mut journal) = open_new("maintenance");
    let one = admitted(journal.admit(request("p", "alice", "bob", 1, 1)).unwrap());
    journal
        .mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    journal
        .simulate_publish_admissions(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap();
    journal.maintain().unwrap();
    assert_eq!(identity_status(&journal, 1), 3);
    assert_eq!(
        journal
            .lookup_admission(one.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        3
    );
    journal
        .mark_persisted(&[(
            one.admission_seq,
            one.server_message_id,
            one.payload_fingerprint,
        )])
        .unwrap_err();
    assert_eq!(identity_status(&journal, 1), 3);
    assert_eq!(
        journal
            .lookup_admission(one.admission_seq)
            .unwrap()
            .unwrap()
            .status,
        3
    );
}
