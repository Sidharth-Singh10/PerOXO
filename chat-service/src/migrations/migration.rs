use std::error::Error;
use std::sync::Arc;

use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::statement::Consistency;

pub struct DatabaseMigrations {
    session: Arc<Session>,
}

impl DatabaseMigrations {
    pub async fn new(node: &str) -> Result<Self, Box<dyn Error>> {
        let profile = ExecutionProfile::builder()
            .consistency(Consistency::One)
            .build();

        let session: Session = SessionBuilder::new()
            .known_node(node)
            .default_execution_profile_handle(profile.into_handle())
            .build()
            .await?;

        Ok(Self {
            session: Arc::new(session),
        })
    }

    pub async fn run_migrations(&self) -> Result<(), Box<dyn Error>> {
        println!("Starting database migrations...");

        self.create_keyspace().await?;

        self.use_keyspace().await?;

        self.create_tables().await?;

        println!("Database migrations completed successfully!");
        Ok(())
    }

    async fn create_keyspace(&self) -> Result<(), Box<dyn Error>> {
        // Replication factor defaults to 3 for durability; single-node dev
        // clusters should set SCYLLA_REPLICATION_FACTOR=1. Note this only
        // affects new keyspaces — ALTER is needed to change an existing one.
        let replication_factor = std::env::var("SCYLLA_REPLICATION_FACTOR")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(3);

        let query = format!(
            "CREATE KEYSPACE IF NOT EXISTS affinity \
             WITH REPLICATION = {{ 'class': 'SimpleStrategy', 'replication_factor': {} }}",
            replication_factor
        );

        println!("Creating keyspace 'affinity'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Keyspace 'affinity' created successfully");
        Ok(())
    }

    async fn use_keyspace(&self) -> Result<(), Box<dyn Error>> {
        let query = "USE affinity";

        println!("Switching to keyspace 'affinity'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Now using keyspace 'affinity'");
        Ok(())
    }

    async fn create_tables(&self) -> Result<(), Box<dyn Error>> {
        self.create_projects_table().await?;
        self.create_direct_messages_table().await?;
        self.create_user_conversations_table().await?;
        self.add_last_message_id_column().await?;
        self.create_dm_lookup_table().await?;
        self.create_conversation_members_table().await?;
        self.create_room_messages_table().await?;
        self.create_project_rooms_table().await?;
        self.add_last_activity_id_column().await?;
        self.add_client_message_id_columns().await?;
        self.create_conversation_read_state_table().await?;
        self.create_message_identity_table().await?;

        Ok(())
    }

    /// Message identity claims: one immutable row per exact scope tuple.
    ///
    /// The key is the explicit scope (project, sender, kind, destination,
    /// client id), not a hash of it, so two different scopes can never collide.
    /// The row stores only the canonical identity and a SHA-256 of the payload;
    /// the payload itself is never journaled.
    ///
    /// Retention: there is deliberately no TTL. Expiring an identity while a
    /// client can still retry against it would turn a duplicate into a new
    /// message. Retention/GC is a separate, explicit decision.
    async fn create_message_identity_table(&self) -> Result<(), Box<dyn Error>> {
        let query = r#"
            CREATE TABLE IF NOT EXISTS message_identity (
                project_id text,
                sender_id text,
                kind tinyint,
                destination_id text,
                client_message_id uuid,
                message_id timeuuid,
                created_at timestamp,
                payload_fingerprint blob,
                PRIMARY KEY ((project_id, sender_id, kind, destination_id, client_message_id))
            )
        "#;

        println!("Creating table 'message_identity'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'message_identity' created successfully");
        Ok(())
    }

    /// Durable read receipts for one-to-one conversations.
    ///
    /// One row per `(conversation, reader)` rather than a flag on every
    /// message: the value is the newest message the reader confirmed as seen,
    /// so a read receipt is a cursor that only moves forward. Writes carry a
    /// timestamp derived from the message's timeuuid (see `queries.rs`), which
    /// makes an older receipt lose to a newer one under Scylla's last-write-
    /// wins rule without a read-modify-write round trip.
    async fn create_conversation_read_state_table(&self) -> Result<(), Box<dyn Error>> {
        let query = r#"
            CREATE TABLE IF NOT EXISTS conversation_read_state (
                project_id text,
                conversation_id text,
                reader_id text,
                through_message_id timeuuid,
                through_timestamp timestamp,
                updated_at timestamp,
                PRIMARY KEY ((project_id, conversation_id), reader_id)
            )
        "#;

        println!("Creating table 'conversation_read_state'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'conversation_read_state' created successfully");
        Ok(())
    }

