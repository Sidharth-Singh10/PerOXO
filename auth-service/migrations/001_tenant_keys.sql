-- Tenant API credentials for auth-service.
--
-- Consumed by auth-service/src/db.rs:
--   INSERT INTO tenant_keys (project_id, secret_api_key) VALUES ($1, $2)
--   SELECT project_id, secret_api_key FROM tenant_keys WHERE project_id = $1
--
-- project_id is generated as `peroxo_pj_<nanoid>` (auth-service/src/tenant.rs)
-- and secret_api_key as `peroxo_<40 alphanumeric chars>`. Both are plain TEXT:
-- the application bounds inbound ids to 128 bytes and does not require a
-- fixed width or collation-sensitive comparison.
--
-- The primary key is the unique key behind the existing project_id lookup and
-- any INSERT ... ON CONFLICT (project_id) use. PostgreSQL names it
-- tenant_keys_pkey by default; it is named explicitly here for clarity.
--
-- This file is meant to be mounted in the Postgres init directory
-- (/docker-entrypoint-initdb.d/) so it runs once when the data volume is first
-- initialized. CREATE TABLE IF NOT EXISTS makes a manual re-run harmless and
-- avoids destructive DDL. It contains no seed rows.

CREATE TABLE IF NOT EXISTS tenant_keys (
    project_id     TEXT NOT NULL,
    secret_api_key TEXT NOT NULL,
    CONSTRAINT tenant_keys_pkey PRIMARY KEY (project_id)
);
