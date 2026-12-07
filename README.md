# PerOXO Server

A high-performance, actor-based WebSocket gateway written in Rust for real-time direct messaging and rooms. PerOXO runs on Tokio and Axum and keeps all mutable state inside actors that communicate through channels — there is no shared connection registry and no `Mutex` on the message path.

Around the gateway, `auth-service` issues and verifies short-lived user tokens, `chat-service` owns durable persistence in ScyllaDB, and Prometheus and Grafana provide observability.

## Features

- **Authenticated, full-duplex WebSockets** using `axum`
- **Actor-isolated sessions** with bounded mailboxes and no shared mutable state
- **Tenant-scoped direct messaging and rooms**, with server-derived conversation membership
- **Delivery acknowledgements** for every message (`Delivered`, `Persisted`, `NotDelivered`, `Failed`)
- **Durable read receipts** (seen ticks) stored as a monotonic per-conversation cursor ([details](docs/READ_RECEIPTS.md))
- **Durable persistence over gRPC** through `chat-service`, with bounded concurrency, timeouts, and retries
- **Short-lived user tokens** backed by Redis, plus Google sign-in for tenant creation
- **Atomic rate limiting** in Redis across auth endpoints
- **Prometheus metrics and Grafana dashboards**, scraped on an internal-only listener
- **Graceful shutdown** that drains WebSocket sessions before exit

## The Problem it Solves

Modern real-time chat applications face significant challenges when scaling:

1. **The Lock Contention Bottleneck**: Traditional chat architectures often rely on monolithic shared state (e.g., locking a massive `Arc<Mutex<GlobalState>>` to track connections). This creates immense thread contention and latency spikes as concurrent users increase.
2. **Excessive Resource Overheads**: Standard threaded or GC-heavy WebSocket servers consume high memory and CPU allocations per connection, raising server costs significantly.
3. **Synchronous Coupling**: Mixing rapid real-time message routing with slower database operations blocks event loops, severely degrading real-time chat responsiveness.

## Why Our Method is Better

PerOXO addresses these bottlenecks by strictly adhering to the **Actor Model** powered by Rust:

- **Zero Lock Contention**: By eliminating shared mutable memory in favor of message passing through channels, actors process their own queues sequentially. No mutex is required to route a message from one user to another.
- **Extreme Hardware Efficiency**: Rust's zero-cost abstractions combined with Tokio's lightweight async tasks allow many concurrent WebSocket connections on commodity hardware, with predictable tail latencies compared to garbage-collected runtimes.
- **Fail-Safe Fault Isolation**: If a single `UserSession` actor panics, only that user's session task crashes. The `MessageRouter` and every other active session remain insulated.
- **Decoupled Asynchronous Persistence**: Database writes are handed to a `PersistenceActor` that talks to `chat-service` over gRPC. Routing and delivery never wait on disk or network I/O, and in-flight persistence is capped at 256 calls so a slow database cannot spawn unbounded work.
- **Tenant Isolation by Construction**: Every routed message is keyed by `(project_id, user_id)` derived from the authenticated token, so one tenant cannot address another tenant's users or conversations.

## Architecture Overview

[![PerOXO architecture](docs/peroxo/architecture.png)](docs/peroxo/architecture.png)

The message path:

1. A client obtains a user token from `auth-service`, then opens an authenticated WebSocket at `/ws`.
2. `ConnectionManager` upgrades the socket and starts one `UserSession` actor for the connection.
3. `UserSession` forwards the client's intent to the tenant-scoped `MessageRouter`.
4. The router delivers to the recipient's `UserSession`, or to a `RoomActor` which fans out to room members.
5. `PersistenceActor` writes the message through `chat-service` in the background.
6. `MessageAck`, `ReadReceiptAck`, and `ConversationRead` carry delivery and seen state back to the clients.

Routing and delivery complete without waiting for the database. History and sync requests are served from ScyllaDB through the same gRPC service.

## Services and Data

| Component | Responsibility | Exposure | Store |
|---|---|---|---|
| `per-oxo` | WebSocket gateway, actors, routing, metrics | `:3000` public (`/ws`, `/conversations`), `:9100` internal metrics | — |
| `auth-service` | User tokens, Google tenant sign-in, rate limits | `:3004` HTTP, `:50053` gRPC | Postgres, Redis |
| `chat-service` | Conversations, messages, rooms, read cursors | `:50052` gRPC, internal only | ScyllaDB |
| `user-service` | Standalone user-matching lookup | gRPC, not part of the chat Compose stack | Postgres |

All internal gRPC calls carry a shared service secret. Health probes remain unauthenticated so container checks keep working.

## How the Actor Model is Implemented

### 1. ConnectionManager

- **Purpose:** Accepts WebSocket upgrades and spawns a session actor
- **State:** Router sender and shutdown broadcast channel
- **Runs:** Inside the Axum handler for each connection

### 2. UserSession Actor

- **Purpose:** Manages one WebSocket connection
- **State:** Tenant user id, the socket, and channels to the router
- **Responsibilities:** Parses client frames, forwards intents, sends outbound events, handles disconnect
- **Runs:** Sending and receiving tasks with bounded mailboxes