    /// Membership index for DMs.
    ///
    /// `dm_lookup` is keyed by `(project_id, user_id_1, user_id_2)`, so it can
    /// answer "what is the conversation for this pair" but not "is this caller
    /// a participant of this conversation". The read path needs the latter to
    /// stop one tenant member from reading another pair's history with a
    /// guessed conversation id, so membership is materialized here.
    async fn create_conversation_members_table(&self) -> Result<(), Box<dyn Error>> {
        let query = r#"
            CREATE TABLE IF NOT EXISTS conversation_members (
                project_id text,
                conversation_id text,
                user_id text,
                PRIMARY KEY ((project_id, conversation_id), user_id)
            )
        "#;

        println!("Creating table 'conversation_members'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'conversation_members' created successfully");
        Ok(())
    }

    async fn create_projects_table(&self) -> Result<(), Box<dyn Error>> {
        let query = r#"
            CREATE TABLE IF NOT EXISTS projects (
                project_id text PRIMARY KEY,
                name text,
                created_at timestamp
            )
        "#;

        println!("Creating table 'projects'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'projects' created successfully");
        Ok(())
    }

    async fn create_direct_messages_table(&self) -> Result<(), Box<dyn Error>> {
        // Partition key: (project_id, conversation_id)
        // Clustering key: message_id (timeuuid)
        let query = r#"
            CREATE TABLE IF NOT EXISTS direct_messages (
                project_id text,
                conversation_id text,
                message_id timeuuid,
                sender_id text,
                recipient_id text,
                message_text text,
                created_at timestamp,
                PRIMARY KEY ((project_id, conversation_id), message_id)
            ) WITH CLUSTERING ORDER BY (message_id ASC)
        "#;

        println!("Creating table 'direct_messages'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'direct_messages' created successfully");
        Ok(())
    }

    async fn create_user_conversations_table(&self) -> Result<(), Box<dyn Error>> {
        // Partition key: (project_id, user_id)
        // Clustering key: conversation_id
        let query = r#"
            CREATE TABLE IF NOT EXISTS user_conversations (
                project_id text,
                user_id text,
                conversation_id text,
                last_message timestamp,
                PRIMARY KEY ((project_id, user_id), conversation_id)
            )
        "#;

        println!("Creating table 'user_conversations'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'user_conversations' created successfully");
        Ok(())
    }

    /// Adds the nullable `client_message_id` cell to both message tables.
    ///
    /// The claim key that produced a row is stored alongside it so a client can
    /// reconcile a pending local send with the stored message. Like the
    /// ordering cells above, this is a **new nullable column**: existing rows
    /// have no cell and read back as `NULL`/absent, and no data rewrite or
    /// backfill is required or possible.
    ///
    /// The column is not part of any key, so adding it cannot reorder rows or
    /// change a query plan that matters. Both `ALTER`s go through the same
    /// guarded helper as the ordering columns: catalog check, concurrent-ADD
    /// loser accepted only on an exact type match, then schema agreement.
    async fn add_client_message_id_columns(&self) -> Result<(), Box<dyn Error>> {
        self.add_uuid_column("direct_messages", "client_message_id")
            .await?;
        self.add_uuid_column("room_messages", "client_message_id")
            .await
    }

    /// Adds the versioned `user_conversations.last_message_id` cell.
    ///
    /// This must be a new column rather than a change of scheme on
    /// `last_message`. A newly added column has no pre-existing cell, so its
    /// first write can never lose to the coordinator timestamp an older write
    /// left behind; `last_message` is frozen and only read (see `queries.rs`).
    ///
    /// Cutover is single-version: stop, drain, start. This version no longer
    /// writes `last_message`, so a reader from an older version sees `NULL`
    /// for rows created after the cutover. That is accepted, not papered over
    /// with dual writes: dual writing would restore the regression this whole
    /// change removes.
    async fn add_last_message_id_column(&self) -> Result<(), Box<dyn Error>> {
        self.add_timeuuid_column("user_conversations", "last_message_id")
            .await
    }

