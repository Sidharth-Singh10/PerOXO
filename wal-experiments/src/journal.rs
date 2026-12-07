//! Prototype A: a minimal append-only journal.
//!
//! Scope is intentionally the isolated slice plus the minimum needed to run
//! the representative workload: one writer, no compaction, no manifest, no
//! snapshot, no sync publication, and no production wiring.
//!
//! Contract (identical to the SQLite prototype on the axes that matter):
//! * acceptance = one complete `write_all` returned for one whole frame;
//! * no `fsync`/`fdatasync` anywhere, matching SQLite `synchronous=NORMAL`;
//! * recovery scans every segment and fails closed on interior corruption;
//! * a provably incomplete EOF suffix is retained untouched and appends
//!   continue in a new segment, so no byte is ever truncated;
//! * the canonical identity index is rebuilt from the frames themselves.
//!
//! The one deliberate extension beyond the slice documents is segment roll:
//! a 64 MiB cap would stop a 10k msg/s run after a few seconds. Roll is
//! append-only (a new file, never a seal or a manifest) and is recorded as a
//! prototype deviation, not as production rotation.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::engine::{
    Admission, AdmissionRequest, AdmitOutcome, Engine, EngineError, EngineResult, EngineStats,
    Lookup, RecoveryReport, StreamKey,
};
use crate::format::{
    self, Body, Frame, SegmentHeader, decode_frame, decode_header, encode_admit, encode_complete,
    server_uuid_v1, SEGMENT_HEADER_LEN, SEGMENT_TARGET_BYTES,
};
use crate::workload::{canonical_scope, stream_key};

pub struct JournalConfig {
    pub root: PathBuf,
    pub authority_id: [u8; 16],
    pub namespace: u32,
    pub writer_id: u32,
    pub authority_epoch: u64,
}

