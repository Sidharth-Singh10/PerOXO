# Local SQLite MVP packaging and runbook

**Status:** local, disposable packaging and compiled MVP implementation. Direct
and room paths build, but **nothing has been deployed or run end-to-end**. No
runtime or campaign tests, no production acceptance, and no recovery,
performance, migration, or production-readiness claim is made; these are
deferred by the user. Status is stated per commit below.

## 1. What this overlay is for

`docker-compose.sqlite-mvp.yaml` layers one disposable local authority on top
of the existing repository compose file:

- one project id: `local-mvp`;
- one gateway (`per-oxo`) with `PER_OXO_LOCAL_AUTHORITY=synthetic-disposable`;
- one chat-service mirror enrolment for the same project;
- one local Docker named volume, `journal_data`, mounted at `/var/lib/per-oxo`;
- one explicit, profile-gated initializer, `per-oxo-init`.

It is deliberately **not** production configuration:

- do not point it at production Scylla data or production users;
- do not scale `per-oxo` or mount the same volume into a second writer; there
  is no distributed lock in this packaging;
- do not treat the local journal as a backup, a sync source, or a replacement
  for the production authority.

## 2. Current implementation status

| Area | Commit | What is present | Limit |
| --- | --- | --- | --- |
| Local DIRECT admission | `fa5fda6` | Journal-backed admission, best-effort live fan-out, and the legacy `Persisted` acknowledgement after the exact row reaches state 2/3. | Compiled, not run. |
| Local ROOM admission | `393915e` | Journal admission gated by point-in-time **live open-channel membership**, plus live fan-out. | Live membership only: **no durable ACL**. Compiled, not run. |
| Room catch-up service | `4c71517` | Chat-service `PublishRoomSync` / `ReadRoomSync` contiguous room projection with opaque cursor and bounded pages. | Compiled, not run. |
| `RoomSyncV1` WebSocket | `8f7dad5` | Live-member room catch-up frames over the gateway session. | Current live membership check only; no durable ACL. Compiled, not run. |
| Room publisher | `4416666` | Persisted (`state == 2`) ROOM rows published to `PublishRoomSync` with exact local confirmation and bounded counters. | Retains exact state-2 row/payload on failure; no lost-history or remote-repair claim. Compiled, not run. |
| `wal_events_v1` | `495fe7b` | Opt-in session capability. Accepted only for protocol version 1 and the exact local project. Adds `LocallyAccepted`; it does not replace the legacy `MessageAck`. | Compiled, not run. Legacy clients keep receiving legacy frames only. |
| `DirectSyncV1` | `495fe7b`, `e9cc6fd` | Gateway catch-up request/response over the P2 direct projection. The server derives caller/peer streams, uses an opaque cursor, and caps the page at 200. | Local authority project only; no fallback to the legacy TimeUUID sync path. Compiled, not run. |
| Direct publisher | `579882b` | Redrive publishes persisted (`state == 2`) DIRECT rows one at a time to `PublishDirectSync` and confirms the remote head locally. | A publication conflict/failure retains the exact state-2 row and payload locally; no lost-history or remote-repair claim. Committed; not run. |
| Default-run packaging | `dafda67` | `peroxo/Cargo.toml` sets `default-run = "per_oxo"`; local message/migration tool docs. | Config/docs only; no runtime. |
| Offline identity staging | `2490bf0` | `identity_import stage/verify/inspect` writes a claims-only `IMPT` staging artifact. | Separate track; not a journal and not activation. No runtime import. Committed; not run. |
| Journal backup/admin | `3f6650c` | `journal_admin initialize/backup/verify/restore`. | Restore does not fence an old writer; snapshots have an RPO gap. Compiled; not run. |
| Offline direct-sync bootstrap | `6978b58` | `peroxo/src/bin/local_sync_bootstrap.rs` provides `verify`, `publish`, and `contract` under the exact inactive-epoch contract. | Cargo check reported green; not invoked; not included in the MVP image. |

**Historical activation is unimplemented.** `identity_import` stages claims
only; it does not install imported bindings into the active journal, import
binding-only orphans into the real journal, seed the clock high-water, fence
legacy mints, or activate an authority. The offline direct-sync bootstrap is
**inactive-only**; there is **no old cursor migration**. Do not treat a
completed stage or bootstrap as a cutover or as evidence that history is
complete.

The gateway still requires `auth-service`, which in turn requires its existing
`.env`, Postgres and Redis configuration. Those are inherited from
`docker-compose.yaml` and are **not** provisioned by this overlay.

