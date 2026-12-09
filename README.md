# PerOXO Server

PerOXO is an actor-based Rust WebSocket gateway for direct messages and rooms. Tokio and Axum carry the public socket; mutable presence and routing state stay inside actors with bounded mailboxes instead of a shared connection registry.

The default VPS stack now treats a **local SQLite journal** as the admission authority for **one explicitly configured project**. `chat-service` remains the asynchronous mirror, durable business-write and contiguous catch-up projection over ScyllaDB. `auth-service` keeps tenant data in PostgreSQL and short-lived tokens and rate-limit counters in Redis.

> **Status:** compiled MVP and packaging. Images were not built locally, pushed, or deployed, and no end-to-end run was performed. Phase D performance/crash acceptance, historical activation, production security review, and an SLA are not complete. Read the limits below before treating this as a production design.

## Architecture

[![PerOXO SQLite-default architecture](docs/peroxo/architecture-sqlite.png)](docs/peroxo/architecture-sqlite.svg)

The new diagram is also available as [SVG source](docs/peroxo/architecture-sqlite.svg). The earlier Scylla-first diagram is retained at [docs/peroxo/architecture.png](docs/peroxo/architecture.png) for history.

### Synchronous local path

1. A client obtains a user token from `auth-service`, then opens an authenticated WebSocket at `/ws`. The gateway verifies the token and derives `project_id` and `user_id` from it.
2. `ConnectionManager` starts one `UserSession` actor. For the configured project, `UserSession` sends the DIRECT or ROOM admission to the local journal before any live routing; `MessageRouter` and `RoomActor` handle the post-commit live fan-out.
3. The admission goes to the dedicated blocking SQLite writer through a bounded queue. The writer owns the dedicated writer connection and the canonical journal row; the checkpoint worker uses its separate connection.
4. After the local `COMMIT`, the gateway may fan the message out live and, for a client that negotiated `wal_events_v1`, emit an additive `LocallyAccepted`. `LocallyAccepted` means the full record reached the local journal; mirror, business persistence, publication and delivery may still be outstanding.
5. The legacy `MessageAck` still follows. It reports `Persisted` only after the exact journal row reaches state 2 (persisted) or 3 (published).

### Asynchronous persistence and readback

1. An independent redrive worker pages unsettled journal rows with bounded pass, row, RPC and journal deadlines. It never holds a SQLite transaction across an await.
2. It proves the exact canonical identity through `MirrorClaimIdentity` against the verify-only `chat-service` authority, which uses ScyllaDB LWT. A different stored identity is a hard conflict; it is never overwritten or remapped.
3. The existing `WriteDM` / `WriteRoomMessage` business write runs, then the worker marks the exact admission binding persisted.
4. Persisted DIRECT and ROOM rows are published one exact row at a time through `PublishDirectSync` / `PublishRoomSync` into the contiguous projection, with a conditional published head and authoritative read-back.
5. `DirectSyncV1` and `RoomSyncV1` cursor reads then serve catch-up from the chat-service projection, not directly from the journal. A failed publication keeps the exact state-2 row and payload locally; it is not a lost-history or remote-repair guarantee.
6. Room catch-up checks **current live open-channel membership** before reading. There is no durable room ACL, so an offline member may be denied even with a valid room id.

### One authority, explicit fallback

The default stack enrols one project and one dedicated mirror credential. Requests for other projects are not silently migrated to the local journal; they keep the existing legacy path. The default gateway and chat-service must agree on the exact project and credential, or startup/catch-up fails closed.

The legacy synchronous Scylla LWT claim path is still available only as an explicit opt-in: `PER_OXO_LOCAL_AUTHORITY=disabled` with an explicitly blank `PER_OXO_SQLITE_PROJECT`. Do not run both authorities for one project, and do not disable the local authority while journal rows are still pending.

## Services and data

| Component | Responsibility | Exposure | Store |
|---|---|---|---|
| `per-oxo` | WebSocket gateway, actors, local admission, redrive | Host `127.0.0.1:4001` by default (`/ws`, `/conversations`), public only via TLS proxy; `:9100` internal metrics | Local SQLite WAL journal |
| `auth-service` | Tenant/user tokens, Google tenant sign-in, rate limits | Host `127.0.0.1:3004` HTTP by default, public only via TLS proxy; `:50053` gRPC internal | PostgreSQL, Redis |
| `chat-service` | Verify-only mirror, business writes, sync projection and reads | `:50052` gRPC, internal only | ScyllaDB |
| `user-service` | Standalone user-matching service | Not part of the chat Compose stack | PostgreSQL |
| Prometheus / Grafana | Metrics scrape and dashboards (source-build Compose only) | `127.0.0.1:9090` / `127.0.0.1:9091` | Their own volumes |

