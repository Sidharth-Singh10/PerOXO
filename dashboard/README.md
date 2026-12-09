# Per Oxo dashboard

Standalone Next.js App Router console for managing Per Oxo projects and server
API keys. It runs as its own Node.js process, separate from `auth-service`, the
Rust gateway, and the SQLite journal, and shares the existing auth PostgreSQL
database.

## What it does

The dashboard is the self-service project console for Per Oxo:

- **Account access.** Create an account and sign in with email and password.
  Passwords are stored as bounded `scrypt` hashes, and the session is a
  JWT in a server-set HttpOnly cookie. No OAuth login, email verification, or
  password reset is implemented. Registering with an email does not grant
  access to any existing tenant.
- **Projects.** Each signed-in account can list and create projects. Project IDs
  use the existing `peroxo_pj_...` shape and are scoped to the owning account.
- **One key per project.** A project can have one server API key in
  `tenant_keys`. Issue it once, rotate it (the old key stops working immediately),
  or revoke it (the row is deleted).
- **Integration handshake.** Your application server sends `project_id`,
  `user_id`, and `secret_api_key` to `auth-service` at `POST /generate-user-token`.
  The returned `user_token` is for the gateway WebSocket.

The generated API key is shown once in the response and the browser panel. The
dashboard never writes it to `dashboard_*` tables, browser storage, or the
session JWT. The plaintext key is persisted only in the compatibility
`tenant_keys` table because the existing `auth-service` reads it. All dashboard
APIs are same-origin and all assets are local.

The UI uses only these same-origin routes: `POST /api/auth/signup`,
`POST /api/auth/login`, `POST /api/auth/logout`, `GET`/`POST /api/projects`, and
`POST`/`DELETE /api/projects/:id/key`. There is no cross-origin API call.

Application code lives in `dashboard/app`, `dashboard/components`, and
`dashboard/lib`. The database schema is `dashboard/db/001_dashboard.sql`.

## Toolchain

| Component  | Version |
| ---------- | ------- |
| Next.js    | 16.5.1  |
| React      | 19.3.1  |
| Node.js    | >= 20.9 (24 LTS or newer recommended; built here with 26.14.0) |
| TypeScript | 5.9.3   |
| pg         | 8.23.1  |
| jose       | 6.3.1   |

`next.config.ts` enables standalone output, keeps `pg` external to the server
bundle, disables the `X-Powered-By` header, and sets baseline security headers.
The project does not use `next/font`, so builds never download fonts; use a
local/system font stack or a self-hosted font package.

## Content Security Policy

`next.config.ts` sends this baseline CSP on every route (wrapped for
readability):

```text
default-src 'self'; base-uri 'self'; object-src 'none'; frame-ancestors 'none';
form-action 'self'; script-src 'self' 'unsafe-inline'; style-src 'self'
'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self';
media-src 'none'; manifest-src 'self'; worker-src 'self' blob:;
frame-src 'none'
```

Production has no `'unsafe-eval'`, and external scripts, styles, fonts, images,
frames, and API connections are restricted to same-origin resources (with
`data:` images and `blob:` workers only). Development adds `'unsafe-eval'` and
`ws:`/`wss:` for React Refresh and the Next.js HMR connection.

This is not nonce-enforced. Next.js injects inline hydration/bootstrap scripts,
and React may emit inline style attributes, so `script-src` and `style-src`
retain `'unsafe-inline'`. Do not claim nonce-based enforcement until the app
adopts a nonce, removes `'unsafe-inline'`, and verifies the production build.

## Requirements

- Node.js 20.9 or newer. Node 24 LTS or newer is recommended for production;
  this project was installed and built with Node 26.14.0.
- npm with lockfile support (`npm ci`).
- PostgreSQL reachable from the dashboard host. Use the database already used
  by `auth-service`; do not point the dashboard at the SQLite journal.
- A dedicated, least-privilege PostgreSQL role for the dashboard.

### Connecting to the bundled Compose database

The root Compose stack does not publish PostgreSQL. When running the dashboard
as a host process on the same VPS, add a local Compose override (keep it out of
Git):

