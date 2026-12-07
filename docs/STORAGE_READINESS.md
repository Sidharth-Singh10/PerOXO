# Storage Readiness Checklist

**Last updated:** 2026-12-07
**Scope:** readiness requirements, not a design. Nothing here is implemented; this document does
not choose a mount type, path layout, format, recovery mechanism, or locking primitive.

## Current state (verified)

- **No persistent storage today.** Neither Compose variant mounts anything into `per-oxo`
  (`docker-compose.yaml`, `docker-compose_prebuilt.yaml`), and the gateway source performs no
  filesystem I/O: no `std::fs`, `tokio::fs`, `File`, or `PathBuf` under `peroxo/src`.
- **Non-root by construction.** The image declares `USER 10001:10001`
  (`peroxo/Dockerfile`, alongside the matching `groupadd`/`useradd`), and has no entrypoint, so
  nothing creates or chowns a directory at container start.
- **No config key for a data directory.** `peroxo/src/config.rs` and `peroxo/src/startup.rs`
  (`Config::from_env`, `build_state`) read only environment configuration for network peers.
- **State is in memory.** `MessageRouter` (`peroxo/src/actors/message_router/router.rs`) and
  `RoomActor` (`peroxo/src/actors/room_actor.rs`) hold routing and membership in maps, with a
  separate online-user vector.
- **Durability lives elsewhere.** Message history is written by `chat-service` to ScyllaDB; the
  gateway reaches it through `PersistenceService` over gRPC
  (`with_persistence_connection_url`, `peroxo/src/state.rs`).
- **Operational gaps to account for.** `per-oxo` has no Compose healthcheck, and both variants use
  `restart: unless-stopped`, so a failed start loops rather than failing loudly.

Because no writer exists, adding a mount now would create an unused volume or an empty host
directory. Do not add one in a docs-only change.

## Checklist for the change that introduces a directory

### 1. Path and mount

- [ ] The path is configurable, with one container-side default matching the mount target.
- [ ] Mount type is chosen and justified: a **named volume** (engine-managed lifecycle and
      ownership) or a **bind mount** (explicit host path, operator-provisioned ownership). Either
      is acceptable; neither is preferred here.
- [ ] The mount target is not under `/app` or another image-owned path, so container recreation
      cannot hide data in the writable layer.
- [ ] `docker-compose.yaml` and `docker-compose_prebuilt.yaml` carry the same mount, so switching
      variants does not silently change where data lands.
- [ ] Initialization is idempotent: an empty directory, or a repeatable init step.
- [ ] No volume or directory is declared without a writer that uses it.

### 2. Identity, UID mapping, permissions

- [ ] Container-side owner is `10001:10001`, matching the image's `USER`.
- [ ] Host-side owner is **determined empirically, not assumed**: under rootless Docker or
      `userns-remap`, container uid 10001 maps to an offset host uid. Provision the mapped
      identity and confirm it by inspecting a file the container creates.
- [ ] The directory is writable by that identity and not world-writable; permissions are explicit
      and reproducible by provisioning, since no entrypoint fixes them.
- [ ] Ownership and mode are verified before first start and after every restore or migration.
- [ ] Permission failures are provisioning defects; root, `privileged`, and world-writable modes
      are not remediations.

### 3. Exclusive process ownership

- [ ] Exactly one process writes to the directory, and a second one fails visibly instead of
      sharing it silently.
- [ ] The exclusion mechanism is the implementation's choice (engine, process, or an
      operator-enforced single-instance procedure); this checklist does not mandate one.
- [ ] The operator can confirm no writer is active before start, backup, restore, or replacement —
      by observation, not by inferring it from a container being stopped.
- [ ] A startup failure caused by contention is visible in logs rather than absorbed by
      `restart: unless-stopped`.

### 4. Recovery and backups (engine-specific)

- [ ] The storage engine's own documented backup and recovery procedure is identified, and
      confirmed to cover the failure modes the deployment actually cares about.
- [ ] A restore is tested end to end on the same host class — back up, restore into a scratch
      location, stop, restore, start, and confirm the application reads what it wrote — because
      ownership, mounts, and access policy are where restores break.
- [ ] What a crash may leave behind, and the operator's recovery step, is documented per engine — a
      log, journal, or nothing extra is the engine's answer, not a decision here.
- [ ] Retention is defined: how many copies, how old they may be, where they are kept, and who can
      restore them without the primary host. An untested backup is treated as no backup.

### 5. Replacement

- [ ] Single host, single writer: stop the old process fully, confirm no writer remains, then start
      the new one. No overlapping instances.
- [ ] A pre-change backup exists, and the previous deployable artifact is retained, so rollback is
      restore-plus-previous-artifact rather than guesswork.
- [ ] Success is verified by exercising a read and a write path, not by container state. On failure,
      stop, restore, and reintroduce the previous artifact — never run old and new concurrently.

### 6. Operating requirements

- [ ] Disk-full behaviour is known: which writes fail, whether the process degrades or crashes, and
      what the operator sees. Alert thresholds and headroom are set before launch.
- [ ] Readiness and growth are observable without a `per-oxo` healthcheck: the mount is present,
      writable, and correctly owned after a restart or host reboot, and size plus ownership drift
      are monitored.
- [ ] Decommission is explicit: whether removing the deployment deletes data, how data is archived
      first, and how bind mounts and named volumes differ there.

## Out of scope

Code, configuration, Compose, and mount changes. Implementation choices — engine, mount type,
locking, recovery — belong to the change that ships them.