#[derive(Debug)]
pub enum JournalError {
    Io(String),
    LockHeld,
    Corrupt(String),
    Halted(String),
    Conflict([u8; 16]),
    UnknownCompletion(i64),
    BadState(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for JournalError {}

impl From<JournalError> for EngineError {
    fn from(value: JournalError) -> Self {
        match value {
            JournalError::Io(message) => EngineError::Io(message),
            JournalError::Corrupt(message) => EngineError::Corrupt(message),
            JournalError::Halted(message) => EngineError::Halted(message),
            JournalError::Conflict(client) => EngineError::Conflict {
                client_message_id: client,
            },
            JournalError::UnknownCompletion(seq) => EngineError::UnknownCompletion {
                admission_seq: seq,
            },
            JournalError::LockHeld => EngineError::Halted("lock held".into()),
            JournalError::BadState(message) => EngineError::Corrupt(message),
        }
    }
}

fn io_error(context: &str, error: std::io::Error) -> JournalError {
    JournalError::Io(format!("{context}: {error}"))
}

#[derive(Debug, Clone)]
struct Entry {
    stream_key: [u8; 32],
    fingerprint: [u8; 32],
    server_message_id: [u8; 16],
    admission_seq: i64,
    stream_seq: i64,
    flags: u8,
}

pub struct Journal {
    root: PathBuf,
    _lock: File,
    file: File,
    segment_ordinal: u64,
    safe_offset: u64,
    authority_id: [u8; 16],
    namespace: u32,
    writer_id: u32,
    authority_epoch: u64,
    next_frame_lsn: u64,
    next_admission_seq: i64,
    clients: HashMap<([u8; 32], [u8; 16]), Entry>,
    admissions: HashMap<i64, ([u8; 32], [u8; 16])>,
    streams: HashMap<[u8; 32], i64>,
    stats: EngineStats,
    halted: Option<String>,
    recovery: RecoveryReport,
}

struct SegmentScan {
    frames: u64,
    admits: u64,
    completes: u64,
    safe_offset: u64,
    torn_suffix: Option<u64>,
    last_lsn: u64,
}

impl Journal {
    pub fn open(config: &JournalConfig) -> Result<Self, JournalError> {
        std::fs::create_dir_all(&config.root).map_err(|error| io_error("create dir", error))?;

        let lock_path = config.root.join("LOCK");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| io_error("open LOCK", error))?;
        let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(JournalError::LockHeld);
        }

        let started = Instant::now();
        let mut recovery = RecoveryReport::default();

        let mut segments = list_segments(&config.root)?;
        segments.sort();
        let mut position = 0usize;
        if segments.is_empty() {
            segments.push(create_segment(&config.root, config, 0)?);
            // The new file is empty by construction; do not scan it as if it
            // were an incomplete segment created by a crash.
            position = 1;
        }

        let mut clients: HashMap<([u8; 32], [u8; 16]), Entry> = HashMap::new();
        let mut admissions: HashMap<i64, ([u8; 32], [u8; 16])> = HashMap::new();
        let mut streams: HashMap<[u8; 32], i64> = HashMap::new();
        let mut next_frame_lsn = 1u64;
        let mut next_admission_seq = 1i64;

        while position < segments.len() {
            let path = segments[position].clone();
            let is_last = position + 1 == segments.len();
            let scan = scan_segment(
                &path,
                config.authority_epoch,
                &mut |frame: &Frame| -> Result<(), JournalError> {
                    match &frame.body {
                        Body::Admit(admit) => {
                            let (first, second) = canonical_scope(
                                &admit.project_id,
                                admit.kind,
                                &admit.sender_id,
                                &admit.destination_id,
                            );
                            let key = stream_key(
                                &admit.project_id,
                                admit.kind,
                                &first,
                                &second,
                            );
                            let composite = (key, admit.client_message_id);
                            if let Some(existing) = clients.get(&composite) {
                                if existing.fingerprint != admit.payload_fingerprint
                                    || existing.server_message_id != admit.server_message_id
                                    || existing.admission_seq != admit.admission_seq
                                {
                                    return Err(JournalError::Corrupt(format!(
                                        "conflicting duplicate client id at lsn {}",
                                        frame.header.frame_lsn
                                    )));
                                }
                                recovery.duplicate_admits += 1;
                            } else {
                                clients.insert(
                                    composite,
                                    Entry {
                                        stream_key: key,
                                        fingerprint: admit.payload_fingerprint,
                                        server_message_id: admit.server_message_id,
                                        admission_seq: admit.admission_seq,
                                        stream_seq: admit.stream_seq,
                                        flags: 0,
                                    },
                                );
                                admissions.insert(admit.admission_seq, composite);
                                next_admission_seq = next_admission_seq.max(admit.admission_seq + 1);
                                let next_stream = streams.entry(key).or_insert(1);
                                *next_stream = (*next_stream).max(admit.stream_seq + 1);
                            }
                        }
                        Body::Complete(complete) => {
                            let Some(client) = admissions.get(&complete.admission_seq) else {
                                return Err(JournalError::Corrupt(format!(
                                    "completion for unknown admission {}",
                                    complete.admission_seq
                                )));
                            };
                            let entry = clients
                                .get_mut(client)
                                .expect("admission map points at a client entry");
                            if entry.server_message_id != complete.server_message_id
                                || entry.fingerprint != complete.payload_fingerprint
                            {
                                return Err(JournalError::Corrupt(format!(
                                    "completion binding mismatch at admission {}",
                                    complete.admission_seq
                                )));
                            }
                            entry.flags |= frame.header.flags;
                        }
                    }
                    Ok(())
                },
            )?;

            recovery.frames += scan.frames;
            recovery.admits += scan.admits;
            recovery.completes += scan.completes;
            next_frame_lsn = next_frame_lsn.max(scan.last_lsn + 1);

            if let Some(suffix) = scan.torn_suffix {
                recovery.torn_tail_bytes += suffix;
                recovery.safe_offset = recovery.safe_offset.max(scan.safe_offset);
                if is_last {
                    // Retain every suffix byte; append only to a fresh
                    // segment. A torn tail may be revisited on later opens,
                    // so it is tolerated in a non-final segment too: it is at
                    // EOF of a file that received no further writes.
                    segments.push(create_segment(
                        &config.root,
                        config,
                        (position + 1) as u64,
                    )?);
                    break;
                }
            }

            position += 1;
        }

        let last = segments
            .last()
            .expect("at least one segment exists")
            .clone();
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&last)
            .map_err(|error| io_error("open active segment", error))?;
        let mut safe_offset = file
            .metadata()
            .map_err(|error| io_error("segment metadata", error))?
            .len();
        if safe_offset == 0 {
            let header = SegmentHeader {
                authority_id: config.authority_id,
                namespace: config.namespace,
                writer_id: config.writer_id,
                authority_epoch: config.authority_epoch,
                segment_ordinal: (segments.len() - 1) as u64,
                first_frame_lsn: next_frame_lsn,
            };
            write_segment_header(&mut file, &header)?;
            safe_offset = SEGMENT_HEADER_LEN as u64;
        }
        if safe_offset < SEGMENT_HEADER_LEN as u64 {
            return Err(JournalError::Corrupt("active segment below header".into()));
        }
        recovery.segments = segments.len();
        recovery.safe_offset = recovery.safe_offset.max(safe_offset);
        recovery.elapsed_ns = started.elapsed().as_nanos();

