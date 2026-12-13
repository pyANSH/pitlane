# Cleanup

Docker and project cleanup, archive a project, disk view and log retention.

Plan: PLAN-v5 §1, §11 ("PC clean"). Code: `src/packages/cleanup/` (the list and removal in `list.rs`, disk view,
retention and archive in `disk.rs`, Docker's report in `parse.rs`).

## Needs

Nothing. Docker for the Docker part (the host folders and logs work without it).

## What it adds

- **The list**, per project and for the whole computer: stopped containers, images nothing uses (unnamed ones, older
  dev container builds), volumes no container references (old dependency volumes, unnamed scratch volumes, volumes
  that may hold a database), Docker's build cache, `node_modules` / `.venv` / `target` left on the host by projects
  that don't run, logs of removed projects. Each item: size (Docker's or measured, never guessed), project, risk:
  `none` (nothing lost), `rebuild` (made again on the next start), `data` (may hold a database).
- **Removal** after one yes, exactly the picked items, one narrow command each (`docker rm --`, `docker rmi --`,
  `docker volume rm --`, `docker builder prune -f`; never `-f` on those, never `system prune`). A `data` item goes only
  after a checkpoint of its project (`cleanup::checkpoint_before`, which calls
  `checkpoints::checkpoint_before`). Without the checkpoints package, with checkpoints off for the project, for a
  volume of no project, or when a database copy failed, `data` items are kept.
- **Archive** a project: it stops, a checkpoint (the same hook), then its containers, dev container images,
  dependency volumes and dependency folders go. Code, keys and databases stay. **Restore** starts it again (Forge
  builds what it needs).
- **Disk view** per project: dev container image, containers, volumes, databases (sizes while their container runs),
  worktrees, logs, dependency folders.
- **Log retention** every hour: per project `log_retention_days` and `log_max_mb` (oldest days first; today's file stays).
- **Background**: retention; `docker_prune: auto` removes the `none` items on its own; `archive_after_days`.
- **Window**: the Cleanup page and a Disk tab on each project (items with check boxes, one "Clean up" button that
  asks once, Archive / Restore).
- **MCP**: `cleanup_preview {projectId?}` (read), `cleanup_run {projectId?, items?}` (asks the person: the card lists
  the items and sizes).
- **HTTP**: `GET /api/cleanup[?project=]`, `POST /api/cleanup/run {project?, items?}`, `GET /api/projects/:id/disk`,
  `POST /api/projects/:id/archive`, `POST /api/projects/:id/restore {start?}` (the POSTs: the person's).
- **Table**: `cleanup_archives`. **Events**: `cleanup.done`, `cleanup.archived`, `cleanup.restored`, `cleanup.logs`.

## Config (`packages/cleanup.md`, per project `.forge/cleanup.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `log_retention_days` | whole number | `14` | days of logs kept |
| `log_max_mb` | whole number | `500` | most megabytes of logs kept per project (oldest days go first) |
| `docker_prune` | one of ask \| auto \| off | `ask` | unused Forge images and volumes: ask, remove on their own, or leave |
| `archive_after_days` | whole number | `0` | archive a project untouched this long (0: never) |

Never a secret value: only vault names, in `secrets`.

## Setup

None: ready on install.
