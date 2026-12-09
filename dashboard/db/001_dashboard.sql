-- Dashboard-owned schema for the Per Oxo project portal.
--
-- Apply once per environment, before the dashboard starts:
--
--   psql --set ON_ERROR_STOP=1 --file db/001_dashboard.sql
--
-- This file is intentionally additive and idempotent. It contains no DROP,
-- ALTER, or seed statements. The dashboard runtime never runs it.
--
-- `tenant_keys` is created only when the dashboard database is clean. Its
-- definition matches auth-service/migrations/001_tenant_keys.sql exactly so the
-- existing auth-service can read the same row. If that migration already ran in
-- this database, CREATE TABLE IF NOT EXISTS leaves it untouched.
--
-- Secrets are deliberately not stored in dashboard tables. `key_updated_at` is
-- dashboard-owned metadata only; the single plaintext key continues to live in
-- tenant_keys because the existing auth-service requires it.

BEGIN;

CREATE TABLE IF NOT EXISTS tenant_keys (
    project_id     TEXT NOT NULL,
    secret_api_key TEXT NOT NULL,
    CONSTRAINT tenant_keys_pkey PRIMARY KEY (project_id)
);

CREATE TABLE IF NOT EXISTS dashboard_accounts (
    id            UUID        NOT NULL,
    email         TEXT        NOT NULL,
    password_hash TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT dashboard_accounts_pkey PRIMARY KEY (id),
    CONSTRAINT dashboard_accounts_email_key UNIQUE (email),
    CONSTRAINT dashboard_accounts_email_len CHECK (char_length(email) BETWEEN 3 AND 254),
    CONSTRAINT dashboard_accounts_hash_len CHECK (char_length(password_hash) BETWEEN 16 AND 512)
);

CREATE TABLE IF NOT EXISTS dashboard_projects (
    id             TEXT        NOT NULL,
    account_id     UUID        NOT NULL,
    name           TEXT        NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    key_updated_at TIMESTAMPTZ,
    CONSTRAINT dashboard_projects_pkey PRIMARY KEY (id),
    CONSTRAINT dashboard_projects_account_fk
        FOREIGN KEY (account_id) REFERENCES dashboard_accounts (id) ON DELETE CASCADE,
    CONSTRAINT dashboard_projects_name_len CHECK (char_length(name) BETWEEN 1 AND 80)
);

CREATE INDEX IF NOT EXISTS dashboard_projects_account_created_idx
    ON dashboard_projects (account_id, created_at DESC);

CREATE TABLE IF NOT EXISTS dashboard_sessions (
    jti         TEXT        NOT NULL,
    account_id  UUID        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NOT NULL,
    revoked_at  TIMESTAMPTZ,
    CONSTRAINT dashboard_sessions_pkey PRIMARY KEY (jti),
    CONSTRAINT dashboard_sessions_account_fk
        FOREIGN KEY (account_id) REFERENCES dashboard_accounts (id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS dashboard_sessions_account_idx
    ON dashboard_sessions (account_id);

-- Coarse, fixed-window counters used before password hashing is attempted.
-- Bucket names contain only a prefix and a SHA-256 digest, never an email
-- address or IP address in plaintext.
CREATE TABLE IF NOT EXISTS dashboard_auth_attempts (
    bucket       TEXT        NOT NULL,
    window_start TIMESTAMPTZ NOT NULL,
    count        INTEGER     NOT NULL,
    CONSTRAINT dashboard_auth_attempts_pkey PRIMARY KEY (bucket, window_start),
    CONSTRAINT dashboard_auth_attempts_count_check CHECK (count > 0),
    CONSTRAINT dashboard_auth_attempts_bucket_len CHECK (char_length(bucket) <= 200)
);

CREATE INDEX IF NOT EXISTS dashboard_auth_attempts_window_idx
    ON dashboard_auth_attempts (window_start);

-- Required runtime privileges (grant to the dedicated dashboard role only; do
-- not use a superuser or the auth-service owner). Column lists match the exact
-- statements under dashboard/lib and dashboard/app/api:
--
--   GRANT SELECT (id, email, password_hash),
--         INSERT (id, email, password_hash)
--     ON dashboard_accounts TO <dashboard_role>;
--
--   GRANT SELECT (id, account_id, name, created_at, key_updated_at),
--         INSERT (id, account_id, name),
--         UPDATE (key_updated_at)
--     ON dashboard_projects TO <dashboard_role>;
--
--   GRANT SELECT (jti, account_id, expires_at, revoked_at),
--         INSERT (jti, account_id, expires_at),
--         UPDATE (revoked_at)
--     ON dashboard_sessions TO <dashboard_role>;
--
--   GRANT SELECT (bucket, window_start, count),
--         INSERT (bucket, window_start, count),
--         UPDATE (count),
--         DELETE
--     ON dashboard_auth_attempts TO <dashboard_role>;
--
-- Key issue/rotate/revoke and hasKey need the secret-bearing tenant_keys table.
-- The dashboard never reads an existing secret; it only inserts, replaces, or
-- deletes the row for a project it owns:
--
--   GRANT SELECT (project_id),
--         INSERT (project_id, secret_api_key),
--         UPDATE (secret_api_key)
--     ON tenant_keys TO <dashboard_role>;
--   GRANT DELETE ON tenant_keys TO <dashboard_role>;

COMMIT;