Every internal gRPC call presents `GRPC_SHARED_SECRET`. The mirror and sync authority operations additionally require the dedicated `x-authority-credential` derived from `PER_OXO_SQLITE_AUTHORITY_SECRET`; the generic service secret is not a substitute. Health probes remain unauthenticated.

Read receipts are unchanged and remain on the chat-service/ScyllaDB path; this SQLite admission change does not move them into the journal. See [docs/READ_RECEIPTS.md](docs/READ_RECEIPTS.md).

## Configuration

Copy the root template and keep the real file out of Git:

```bash
cp .env.example .env
```

Required values in `.env`:

| Key | Meaning |
|---|---|
| `PER_OXO_SQLITE_PROJECT` | The actual auth tenant id (`peroxo_pj_...`). Never a placeholder. |
| `PER_OXO_SQLITE_AUTHORITY_SECRET` | Dedicated gateway/chat-service mirror credential. Not the tenant `secret_api_key` and not `GRPC_SHARED_SECRET`. |
| `PER_OXO_SQLITE_AUTHORITY_ID` | Fresh 32-hex journal authority id: `openssl rand -hex 16`. Not all zero. |
| `PER_OXO_SQLITE_EPOCH` | Positive dataset epoch; default `1`. Must match the journal for its lifetime. |
| `GRPC_SHARED_SECRET` | Existing internal gRPC bearer secret. |
| `REDIS_PASSWORD` | Redis AUTH password. |
| `POSTGRES_PASSWORD` | Compose-managed PostgreSQL password; use URL-safe output because it is interpolated into `DATABASE_URL`. |
| `GRAFANA_ADMIN_PASSWORD` | Grafana admin password for the source-build file. |

Compose maps the single project value to the gateway project, the gateway mirror project and the chat-service mirror enrolment. It maps the authority secret to both sides of the mirror. Do not set the native `PER_OXO_LOCAL_AUTHORITY_*`/`CHAT_MIRROR_AUTHORITY_*` names separately when using Compose.

Optional overrides include `PER_OXO_AUTH_DATABASE_URL` for an explicit external auth PostgreSQL, `PER_OXO_BIND_ADDR` (default `127.0.0.1`), `PER_OXO_LOCAL_IMAGE` for the source build, and `PER_OXO_IMAGE_TAG` for the prebuilt files.

`GOOGLE_CLIENT_ID` and `ALLOWED_ORIGINS` intentionally stay in the optional `auth-service/.env`, so a blank Compose value cannot override an existing valid value. Without that file, `auth-service` still starts, but `/generate-tenant` rejects requests until a Google client id is configured. A stale `DATABASE_URL` in `auth-service/.env` is not silently reused; set `PER_OXO_AUTH_DATABASE_URL` to choose an external database.

Generate the deployment secrets once and record them with the volume:

```bash
openssl rand -hex 32   # GRPC_SHARED_SECRET, REDIS_PASSWORD, mirror secret
openssl rand -hex 24   # POSTGRES_PASSWORD (URL-safe)
openssl rand -hex 16   # PER_OXO_SQLITE_AUTHORITY_ID (32 hex characters)
```

## First run: default VPS stack

Start the auth database and service before initializing the journal. The SQLite project and authority ID may stay blank for this first step; both are required for gateway startup.

### 1. Start auth and its dependencies

```bash
docker compose up -d postgres redis auth-service
docker compose ps
curl -fsS http://127.0.0.1:3004/health
```

The bundled PostgreSQL is the default. Its `tenant_keys` table is created when the `postgres_data` volume is first initialized. If the volume already existed, apply the migration manually:

```bash
docker compose exec -T postgres psql -U per_oxo -d per_oxo \
  < auth-service/migrations/001_tenant_keys.sql
```

### 2. Choose the one real tenant