    /// Adds the versioned `project_rooms.last_activity_id` cell.
    ///
    /// Same reasoning as `last_message_id`: the legacy `last_activity` was
    /// written with coordinator timestamps, so a delayed room message could
    /// move it backwards. `last_activity` is frozen and this fresh cell is the
    /// only one written from now on.
    async fn add_last_activity_id_column(&self) -> Result<(), Box<dyn Error>> {
        self.add_timeuuid_column("project_rooms", "last_activity_id")
            .await
    }

    /// Idempotently adds a `timeuuid` column (an ordering cell) to an existing
    /// table. See [`Self::add_column`] for the guarded-ADD mechanism.
    async fn add_timeuuid_column(&self, table: &str, column: &str) -> Result<(), Box<dyn Error>> {
        self.add_column(table, column, "timeuuid").await
    }

    /// Idempotently adds a nullable `uuid` column (not a key, not a `timeuuid`).
    async fn add_uuid_column(&self, table: &str, column: &str) -> Result<(), Box<dyn Error>> {
        self.add_column(table, column, "uuid").await
    }

    /// Idempotently adds a column of `column_type` to an existing table.
    ///
    /// CQL's `ALTER TABLE ... ADD` has no `IF NOT EXISTS`, so the catalog is
    /// inspected first. If a concurrent migration wins the race, the error is
    /// swallowed **only** when a re-query proves the column now exists with the
    /// exact type this code expects; any other failure propagates. Schema
    /// agreement is awaited after the change.
    async fn add_column(
        &self,
        table: &str,
        column: &str,
        column_type: &str,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(existing_type) = self.column_type(table, column).await? {
            if existing_type != column_type {
                return Err(format!(
                    "{table}.{column} exists with type '{existing_type}', expected '{column_type}'"
                )
                .into());
            }

            println!("Column '{table}.{column}' already present");
            return Ok(());
        }

        println!("Adding column '{table}.{column}'...");
        // Identifiers and types are compile-time constants, never caller input.
        let alter = format!("ALTER TABLE affinity.{table} ADD {column} {column_type}");

        match self.session.query_unpaged(alter, &[]).await {
            Ok(_) => {
                println!("Column '{table}.{column}' added");
            }
            Err(alter_error) => {
                // Two instances booting together: one ADD wins, the other is
                // rejected. Accept it only if the column really is there with
                // the expected type.
                match self.column_type(table, column).await? {
                    Some(existing_type) if existing_type == column_type => {
                        println!("Column '{table}.{column}' was added concurrently");
                    }
                    _ => return Err(alter_error.into()),
                }
            }
        }

        // DDL is only safe to use once every node agrees on the schema.
        self.session.await_schema_agreement().await?;
        Ok(())
    }

    /// Returns the catalog type of `table.column`, when the column exists.
    async fn column_type(
        &self,
        table: &str,
        column: &str,
    ) -> Result<Option<String>, Box<dyn Error>> {
        let existing = self
            .session
            .query_unpaged(
                "SELECT type FROM system_schema.columns \
                 WHERE keyspace_name = 'affinity' \
                 AND table_name = ? \
                 AND column_name = ?",
                (table, column),
            )
            .await?;

        let rows_result = existing.into_rows_result()?;
        let mut rows = rows_result.rows::<(String,)>()?;

        match rows.next() {
            Some(row) => Ok(Some(row?.0)),
            None => Ok(None),
        }
    }

    async fn create_dm_lookup_table(&self) -> Result<(), Box<dyn Error>> {
        let query = r#"
            CREATE TABLE IF NOT EXISTS dm_lookup (
                project_id text,
                user_id_1 text,
                user_id_2 text,
                conversation_id text,
                created_at timestamp,
                PRIMARY KEY ((project_id, user_id_1, user_id_2))
            )
        "#;

        println!("Creating table 'dm_lookup'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'dm_lookup' created successfully");
        Ok(())
    }