```yaml
services:
  postgres:
    ports:
      - "127.0.0.1:5433:5432"
```

For example, save it as `compose.dashboard.local.yaml` and start the auth stack
with `docker compose -f docker-compose.yaml -f compose.dashboard.local.yaml up
-d postgres redis auth-service`. Use the same file arguments for subsequent
Compose commands; for prebuilt images, substitute `docker-compose_prebuilt.yaml`
for the base file. Set `DASHBOARD_DATABASE_URL` to the `per_oxo` database at
`127.0.0.1:5433` using the dedicated dashboard role described below. Leave the
auth service on its internal PostgreSQL connection.

## Local development

From the repository root:

```bash
cd dashboard
cp .env.example .env.local
# Edit .env.local and fill in all three values.
npm ci
npm run dev
```

Open <http://127.0.0.1:3000>.

Useful commands:

```bash
npm run dev        # Next.js development server
npm run typecheck  # generate Next route types, then run tsc --noEmit
npm run build      # production build and standalone asset assembly
npm run start      # run .next/standalone/server.js (after npm run build)
```

For a loopback-only production-style check:

```bash
npm run build
HOSTNAME=127.0.0.1 PORT=3000 npm run start
```

`npm ci` installs exactly the versions in `package-lock.json`. Do not use
`npm install` in production; it may update the lockfile.

## Environment variables

All three variables are server-side only. Never prefix them with
`NEXT_PUBLIC_`, never pass them to a client component, and never log their
values. `next dev` reads `.env.local` automatically; the standalone production
server should receive the variables from its process environment (systemd uses
`EnvironmentFile` below), not from a `.env.local` file shipped to the VPS.

| Variable                 | Required | Purpose |
| ------------------------ | -------- | ------- |
| `DASHBOARD_DATABASE_URL` | yes      | PostgreSQL connection string for the existing auth database. Use a dedicated least-privilege role. |
| `DASHBOARD_ORIGIN`       | yes      | Exact public origin, no trailing slash and no path, for example `https://dashboard.example.com`. |
| `DASHBOARD_JWT_SECRET`   | yes      | HS256 signing key for dashboard session tokens. At least 32 random bytes. |

Generate the signing key with:

```bash
openssl rand -hex 32
```

For a remote database, require verified TLS instead of disabling certificate
checks. URL-encode any special characters in the password, or generate a
URL-safe hex password:

```text
postgresql://peroxo_dashboard:CHANGE_ME@db.example.com:5432/per_oxo?sslmode=verify-full
```

If the database uses a private CA, install that CA in the host trust store or
provide it through the connection configuration supported by the dashboard
server module. Do not use `sslmode=require` with `rejectUnauthorized: false` as
a shortcut.

## Apply the database schema

`dashboard/db/001_dashboard.sql` is the dashboard-owned schema. It is additive
and idempotent: it creates the `dashboard_*` tables, adds the compatibility
`tenant_keys` table when the database is clean, and contains no seed rows or
destructive statements. If `auth-service` already created `tenant_keys`, the
idempotent `CREATE TABLE IF NOT EXISTS` leaves that table unchanged. Apply it
once per environment, before the dashboard starts. The dashboard never runs it
at startup, and no Compose service applies it automatically.

Run it from the `dashboard/` directory as an administrative or migration role.
`psql` prompts for the password, so it is not placed in the command line or
shell history:

```bash
cd dashboard
psql \
  --host db.example.com \
  --port 5432 \
  --username peroxo_migrator \
  --dbname per_oxo \
  --set ON_ERROR_STOP=1 \
  --file db/001_dashboard.sql
```

Verify the objects the migration creates:

```bash
psql \
  --host db.example.com \
  --port 5432 \
  --username peroxo_migrator \
  --dbname per_oxo \
  --command '\dt'
```

The schema file is the source of truth for table definitions. The grant
runbook below reflects the columns and statements used by the current routes.
Do not create dashboard tables ad hoc against production, and do not duplicate
this migration elsewhere.

## Database role and least privilege

Use two roles: a migration/owner role that applies the schema, and a separate
runtime role that the dashboard uses. The runtime role must not own the tables,
must not have DDL rights, and must not be a superuser.