### 3. MessageRouter Actor

- **Purpose:** Central routing hub for direct messages and rooms
- **State:** `HashMap<TenantUserId, mpsc::Sender<ChatMessage>>` and room handles
- **Message Types:** `RegisterUser`, `UnregisterUser`, `SendDirectMessage`, `GetOnlineUsers`, pagination/sync requests, room operations, and the read-receipt pair (`ValidateReadReceipt`, `CommitReadReceipt`)
- **Runs:** A continuous loop over its mailbox, with stale-session self-healing

### 4. RoomActor

- **Purpose:** Owns membership and fan-out for one room
- **State:** Member set and per-member senders
- **Responsibilities:** Join, leave, broadcast, and retire empty rooms

### 5. PersistenceActor

- **Purpose:** Durable persistence and history through `chat-service`
- **State:** gRPC client and a semaphore capping concurrent calls
- **Message Types:** Persist message, paginated history, sync, read-receipt validation and commit
- **Runs:** Timeouts and retries around every call, without blocking routing

## Read Receipts

Read receipts record what a client reported seeing and deliver that to the sender. They are separate from delivery acknowledgements:

- One row per `(project, conversation, reader)` in `conversation_read_state`, holding the newest message the reader confirmed. The cursor only moves forward.
- The gateway validates a receipt against the stored message **before** notifying anyone or writing anything, so only the actual recipient can mark a message read.
- The sender is notified immediately; the durable cursor is committed concurrently. The reader's `ReadReceiptAck::Persisted` is sent only after the write succeeds.
- History and sync responses include both participants' cursors, so a reconnecting client restores seen ticks without replaying notifications.

Read receipts currently cover direct messages, not rooms. See [docs/READ_RECEIPTS.md](docs/READ_RECEIPTS.md) for the wire protocol and data model.

## Lock Elimination

### 1. Message Passing Instead of Shared State

- No shared mutable data structures on the message path
- Each actor owns its state exclusively
- Communication only through channels (`mpsc`, `oneshot`)

### 2. Actor Isolation

- Each actor runs in its own task with private state
- No direct memory sharing between actors
- Tokio's async runtime handles task scheduling
- Bounded mailboxes provide backpressure instead of unbounded queues

## Security Model

- **Authentication:** Clients exchange a Google ID token for a tenant, then a tenant API key for a short-lived opaque user token. The gateway verifies that token with `auth-service` on every `/ws` upgrade and `/conversations` request; the token is stored in Redis with a 10-minute TTL.
- **Tenant isolation:** `project_id` and `user_id` are derived from the authenticated token. Client-supplied conversation ids are not trusted for addressing.
- **Internal services:** gRPC endpoints require `GRPC_SHARED_SECRET`. Only health checks are exempt.
- **Rate limiting:** Redis-backed atomic fixed-window counters protect tenant generation, token generation, and token verification. `X-Forwarded-For` is only trusted when `TRUST_PROXY_HEADERS=1`.
- **Transport:** TLS is expected to terminate in front of the gateway. Responses carry restrictive security headers, and WebSocket frame sizes are capped.
- **Containers:** Images are pinned by digest, services run as non-root, and Compose health checks gate startup.

## Observability

- Metrics are served on a separate, internal listener (`:9100` by default), never through the public chat port.
- Prometheus scrapes that listener; Grafana reads from Prometheus. The provisioned dashboard lives in `grafana_dashboard.json`.
- In Compose, Prometheus binds to `127.0.0.1:9090` and Grafana to `127.0.0.1:9091`.

## Project Layout

```text
peroxo/         WebSocket gateway: Axum routes, actors, tenant auth, metrics
auth-service/   Tenant and user tokens, Google sign-in, Redis rate limits
chat-service/   gRPC API and ScyllaDB schema/migrations
user-service/   Standalone gRPC user-matching service
docs/           Architecture notes, protocols, and API references
```

## Running Locally

Requirements: Docker with Compose, plus a PostgreSQL database reachable by `auth-service`.

```bash
# 1. Configure auth-service (database URL, allowed origins, Google client id)
cp auth-service/.env.example auth-service/.env

# 2. Provide the secrets Compose requires
export GRPC_SHARED_SECRET="$(openssl rand -hex 32)"
export REDIS_PASSWORD="$(openssl rand -hex 16)"
export GRAFANA_ADMIN_PASSWORD="choose-a-strong-password"

# 3. Start the stack
docker compose up --build
```

Endpoints:

- Gateway: `http://localhost:4001` (`/ws`, `/conversations`)
- Auth API: `http://localhost:3004` (`/health`, `/generate-tenant`, `/generate-user-token`, `/verify-user-token`)
- Prometheus: `http://127.0.0.1:9090`
- Grafana: `http://127.0.0.1:9091`

## Further Reading

- [Read receipts protocol and data model](docs/READ_RECEIPTS.md)
- [The Actor Model in PerOXO](docs/peroxo/actor-model.md)