        let ordinal = segment_ordinal(&last).unwrap_or(0);
        Ok(Self {
            root: config.root.clone(),
            _lock: lock,
            file,
            segment_ordinal: ordinal,
            safe_offset,
            authority_id: config.authority_id,
            namespace: config.namespace,
            writer_id: config.writer_id,
            authority_epoch: config.authority_epoch,
            next_frame_lsn,
            next_admission_seq,
            clients,
            admissions,
            streams,
            stats: EngineStats {
                admits: recovery.admits,
                duplicates: recovery.duplicate_admits,
                completed: recovery.completes,
                recovery: Some(recovery.clone()),
                ..EngineStats::default()
            },
            halted: None,
            recovery,
        })
    }

    fn append(&mut self, frame: &Frame) -> Result<(), JournalError> {
        if let Some(reason) = &self.halted {
            return Err(JournalError::Halted(reason.clone()));
        }
        if frame.header.frame_lsn != self.next_frame_lsn {
            return Err(JournalError::BadState(format!(
                "lsn {} != expected {}",
                frame.header.frame_lsn, self.next_frame_lsn
            )));
        }
        if frame.header.authority_epoch != self.authority_epoch {
            return Err(JournalError::BadState("authority epoch mismatch".into()));
        }

        let bytes = frame.as_bytes();
        let len = bytes.len() as u64;

        // Roll before writing so a frame never splits across segments.
        if self.safe_offset + len > SEGMENT_TARGET_BYTES {
            self.roll_segment()?;
        }

        // The only append path. No BufWriter, no flush, no fsync.
        if let Err(error) = append_bytes(&mut self.file, bytes) {
            let message = format!("append failed: {error}");
            self.halted = Some(message.clone());
            return Err(JournalError::Io(message));
        }
        self.safe_offset += len;
        self.next_frame_lsn += 1;
        Ok(())
    }

    fn roll_segment(&mut self) -> Result<(), JournalError> {
        let next = self.segment_ordinal + 1;
        let path = create_segment(&self.root, &self.config(), next)?;
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|error| io_error("open new segment", error))?;
        let header = SegmentHeader {
            authority_id: self.authority_id,
            namespace: self.namespace,
            writer_id: self.writer_id,
            authority_epoch: self.authority_epoch,
            segment_ordinal: next,
            first_frame_lsn: self.next_frame_lsn,
        };
        write_segment_header(&mut file, &header)?;
        self.file = file;
        self.segment_ordinal = next;
        self.safe_offset = SEGMENT_HEADER_LEN as u64;
        Ok(())
    }

    fn config(&self) -> JournalConfig {
        JournalConfig {
            root: self.root.clone(),
            authority_id: self.authority_id,
            namespace: self.namespace,
            writer_id: self.writer_id,
            authority_epoch: self.authority_epoch,
        }
    }

    fn apply_completion(
        &mut self,
        admission_seq: i64,
        server_message_id: [u8; 16],
        payload_fingerprint: [u8; 32],
        flags: u8,
    ) -> Result<(), JournalError> {
        let client = *self
            .admissions
            .get(&admission_seq)
            .ok_or(JournalError::UnknownCompletion(admission_seq))?;
        let entry = self
            .clients
            .get(&client)
            .expect("admission map points at a client entry")
            .clone();
        if entry.server_message_id != server_message_id
            || entry.fingerprint != payload_fingerprint
        {
            return Err(JournalError::UnknownCompletion(admission_seq));
        }

        let complete = format::Complete {
            admission_seq,
            server_message_id,
            payload_fingerprint,
        };
        let frame = encode_complete(&complete, flags, self.authority_epoch, self.next_frame_lsn)
            .map_err(|error| JournalError::BadState(format!("encode complete: {error}")))?;
        self.append(&frame)?;
        if let Some(entry) = self.clients.get_mut(&client) {
            entry.flags |= flags;
        }
        self.stats.completed += 1;
        Ok(())
    }
}

