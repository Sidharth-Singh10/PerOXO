//! External crash oracle.
//!
//! The child process admits messages and reports each acknowledgement on
//! stdout. The parent — a different process from the one that is killed —
//! writes those acknowledgements to a durable (fsync'd) oracle log, then
//! SIGKILLs the child at a seeded point. After the kill the parent reopens the
//! engine and proves that every acknowledged message is still fully
//! recoverable with the same canonical identity and fingerprint.
//!
//! An unacknowledged message that is nevertheless recovered is allowed (the
//! append/commit may have completed before the report). A missing or changed
//! acknowledged message is a violation.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wal_experiments::engine::{AdmitOutcome, Engine, FLAG_SETTLED};
use wal_experiments::journal::{Journal, JournalConfig};
use wal_experiments::sqlite_engine::SqliteEngine;
use wal_experiments::workload::{canonical_scope, request_for, splitmix64, stream_key};

struct Args {
    engine: String,
    runs: u64,
    seed: u64,
    out_dir: PathBuf,
    child: bool,
    directory: PathBuf,
    rate: u64,
}

fn parse_args() -> Args {
    let mut args = Args {
        engine: "custom".into(),
        runs: 50,
        seed: 1,
        out_dir: PathBuf::from("crash-results"),
        child: false,
        directory: PathBuf::from("crash-data"),
        rate: 0,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().expect("flag value");
        match flag.as_str() {
            "--engine" => args.engine = value(),
            "--runs" => args.runs = value().parse().expect("runs"),
            "--seed" => args.seed = value().parse().expect("seed"),
            "--out-dir" => args.out_dir = PathBuf::from(value()),
            "--child" => args.child = true,
            "--dir" => args.directory = PathBuf::from(value()),
            "--rate" => args.rate = value().parse().expect("rate"),
            other => panic!("unknown flag {other}"),
        }
    }
    args
}

fn open_engine(engine: &str, directory: &Path) -> Box<dyn Engine> {
    match engine {
        "custom" => Box::new(
            Journal::open(&JournalConfig {
                root: directory.to_path_buf(),
                authority_id: [0x22; 16],
                namespace: 1,
                writer_id: 1,
                authority_epoch: 9,
            })
            .expect("open custom journal"),
        ),
        "sqlite" => Box::new(
            SqliteEngine::open(&directory.join("scratch.db")).expect("open sqlite"),
        ),
        other => panic!("unknown engine {other}"),
    }
}

fn main() {
    let args = parse_args();
    if args.child {
        child(&args);
    } else {
        parent(&args);
    }
}

fn child(args: &Args) {
    let mut engine = open_engine(&args.engine, &args.directory);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut pending = Vec::new();
    let mut index = 0u64;
    loop {
        let request = request_for(index, args.seed);
        let started = Instant::now();
        match engine.admit(request) {
            Ok(AdmitOutcome::Accepted(admission)) => {
                let client = engine
                    .lookup_admission(admission.admission_seq)
                    .map(|lookup| lookup.admission_seq)
                    .unwrap_or(0);
                debug_assert_eq!(client, admission.admission_seq);
                // Report the logical index, canonical admission sequence and
                // the client key. The parent recomputes the expected payload.
                out.write_all(
                    format!(
                        "ACK {index} {} {}\n",
                        admission.admission_seq,
                        hex(&admission.server_message_id)
                    )
                    .as_bytes(),
                )
                .expect("report ack");
                out.flush().expect("flush ack");
                pending.push((
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ));
            }
            Ok(AdmitOutcome::Duplicate(_)) => {}
            Err(error) => {
                eprintln!("CHILD-ERROR {error}");
                std::process::exit(70);
            }
        }
        // Completion-heavy: settle every fourth admission. This puts kills at
        // admission and completion boundaries, not only at startup.
        if pending.len() >= 4 {
            engine.complete(&pending, FLAG_SETTLED).expect("complete");
            pending.clear();
        }
        index += 1;
        if args.rate > 0 {
            let intended = Duration::from_nanos(index * 1_000_000_000 / args.rate);
            let elapsed = started.elapsed();
            if intended > elapsed {
                std::thread::sleep(intended - elapsed);
            }
        }
    }
}

#[derive(Default)]
struct RunAudit {
    acks: u64,
    violations: Vec<String>,
    recovered_unacked: u64,
}