Create the runtime role as an administrator (once), then grant connection and
schema usage:

```sql
CREATE ROLE peroxo_dashboard LOGIN PASSWORD 'replace-with-a-generated-password';
GRANT CONNECT ON DATABASE per_oxo TO peroxo_dashboard;
GRANT USAGE ON SCHEMA public TO peroxo_dashboard;
```

Grant exactly the privileges used by the current routes:

```sql
GRANT SELECT, INSERT ON dashboard_accounts TO peroxo_dashboard;

GRANT SELECT, INSERT ON dashboard_projects TO peroxo_dashboard;
GRANT UPDATE (key_updated_at) ON dashboard_projects TO peroxo_dashboard;

GRANT SELECT, INSERT ON dashboard_sessions TO peroxo_dashboard;
GRANT UPDATE (revoked_at) ON dashboard_sessions TO peroxo_dashboard;

GRANT SELECT, INSERT, UPDATE, DELETE ON dashboard_auth_attempts TO peroxo_dashboard;

GRANT SELECT (project_id),
      INSERT (project_id, secret_api_key),
      UPDATE (secret_api_key)
ON tenant_keys TO peroxo_dashboard;

-- DELETE cannot be column-scoped, and PostgreSQL does not mix it with the
-- column-level grants above in one statement.
GRANT DELETE ON tenant_keys TO peroxo_dashboard;
```

The `tenant_keys` grants are deliberately column-scoped. The dashboard uses
`SELECT (project_id)` for the `hasKey` check, conflict target, and
`RETURNING project_id`; `INSERT` for issue; `UPDATE (secret_api_key)` for
rotate; and `DELETE` for revoke. It never reads `secret_api_key`, so do not grant
plain `SELECT` on that column. Application queries list their columns
explicitly; adding `SELECT *` on `tenant_keys` will fail under these grants.
`DELETE` applies to the row after the application checks project ownership under
a row lock. The existing `auth-service` keeps its own broader `SELECT` on
`tenant_keys`; these dashboard grants do not change it.

`dashboard_accounts` currently needs only `SELECT` and `INSERT`; add `UPDATE`
only when an account-mutation route ships. Session updates are limited to
`revoked_at`. The `key_updated_at` grant also satisfies PostgreSQL's rule that
`SELECT ... FOR UPDATE` needs `UPDATE` on at least one column, without granting
writes to the rest of `dashboard_projects`. The current schema uses direct table
operations and no `SECURITY DEFINER` functions; if a later migration wraps
issue/rotate/revoke in functions, grant `EXECUTE` on those specific functions
and remove the direct `tenant_keys` grants.

Do not use `GRANT ALL ON ALL TABLES IN SCHEMA public`. Keep PostgreSQL on a
private interface or local socket. Only the dashboard host should be able to
reach it; never expose port 5432 publicly.

## Production deployment (self-hosted VPS)

The dashboard is an ordinary long-running Node.js process. No root Compose
service is required, and these steps do not deploy or write to production
automatically.

### 1. Build

On the build host, from the repository root:

```bash
cd dashboard
npm ci
npm run build
```

The build produces a self-contained server at `.next/standalone/server.js`,
with `.next/static` and `public` (when present) already assembled inside
`.next/standalone`. Copy that directory to the VPS:

```bash
sudo install -d -o peroxo-dashboard -g peroxo-dashboard /opt/peroxo-dashboard
sudo rsync -a --delete .next/standalone/ /opt/peroxo-dashboard/
sudo chown -R peroxo-dashboard:peroxo-dashboard /opt/peroxo-dashboard
```

Run the service as an unprivileged user, not as root. Build on the same OS,
architecture, and libc family as the VPS, because the standalone bundle can
include platform-specific binaries.

### 2. Environment file

Create `/etc/peroxo-dashboard.env` with the three values:

```text
DASHBOARD_DATABASE_URL=postgresql://peroxo_dashboard:CHANGE_ME@db.example.com:5432/per_oxo?sslmode=verify-full
DASHBOARD_ORIGIN=https://dashboard.example.com
DASHBOARD_JWT_SECRET=replace-with-openssl-rand-hex-32
```