impl Engine for Journal {
    fn admit(&mut self, request: AdmissionRequest) -> EngineResult<AdmitOutcome> {
        let (first, second) = canonical_scope(
            &request.project_id,
            request.kind,
            &request.sender_id,
            &request.destination_id,
        );
        let key = stream_key(&request.project_id, request.kind, &first, &second);
        let composite = (key, request.client_message_id);
        if let Some(existing) = self.clients.get(&composite) {
            if existing.fingerprint != request.payload_fingerprint {
                self.stats.conflicts += 1;
                return Err(EngineError::Conflict {
                    client_message_id: request.client_message_id,
                });
            }
            self.stats.duplicates += 1;
            return Ok(AdmitOutcome::Duplicate(Admission {
                admission_seq: existing.admission_seq,
                stream_seq: existing.stream_seq,
                server_message_id: existing.server_message_id,
                payload_fingerprint: existing.fingerprint,
                stream_key: StreamKey(existing.stream_key),
            }));
        }

        let stream_seq = *self.streams.entry(key).or_insert(1);
        let admission_seq = self.next_admission_seq;
        let server_message_id = server_uuid_v1(request.tick_100ns, admission_seq as u16);

        let admit = format::Admit {
            kind: request.kind,
            admission_seq,
            stream_seq,
            tick_100ns: request.tick_100ns,
            project_id: request.project_id,
            sender_id: request.sender_id,
            destination_id: request.destination_id,
            client_message_id: request.client_message_id,
            server_message_id,
            created_at_ms: format::created_at_ms_from_tick(request.tick_100ns)
                .map_err(|error| EngineError::Io(format!("tick: {error}")))?,
            received_at_ms: request.received_at_ms,
            payload_fingerprint: request.payload_fingerprint,
            auth_attest: Vec::new(),
            delivery_hint: 0,
            content: request.content,
        };
        let frame = encode_admit(&admit, self.authority_epoch, self.next_frame_lsn)
            .map_err(|error| EngineError::Io(format!("encode admit: {error}")))?;
        self.append(&frame)?;

        self.clients.insert(
            composite,
            Entry {
                stream_key: key,
                fingerprint: admit.payload_fingerprint,
                server_message_id,
                admission_seq,
                stream_seq,
                flags: 0,
            },
        );
        self.admissions.insert(admission_seq, composite);
        self.streams.insert(key, stream_seq + 1);
        self.next_admission_seq += 1;
        self.stats.admits += 1;

        Ok(AdmitOutcome::Accepted(Admission {
            admission_seq,
            stream_seq,
            server_message_id,
            payload_fingerprint: admit.payload_fingerprint,
            stream_key: StreamKey(key),
        }))
    }