For a brand-new deployment, use the [dashboard](dashboard/README.md) against the same PostgreSQL database to create a project and issue its API key. The dashboard uses email and password. Alternatively, the existing auth endpoint creates a tenant using a Google ID token whose audience matches `GOOGLE_CLIENT_ID`:

```bash
curl -fsS http://127.0.0.1:3004/generate-tenant \
  -H "Authorization: Bearer ${GOOGLE_ID_TOKEN}"
```

Use the project ID as `PER_OXO_SQLITE_PROJECT`. Keep the project API key on your application server for token exchange; use a separate secret for the SQLite authority.

For an established deployment, list the registered projects before choosing a tenant:

```bash
docker compose exec -T postgres psql -U per_oxo -d per_oxo \
  -c 'SELECT project_id FROM tenant_keys ORDER BY project_id;'
```

An existing project with message history must stay on the legacy path; historical activation is not supported.

### 3. Set the real project and authority values

Edit `.env` with the actual tenant and a fresh authority id:

```dotenv
PER_OXO_SQLITE_PROJECT=peroxo_pj_...
PER_OXO_SQLITE_AUTHORITY_ID=<fresh 32-hex value>
PER_OXO_SQLITE_AUTHORITY_SECRET=<dedicated 32-byte secret as hex>
PER_OXO_SQLITE_EPOCH=1
```

The authority id and epoch are written into the journal. Changing either after initialization makes startup fail with an authority or dataset mismatch. The project must be identical everywhere; Compose derives the gateway and chat-service values from this one key.

### 4. Initialize the journal exactly once

```bash
docker compose --profile init run --rm per-oxo-init
```

`per-oxo-init` runs `journal_admin initialize` against `/var/lib/per-oxo/journal.db` in a network-disabled, read-only, one-shot container. It refuses an existing journal and its SQLite sidecars. `docker compose up` never creates or reinitializes the journal.

The initializer does not read `PER_OXO_SQLITE_PROJECT`; it will accept a blank project. Set the real tenant before starting the gateway, or the gateway fails closed. A blank `PER_OXO_SQLITE_AUTHORITY_ID` is rejected. Never initialize with a temporary or placeholder authority id.

### 5. Start the stack

```bash
docker compose up -d
docker compose ps
docker compose logs --tail=100 per-oxo chat-service auth-service
```

A healthy `per-oxo` logs the mirror-authority readiness path and then opens the existing journal. It has no HTTP health endpoint; its readiness signal is the authenticated `CheckMirrorAuthority` probe followed by the journal open. Both default Compose files use `restart: unless-stopped`, so a misconfigured gateway can restart-loop instead of looking merely slow. Read `docker compose logs per-oxo` and fix the configuration; do not delete the volume to "reset" it.

Gateway and auth host ports bind to `127.0.0.1` by default and are not public. Publish them only through a TLS-terminating reverse proxy, or deliberately change `PER_OXO_BIND_ADDR` for a trusted private interface. From the Docker host:

- Gateway: `http://127.0.0.1:4001` (`/ws`, `/conversations`)
- Auth API: `http://127.0.0.1:3004` (`/health`, `/generate-tenant`, `/generate-user-token`, `/verify-user-token`)
- Prometheus: `http://127.0.0.1:9090`
- Grafana: `http://127.0.0.1:9091`

For the prebuilt-image variant, use the same order with `-f docker-compose_prebuilt.yaml` and a full shared Git SHA:

```bash
export PER_OXO_IMAGE_TAG="<full-git-sha>"
docker compose -f docker-compose_prebuilt.yaml --profile init run --rm per-oxo-init
docker compose -f docker-compose_prebuilt.yaml up -d
```

The prebuilt file has no Prometheus or Grafana. Without `PER_OXO_IMAGE_TAG`, its gateway, chat-service and auth-service tags are not guaranteed to be the same commit.

## Native and legacy modes

Native `cargo run` does not use the Compose keys. Set the native `PER_OXO_LOCAL_AUTHORITY_*` values from [peroxo/.env.example](peroxo/.env.example), initialize an existing absolute-path journal with `journal_admin initialize`, and give `chat-service` the matching `CHAT_MIRROR_AUTHORITY_PROJECT` / `CHAT_MIRROR_AUTHORITY_SECRET`.

The only supported legacy fallback is an explicit matched disable:

```dotenv
PER_OXO_LOCAL_AUTHORITY=disabled
PER_OXO_SQLITE_PROJECT=
```