fn parent(args: &Args) {
    std::fs::create_dir_all(&args.out_dir).expect("out dir");
    let exe = std::env::current_exe().expect("current exe");
    let mut total_acks = 0u64;
    let mut total_violations = 0u64;
    let mut total_unacked = 0u64;

    for run in 0..args.runs {
        let directory = args.out_dir.join(format!("run-{run:03}"));
        if directory.exists() {
            std::fs::remove_dir_all(&directory).expect("clean run dir");
        }
        std::fs::create_dir_all(&directory).expect("run dir");

        let mut command = Command::new(&exe);
        command
            .arg("--child")
            .arg("--engine")
            .arg(&args.engine)
            .arg("--dir")
            .arg(&directory)
            .arg("--seed")
            .arg(args.seed.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut process = command.spawn().expect("spawn child");
        let stdout = process.stdout.take().expect("child stdout");
        let pid = process.id();

        let oracle_path = directory.join("oracle.log");
        let mut oracle = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&oracle_path)
            .expect("oracle log");
        let ack = Arc::new(AtomicBool::new(false));

        let reader_ack = ack.clone();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut acked = Vec::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.starts_with("ACK ") {
                            reader_ack.store(true, Ordering::SeqCst);
                            oracle.write_all(line.as_bytes()).expect("oracle write");
                            oracle.sync_data().expect("oracle fsync");
                            acked.push(line.trim_end().to_string());
                        }
                    }
                }
            }
            acked
        });

        // Wait for the first acknowledgement, then kill at a seeded point.
        let wait_started = Instant::now();
        while !ack.load(Ordering::SeqCst) {
            if wait_started.elapsed() > Duration::from_secs(10) {
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        let delay_ms = 2 + splitmix64(args.seed ^ (run * 0x9E37_79B9)) % 120;
        std::thread::sleep(Duration::from_millis(delay_ms));
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        let _ = process.wait();
        let acks = reader.join().expect("reader");

        let audit = audit(&args.engine, &directory, &acks, args.seed);
        total_acks += audit.acks;
        total_unacked += audit.recovered_unacked;
        total_violations += audit.violations.len() as u64;
        if !audit.violations.is_empty() {
            eprintln!(
                "run {run}: {} violations: {:?}",
                audit.violations.len(),
                &audit.violations[..audit.violations.len().min(5)]
            );
        }
    }

    let report = format!(
        "{{\"engine\":\"{}\",\"runs\":{},\"seed\":{},\"acked\":{},\
         \"recovered_unacked\":{},\"violations\":{}}}",
        args.engine, args.runs, args.seed, total_acks, total_unacked, total_violations
    );
    let path = args.out_dir.join(format!("crash-{}.json", args.engine));
    std::fs::write(path, &report).expect("write report");
    println!("{report}");
    if total_violations > 0 {
        std::process::exit(1);
    }
}

fn audit(engine_name: &str, directory: &Path, acks: &[String], seed: u64) -> RunAudit {
    let mut audit = RunAudit::default();
    let engine = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open_engine(engine_name, directory)
    })) {
        Ok(engine) => engine,
        Err(_) => {
            audit
                .violations
                .push("engine failed to reopen after SIGKILL".into());
            return audit;
        }
    };

    let mut seen_clients: std::collections::HashMap<u64, i64> = std::collections::HashMap::new();
    for line in acks {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("ACK") {
            continue;
        }
        let index: u64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let admission_seq: i64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        audit.acks += 1;

        if let Some(previous) = seen_clients.insert(index, admission_seq) {
            if previous != admission_seq {
                audit.violations.push(format!(
                    "client index {index} acknowledged twice with different ids"
                ));
            }
        }

        match engine.lookup_admission(admission_seq) {
            Some(lookup) => {
                let request = request_for(index, seed);
                if lookup.payload_fingerprint != request.payload_fingerprint {
                    audit.violations.push(format!(
                        "admission {admission_seq}: recovered fingerprint differs"
                    ));
                }
                let (first, second) = canonical_scope(
                    &request.project_id,
                    request.kind,
                    &request.sender_id,
                    &request.destination_id,
                );
                let key = stream_key(&request.project_id, request.kind, &first, &second);
                match engine.lookup_client(&key, &request.client_message_id) {
                    Some(by_client) if by_client.admission_seq == admission_seq => {}
                    _ => audit.violations.push(format!(
                        "admission {admission_seq}: client key does not resolve to the acknowledged id"
                    )),
                }
            }
            None => audit.violations.push(format!(
                "acknowledged admission {admission_seq} is not recoverable"
            )),
        }
    }

    // Unacknowledged but recoverable is allowed; count it for the report.
    let recovered_admits = engine.stats().admits;
    audit.recovered_unacked = recovered_admits.saturating_sub(audit.acks);
    audit
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[allow(dead_code)]
fn ensure_parent(path: &Path) -> File {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open")
}
