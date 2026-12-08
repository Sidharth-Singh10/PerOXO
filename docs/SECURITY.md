# Security model

This document records the trust boundaries and the controls that enforce them.
When a control changes, update this file and its tests.

## Trust boundaries

| Boundary | Untrusted input | Control |
| --- | --- | --- |
| Browser → `peroxo` `/ws?token=` | bearer token, JSON frames | token verified over gRPC; frame size, content, and rate limits; tenant pinned from the token |
| Browser → `peroxo` `/conversations` | `project_id`, `user_id_1`, `user_id_2` | project must match the token; caller must be one of the two users; ids bounded |
| Client → `auth-service` HTTP | Google ID token, project/user ids, tenant secret | Google token verification, constant-time secret compare, per-IP/project rate limits, 16 KiB body cap |
| `peroxo` → `auth-service` gRPC | token | shared bearer secret (`GRPC_SHARED_SECRET`) |
| `peroxo` → `chat-service` gRPC | project/user ids, message bodies, conversation ids | shared bearer secret; server-side conversation resolution; participant checks |
| `chat-service` → Scylla / `auth-service` → Postgres+Redis | query parameters | bound/prepared statements; credentials from environment |

## Access-control rules

1. **Tenants are derived, never trusted.** `project_id` and `user_id` come from
   the verified token. Client-supplied `project_id` values are ignored.
2. **A conversation id is not a capability.** On write, chat-service resolves the
   conversation from `(project_id, sender_id, receiver_id)` and ignores the
   client's id. It then requires the resolved id to be the exact pair's
   `dm_lookup` mapping and the verified peer to equal `receiver_id`. On read, it
   requires the caller to be one of **exactly two** members and the exact pair
   mapping to point at the presented id; a merged or ambiguous legacy id fails
   closed. The member read is bounded to `LIMIT 3`.
3. **Only participants can resolve a pair.** `GET /conversations` and
   `GetSertConversation` require the caller to be one of the two user ids.
4. **Returned metadata is target-validated.** Read cursors are returned only
   when the cursor message's parties are the exact authorized pair; a foreign,
   missing, or unreadable target withholds the cursor. A conversation-list
   `last_message` is exposed only when its id resolves to a message of the exact
   pair; a foreign or unprovable projection is omitted.
5. **Rooms are project-wide.** Any member of a project may join a room in that
   project and receive its traffic. This is intentional; if rooms become
   private, they need an explicit membership table and the same participant
   check as DMs.

## Data protection

- Tokens are 24-character random strings stored in Redis with a 600 s TTL.
- Logs redact tokens and credential-bearing URLs (`auth-service/src/redact.rs`).
- `Cache-Control: no-store` is set on auth responses; security headers are set
  on both HTTP surfaces.
- Secrets live in `.env` / the platform secret store, never in images or git
  (`docs/SECRETS.md`).

## Known limitations

- **No TLS in-process.** `auth-service` (3004) and `peroxo` (4001) expect a TLS
  terminator in front. HSTS is emitted but only takes effect over HTTPS.
- **Bearer tokens in query strings.** Browser WebSockets cannot set an
  `Authorization` header, so `/ws?token=` is supported. Tokens are redacted from
  logs; a short-lived single-use ticket exchange is the next step.
- **Room membership is not authorized.** See rule 5.
- **Legacy conversations need explicit reconciliation.** `BACKFILL_CONVERSATION_MEMBERS=1`
  copies `conversation_members` from existing `dm_lookup` rows for conversations
  that predate the membership index. It **cannot** create a missing `dm_lookup`
  row or restore a lost mapping. A conversation with a mapping but zero member
  rows no longer self-heals on read (that write was removed) and is denied for
  reads and writes until an operator backfills it. A merged or ambiguous legacy
  id is denied to every caller and must be split or quarantined by an operator.
- **Rollout is not mixed-version safe.** Old chat-service pods still authorize
  reads by `conversation_members` membership alone, so a merged id remains
  readable by an old reader until every pod is replaced. Old writers still use an
  unconditional `dm_lookup` upsert and can overwrite a mapping written by the new
  conditional create. Quiesce/replace all old writers before enabling this
  version. No mixed-version protection is claimed.
- **Random legacy ids are a parallel-thread gap.** `getsert` can derive the
  deterministic legacy and v2 ids, but not a randomly minted legacy id. If a
  random-id conversation loses its `dm_lookup` row, a new v2 thread can be minted
  while the old partition remains orphaned and denied. This is not a
  no-rekey-all-history guarantee.
- **Inventory completeness is a trust assertion.** The offline JSON export's
  `complete` flag and manifest are the exporter's assertion, not an authenticated
  database snapshot. See `docs/CONVERSATION_ISOLATION.md` §5.
- **The optional `mongo_db` feature is legacy.** Its conversation ids are
  derived from user ids only, not scoped by project, and its read path
  authorizes from sender/recipient rows rather than `conversation_members`.
  Do not enable it for multi-tenant deployments.
- **gRPC is bearer-secret, not mTLS.** Anything that can read the secret can
  impersonate a service. Rotate it like any other credential.
- **Rate limits key on the peer address.** Behind a reverse proxy set
  `TRUST_PROXY_HEADERS=1` so the limiter uses the client address from
  `X-Forwarded-For`; only do this when the proxy overwrites the header.

## Verification checklist

Run before a release:

1. `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings -A clippy::result_large_err`, and `cargo test --locked` in each service.
2. `cargo audit` in each service (CI does this).
3. Abuse cases, with a real token:
   - user A cannot fetch history for a conversation between B and C;
   - a forged `conversation_id` on `SendDirectMessage` is ignored and the
     message lands in the A↔B thread;
   - a corrupted shared id whose verified peer is not the requested receiver
     refuses the write;
   - `GET /conversations` for a pair the caller is not part of returns 403;
   - a historical cursor pointing at a foreign message is withheld from
     pagination and sync, and a foreign `last_message` projection is omitted;
   - a frame over 64 KiB is rejected;
   - a burst above ~30 msg/s closes the session;
   - `GET /metrics` on the public port returns 404;
   - `curl -I` shows the security headers.
4. `docker compose config` succeeds and refuses to start without
   `GRPC_SHARED_SECRET`, `REDIS_PASSWORD`, and `GRAFANA_ADMIN_PASSWORD`.
5. Grep the logs of an end-to-end run for `pxtok_` and the database password:
   no matches.
