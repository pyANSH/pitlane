# Databases

Databases, caches, queues, search, file storage and a mail catcher in Docker, started on demand. Nothing is
installed on the computer. `connect` gives an app its own database and user in a shared container and puts the URL
in the vault.

## What it adds

- Window: the **Databases** page (what runs in Docker, start / stop).
- MCP: `connect` (give a service a database: `shared:postgres`, `shared:valkey`, `shared:mongo`, `shared:mysql`,
  `shared:opensearch`, `shared:s3`, `shared:mailpit`, `shared:kafka`, `shared:rabbitmq`, `shared:nats`,
  `shared:meilisearch`, `shared:clickhouse`), `database_sizes` (read only).
- HTTP: `/api/containers`, `/api/databases/*`.

Not installed: projects that already use a database still start it (their data is never cut off) and the disk guard
keeps watching sizes, but no new connections are made and the page is hidden.

## Config (`packages/databases.md`)

No settings yet: `package`, `version`, `status` only.

## Setup

None: ready on install (Docker must run; Forge says when it doesn't).