    fn complete(
        &mut self,
        targets: &[(i64, [u8; 16], [u8; 32])],
        flags: u8,
    ) -> EngineResult<()> {
        for (admission_seq, server_message_id, fingerprint) in targets {
            self.apply_completion(*admission_seq, *server_message_id, *fingerprint, flags)?;
        }
        Ok(())
    }

    fn lookup_client(&self, stream_key: &[u8; 32], client_message_id: &[u8; 16]) -> Option<Lookup> {
        self.clients.get(&(*stream_key, *client_message_id)).map(|entry| Lookup {
            admission_seq: entry.admission_seq,
            stream_seq: entry.stream_seq,
            server_message_id: entry.server_message_id,
            payload_fingerprint: entry.fingerprint,
            flags: entry.flags,
        })
    }

    fn lookup_admission(&self, admission_seq: i64) -> Option<Lookup> {
        self.admissions
            .get(&admission_seq)
            .and_then(|client| self.clients.get(client))
            .map(|entry| Lookup {
                admission_seq: entry.admission_seq,
                stream_seq: entry.stream_seq,
                server_message_id: entry.server_message_id,
                payload_fingerprint: entry.fingerprint,
                flags: entry.flags,
            })
    }

    fn stats(&self) -> &EngineStats {
        &self.stats
    }

    fn recovery(&self) -> Option<&RecoveryReport> {
        Some(&self.recovery)
    }

    fn durable_frame_count(&self) -> u64 {
        self.stats.admits + self.stats.completed
    }

    fn data_bytes(&self) -> u64 {
        directory_bytes(&self.root)
    }

    fn flush(&mut self) -> EngineResult<()> {
        Ok(())
    }

    fn name(&self) -> &'static str {
        "custom-journal"
    }
}

fn list_segments(root: &Path) -> Result<Vec<PathBuf>, JournalError> {
    let mut segments = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|error| io_error("read dir", error))? {
        let entry = entry.map_err(|error| io_error("dir entry", error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("seg-") && name.ends_with(".wal") {
            segments.push(entry.path());
        }
    }
    Ok(segments)
}

fn segment_ordinal(path: &Path) -> Option<u64> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("seg-"))
        .and_then(|name| name.strip_suffix(".wal"))
        .and_then(|value| value.parse().ok())
}

fn create_segment(
    root: &Path,
    _config: &JournalConfig,
    ordinal: u64,
) -> Result<PathBuf, JournalError> {
    // Created empty. The caller that is about to append writes the 64-byte
    // header with the correct first_frame_lsn, so a crash between create and
    // header leaves a provably incomplete (zero/partial) segment, never a
    // segment with a wrong initial LSN.
    let path = root.join(format!("seg-{ordinal:08}.wal"));
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| io_error("create segment", error))?;
    Ok(path)
}

fn write_segment_header(file: &mut File, header: &SegmentHeader) -> Result<(), JournalError> {
    file.write_all(&header.encode())
        .map_err(|error| io_error("write segment header", error))
}

