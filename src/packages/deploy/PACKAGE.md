# Deploy

Deploy a project's service to a target and roll it back: Kamal over SSH, a static site, Coolify, or a build artefact.
Every deploy an agent starts asks the person first (target, commit, uncommitted changes).

## What it adds

- MCP: `deploy_targets`, `deploy` (asks), `deploy_status`, `rollback` (asks).
- HTTP: `/api/deploy-targets`, `/api/deploys/*`, `/api/artefacts/*`, `/api/projects/:id/deploys|deploy-settings|rollback`.
- CLI: `forge deploys [project]`.
- Tables: `deploy_targets`, `deploys` (emptied by uninstall with `delete: true`).

## Config (`packages/deploy.md`)

No settings yet: `package`, `version`, `status` only. Targets live in Forge's database.

## Setup

None: ready on install. Add a target from the window or with the HTTP API.
