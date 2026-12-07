//! Prototype B: SQLite in WAL mode with `synchronous=NORMAL`.
//!
//! This is the incumbent comparator, configured exactly as the benchmark plan
//! permits: WAL + NORMAL (no per-commit fsync), one connection, one writer
//! thread. It is not weakened to favour the custom engine and it is not
//! strengthened to `FULL`, which would answer a different durability question.
//!
//! Logical equivalence with prototype A:
//! * one admission = one transaction covering identity lookup, duplicate
//!   check, dense stream counter, global admission counter and payload row;
//! * one completion = one transaction that verifies the binding and ORs the
//!   settle mask;
//! * duplicate returns the existing canonical coordinates, a different
//!   fingerprint for the same key is a typed conflict;
//! * recovery is SQLite's WAL replay plus a full scan of the message table.

use std::path::PathBuf;
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, params};

use crate::engine::{
    Admission, AdmissionRequest, AdmitOutcome, Engine, EngineError, EngineResult, EngineStats,
    Lookup, RecoveryReport, StreamKey,
};
use crate::format::{server_uuid_v1, COMPLETE_FLAG_MASK, KIND_DIRECT, KIND_ROOM};
use crate::workload::{canonical_scope, stream_key};

pub struct SqliteEngine {
    connection: Connection,
    path: PathBuf,
    stats: EngineStats,
    recovery: RecoveryReport,
}

impl SqliteEngine {
    pub fn open(path: &PathBuf) -> Result<Self, EngineError> {
        Self::open_with(path, None)
    }

    /// `autocheckpoint`: `None` keeps SQLite's default (1000 pages); `Some(0)`
    /// disables automatic checkpoints for a diagnostic run only. The matrix
    /// always uses the default; this knob exists to locate the latency
    /// bottleneck, not to select a winner after the fact.
    pub fn open_with(
        path: &PathBuf,
        autocheckpoint: Option<i64>,
    ) -> Result<Self, EngineError> {
        let started = Instant::now();
        let connection = Connection::open(path).map_err(|e| EngineError::Io(e.to_string()))?;

        let mode: String = connection
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(|e| EngineError::Io(e.to_string()))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(EngineError::Io(format!("journal_mode is {mode}, not WAL")));
        }
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| EngineError::Io(e.to_string()))?;
        connection
            .pragma_update(None, "temp_store", "MEMORY")
            .map_err(|e| EngineError::Io(e.to_string()))?;
        connection
            .pragma_update(None, "busy_timeout", 5_000)
            .map_err(|e| EngineError::Io(e.to_string()))?;
        if let Some(pages) = autocheckpoint {
            connection
                .pragma_update(None, "wal_autocheckpoint", pages)
                .map_err(|e| EngineError::Io(e.to_string()))?;
        }

        connection
            .execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS meta (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    next_admission INTEGER NOT NULL
                );
                INSERT OR IGNORE INTO meta (id, next_admission) VALUES (1, 1);
                CREATE TABLE IF NOT EXISTS streams (
                    stream_key BLOB PRIMARY KEY,
                    next_seq INTEGER NOT NULL
                ) WITHOUT ROWID;
                CREATE TABLE IF NOT EXISTS messages (
                    admission_seq INTEGER PRIMARY KEY,
                    stream_key BLOB NOT NULL,
                    stream_seq INTEGER NOT NULL,
                    client_message_id BLOB NOT NULL,
                    server_message_id BLOB NOT NULL,
                    payload_fingerprint BLOB NOT NULL,
                    content BLOB NOT NULL,
                    flags INTEGER NOT NULL DEFAULT 0,
                    UNIQUE (stream_key, client_message_id)
                );
                CREATE INDEX IF NOT EXISTS messages_by_client
                    ON messages (client_message_id);
                "#,
            )
            .map_err(|e| EngineError::Io(e.to_string()))?;

        // Force WAL recovery and a full table scan before the first admission,
        // so "time to fully replayed" is measured, not deferred to the first
        // read of each page.
        let (admits, completes, frames): (i64, i64, i64) = connection
            .query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN flags <> 0 THEN 1 ELSE 0 END), 0),
                        COUNT(*)
                 FROM messages",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| EngineError::Io(e.to_string()))?;

        let elapsed = started.elapsed();
        let recovery = RecoveryReport {
            segments: 0,
            frames: frames as u64 + completes as u64,
            admits: admits as u64,
            completes: completes as u64,
            duplicate_admits: 0,
            torn_tail_bytes: 0,
            safe_offset: data_bytes(path),
            elapsed_ns: elapsed.as_nanos(),
        };
        let stats = EngineStats {
            admits: admits as u64,
            completed: completes as u64,
            recovery: Some(recovery.clone()),
            ..EngineStats::default()
        };

        Ok(Self {
            connection,
            path: path.clone(),
            stats,
            recovery,
        })
    }

    fn scope_key(request: &AdmissionRequest) -> [u8; 32] {
        let (first, second) = canonical_scope(
            &request.project_id,
            request.kind,
            &request.sender_id,
            &request.destination_id,
        );
        stream_key(&request.project_id, request.kind, &first, &second)
    }
}