Protect it:

```bash
sudo chown root:peroxo-dashboard /etc/peroxo-dashboard.env
sudo chmod 0640 /etc/peroxo-dashboard.env
```

### 3. systemd unit

`/etc/systemd/system/peroxo-dashboard.service`:

```ini
[Unit]
Description=Per Oxo dashboard
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=peroxo-dashboard
Group=peroxo-dashboard
WorkingDirectory=/opt/peroxo-dashboard
EnvironmentFile=/etc/peroxo-dashboard.env
Environment=NODE_ENV=production
Environment=HOSTNAME=127.0.0.1
Environment=PORT=3000
ExecStart=/usr/bin/node /opt/peroxo-dashboard/server.js
Restart=on-failure
RestartSec=5s
UMask=0077
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=full
ProtectHome=true
ProtectKernelTunables=true
ProtectControlGroups=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictNamespaces=true
LockPersonality=true

[Install]
WantedBy=multi-user.target
```

Enable and start it:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now peroxo-dashboard
sudo systemctl status peroxo-dashboard
```

The service listens on `127.0.0.1:3000` only. Do not expose that port publicly.
Adjust `/usr/bin/node` to the output of `command -v node` if Node is installed
elsewhere, such as `/usr/local/bin/node`.

### 4. Reverse proxy and TLS

Terminate TLS at a reverse proxy and forward only to the loopback listener.
Caddy obtains and renews certificates automatically:

```caddyfile
dashboard.example.com {
    encode zstd gzip

    header {
        Strict-Transport-Security "max-age=31536000; includeSubDomains"
        -Server
    }

    reverse_proxy 127.0.0.1:3000
}
```

For nginx, use an equivalent TLS server block with:

```nginx
add_header Strict-Transport-Security "max-age=31536000; includeSubDomains" always;

location / {
    proxy_pass http://127.0.0.1:3000;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-Proto $scheme;
   proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Real-IP $remote_addr;
}
```

Set `DASHBOARD_ORIGIN` to the external HTTPS origin, not to
`http://127.0.0.1:3000`, and restart the dashboard after changing it. Allow only
80/443 through the firewall; keep 3000 and PostgreSQL private.

## Sessions and key rotation

Dashboard sessions are HS256 JWTs signed with `DASHBOARD_JWT_SECRET` and stored
in the `__Host-peroxo_dashboard_session` HttpOnly, Secure, SameSite cookie.
Each token also has a row in `dashboard_sessions` keyed by `jti`; sign-out and
current-session revocation set `revoked_at`, so they take effect immediately.
There is no OAuth callback and no provider secret.

Replacing `DASHBOARD_JWT_SECRET` and restarting invalidates existing dashboard
JWTs. It does not change project keys or `auth-service` user tokens. Expired
and revoked dashboard session rows are rejected and are not automatically
purged.

Project API keys are separate from dashboard sessions. Rotating a project key
updates `tenant_keys.secret_api_key` in place; revoking deletes the row. Either
operation blocks future token exchanges with the old key. It does not
invalidate previously issued user tokens. The new key is returned once.

Never reuse an auth-service, gRPC, Grafana, or database secret for
`DASHBOARD_JWT_SECRET`.

## Operational notes

- The dashboard shares the existing auth PostgreSQL database. It owns the
  `dashboard_*` tables and keeps `tenant_keys` compatible with the
  `auth-service`; it does not own or migrate the auth-service schema.
- Applying `dashboard/db/001_dashboard.sql` and granting the runtime privileges
  are explicit administrative actions, not application startup behaviour.
- Back up the auth database as usual. Dashboard tables live in the same
  PostgreSQL database and are covered by those backups.
- Do not put real secrets in `.env.example`, `README.md`, Compose files, or the
  repository. Use `.env.local` for development and a protected environment file
  in production.
- The dashboard exposes project IDs and one-time API keys. Do not add an
  endpoint that retrieves an existing key; if a key is lost, rotate it.
- Keep scripts, styles, fonts, and API calls same-origin. Adding a third-party
  script, font, analytics host, or API requires an explicit CSP change; do not
  widen `script-src` or `connect-src` casually.