Setting `CHAT_MIRROR_AUTHORITY_SECRET` also makes the current chat-service
startup run the draft P2 projection CQL migration. That is existing draft
behaviour; it does not make sync or publication production-ready.

## 3. Environment contract

The overlay reads these keys directly. The project value and the dedicated
mirror secret must match exactly across the gateway and chat-service.

### Gateway (`per-oxo`)

| Key | Value in this overlay |
| --- | --- |
| `PER_OXO_LOCAL_AUTHORITY` | `synthetic-disposable` |
| `PER_OXO_LOCAL_AUTHORITY_PROJECT` | `local-mvp` |
| `PER_OXO_LOCAL_AUTHORITY_JOURNAL_PATH` | `/var/lib/per-oxo/journal.db` (absolute; must already exist) |
| `PER_OXO_LOCAL_AUTHORITY_ID` | `11111111111111111111111111111111` (32 hex) |
| `PER_OXO_LOCAL_AUTHORITY_EPOCH` | `1` (positive) |
| `PER_OXO_LOCAL_AUTHORITY_MIRROR_ADDR` | `http://chat-service:50052` |
| `PER_OXO_LOCAL_AUTHORITY_MIRROR_MODE` | `verify-only` |
| `PER_OXO_LOCAL_AUTHORITY_MIRROR_PROJECT` | `local-mvp` |
| `PER_OXO_LOCAL_AUTHORITY_MIRROR_SECRET` | `${LOCAL_MVP_AUTHORITY_SECRET}` |

Optional finite limits remain at the code defaults unless explicitly set:
`PER_OXO_LOCAL_AUTHORITY_MAX_STORAGE_BYTES`,
`PER_OXO_LOCAL_AUTHORITY_MAX_IDENTITIES`,
`PER_OXO_LOCAL_AUTHORITY_MAX_RETAINED_BYTES`,
`PER_OXO_LOCAL_AUTHORITY_MAX_UNSETTLED_BYTES`,
`PER_OXO_LOCAL_AUTHORITY_COMMAND_CAPACITY`.

### Chat-service

| Key | Value in this overlay |
| --- | --- |
| `CHAT_MIRROR_AUTHORITY_PROJECT` | `local-mvp` |
| `CHAT_MIRROR_AUTHORITY_SECRET` | `${LOCAL_MVP_AUTHORITY_SECRET}` |

`LOCAL_MVP_AUTHORITY_SECRET` is a compose-level variable, not a service key.
Use a fresh local value (for example `openssl rand -hex 32`). Do not reuse the
generic `GRPC_SHARED_SECRET`: the mirror credential is a separate trust level.

## 4. One-shot volume initialization

The gateway runtime calls `open_existing` only. It does **not** create a
missing journal, so an empty volume makes `per-oxo` fail startup by design.

Initialize the named volume exactly once with the image's `journal_admin`
binary:

```bash
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  --profile init run --rm per-oxo-init
```

`journal_admin initialize` refuses an existing output, including sidecar and
lock files. Never run it against a populated journal. To deliberately discard
the local journal and start over, remove the named volume first (this destroys
local data):

```bash
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  down
docker volume rm "$(basename "$PWD")_journal_data"
```

The exact generated volume name depends on the Compose project name; confirm it
with `docker volume ls` before removing anything.

## 5. Run commands

Run from the repository root. These are documented commands, not executed
commands.

```bash
export LOCAL_MVP_AUTHORITY_SECRET="$(openssl rand -hex 32)"
export GRPC_SHARED_SECRET="$(openssl rand -hex 32)"
export REDIS_PASSWORD="$(openssl rand -hex 16)"
export GRAFANA_ADMIN_PASSWORD="$(openssl rand -hex 16)"

# 1. Build the gateway image with the repository-root context. The CI workflow
#    uses the same context but is not executed here.
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  build per-oxo

# 2. Initialize the empty local volume once.
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  --profile init run --rm per-oxo-init

# 3. Start the services this overlay concerns. The inherited auth-service
#    still needs its own .env and a reachable Postgres.
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  up -d scylladb redis auth-service chat-service per-oxo
```

Step 3 cannot start from a checkout without `auth-service/.env` and a
reachable Postgres. That is a pre-existing stack prerequisite; this overlay
does not supply it.

Static configuration check only (no containers are started):

```bash
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  config --quiet
```

The check needs the same exported variables and the existing
`auth-service/.env`; a missing prerequisite fails before the SQLite overlay is
exercised.