impl Engine for SqliteEngine {
    fn admit(&mut self, request: AdmissionRequest) -> EngineResult<AdmitOutcome> {
        if request.kind != KIND_DIRECT && request.kind != KIND_ROOM {
            return Err(EngineError::Io("invalid kind".into()));
        }
        let key = Self::scope_key(&request);
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| EngineError::Io(e.to_string()))?;

        let existing: Option<(i64, i64, Vec<u8>, Vec<u8>)> = transaction
            .query_row(
                "SELECT admission_seq, stream_seq, server_message_id, payload_fingerprint
                 FROM messages WHERE stream_key = ?1 AND client_message_id = ?2",
                params![&key[..], &request.client_message_id[..]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| EngineError::Io(e.to_string()))?;

        if let Some((admission_seq, stream_seq, server, fingerprint)) = existing {
            transaction
                .commit()
                .map_err(|e| EngineError::Io(e.to_string()))?;
            let mut server_message_id = [0u8; 16];
            server_message_id.copy_from_slice(&server);
            let mut stored_fingerprint = [0u8; 32];
            stored_fingerprint.copy_from_slice(&fingerprint);
            if stored_fingerprint != request.payload_fingerprint {
                self.stats.conflicts += 1;
                return Err(EngineError::Conflict {
                    client_message_id: request.client_message_id,
                });
            }
            self.stats.duplicates += 1;
            return Ok(AdmitOutcome::Duplicate(Admission {
                admission_seq,
                stream_seq,
                server_message_id,
                payload_fingerprint: stored_fingerprint,
                stream_key: StreamKey(key),
            }));
        }

        let next_stream: Option<i64> = transaction
            .query_row(
                "SELECT next_seq FROM streams WHERE stream_key = ?1",
                params![&key[..]],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| EngineError::Io(e.to_string()))?;
        let stream_seq = next_stream.unwrap_or(1);
        transaction
            .execute(
                "INSERT INTO streams (stream_key, next_seq) VALUES (?1, ?2)
                 ON CONFLICT(stream_key) DO UPDATE SET next_seq = ?2",
                params![&key[..], stream_seq + 1],
            )
            .map_err(|e| EngineError::Io(e.to_string()))?;

        let admission_seq: i64 = transaction
            .query_row("SELECT next_admission FROM meta WHERE id = 1", [], |row| {
                row.get(0)
            })
            .map_err(|e| EngineError::Io(e.to_string()))?;
        transaction
            .execute(
                "UPDATE meta SET next_admission = ?1 WHERE id = 1",
                params![admission_seq + 1],
            )
            .map_err(|e| EngineError::Io(e.to_string()))?;

        let server_message_id = server_uuid_v1(request.tick_100ns, admission_seq as u16);
        transaction
            .execute(
                "INSERT INTO messages
                    (admission_seq, stream_key, stream_seq, client_message_id,
                     server_message_id, payload_fingerprint, content, flags)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                params![
                    admission_seq,
                    &key[..],
                    stream_seq,
                    &request.client_message_id[..],
                    &server_message_id[..],
                    &request.payload_fingerprint[..],
                    &request.content,
                ],
            )
            .map_err(|e| EngineError::Io(e.to_string()))?;
        transaction
            .commit()
            .map_err(|e| EngineError::Io(e.to_string()))?;

        self.stats.admits += 1;
        Ok(AdmitOutcome::Accepted(Admission {
            admission_seq,
            stream_seq,
            server_message_id,
            payload_fingerprint: request.payload_fingerprint,
            stream_key: StreamKey(key),
        }))
    }

