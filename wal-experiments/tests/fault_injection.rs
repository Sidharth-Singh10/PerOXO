//! Fault injection for the custom journal: torn suffixes, interior
//! corruption, truncation sweeps, lock ownership, and strict recovery.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use wal_experiments::engine::{AdmitOutcome, Engine, EngineError, FLAG_SETTLED};
use wal_experiments::format::{self, Admit, encode_admit, server_uuid_v1};
use wal_experiments::journal::{Journal, JournalConfig, JournalError};
use wal_experiments::workload::request_for;

fn root(name: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!("wal-fault-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &PathBuf) -> JournalConfig {
    JournalConfig {
        root: dir.clone(),
        authority_id: [4; 16],
        namespace: 1,
        writer_id: 1,
        authority_epoch: 3,
    }
}

fn segment_paths(dir: &PathBuf) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("seg-") && name.ends_with(".wal"))
                .unwrap_or(false)
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn torn_suffix_is_retained_and_append_continues_in_a_new_segment() {
    let dir = root("torn");
    let mut journal = Journal::open(&config(&dir)).unwrap();
    for index in 0..3u64 {
        assert!(matches!(
            journal.admit(request_for(index, 3)).unwrap(),
            AdmitOutcome::Accepted(_)
        ));
    }
    drop(journal);

    let first_segment = segment_paths(&dir).pop().unwrap();
    let before = std::fs::read(&first_segment).unwrap();

    // A valid frame prefix: header plus part of the payload, never the whole.
    let request = request_for(900, 3);
    let admit = Admit {
        kind: request.kind,
        admission_seq: 4,
        stream_seq: 1,
        tick_100ns: request.tick_100ns,
        project_id: request.project_id.clone(),
        sender_id: request.sender_id.clone(),
        destination_id: request.destination_id.clone(),
        client_message_id: request.client_message_id,
        server_message_id: server_uuid_v1(request.tick_100ns, 4),
        created_at_ms: format::created_at_ms_from_tick(request.tick_100ns).unwrap(),
        received_at_ms: request.received_at_ms,
        payload_fingerprint: request.payload_fingerprint,
        auth_attest: Vec::new(),
        delivery_hint: 0,
        content: request.content.clone(),
    };
    let frame = encode_admit(&admit, 3, 4).unwrap();
    let suffix = &frame.as_bytes()[..50];
    let mut file = OpenOptions::new().append(true).open(&first_segment).unwrap();
    file.write_all(suffix).unwrap();
    drop(file);

    let journal = Journal::open(&config(&dir)).unwrap();
    let recovery = journal.recovery().unwrap().clone();
    assert_eq!(recovery.admits, 3, "three complete admissions recover");
    assert_eq!(recovery.torn_tail_bytes, 50);
    assert_eq!(std::fs::read(&first_segment).unwrap().len(), before.len() + 50);
    assert_eq!(segment_paths(&dir).len(), 2, "appends move to a new segment");
    drop(journal);

    // The torn segment is now non-final on the next open and must still be
    // tolerated without losing the three recoverable records.
    let mut journal = Journal::open(&config(&dir)).unwrap();
    assert_eq!(journal.recovery().unwrap().admits, 3);
    assert_eq!(
        std::fs::read(&first_segment).unwrap(),
        {
            let mut expected = before.clone();
            expected.extend_from_slice(suffix);
            expected
        },
        "recovery never truncates or rewrites the torn suffix"
    );
    assert!(matches!(
        journal.admit(request_for(901, 3)).unwrap(),
        AdmitOutcome::Accepted(_)
    ));
}

#[test]
fn interior_corruption_fails_closed() {
    let dir = root("corrupt");
    let mut journal = Journal::open(&config(&dir)).unwrap();
    for index in 0..2u64 {
        journal.admit(request_for(index, 3)).unwrap();
    }
    drop(journal);

    let segment = segment_paths(&dir).pop().unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes[64 + 32 + 6] ^= 0xFF; // inside the first payload, length unchanged
    std::fs::write(&segment, &bytes).unwrap();

    match Journal::open(&config(&dir)).err() {
        Some(JournalError::Corrupt(_)) => {}
        other => panic!("interior corruption must fail closed, got {other:?}"),
    }
}

#[test]
fn truncation_sweep_never_claims_an_incomplete_frame() {
    let source = root("truncation-source");
    let mut journal = Journal::open(&config(&source)).unwrap();
    assert!(matches!(
        journal.admit(request_for(0, 3)).unwrap(),
        AdmitOutcome::Accepted(_)
    ));
    drop(journal);
    let segment = segment_paths(&source).pop().unwrap();
    let bytes = std::fs::read(&segment).unwrap();
    let full = bytes.len();

    for cut in 64..full {
        let dir = root(&format!("trunc-{cut}"));
        std::fs::write(dir.join("seg-00000000.wal"), &bytes[..cut]).unwrap();
        let journal = Journal::open(&config(&dir)).unwrap();
        let recovery = journal.recovery().unwrap().clone();
        assert_eq!(
            recovery.admits, 0,
            "cut {cut}: no complete frame may be claimed"
        );
        // Only bytes present after the 64-byte segment header can be an
        // incomplete suffix; exactly 64 bytes is a clean empty segment.
        let expected_torn = (cut - 64) as u64;
        assert_eq!(recovery.torn_tail_bytes, expected_torn, "cut {cut}");
        assert_eq!(recovery.safe_offset, 64, "cut {cut}");
        drop(journal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The complete file is clean and contains the frame.
    let dir = root("trunc-full");
    std::fs::write(dir.join("seg-00000000.wal"), &bytes).unwrap();
    let journal = Journal::open(&config(&dir)).unwrap();
    assert_eq!(journal.recovery().unwrap().admit_or_zero(), 1);
}

trait AdmitCount {
    fn admit_or_zero(&self) -> u64;
}

impl AdmitCount for wal_experiments::engine::RecoveryReport {
    fn admit_or_zero(&self) -> u64 {
        self.admits
    }
}

#[test]
fn one_writer_only_and_lock_released_on_drop() {
    let dir = root("lock");
    let journal = Journal::open(&config(&dir)).unwrap();
    match Journal::open(&config(&dir)).err() {
        Some(JournalError::LockHeld) => {}
        other => panic!("second writer must be refused, got {other:?}"),
    }
    drop(journal);
    assert!(Journal::open(&config(&dir)).is_ok());
}

#[test]
fn unknown_completion_is_typed_and_does_not_halt_the_writer() {
    let dir = root("unknown-completion");
    let mut journal = Journal::open(&config(&dir)).unwrap();
    let admission = match journal.admit(request_for(0, 3)).unwrap() {
        AdmitOutcome::Accepted(admission) => admission,
        other => panic!("expected acceptance, got {other:?}"),
    };
    assert!(matches!(
        journal.complete(&[(999, admission.server_message_id, admission.payload_fingerprint)], FLAG_SETTLED),
        Err(EngineError::UnknownCompletion { .. })
    ));
    // A binding mismatch for an existing admission is also refused.
    assert!(matches!(
        journal.complete(
            &[(admission.admission_seq, [0xEE; 16], admission.payload_fingerprint)],
            FLAG_SETTLED
        ),
        Err(EngineError::UnknownCompletion { .. })
    ));
    // The engine still accepts new work.
    assert!(matches!(
        journal.admit(request_for(1, 3)).unwrap(),
        AdmitOutcome::Accepted(_)
    ));
}