`peroxo/Cargo.toml` sets `default-run = "per_oxo"`, so plain `cargo run`
remains the gateway even when the offline binary is present. Use an explicit
`--bin` for admin tools.

## 6. Client opt-in and catch-up

Legacy clients need no change: without capability negotiation they receive the
existing acknowledgement contract only.

For an authenticated session in the exact `local-mvp` project, send:

```json
{"NegotiateCapabilities":{"protocol_version":1,"capabilities":["wal_events_v1"]}}
```

A successful response reports `accepted: ["wal_events_v1"]` and
`locally_accepted: "LocalJournalCommitted"`. While negotiated, a fresh local
admission may send an additive `LocallyAccepted` frame. That frame means the
full record is committed to the local journal; mirror, database persistence and
publication may still be outstanding. It is **not** `Persisted` and is not a
delivery or read guarantee. The legacy `MessageAck` still follows, with
`Persisted` only when the exact journal row reaches state 2/3.

After `wal_events_v1`, a client may request direct catch-up:

```json
{"DirectSyncV1":{"peer_user_id":"peer","cursor":[],"limit":200}}
```

`peer_user_id` is required and must not be the caller. `limit` is capped at
200; `cursor` is opaque and capped at 1024 bytes. The server derives the
caller/peer streams and returns `DirectSyncV1Response` with messages,
`next_cursor`, `has_more`, or a stable error code. This path requires the exact
local authority project and has no legacy fallback. Do not treat it as a
production migration cursor.

Room catch-up uses the versioned `RoomSyncV1` frame:

```json
{"RoomSyncV1":{"room_id":"room","cursor":[],"limit":200}}
```

The gateway checks **current live open-channel membership** before any read;
there is **no durable ACL**. The frame is accepted only for the exact local
authority project and a valid room id. `cursor` is opaque and capped at 1024
bytes; `limit` is capped at 200. The server returns
`RoomSyncV1Response` with `messages`, `next_cursor`, `has_more`, and an
optional stable `error`; a failed response does not advance the cursor. The
room stream is the same contiguous projection used by `PublishRoomSync` /
`ReadRoomSync`; this is not a durable membership or migration guarantee.

## 7. Offline and administrative tools

These tools are not part of the Compose startup path. Only
`/app/journal_admin` is in the MVP image; `identity_import` and
`local_sync_bootstrap` must be built separately. None was run by this
packaging.

### Journal administration (`3f6650c`)

The gateway image contains `/app/journal_admin`:

```text
journal_admin backup  --journal <existing-journal> --output <new-backup> \
  --authority-id <32-hex> --dataset-epoch <u64>
journal_admin verify  --journal <quiescent-database> \
  --authority-id <32-hex> --dataset-epoch <u64>
journal_admin restore --backup <quiescent-backup> --output <new-journal> \
  --authority-id <32-hex> --dataset-epoch <u64>
```

`backup` uses SQLite's online backup API. `verify` and `restore` refuse a
database with `-wal`, `-shm` or `-journal` sidecars. Outputs must not exist.
Restore does not fence an old writer or advance an authority generation; a
backup is a snapshot with an RPO gap, not proof that later acknowledged writes
are present.

### Offline identity staging (`2490bf0`)

`sqlite-journal/src/bin/identity_import.rs` provides:

```text
identity_import stage  --manifest <snapshot-manifest> --data <claims> --db <new-staging.db>
identity_import verify --db <staging.db> [--manifest <...> --data <...>]
identity_import inspect --db <staging.db>
```

The output is a claims-only `IMPT` staging database, not a `PERX` journal. It
contains no payload, admission sequence, stream or authority metadata.
Incomplete output is never admissible. Activation remains unimplemented.

### Offline direct-sync bootstrap (`6978b58`)

`peroxo/src/bin/local_sync_bootstrap.rs` provides:

```text
local_sync_bootstrap verify  --manifest <manifest> --data <export>
local_sync_bootstrap publish --manifest <manifest> --data <export> \
  --endpoint http://127.0.0.1:50052 \
  --confirm-target-epoch-inactive --offline-actor-stopped
local_sync_bootstrap contract
```

`verify` checks the strict manifest, count, digest and ordering. The manifest
is flat `key=value`, LF-only, with no blank lines, comments, duplicate or
unknown keys, and fixed values:

```text
format=peroxo.direct-sync-bootstrap-export
format_version=1
encoding=hex-fields-v1
ordering=pair-bytes-timeuuid-v1
record_type=direct-message
source=direct_messages
deployment=disposable-local
target_epoch_state=inactive
offline_actor=stopped
```

