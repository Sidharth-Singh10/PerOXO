//! Benchmark driver for the Stage 0.5 prototypes.
//!
//! Usage:
//!   bench --engine custom|sqlite --dir DIR [--preload N] [--recover-only]
//!         [--rate N] [--warmup S] [--duration S] [--seed N]
//!         [--completion-batch N] [--out-dir DIR]
//!
//! Open-loop producers, one writer thread, the same generator for both
//! engines. Latency is measured from the intended send time, not from
//! dequeue, so queueing is visible instead of cancelled out.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use wal_experiments::engine::{
    AdmissionRequest, AdmitOutcome, Engine, EngineStats, FLAG_SETTLED,
};
use wal_experiments::journal::{Journal, JournalConfig};
use wal_experiments::sqlite_engine::SqliteEngine;
use sha2::{Digest, Sha256};
use wal_experiments::workload::{PRODUCERS, canonical_scope, request_for, stream_key};

struct Args {
    engine: String,
    directory: PathBuf,
    out_dir: Option<PathBuf>,
    rate: u64,
    warmup_s: u64,
    duration_s: u64,
    seed: u64,
    preload: Option<u64>,
    dump_fixture: Option<u64>,
    recover_only: bool,
    completion_batch: usize,
    sqlite_autocheckpoint: Option<i64>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        engine: "custom".into(),
        directory: PathBuf::from("bench-data"),
        out_dir: None,
        rate: 1_000,
        warmup_s: 5,
        duration_s: 20,
        seed: 42,
        preload: None,
        dump_fixture: None,
        recover_only: false,
        completion_batch: 64,
        sqlite_autocheckpoint: None,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--engine" => args.engine = value()?,
            "--dir" => args.directory = PathBuf::from(value()?),
            "--out-dir" => args.out_dir = Some(PathBuf::from(value()?)),
            "--rate" => args.rate = value()?.parse().map_err(|_| "bad --rate")?,
            "--warmup" => args.warmup_s = value()?.parse().map_err(|_| "bad --warmup")?,
            "--duration" => args.duration_s = value()?.parse().map_err(|_| "bad --duration")?,
            "--seed" => args.seed = value()?.parse().map_err(|_| "bad --seed")?,
            "--preload" => args.preload = Some(value()?.parse().map_err(|_| "bad --preload")?),
            "--dump-fixture" => {
                args.dump_fixture = Some(value()?.parse().map_err(|_| "bad --dump-fixture")?)
            }
            "--recover-only" => args.recover_only = true,
            "--completion-batch" => {
                args.completion_batch = value()?.parse().map_err(|_| "bad --completion-batch")?
            }
            "--sqlite-autocheckpoint" => {
                args.sqlite_autocheckpoint =
                    Some(value()?.parse().map_err(|_| "bad --sqlite-autocheckpoint")?)
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(args)
}

fn open_engine(args: &Args) -> Box<dyn Engine> {
    match args.engine.as_str() {
        "custom" => {
            let config = JournalConfig {
                root: args.directory.clone(),
                authority_id: [0x11; 16],
                namespace: 1,
                writer_id: 1,
                authority_epoch: 7,
            };
            Box::new(Journal::open(&config).expect("open custom journal"))
        }
        "sqlite" => Box::new(
            SqliteEngine::open_with(&args.directory, args.sqlite_autocheckpoint)
                .expect("open sqlite"),
        ),
        other => panic!("unknown engine {other}"),
    }
}

fn main() {
    let args = parse_args().expect("arguments");
    if args.recover_only {
        run_recovery_only(&args);
        return;
    }
    if let Some(count) = args.dump_fixture {
        dump_fixture(&args, count);
        return;
    }
    if let Some(count) = args.preload {
        run_preload(&args, count);
        return;
    }
    run_measured(&args);
}

fn dump_fixture(args: &Args, count: u64) {
    let mut hasher = Sha256::new();
    let mut sizes = std::collections::BTreeMap::new();
    let mut streams = std::collections::HashSet::new();
    for index in 0..count {
        let request = request_for(index, args.seed);
        let (first, second) = canonical_scope(
            &request.project_id,
            request.kind,
            &request.sender_id,
            &request.destination_id,
        );
        let key = stream_key(&request.project_id, request.kind, &first, &second);
        streams.insert(key);
        *sizes.entry(request.content.len()).or_insert(0u64) += 1;
        hasher.update(index.to_le_bytes());
        hasher.update((request.content.len() as u32).to_le_bytes());
        hasher.update(request.client_message_id);
        hasher.update(request.payload_fingerprint);
        hasher.update((request.sender_id.len() as u32).to_le_bytes());
        hasher.update(request.sender_id.as_bytes());
        hasher.update((request.destination_id.len() as u32).to_le_bytes());
        hasher.update(request.destination_id.as_bytes());
        hasher.update([request.kind]);
        hasher.update(key);
    }
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let size_json: Vec<String> = sizes
        .iter()
        .map(|(size, count)| format!("\"{size}\":{count}"))
        .collect();
    println!(
        "{{\"fixture_count\":{},\"seed\":{},\"frame_content_sha256\":\"{}\",\
         \"distinct_streams\":{},\"size_counts\":{{{}}}}}",
        count,
        args.seed,
        digest,
        streams.len(),
        size_json.join(",")
    );
}

fn run_recovery_only(args: &Args) {
    let started = Instant::now();
    let mut engine = open_engine(args);
    let recovered_at = started.elapsed();

    // Time to first admission after recovery.
    let request = request_for(10_000_000, args.seed);
    let first_started = Instant::now();
    let outcome = engine.admit(request).expect("admission after recovery");
    let first_admit = first_started.elapsed();
    let accepted = matches!(outcome, AdmitOutcome::Accepted(_));
    engine.flush().expect("flush");

    let stats = engine.stats().clone();
    let recovery = engine.recovery().cloned().unwrap_or_default();
    println!(
        "{{\"engine\":\"{}\",\"mode\":\"recover-only\",\"recovered_ns\":{},\
         \"first_admit_ns\":{},\"first_admit_accepted\":{},\"frames_recovered\":{},\
         \"admits_recovered\":{},\"completes_recovered\":{},\"torn_tail_bytes\":{},\
         \"data_bytes\":{},\"stats\":{}}}",
        engine.name(),
        recovered_at.as_nanos(),
        first_admit.as_nanos(),
        accepted,
        recovery.frames,
        recovery.admits,
        recovery.completes,
        recovery.torn_tail_bytes,
        engine.data_bytes(),
        stats_json(&stats),
    );
}

fn stats_json(stats: &EngineStats) -> String {
    format!(
        "{{\"admits\":{},\"duplicates\":{},\"conflicts\":{},\"completed\":{}}}",
        stats.admits, stats.duplicates, stats.conflicts, stats.completed
    )
}

fn run_preload(args: &Args, count: u64) {
    let started = Instant::now();
    let mut engine = open_engine(args);
    // Fresh measurement: recovery counters from opening are not this run's.
    let mut pending: Vec<(i64, [u8; 16], [u8; 32])> = Vec::with_capacity(args.completion_batch);
    let mut last_flush = Instant::now();
    for index in 0..count {
        let request = request_for(index, args.seed);
        if let AdmitOutcome::Accepted(admission) = engine.admit(request).expect("admit") {
            pending.push((
                admission.admission_seq,
                admission.server_message_id,
                admission.payload_fingerprint,
            ));
        }
        if pending.len() >= args.completion_batch
            || last_flush.elapsed() > Duration::from_millis(2)
        {
            engine.complete(&pending, FLAG_SETTLED).expect("complete");
            pending.clear();
            last_flush = Instant::now();
        }
    }
    if !pending.is_empty() {
        engine.complete(&pending, FLAG_SETTLED).expect("complete");
    }
    engine.flush().expect("flush");
    println!(
        "{{\"engine\":\"{}\",\"mode\":\"preload\",\"messages\":{},\"elapsed_ns\":{},\
         \"data_bytes\":{}}}",
        engine.name(),
        count,
        started.elapsed().as_nanos(),
        engine.data_bytes(),
    );
}

fn run_measured(args: &Args) {
    let mut engine = open_engine(args);
    let data_before = engine.data_bytes();
    let io_before = proc_io();

    let start = Instant::now();
    let warmup_end = start + Duration::from_secs(args.warmup_s);
    let measurement_end = warmup_end + Duration::from_secs(args.duration_s);
    let total = args.rate * (args.warmup_s + args.duration_s);
    let (sender, receiver) = sync_channel::<(u64, AdmissionRequest, Instant, Instant)>(8_192);

    let producers: Vec<_> = (0..PRODUCERS)
        .map(|producer| {
            let sender: SyncSender<_> = sender.clone();
            let seed = args.seed;
            let rate = args.rate;
            std::thread::spawn(move || {
                let mut index = producer as u64;
                while index < total {
                    let intended = start
                        + Duration::from_nanos((index as u128 * 1_000_000_000 / rate as u128) as u64);
                    let request = request_for(index, seed);
                    sleep_until(intended);
                    let enqueued = Instant::now();
                    if sender.send((index, request, intended, enqueued)).is_err() {
                        break;
                    }
                    index += PRODUCERS as u64;
                }
            })
        })
        .collect();
    drop(sender);

    let mut latencies: Vec<u64> = Vec::new();
    let mut queue_ns: Vec<u64> = Vec::new();
    let mut outcomes = (0u64, 0u64, 0u64); // accepted, duplicate, conflict
    let mut measured_accepted = 0u64;
    let mut pending: Vec<(i64, [u8; 16], [u8; 32])> = Vec::with_capacity(args.completion_batch);
    let mut last_flush = Instant::now();
    let mut csv = args.out_dir.as_ref().map(|dir| {
        std::fs::create_dir_all(dir).expect("create output dir");
        let name = format!("proto-{}", if args.engine == "custom" { "a" } else { "b" });
        let path = dir.join(format!("{name}-rate{}-raw.csv", args.rate));
        let mut writer = BufWriter::new(File::create(&path).expect("create csv"));
        writeln!(writer, "index,size_bytes,latency_ns,queue_ns,outcome").expect("header");
        writer
    });

    while let Ok((index, request, intended, enqueued)) = receiver.recv() {
        let dequeued = Instant::now();
        let size = request.content.len() as u64;
        let outcome = engine.admit(request);
        let finished = Instant::now();
        // Open-loop measurement window: a completion belongs to the run when
        // it happens inside the wall-clock window, and its latency is measured
        // from its own intended send time. Counting by completion is what
        // makes saturation honest: a backlog that drains after the window
        // cannot be reported as in-window throughput.
        let measured = finished >= warmup_end && finished < measurement_end;
        if measured {
            latencies.push(finished.duration_since(intended).as_nanos() as u64);
            queue_ns.push(dequeued.duration_since(enqueued).as_nanos() as u64);
        }
        match outcome {
            Ok(AdmitOutcome::Accepted(admission)) => {
                outcomes.0 += 1;
                if measured {
                    measured_accepted += 1;
                }
                pending.push((
                    admission.admission_seq,
                    admission.server_message_id,
                    admission.payload_fingerprint,
                ));
                if let Some(writer) = csv.as_mut() {
                    if measured {
                        writeln!(
                            writer,
                            "{index},{size},{},{},accepted",
                            finished.duration_since(intended).as_nanos(),
                            dequeued.duration_since(enqueued).as_nanos()
                        )
                        .expect("csv row");
                    }
                }
            }
            Ok(AdmitOutcome::Duplicate(_)) => {
                outcomes.1 += 1;
                if let Some(writer) = csv.as_mut() {
                    if measured {
                        writeln!(writer, "{index},{size},0,0,duplicate").expect("csv row");
                    }
                }
            }
            Err(error) => {
                outcomes.2 += 1;
                if let Some(writer) = csv.as_mut() {
                    if measured {
                        writeln!(writer, "{index},{size},0,0,rejected").expect("csv row");
                    }
                }
                eprintln!("admission error: {error}");
            }
        }
        if pending.len() >= args.completion_batch
            || last_flush.elapsed() > Duration::from_millis(2)
        {
            engine.complete(&pending, FLAG_SETTLED).expect("complete");
            pending.clear();
            last_flush = Instant::now();
        }
    }
    if !pending.is_empty() {
        engine.complete(&pending, FLAG_SETTLED).expect("complete");
    }
    engine.flush().expect("flush");

    for producer in producers {
        producer.join().expect("producer");
    }
    let elapsed = start.elapsed();
    let data_after = engine.data_bytes();
    let io_after = proc_io();

    let (p50, p95, p99) = percentiles(&mut latencies);
    let (q50, q95, _) = percentiles(&mut queue_ns);
    let measured_window = Duration::from_secs(args.duration_s).as_secs_f64();
    let throughput = if args.duration_s == 0 {
        0.0
    } else {
        measured_accepted as f64 / measured_window
    };
    let rss_kb = rss_kb();

    if let Some(dir) = &args.out_dir {
        let name = if args.engine == "custom" { "a" } else { "b" };
        let path = dir.join(format!("proto-{name}-rate{}-summary.json", args.rate));
        let mut file = File::create(path).expect("summary file");
        writeln!(
            file,
            "{{\"engine\":\"{}\",\"rate\":{},\"warmup_s\":{},\"duration_s\":{},\
             \"seed\":{},\"completion_batch\":{},\"total_elapsed_s\":{:.3},\
             \"accepted\":{},\"duplicates\":{},\"conflicts\":{},\
             \"latency_p50_ns\":{},\"latency_p95_ns\":{},\"latency_p99_ns\":{},\
             \"queue_p50_ns\":{},\"queue_p95_ns\":{},\
             \"throughput_per_s\":{:.1},\"rss_peak_kb\":{},\
             \"write_bytes\":{},\"data_bytes_before\":{},\"data_bytes_after\":{},\
             \"stats\":{}}}",
            engine.name(),
            args.rate,
            args.warmup_s,
            args.duration_s,
            args.seed,
            args.completion_batch,
            elapsed.as_secs_f64(),
            outcomes.0,
            outcomes.1,
            outcomes.2,
            p50,
            p95,
            p99,
            q50,
            q95,
            throughput,
            rss_kb,
            io_after.0.saturating_sub(io_before.0),
            data_before,
            data_after,
            stats_json(engine.stats()),
        )
        .expect("write summary");
    }

    println!(
        "{{\"engine\":\"{}\",\"rate\":{},\"accepted\":{},\"duplicates\":{},\"conflicts\":{},\
         \"latency_p50_ns\":{},\"latency_p95_ns\":{},\"latency_p99_ns\":{},\
         \"queue_p50_ns\":{},\"queue_p95_ns\":{},\"throughput_per_s\":{:.1},\
         \"rss_peak_kb\":{},\"data_bytes\":{},\"stats\":{}}}",
        engine.name(),
        args.rate,
        outcomes.0,
        outcomes.1,
        outcomes.2,
        p50,
        p95,
        p99,
        q50,
        q95,
        throughput,
        rss_kb,
        data_after,
        stats_json(engine.stats()),
    );
}

fn sleep_until(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline - now;
        if remaining > Duration::from_micros(300) {
            std::thread::sleep(remaining - Duration::from_micros(200));
        } else {
            std::hint::spin_loop();
        }
    }
}

fn percentiles(values: &mut Vec<u64>) -> (u64, u64, u64) {
    if values.is_empty() {
        return (0, 0, 0);
    }
    values.sort_unstable();
    let at = |p: f64| {
        let index = ((values.len() as f64 - 1.0) * p).round() as usize;
        values[index]
    };
    (at(0.50), at(0.95), at(0.99))
}

fn rss_kb() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn proc_io() -> (u64, u64) {
    let io = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    let mut read = 0;
    let mut write = 0;
    for line in io.lines() {
        if let Some(rest) = line.strip_prefix("read_bytes:") {
            read = rest.trim().parse().unwrap_or(0);
        }
        if let Some(rest) = line.strip_prefix("write_bytes:") {
            write = rest.trim().parse().unwrap_or(0);
        }
    }
    (read, write)
}

/// Kept for the crash harness: open a fresh output handle without buffering.
#[allow(dead_code)]
fn raw_log(path: &PathBuf) -> File {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open log")
}

#[allow(dead_code)]
fn sync_log(file: &mut File, line: &str) {
    file.write_all(line.as_bytes()).expect("log write");
    file.sync_data().expect("log fsync");
}
