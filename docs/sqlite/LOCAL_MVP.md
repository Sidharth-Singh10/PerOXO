# SQLite-default Compose deployment (VPS runbook)

**Status:** compiled MVP and packaging. The SQLite journal is the **default**
gateway admission path in the default Compose files; the DIRECT and ROOM paths
compile. **Nothing in this change was built, pushed, deployed, or run
end-to-end**, and no container was started. Phase D (frozen-artifact 30-minute
performance and crash acceptance) is **not passed**, historical activation is
**unimplemented**, and live rollout is not authorized by this document. Status
is stated per commit in [§13](#13-implementation-status).

## 1. What the default deployment is

The default Compose files run one single-host stack:

- `per-oxo`, built with the `sqlite-journal` Cargo feature. With that feature
  compiled in, an absent `PER_OXO_LOCAL_AUTHORITY` selects
  `synthetic-disposable`; an incomplete configuration fails startup rather than
  falling back to remote minting.
- A persistent local SQLite journal on a named volume, mounted at
  `/var/lib/per-oxo`. The gateway opens an **existing** journal and never
  creates one.
- `chat-service` as the verify-only mirror authority for the same project, with
  its ScyllaDB dependency and the contiguous direct/room catch-up projection.
- `auth-service` with its own Redis and a Compose-managed PostgreSQL instance.
- Prometheus and Grafana for the existing dashboard, in the **source-build**
  file only.
- `per-oxo-init`, a profile-gated one-shot that initializes the journal
  explicitly.

`docker-compose.yaml` builds from source. `docker-compose_prebuilt.yaml` pulls
the published gateway, chat-service, and auth-service images and does not
include Prometheus or Grafana. Without `PER_OXO_IMAGE_TAG`, the prebuilt file
uses `persistence` for the gateway and `latest` for chat/auth, which are not
guaranteed to be the same commit. The older `docker-compose.sqlite-mvp.yaml` is
a deprecated compatibility overlay: it preserves the old `local-mvp` project
name and `LOCAL_MVP_AUTHORITY_SECRET` input for an existing local volume. Do not
add it for a new VPS deployment.

Read this as **one local authority on one host**:

- Do not scale `per-oxo`, and never mount the journal volume into a second
  writer. This packaging has no distributed lock.
- Do not point it at an existing production project. Historical import,
  activation, and cursor migration are not implemented; local minting for a
  project that already has legacy canonical identities can create a divergent
  identity namespace. This runbook is not a cutover for an existing deployment.
- Do not treat the journal, its backups, or the mirror projection as
  interchangeable. Each has a different completeness guarantee.

## 2. Host preconditions

- Docker Engine with Compose v2, on a host you control.
- A DNS name and a TLS terminator (see [§8](#8-tls-and-reverse-proxy)) if the
  deployment is public. TLS is mandatory for Google ID tokens and user tokens.
- Disk headroom above the journal caps you configure. The default journal cap is
  1 GiB, with a checkpoint reserve of at least 528 MiB; SQLite, PostgreSQL,
  ScyllaDB, and Grafana all keep persistent data. Redis is ephemeral in this
  Compose file.
- No shared Docker daemon, volume, database, or Redis with production.
- Images from a known commit. Either let CI publish them and pin
  `PER_OXO_IMAGE_TAG`, or build the repository locally and set
  `PER_OXO_LOCAL_IMAGE`; no image is built or published by this runbook.

## 3. Deployment environment

The Compose files read a deployment environment (a gitignored `.env` next to the
Compose file, or exported variables). These are **Compose-level** keys; the
services receive the native names listed in the mapping below.

| Variable | Required | Purpose |
| --- | --- | --- |
| `PER_OXO_SQLITE_PROJECT` | yes, before gateway start | Authoritative auth tenant `project_id` (`peroxo_pj_...`) for the gateway and chat-service mirror; intentionally blank during the auth-first step |
| `PER_OXO_SQLITE_AUTHORITY_SECRET` | yes, before gateway start | Dedicated verify-only mirror credential, shared by gateway and chat-service; blank during the auth-first step |
| `PER_OXO_SQLITE_AUTHORITY_ID` | yes, before initializer | Fresh 32-hex journal authority id (not all zero); intentionally blank during the auth-first step |
| `PER_OXO_SQLITE_EPOCH` | no (default `1`) | Positive dataset epoch; must match the journal |
| `GRPC_SHARED_SECRET` | yes | Existing internal gRPC bearer secret |
| `REDIS_PASSWORD` | yes | Existing Redis `requirepass` value |
| `POSTGRES_PASSWORD` | yes | Password for the Compose-managed PostgreSQL used by auth-service |
| `GRAFANA_ADMIN_PASSWORD` | source build | Existing Grafana password; the prebuilt file has no Grafana |
| `GRAFANA_ADMIN_USER` | no (default `admin`) | Existing Grafana login |
| `PER_OXO_IMAGE_TAG` | prebuilt | Full Git SHA tag for the gateway, chat-service, and auth-service; pairs all three images on one commit |
| `PER_OXO_LOCAL_IMAGE` | source build | Local image name for the built gateway (default `per-oxo-sqlite:local`) |
| `PER_OXO_BIND_ADDR` | no (default `127.0.0.1`) | Host address for the gateway and auth ports; change only when the reverse proxy is not on this host |
| `PER_OXO_AUTH_DATABASE_URL` | no | Explicit external PostgreSQL URL for auth-service; otherwise Compose uses its bundled Postgres |

Mapping performed by Compose (do not also set both spellings by hand):

```text
PER_OXO_SQLITE_PROJECT            -> PER_OXO_LOCAL_AUTHORITY_PROJECT
                                  -> PER_OXO_LOCAL_AUTHORITY_MIRROR_PROJECT
                                  -> CHAT_MIRROR_AUTHORITY_PROJECT
PER_OXO_SQLITE_AUTHORITY_SECRET   -> PER_OXO_LOCAL_AUTHORITY_MIRROR_SECRET
                                  -> CHAT_MIRROR_AUTHORITY_SECRET
PER_OXO_SQLITE_AUTHORITY_ID       -> PER_OXO_LOCAL_AUTHORITY_ID
                                  -> per-oxo-init --authority-id
PER_OXO_SQLITE_EPOCH              -> PER_OXO_LOCAL_AUTHORITY_EPOCH
                                  -> per-oxo-init --dataset-epoch
```

Generate the secrets once and keep them with the deployment record:

```bash
# 32 hex characters: the journal authority id.
openssl rand -hex 16

# 32-byte secrets: the mirror credential, the gRPC secret, and others.
openssl rand -hex 32

# Redis, Grafana, and PostgreSQL passwords.
# Use URL-safe values: POSTGRES_PASSWORD is interpolated into DATABASE_URL.
openssl rand -hex 16
```

Rules that prevent a journal that cannot be opened:

- `PER_OXO_SQLITE_AUTHORITY_ID` and `PER_OXO_SQLITE_EPOCH` are written into the
  journal. Changing either after initialization makes startup fail with an
  authority or dataset mismatch. Generate them once, before initialization, and
  keep them with the volume.
- `PER_OXO_SQLITE_AUTHORITY_SECRET` is not the auth tenant `secret_api_key` and
  not `GRPC_SHARED_SECRET`. It authenticates the gateway/chat-service mirror
  pair. Rotating it is safe only if both services receive the new value and are
  restarted together.
- The project value must be identical everywhere. Compose derives all three
  project settings from one key; do not override one service separately.

Compose resolves every `${VAR:?}` while building the config, even for services
you are not starting. Provide the infrastructure secrets (`POSTGRES_PASSWORD`,
`REDIS_PASSWORD`, `GRPC_SHARED_SECRET`, and Grafana's password for the source
build) in `.env` or the exported environment before the first
`docker compose` command.

The SQLite project and authority id are intentionally blank when unset. That is
what lets the auth-first commands in [§4](#4-bootstrap-order-and-auth-tenant-setup)
run before a tenant exists: Compose passes an empty project, which also leaves
the chat-service mirror enrolment empty, and an empty authority id. The project
is required before gateway start; the authority id is required before the
initializer. A blank project never matches an auth tenant, and a blank authority
id makes the initializer reject the command. `PER_OXO_SQLITE_EPOCH` is the one
SQLite value with a default: unset means `1`.

Set `PER_OXO_SQLITE_PROJECT` only after the tenant exists, and set a fresh
`PER_OXO_SQLITE_AUTHORITY_ID` before running the initializer.

`auth-service/.env` supplies the non-database settings, notably
`GOOGLE_CLIENT_ID` and `ALLOWED_ORIGINS`; it is mounted optionally. Compose
does not set those two keys, so a blank value cannot override a valid file.
Compose overrides `DATABASE_URL` with its bundled PostgreSQL URL. For an
external database, set `PER_OXO_AUTH_DATABASE_URL`; a stale `DATABASE_URL` in
`auth-service/.env` is not silently reused.

### Native (non-Compose) equivalent

When running the gateway directly with `cargo run`, the Compose keys are not
used. Set the native `PER_OXO_LOCAL_AUTHORITY_*` names shown in
`peroxo/.env.example`, and give chat-service the matching
`CHAT_MIRROR_AUTHORITY_PROJECT` / `CHAT_MIRROR_AUTHORITY_SECRET`.

## 4. Bootstrap order and auth tenant setup

The project ID comes from the auth tenant registry. Start only the auth side
first.

### 4.1 Start auth and its dependencies

```bash
docker compose up -d postgres redis auth-service
docker compose ps
curl -fsS http://127.0.0.1:3004/health   # or the PER_OXO_BIND_ADDR you set
```

This starts auth-service and the dependencies declared for it: PostgreSQL and
Redis. `PER_OXO_SQLITE_PROJECT` and `PER_OXO_SQLITE_AUTHORITY_ID` are still blank
at this point; that is expected. Check that PostgreSQL is healthy before
continuing, because the `tenant_keys` table is created during its first
initialization.

### 4.2 Ensure the tenant table exists

`auth-service/migrations/001_tenant_keys.sql` creates `tenant_keys`. The Compose
PostgreSQL mounts it in `/docker-entrypoint-initdb.d/`, so it runs once when the
data volume is first created. If the volume already existed, apply it manually:

```bash
docker compose exec -T postgres psql -U per_oxo -d per_oxo \
  < auth-service/migrations/001_tenant_keys.sql
```

The file uses `CREATE TABLE IF NOT EXISTS` and contains no seed rows, so a
manual re-run is harmless.

### 4.3 Obtain the authoritative project id

For a **brand-new deployment**, create a project and issue its API key in the
[email/password dashboard](../../dashboard/README.md), using the same auth
PostgreSQL database. Alternatively, the existing auth endpoint accepts a Google
ID token whose audience matches `GOOGLE_CLIENT_ID`:

```bash
curl -fsS https://auth.example.com/generate-tenant \
  -H "Authorization: Bearer ${GOOGLE_ID_TOKEN}"
```

Before TLS is configured, call the same endpoint on the loopback binding
(`http://127.0.0.1:3004/generate-tenant`). Never send the token to a public
plaintext address.

The response carries the tenant credentials:

```json
{"project_id":"peroxo_pj_...","secret_api_key":"peroxo_..."}
```

Use `project_id` as `PER_OXO_SQLITE_PROJECT`. The `secret_api_key` is the client
credential for token exchange; it is **not** the SQLite authority secret.

For an **established deployment**, read the existing project instead of minting
a second one:

```bash
docker compose exec -T postgres psql -U per_oxo -d per_oxo \
  -c 'SELECT project_id FROM tenant_keys ORDER BY project_id;'
```

Identify the project from its application configuration. A registered project
that has not served traffic can use its existing ID. Keep a project with
historical traffic on the legacy path; historical activation is unsupported.
Users, tokens, conversations, and journal bindings are scoped to the project
ID, so creating a second tenant does not migrate any of them.

### 4.4 Set the project and re-export

```bash
export PER_OXO_SQLITE_PROJECT="peroxo_pj_..."
```

Re-export the other keys if they were not already in the environment. The
auth-first commands ran with the project still blank; do not initialize the
journal until the real tenant value is set.

## 5. One-time journal initialization

The gateway runtime calls `open_existing` only. An empty volume makes `per-oxo`
fail startup by design; the journal is never created implicitly.

Initialize exactly once, from the repository root, after the real project,
authority id, and epoch are exported:

```bash
docker compose --profile init run --rm per-oxo-init
```

The initializer runs `journal_admin initialize` against
`/var/lib/per-oxo/journal.db` with the same `--authority-id` and
`--dataset-epoch` values, on a network-disabled, read-only container as uid
`10001:10001`, and mounts only the journal volume. It verifies that the new
journal reopens through the existing-only path and is empty and consistent.

The initializer does **not** read the project, so a blank project will not stop
it; set the real tenant before the gateway starts. A blank authority id is
rejected: the command requires a fresh 32-hex value. Export the real values
first and confirm them, for example:

```bash
printf '%s\n' "$PER_OXO_SQLITE_PROJECT" "$PER_OXO_SQLITE_AUTHORITY_ID" "$PER_OXO_SQLITE_EPOCH"
```

For the prebuilt variant:

```bash
export PER_OXO_IMAGE_TAG="<full-git-sha>"
docker compose -f docker-compose_prebuilt.yaml \
  --profile init run --rm per-oxo-init
```

Rules:

- `initialize` refuses an existing output, including `-wal`, `-shm`,
  `-journal`, and lock files. That refusal is a safety check, not a retry hint.
- Never run it against a populated journal. Never run it twice for one volume.
- Never initialize with a blank or temporary authority id, and never start the
  gateway with a blank or temporary project value.

To deliberately discard local history and start over, remove the volume first;
this destroys data and requires a new initialization:

```bash
docker compose down
docker volume ls | grep journal_data
# Replace <compose-project> after confirming the exact name above.
docker volume rm <compose-project>_journal_data
```

The exact generated volume name depends on the Compose project name. Confirm it
with `docker volume ls` before removing anything, and never run this against a
volume you have not positively identified.

## 6. Start and verify

```bash
docker compose up -d
docker compose ps
docker compose logs --tail=100 per-oxo chat-service auth-service
```

For prebuilt images, use the same commands with
`-f docker-compose_prebuilt.yaml` and the pinned `PER_OXO_IMAGE_TAG`.

What a healthy start looks like:

- `per-oxo` logs the local authority request and the authenticated mirror
  readiness path, then opens the existing journal and starts listening.
- The log does **not** report a missing or uninitialized journal.
- `chat-service` logs the mirror-authority enrolment for the same project.
- `auth-service` answers `/health`; Redis and PostgreSQL are reachable.

`per-oxo` has no HTTP health endpoint. Its authority readiness signal is the
authenticated `CheckMirrorAuthority` gRPC probe, followed by the existing-journal
open. Both default files use `restart: unless-stopped` for `per-oxo`, so a
fail-closed start can restart-loop: check `docker compose ps` and
`docker compose logs per-oxo` instead of assuming the service is merely slow. Fix
the configuration, then `docker compose up -d per-oxo`. The deprecated
`local-mvp` overlay instead sets `restart: "no"`.

## 7. Persistent volume, retention, and backups

- The journal volume is mounted at `/var/lib/per-oxo` and owned by
  `10001:10001` in the image. Provision ownership for that uid; under rootless
  Docker or `userns-remap`, determine the mapped host uid empirically instead of
  assuming it.
- One volume, one writer. Stop the gateway before any operation that requires
  exclusive access, and confirm no writer remains; do not infer it from a
  container being stopped.
- `docker compose down` keeps named volumes. `docker compose down -v` and
  `docker volume rm` delete the journal and every other service volume. Back up
  first.
- PostgreSQL and ScyllaDB keep their own volumes; the source-build file also
  adds Prometheus and Grafana volumes. Redis has no volume here: auth tokens and
  rate-limit counters are lost when the container is recreated. A copy of one
  volume is not a coherent backup of the others.

The image contains `/app/journal_admin` for the journal itself:

```text
journal_admin backup  --journal <existing-journal> --output <new-backup> \
  --authority-id <32-hex> --dataset-epoch <u64>
journal_admin verify  --journal <quiescent-database> \
  --authority-id <32-hex> --dataset-epoch <u64>
journal_admin restore --backup <quiescent-backup> --output <new-journal> \
  --authority-id <32-hex> --dataset-epoch <u64>
```

`backup` uses SQLite's online backup API. `verify` and `restore` refuse a
database with `-wal`, `-shm`, or `-journal` sidecars, and outputs must not
exist. Copy the finished backup off the VPS. A backup is a snapshot with an RPO
gap; it is not proof that later acknowledged writes are present. Restore does
not fence an old writer or advance an authority generation. Rehearse a restore
into a scratch location before relying on it.

The mirror projection in ScyllaDB is a catch-up read path, not a backup of the
local journal, and the local journal is not a backup of ScyllaDB.

## 8. TLS and reverse proxy

Only the gateway (`4001:3000`) and auth-service (`3004:3004`) are public entry
points. Everything else is internal. `PER_OXO_BIND_ADDR` defaults to
`127.0.0.1`, so both ports are bound to loopback by default; put a TLS
terminator on the same host. If the proxy runs elsewhere, set
`PER_OXO_BIND_ADDR` to a private interface address and restrict it with the host
firewall; do not publish it to the internet.

A minimal Caddy front end:

```caddyfile
chat.example.com {
    reverse_proxy 127.0.0.1:4001
}

auth.example.com {
    reverse_proxy 127.0.0.1:3004
}
```

Caddy handles the WebSocket upgrade on `/ws` automatically. With nginx, forward
`Upgrade` and `Connection` and allow long-lived connections. Keep request and
WebSocket timeouts compatible with the client's reconnect behaviour. A proxy
running in a container does not share the host's `127.0.0.1`; reach the published
ports through a host address instead.

Configuration that must match the public origin:

- `ALLOWED_ORIGINS` is an exact, comma-separated HTTPS origin list. No wildcard.
- Set `TRUST_PROXY_HEADERS=1` **only** when the proxy overwrites
  `X-Forwarded-For`. Otherwise the header is spoofable and must not key the rate
  limiter.
- Do not publish PostgreSQL (`5432`), Redis (`6379`), ScyllaDB (`9042`),
  Prometheus (`9100`/`9090`), or Grafana (`3000`/`9091`) to the internet. The
  source-build file already binds Prometheus and Grafana to `127.0.0.1`; the
  prebuilt file has neither. Keep the database and cache ports internal.
- `WSS` is required in production clients. Google ID tokens and user tokens
  must not cross plaintext HTTP.

## 9. Client opt-in, local history, and catch-up

Legacy clients need no change: without capability negotiation they receive the
existing acknowledgement contract only.

For an authenticated session in the configured project, negotiate the local
capability:

```json
{"NegotiateCapabilities":{"protocol_version":1,"capabilities":["wal_events_v1"]}}
```

A successful response reports `accepted: ["wal_events_v1"]` and
`locally_accepted: "LocalJournalCommitted"`. While negotiated, a fresh local
admission may send an additive `LocallyAccepted` frame. That frame means the
full record is committed to the local journal; mirror, database persistence, and
publication may still be outstanding. It is **not** `Persisted` and is not a
delivery or read guarantee. The legacy `MessageAck` still follows, with
`Persisted` only when the exact journal row reaches state 2 or 3.

Direct catch-up:

```json
{"DirectSyncV1":{"peer_user_id":"peer","cursor":[],"limit":200}}
```

`peer_user_id` is required and must not be the caller. `limit` is capped at
200; `cursor` is opaque and capped at 1024 bytes. The server derives the
caller/peer streams and returns `DirectSyncV1Response` with messages,
`next_cursor`, `has_more`, or a stable error code. This path requires the exact
local authority project and has no legacy fallback.

Room catch-up:

```json
{"RoomSyncV1":{"room_id":"room","cursor":[],"limit":200}}
```

The gateway checks **current live open-channel membership** before any read;
there is **no durable ACL**. The frame is accepted only for the exact local
authority project and a valid room id. The cursor is opaque and capped at 1024
bytes; the limit is capped at 200. The server returns `RoomSyncV1Response` with
`messages`, `next_cursor`, `has_more`, and an optional stable `error`; a failed
response does not advance the cursor.

What "local history" means here:

- New admissions are journal-first. The local journal is the authority record
  for this deployment.
- Catch-up reads the contiguous chat-service projection, not the journal
  directly. Rows are visible there only after publication; a publication
  failure retains the exact state-2 row and payload locally but is not a
  lost-history or remote-repair guarantee.
- Room catch-up depends on live membership. A member who is offline may be
  denied even with a valid room id; there is no durable membership record.
- The journal is not HA and not multi-region. Losing the host without a tested
  backup means losing the local authority record.

## 10. Runtime limitations and non-claims

- **One host, one writer.** No distributed lock, no replica, no safe second
  `per-oxo` against the same volume. There is no automated demotion or cutover
  for rows still pending.
- **Finite local limits.** The defaults are 1 GiB storage, 1,000,000 identities,
  64 MiB retained envelope bytes, and 64 MiB unsettled charge bytes. Identities
  are retained indefinitely; there is no TTL. When a cap is reached, admissions
  are rejected rather than silently evicting accepted work.
- **Fail-closed startup.** A missing journal, authority-id mismatch, epoch
  mismatch, or schema mismatch stops the gateway. That is intentional; do not
  delete the volume to "fix" it.
- **No historical activation.** `identity_import` stages claims only; it does not
  install bindings into the active journal, seed the clock high-water, fence
  legacy mints, or activate an authority. The offline direct-sync bootstrap is
  inactive-only and there is no old cursor migration.
- **No durability upgrade.** A local `COMMIT` is process-crash recoverability on
  a healthy kernel with retained files, not unqualified power-loss durability.
  A backup/restore is not a rollback of later acknowledged writes.
- **No production acceptance.** No Phase D performance/crash run, no
  end-to-end run, no independent security review, and no SLA. The mirror
  projection has no durable ACL and the publication path retains failed rows
  rather than repairing remote history.

## 11. Switching back to legacy minting

The default is the SQLite local authority. The only supported legacy fallback is
an explicit, matched disable.

With the Compose files, set both keys in the deployment environment:

```bash
PER_OXO_LOCAL_AUTHORITY=disabled
PER_OXO_SQLITE_PROJECT=
```

The empty project is deliberate. Compose maps that one value to both the
gateway's local project and the chat-service mirror enrolment, so a blank value
removes the mirror enrolment. Leave it blank or unset in legacy mode; do not
put a tenant project there.

For a native run, set `PER_OXO_LOCAL_AUTHORITY=disabled` in `peroxo/.env` and
unset **both** `CHAT_MIRROR_AUTHORITY_PROJECT` and
`CHAT_MIRROR_AUTHORITY_SECRET` for chat-service.

The two sides must agree:

- Gateway disabled but chat-service still enrolled leaves legacy minting blocked
  for that project, because a partial mirror enrolment fails closed.
- Gateway local but chat-service mirror unset fails gateway startup
  (configuration or readiness), so it does not serve requests.
- Running both paths for one project is never allowed.

Do not switch an established project back to legacy while journal rows from
accepted messages are still pending. The current code has no safe demotion or
cutover path for those rows. For a new deployment, disable before the first
accepted message, not after.

## 12. Operations: stop, upgrade, rollback

- Stop without deleting data: `docker compose stop per-oxo`. `docker compose
  down` also keeps named volumes; do not add `-v`.
- Restart with the same volume, authority id, epoch, project, and mirror
  credential. Do not run `per-oxo-init` again over the existing journal.
- Upgrade by changing `PER_OXO_IMAGE_TAG` to a published full Git SHA and
  recreating the services. The SHA must exist for the gateway, chat-service, and
  auth-service; a tag that only one image has is not a shared version. For the
  source build, rebuild and set `PER_OXO_LOCAL_IMAGE` instead.
- Roll back to the previous image tag and the same journal. If the older image
  cannot open the journal schema, restore the matching backup instead of
  deleting the volume.
- After any upgrade or rollback, exercise a read and a write path. Container
  state alone is not evidence of correctness.
- Keep the previous deployable image and a pre-change backup until the new
  version has been verified.

## 13. Implementation status

| Area | Commit | What is present | Limit |
| --- | --- | --- | --- |
| Local DIRECT admission | `fa5fda6` | Journal-backed admission, best-effort live fan-out, and the legacy `Persisted` acknowledgement after the exact row reaches state 2/3. | Compiled, not run. |
| Local ROOM admission | `393915e` | Journal admission gated by point-in-time **live open-channel membership**, plus live fan-out. | Live membership only: **no durable ACL**. Compiled, not run. |
| Room catch-up service | `4c71517` | Chat-service `PublishRoomSync` / `ReadRoomSync` contiguous room projection with opaque cursor and bounded pages. | Compiled, not run. |
| `RoomSyncV1` WebSocket | `8f7dad5` | Live-member room catch-up frames over the gateway session. | Current live membership check only; no durable ACL. Compiled, not run. |
| Room publisher | `4416666` | Persisted (`state == 2`) ROOM rows published to `PublishRoomSync` with exact local confirmation and bounded counters. | Retains the exact state-2 row/payload on failure; no lost-history or remote-repair claim. Compiled, not run. |
| `wal_events_v1` | `495fe7b` | Opt-in session capability. Accepted only for protocol version 1 and the exact local project. Adds `LocallyAccepted`; it does not replace the legacy `MessageAck`. | Compiled, not run. Legacy clients keep receiving legacy frames only. |
| `DirectSyncV1` | `495fe7b`, `e9cc6fd` | Gateway catch-up request/response over the P2 direct projection. The server derives caller/peer streams, uses an opaque cursor, and caps the page at 200. | Local authority project only; no fallback to the legacy TimeUUID sync path. Compiled, not run. |
| Direct publisher | `579882b` | Redrive publishes persisted (`state == 2`) DIRECT rows one at a time to `PublishDirectSync` and confirms the remote head locally. | A publication conflict/failure retains the exact state-2 row and payload locally; no lost-history or remote-repair claim. Committed; not run. |
| Default-run packaging | `dafda67` | `peroxo/Cargo.toml` sets `default-run = "per_oxo"`; local message/migration tool docs. | Config/docs only; no runtime. |
| Offline identity staging | `2490bf0` | `identity_import stage/verify/inspect` writes a claims-only `IMPT` staging artifact. | Separate track; not a journal and not activation. No runtime import. Committed; not run. |
| Journal backup/admin | `3f6650c` | `journal_admin initialize/backup/verify/restore`. | Restore does not fence an old writer; snapshots have an RPO gap. Compiled; not run. |
| Offline direct-sync bootstrap | `6978b58` | `peroxo/src/bin/local_sync_bootstrap.rs` provides `verify`, `publish`, and `contract` under the exact inactive-epoch contract. | Cargo check reported green; not invoked; not included in the MVP image. |
| SQLite-default packaging | this change | `sqlite-journal` is the cargo default; the default Compose files carry the journal volume, the profile-gated initializer, the SQLite deploy keys, and the bundled auth PostgreSQL. | Packaging/docs only; not built, deployed, or run here. |

**Historical activation is unimplemented.** `identity_import` stages claims
only; it does not install imported bindings into the active journal, import
binding-only orphans into the real journal, seed the clock high-water, fence
legacy mints, or activate an authority. The offline direct-sync bootstrap is
**inactive-only**; there is **no old cursor migration**. Do not treat a
completed stage or bootstrap as a cutover or as evidence that history is
complete.

Setting the chat-service mirror enrolment also makes the current chat-service
startup run the draft P2 projection CQL migration. That is existing draft
behaviour; it does not make sync or publication production-ready.

## 14. Build and publish state

- `.github/workflows/docker-image.yml` builds and pushes the gateway,
  chat-service, and auth-service images tagged with the Git SHA as well as their
  existing tags. `PER_OXO_IMAGE_TAG` only resolves if that commit's workflow
  actually published the tag for all three images.
- `.github/workflows/ci.yml` keeps the persistence-only legacy feature set
  buildable with `--no-default-features --features persistence`.
- No image was built, pushed, pulled, or deployed by this change. No container
  was started, and no runtime, campaign, or end-to-end test was performed.
- Building from source with `docker compose build` is available for an operator
  who does not want the prebuilt images; it was not executed here.

Live rollout remains unauthorized. Historical activation, production
acceptance, and any production SLA remain out of scope.
