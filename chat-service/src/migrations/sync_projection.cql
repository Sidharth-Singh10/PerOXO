-- P2 sync projection store (SYNC_DESIGN.md section 6).
--
-- These tables are owned by the WAL publisher. They are written only from the
-- journal, never from an RPC or the live admission path. The projection rows
-- are immutable; the only mutable value is one published head per typed stream.
--
-- Dataset identity: the keyspace/table names below plus the Rust constants
-- STREAM_KEY_VERSION, BUCKET_ENCODING_VERSION and SEQUENCES_PER_BUCKET in
-- `sync_projection.rs` are part of the dataset. Changing any of them is a
-- dataset replacement, not a runtime tuning change.

CREATE TABLE IF NOT EXISTS affinity.conversation_sync (
    epoch bigint,
    project_id text,
    stream_kind tinyint,
    stream_key blob,
    bucket bigint,
    seq bigint,
    conversation_id text,
    message_id timeuuid,
    sender_id text,
    recipient_id text,
    message_text text,
    created_at timestamp,
    client_message_id uuid,
    PRIMARY KEY ((epoch, project_id, stream_kind, stream_key, bucket), seq)
) WITH CLUSTERING ORDER BY (seq ASC);

CREATE TABLE IF NOT EXISTS affinity.sync_state (
    epoch bigint,
    project_id text,
    stream_kind tinyint,
    stream_key blob,
    published_seq bigint,
    PRIMARY KEY ((epoch, project_id, stream_kind, stream_key))
);
