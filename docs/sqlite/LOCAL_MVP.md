# Local SQLite MVP packaging

**Status:** packaging and static configuration only. This change was not
built, started, or runtime-verified. It makes no acceptance, performance,
recovery, or production-readiness claim. The local DIRECT admission commit
`fa5fda6` compiled but was not run; ROOM admission, sync/publication and
historical import remain incomplete.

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

## 2. Current implementation boundary

Only the local **DIRECT** admission path is present. The baseline commit
`fa5fda6` compiled but was not run. It still requires the normal authenticated
user session and the existing chat-service write path before an acknowledgement
is honest.

The following are **not runnable through this MVP** and need forthcoming
wiring; do not include them in a smoke test yet:

| Area | Status |
| --- | --- |
| Local ROOM admission | Disabled until membership is checked before admission. |
| Sync / P2 publication | Projection RPCs exist in the draft, but there is no end-to-end runnable sync path or production cursor. |
| Historical import | Not implemented for this MVP; the core still lacks the orphan/import-complete representation described in `IDENTITY_AND_RETENTION.md`. |
| Multi-writer / failover | Not provided. Run exactly one `per-oxo` against the volume. |
| Production migration or cutover | Not authorized and not packaged here. |

The gateway also still requires `auth-service`, which in turn requires its
existing `.env`, Postgres and Redis configuration. Those dependencies are
inherited from `docker-compose.yaml` and are **not** provisioned by this
overlay.

Setting `CHAT_MIRROR_AUTHORITY_SECRET` also makes the current chat-service
startup run the draft P2 projection CQL migration. That is existing draft
behaviour; it does not make sync or publication runnable end to end.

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
lock files. To deliberately discard the local journal and start over, remove
the named volume (this destroys the local data) and run the initializer again:

```bash
docker compose -f docker-compose.yaml -f docker-compose.sqlite-mvp.yaml \
  down
docker volume rm "$(basename "$PWD")_journal_data"
```

The exact generated volume name depends on the Compose project name; confirm it
with `docker volume ls` before removing anything.

## 5. Run commands

Run from the repository root. All commands below are documented packaging
steps; they were not executed as part of this change.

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

If the journal is missing, `per-oxo` must fail startup rather than create it.
That failure is the intended fail-closed behavior, not a reason to run the
initializer from the gateway entrypoint.

## 6. Readiness and shutdown

- **chat-service:** the existing compose healthcheck is retained. It probes
  the real gRPC health service with `grpc_health_probe -addr=localhost:50052`.
- **per-oxo:** this service has no HTTP health endpoint. Do not invent one in
  compose. The authority readiness signal is the authenticated
  `CheckMirrorAuthority` gRPC probe performed during gateway startup, before
  the existing journal is opened.
- **shutdown:** the overlay sets `stop_grace_period: 60s`, a finite container
  stop bound. The runtime drains ingress, then the local redrive, then admitted
  persistence work, then closes the journal. This is packaging, not a proof
  that every shutdown path completes within the bound.
- **restart:** the overlay sets `restart: "no"` so a skipped initialization or
  a failed authority probe is visible instead of restart-looping.

## 7. Build entry points and verification

- `docker-compose_prebuilt.yaml` and the production-oriented services in
  `docker-compose.yaml` keep their existing images and settings.
- The gateway step in `.github/workflows/docker-image.yml` now uses
  `context: .` and `file: ./peroxo/Dockerfile`. Its trigger, push settings and
  the other image steps are unchanged.
- No container was started, no image was built, and no test or runtime
  verification was performed.