The blank project is deliberate: it also removes the chat-service mirror enrolment. For a native run, unset both `CHAT_MIRROR_AUTHORITY_PROJECT` and `CHAT_MIRROR_AUTHORITY_SECRET` for chat-service. A gateway that is disabled while chat-service remains enrolled, or a local gateway with an unset mirror, fails closed rather than choosing a fallback. Do not demote a project while accepted journal rows are pending.

## Operations and limits

- **One host, one writer.** Do not scale `per-oxo`, and never mount `journal_data` into a second writer. There is no distributed lock, replica, automated demotion or cutover for pending rows.
- **Fail closed.** A missing journal, authority-id mismatch, epoch mismatch, schema mismatch, blank project, or blank authority id stops startup. `journal_data` is a named volume; `docker compose down` keeps it, while `down -v` or `docker volume rm` destroys it.
- **Backups have an RPO gap.** The image includes `journal_admin backup`, `verify` and `restore`. `backup` uses SQLite's online backup API; `verify`/`restore` require quiescent inputs and no sidecars. A backup is not proof that later acknowledged writes survived, and restore does not fence an old writer. The ScyllaDB mirror projection is a catch-up read path, not a backup of the journal.
- **Bounded, finite local capacity.** Defaults are 1 GiB storage, 1,000,000 identities, 64 MiB retained envelope bytes, and 64 MiB unsettled charge bytes. Admissions are rejected when a cap is reached; accepted work is not silently evicted.
- **Checkpoint status.** The default runtime opens the journal with the core's existing periodic checkpoint worker enabled, and journal close stops and joins that worker. The worker is bounded by the journal policy, but this revision makes no measured WAL-bound or checkpoint-driven performance claim.
- **No durability upgrade.** A local `COMMIT` is process-crash recoverability on a healthy kernel with retained files, not unqualified power-loss durability. There is no multi-authority or multi-region claim.
- **No production acceptance.** No Phase D 30-minute performance/crash run, end-to-end run, independent security review, SLA, or historical activation. `identity_import` stages claims only and does not activate an authority or migrate old cursors.
- **TLS.** Plaintext gateway and auth ports bind to loopback by default and are not public. Expose them only through a TLS terminator; Google ID tokens and user tokens must not cross plaintext HTTP. Set `TRUST_PROXY_HEADERS=1` only when a trusted proxy overwrites `X-Forwarded-For`.

## Repository layout

```text
peroxo/          WebSocket gateway: Axum routes, actors, local admission, redrive, metrics
sqlite-journal/  SQLite journal core, journal_admin, checkpoint policy and tests
auth-service/    Tenant/user tokens, Google sign-in, PostgreSQL and Redis
chat-service/    Mirror authority, business writes, contiguous sync projection
user-service/    Standalone gRPC user-matching service
dashboard/       Standalone Next.js project and API-key console
docs/            Runbooks, protocols, design notes and architecture diagrams
```

The dashboard runs separately from root Compose and shares the auth PostgreSQL database. Users sign in with email and password, create projects, and issue, rotate, or revoke their own API keys. The dashboard shows the active secret only when it issues or rotates a key. See [dashboard/README.md](dashboard/README.md) for setup.

## Further reading

- [SQLite-default VPS runbook](docs/sqlite/LOCAL_MVP.md) — canonical setup, bootstrap order, wire frames, backup and rollback details.
- [PerOXO SQLite-default architecture](docs/peroxo/architecture-sqlite.svg) — this README's source diagram.
- [Historical Scylla-first architecture](docs/peroxo/architecture.png) — retained for context, not the current default.
- [The Actor Model in PerOXO](docs/peroxo/actor-model.md)
- [Read receipts protocol and data model](docs/READ_RECEIPTS.md)
- [Next.js dashboard setup](dashboard/README.md)
- SQLite design and gate notes: [docs/sqlite/ARCHITECTURE.md](docs/sqlite/ARCHITECTURE.md), [docs/sqlite/ACTOR_AND_PERSISTENCE.md](docs/sqlite/ACTOR_AND_PERSISTENCE.md), and [docs/sqlite/CHECKPOINT_POLICY.md](docs/sqlite/CHECKPOINT_POLICY.md). Some of these date from the isolated-design phase; the VPS runbook is the current setup authority.