It also requires exactly `project_id=<lowercase hex>`,
`dataset_epoch=<positive decimal>`, `snapshot_id=<1..=128 graphic chars>`,
`expected_count=<positive decimal>` and `expected_digest=<64 lowercase hex>`.
`expected_digest` is SHA-256 over
`peroxo.direct-sync-bootstrap.export.v1`, then for every row in file order
`peroxo.direct-sync-bootstrap.row.v1 ||
LP64(project) || LP64(sender) || LP64(recipient) || message_id[16]`. The data
file has exactly `expected_count` LF-terminated lines of five tab-separated
fields:

```text
direct <project_hex> <sender_hex> <recipient_hex> <message_id_hex>
```

IDs are lowercase hex of their exact UTF-8 bytes; sender and recipient must
differ; `message_id` must be an RFC 4122 v1 TimeUUID. Rows must already be
sorted by byte-sorted participant pair and then by the full 16-byte TimeUUID.
Dense `stream_seq=1..B_pair` follows that file order; ids are never renumbered.
The export count/digest is checked before any RPC.

**Inactive-epoch rules are mandatory.** The manifest must contain
`target_epoch_state=inactive` and `offline_actor=stopped`, and `publish` must
also receive both `--confirm-target-epoch-inactive` and
`--offline-actor-stopped`. These are **operator attestations, not proof**:
stop the gateway/actor and confirm no other publisher uses the target epoch
before publishing. If a remote head exceeds the supplied pair end, the run
fails rather than claiming completeness.

`publish` accepts only an explicit loopback HTTP endpoint with an explicit
port (`localhost`, `127.0.0.1`, or `::1`). It refuses remote hosts, paths,
query/fragment components and non-HTTP schemes. The dedicated authority
credential comes from an environment variable, never argv, and is never
printed.

This tool does **not** activate a route, install `HEADS_INSTALLED`, reset or
mutate a cursor, import identity claims, open the journal, or write a progress
file. Only pairs with at least one exported row are covered; an empty pair has
no zero head installed or asserted. A complete run still reports
`route_activation_ready=false` and `activation=not_performed`. There is no
resume file: re-running `publish` replays the exact rows from stream position 1
for every pair, and the server verifies covered rows idempotently. The binary
is not part of the MVP image; its cargo check is reported green, but it was not
invoked for this runbook.

## 8. Stop, retention and rollback

- Stop the gateway without deleting the journal:
  `docker compose ... stop per-oxo`. `docker compose ... down` also keeps the
  named volume by default; do **not** use `down -v` or `docker volume rm`
  while accepted work may still be pending.
- Restart the same authority with the same volume, authority id and dataset
  epoch. Do not run `per-oxo-init` again over an existing journal.
- Do not disable the local authority or switch that project back to remote
  minting while journal rows from accepted messages are still pending. The
  current code has no safe demotion or cutover path for those rows.
- If startup fails because the journal is missing, initialize only an empty
  volume. That fail-closed startup is intentional, not a reason to delete data.
- A backup or restore is an administrative action, not a rollback of already
  acknowledged writes. There is no automated historical activation.

## 9. Readiness and shutdown

- **chat-service:** the existing compose healthcheck is retained. It probes
  the real gRPC health service with `grpc_health_probe -addr=localhost:50052`.
- **per-oxo:** this service has no HTTP health endpoint. The authority
  readiness signal is the authenticated `CheckMirrorAuthority` gRPC probe
  performed during gateway startup, before the existing journal is opened.
- **shutdown:** the overlay sets `stop_grace_period: 60s`, a finite container
  stop bound. The runtime drains ingress, then local redrive, then admitted
  persistence work, then closes the journal. This is packaging, not a proof
  that every shutdown path completes within the bound.
- **restart:** the overlay sets `restart: "no"` so a skipped initialization or
  failed authority probe is visible instead of restart-looping.

## 10. Build entry points and verification

- `docker-compose_prebuilt.yaml` and the production-oriented services in
  `docker-compose.yaml` keep their existing images and settings.
- The gateway step in `.github/workflows/docker-image.yml` uses `context: .`
  and `file: ./peroxo/Dockerfile`. Its trigger, push settings and the other
  image steps are unchanged.
- No container was started, no image was built, and no runtime, campaign, or
  end-to-end test was performed. Production acceptance is deferred by the user.
  Historical activation and production use remain out of scope.