fn scan_segment(
    path: &Path,
    expected_epoch: u64,
    visit: &mut dyn FnMut(&Frame) -> Result<(), JournalError>,
) -> Result<SegmentScan, JournalError> {
    let mut file = File::open(path).map_err(|error| io_error("open segment for scan", error))?;
    let length = file
        .metadata()
        .map_err(|error| io_error("scan metadata", error))?
        .len();
    let mut scan = SegmentScan {
        frames: 0,
        admits: 0,
        completes: 0,
        safe_offset: 0,
        torn_suffix: None,
        last_lsn: 0,
    };

    if length == 0 {
        // Crash between creating the file and writing its header. Only the
        // final segment can legitimately be empty.
        scan.safe_offset = 0;
        scan.torn_suffix = Some(0);
        return Ok(scan);
    }
    if length < SEGMENT_HEADER_LEN as u64 {
        // A crash during segment creation can leave a partial header. It is a
        // provably incomplete prefix of the one write that creates a segment,
        // not interior corruption, so it is retained and the writer continues
        // in a new segment.
        scan.safe_offset = 0;
        scan.torn_suffix = Some(length);
        return Ok(scan);
    }

    let mut header_bytes = [0u8; SEGMENT_HEADER_LEN];
    file.read_exact(&mut header_bytes)
        .map_err(|error| io_error("read segment header", error))?;
    let header = SegmentHeader::decode(&header_bytes)
        .map_err(|error| JournalError::Corrupt(format!("segment header: {error}")))?;
    if header.authority_epoch != expected_epoch {
        return Err(JournalError::Corrupt(
            "segment authority epoch does not match configuration".into(),
        ));
    }
    scan.safe_offset = SEGMENT_HEADER_LEN as u64;
    let mut offset = SEGMENT_HEADER_LEN as u64;

    loop {
        let remaining = length - offset;
        if remaining == 0 {
            break;
        }
        if remaining < format::FRAME_HEADER_LEN as u64 {
            scan.torn_suffix = Some(remaining);
            break;
        }

        let mut frame_header = [0u8; format::FRAME_HEADER_LEN];
        file.read_exact(&mut frame_header)
            .map_err(|error| io_error("scan header", error))?;
        let decoded = decode_header(&frame_header).map_err(|error| {
            JournalError::Corrupt(format!(
                "header at offset {offset} in {}: {error}",
                path.display()
            ))
        })?;
        let total = format::FRAME_HEADER_LEN as u64
            + decoded.payload_len as u64
            + format::FRAME_TRAILER_LEN as u64;
        if offset + total > length {
            // The header is trusted (CRC passed) but the declared frame runs
            // past EOF: a provably incomplete write, not corruption.
            scan.torn_suffix = Some(length - offset);
            break;
        }

        let mut rest = vec![0u8; total as usize - format::FRAME_HEADER_LEN];
        file.read_exact(&mut rest)
            .map_err(|error| io_error("scan frame body", error))?;
        let mut whole = Vec::with_capacity(total as usize);
        whole.extend_from_slice(&frame_header);
        whole.extend_from_slice(&rest);
        let frame = decode_frame(&whole).map_err(|error| {
            JournalError::Corrupt(format!(
                "frame at offset {offset} in {}: {error}",
                path.display()
            ))
        })?;

        if scan.frames > 0 && frame.header.frame_lsn <= scan.last_lsn {
            return Err(JournalError::Corrupt(format!(
                "non-monotonic lsn at offset {offset}"
            )));
        }
        scan.last_lsn = frame.header.frame_lsn;
        match &frame.body {
            Body::Admit(_) => scan.admits += 1,
            Body::Complete(_) => scan.completes += 1,
        }
        visit(&frame)?;
        scan.frames += 1;
        offset += total;
        scan.safe_offset = offset;
    }

    Ok(scan)
}

fn directory_bytes(root: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                total += metadata.len();
            }
        }
    }
    total
}

/// Completes one logical write. `write_all` retries short writes and `EINTR`,
/// so an `Ok` means every byte reached the kernel; a `WriteZero` is a failed
/// append and latches the writer.
pub(crate) fn append_bytes(writer: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(bytes)
}

#[cfg(test)]
mod append_tests {
    use super::append_bytes;
    use std::io::{self, Write};

    struct ShortWriter {
        written: Vec<u8>,
        cap: usize,
    }

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let take = buf.len().min(self.cap);
            self.written.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ZeroWriter {
        written: usize,
        fail_after: usize,
    }

    impl Write for ZeroWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written >= self.fail_after {
                return Ok(0);
            }
            let take = buf.len().min(self.fail_after - self.written);
            self.written += take;
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn one_byte_cap_still_completes_the_whole_record() {
        let mut writer = ShortWriter { written: Vec::new(), cap: 1 };
        append_bytes(&mut writer, &[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(writer.written, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_zero_write_is_an_error_not_a_silent_short_append() {
        let mut writer = ZeroWriter { written: 0, fail_after: 3 };
        let error = append_bytes(&mut writer, &[1, 2, 3, 4, 5]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(writer.written, 3);
    }
}
