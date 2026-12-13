# Sharing

Share a running app: `internal` (your Tailscale network only; Serve), `external` (a public link, Funnel, expires) or
`person` (one named person behind an invite link and an access code only the window shows). Every kind but internal
asks the person. A service locked internal-only never goes on the internet.

## What it adds

- Window: the **Sharing** page and the project's **Sharing** tab.
- MCP: `share`, `close_share`, `share_targets`.
- HTTP: `/api/shares/*`, `/api/share-targets`, `/api/tailscale/*`, `/api/projects/:id/sharing`.
- Background: keeps open shares alive, closes expired ones.
- Tables: `shares` (emptied by uninstall with `delete: true`).

## Config (`packages/share.md`)

No settings yet: `package`, `version`, `status` only.

## Setup

None: ready on install. Tailscale must be installed and logged in; the Sharing page says when it isn't.