    fn complete(
        &mut self,
        targets: &[(i64, [u8; 16], [u8; 32])],
        flags: u8,
    ) -> EngineResult<()> {
        let flags = flags & COMPLETE_FLAG_MASK;
        for (admission_seq, server_message_id, fingerprint) in targets {
            let transaction = self
                .connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| EngineError::Io(e.to_string()))?;
            let binding: Option<(Vec<u8>, Vec<u8>)> = transaction
                .query_row(
                    "SELECT server_message_id, payload_fingerprint
                     FROM messages WHERE admission_seq = ?1",
                    params![admission_seq],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| EngineError::Io(e.to_string()))?;
            let Some((stored_server, stored_fingerprint)) = binding else {
                return Err(EngineError::UnknownCompletion {
                    admission_seq: *admission_seq,
                });
            };
            if stored_server != server_message_id || stored_fingerprint != fingerprint {
                return Err(EngineError::UnknownCompletion {
                    admission_seq: *admission_seq,
                });
            }
            transaction
                .execute(
                    "UPDATE messages SET flags = flags | ?2 WHERE admission_seq = ?1",
                    params![admission_seq, flags],
                )
                .map_err(|e| EngineError::Io(e.to_string()))?;
            transaction
                .commit()
                .map_err(|e| EngineError::Io(e.to_string()))?;
            self.stats.completed += 1;
        }
        Ok(())
    }

    fn lookup_client(&self, stream_key: &[u8; 32], client_message_id: &[u8; 16]) -> Option<Lookup> {
        self.connection
            .query_row(
                "SELECT admission_seq, stream_seq, server_message_id,
                        payload_fingerprint, flags
                 FROM messages WHERE stream_key = ?1 AND client_message_id = ?2",
                params![&stream_key[..], &client_message_id[..]],
                |row| {
                    let server: Vec<u8> = row.get(2)?;
                    let fingerprint: Vec<u8> = row.get(3)?;
                    let mut server_message_id = [0u8; 16];
                    server_message_id.copy_from_slice(&server);
                    let mut payload_fingerprint = [0u8; 32];
                    payload_fingerprint.copy_from_slice(&fingerprint);
                    Ok(Lookup {
                        admission_seq: row.get(0)?,
                        stream_seq: row.get(1)?,
                        server_message_id,
                        payload_fingerprint,
                        flags: row.get(4)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    fn lookup_admission(&self, admission_seq: i64) -> Option<Lookup> {
        self.connection
            .query_row(
                "SELECT admission_seq, stream_seq, server_message_id,
                        payload_fingerprint, flags
                 FROM messages WHERE admission_seq = ?1",
                params![admission_seq],
                |row| {
                    let server: Vec<u8> = row.get(2)?;
                    let fingerprint: Vec<u8> = row.get(3)?;
                    let mut server_message_id = [0u8; 16];
                    server_message_id.copy_from_slice(&server);
                    let mut payload_fingerprint = [0u8; 32];
                    payload_fingerprint.copy_from_slice(&fingerprint);
                    Ok(Lookup {
                        admission_seq: row.get(0)?,
                        stream_seq: row.get(1)?,
                        server_message_id,
                        payload_fingerprint,
                        flags: row.get(4)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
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
        data_bytes(&self.path)
    }

    fn flush(&mut self) -> EngineResult<()> {
        Ok(())
    }

    fn name(&self) -> &'static str {
        "sqlite-wal-normal"
    }
}

fn data_bytes(path: &PathBuf) -> u64 {
    let mut total = 0;
    for suffix in ["", "-wal", "-shm"] {
        let candidate = PathBuf::from(format!("{}{suffix}", path.display()));
        if let Ok(metadata) = std::fs::metadata(candidate) {
            total += metadata.len();
        }
    }
    total
}