    async fn create_room_messages_table(&self) -> Result<(), Box<dyn Error>> {
        // Partition key: (project_id, room_id)
        // Clustering key: message_id (timeuuid)
        let query = r#"
            CREATE TABLE IF NOT EXISTS room_messages (
                project_id text,
                room_id text,
                message_id timeuuid,
                sender_id text,
                content text,
                created_at timestamp,
                PRIMARY KEY ((project_id, room_id), message_id)
            ) WITH CLUSTERING ORDER BY (message_id ASC)
        "#;

        println!("Creating table 'room_messages'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'room_messages' created successfully");
        Ok(())
    }

    async fn create_project_rooms_table(&self) -> Result<(), Box<dyn Error>> {
        // Partition key: (project_id)
        // Clustering key: room_id
        let query = r#"
            CREATE TABLE IF NOT EXISTS project_rooms (
                project_id text,
                room_id text,
                last_activity timestamp,
                PRIMARY KEY ((project_id), room_id)
            ) WITH CLUSTERING ORDER BY (room_id ASC)
        "#;

        println!("Creating table 'project_rooms'...");
        let prepared = self.session.prepare(query).await?;
        self.session.execute_unpaged(&prepared, &[]).await?;
        println!("Table 'project_rooms' created successfully");
        Ok(())
    }

    /// One-off backfill of `conversation_members` from the existing
    /// `dm_lookup` rows.
    ///
    /// Enabled with `BACKFILL_CONVERSATION_MEMBERS=1` on startup. It is
    /// idempotent: inserting an existing `(project_id, conversation_id,
    /// user_id)` row is a no-op upsert. Run it once after deploying the
    /// membership checks, before enabling them for existing deployments, so
    /// that conversations created before the index existed stay readable by
    /// their participants.
    pub async fn backfill_conversation_members(&self) -> Result<(), Box<dyn Error>> {
        println!("Backfilling 'conversation_members' from 'dm_lookup'...");

        let rows = self
            .session
            .query_unpaged(
                "SELECT project_id, user_id_1, user_id_2, conversation_id FROM affinity.dm_lookup",
                &[],
            )
            .await?;

        let rows_result = rows.into_rows_result()?;
        let typed_rows = rows_result.rows::<(String, String, String, Option<String>)>()?;

        let insert = self
            .session
            .prepare(
                "INSERT INTO affinity.conversation_members \
                 (project_id, conversation_id, user_id) VALUES (?, ?, ?)",
            )
            .await?;

        let mut pairs = 0u64;
        for row in typed_rows {
            let (project_id, user_id_1, user_id_2, conversation_id) = row?;

            let Some(conversation_id) = conversation_id else {
                continue;
            };

            for user_id in [&user_id_1, &user_id_2] {
                self.session
                    .execute_unpaged(&insert, (&project_id, &conversation_id, user_id))
                    .await?;
            }
            pairs += 1;
        }

        println!("Backfilled membership for {pairs} conversation pairs");
        Ok(())
    }
}

pub async fn run_database_migrations(node: &str) -> Result<Arc<Session>, Box<dyn Error>> {
    let migrations = DatabaseMigrations::new(node).await?;

    // 2. Run the migrations
    migrations.run_migrations().await?;

    if std::env::var("BACKFILL_CONVERSATION_MEMBERS")
        .ok()
        .as_deref()
        == Some("1")
    {
        migrations.backfill_conversation_members().await?;
    }

    println!("Initializing application session with keyspace 'affinity'...");

    let app_session = SessionBuilder::new()
        .known_node(node)
        .use_keyspace("affinity", true)
        .build()
        .await?;

    Ok(Arc::new(app_session))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires SCYLLA_TEST_HOST to name a disposable Scylla node (no default)"]
    async fn test_migrations() {
        // No default: 9042 and 19042 belong to other sessions.
        let host = std::env::var("SCYLLA_TEST_HOST").expect(
            "SCYLLA_TEST_HOST must name the disposable test node (e.g. 127.0.0.1:19043); \
             this test has no default so a shared cluster can never be touched",
        );

        let result = run_database_migrations(&host).await;

        if let Err(e) = &result {
            eprintln!("Migration failed: {:?}", e);
        }

        assert!(result.is_ok());
    }
}
