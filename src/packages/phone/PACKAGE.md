# Phone

Monitoring from the Forge Android app: health, approvals and alerts over Tailscale. PLAN-v5 §7. The phone
**watches** and answers approvals; it never edits code, env, git, settings or pipelines, and never starts, stops or
restarts anything.

## Needs

Nothing. The app: `mobile/android` (package `dev.forge.phone`), released as `forge-<version>-android.apk`. Core
health feeds the alerts (`health.down` / `health.degraded` / `health.crash-loop`, `service.crashed`); `deploy`
(`deploy.failed`) and `security` (`security.secret*`) add theirs when installed.

## What it adds

- **Its own listener** (`network`, `port`): plain HTTP bound to this computer's Tailscale address (WireGuard
  encrypts the link) or its home-network address, never 0.0.0.0 and never the engine's local API, only while the
  package is installed. It answers the app's API and nothing else (no web app):
  `POST /api/pair`, `GET /api/me`, `GET /api/health`, `GET /api/stream` (Server-Sent Events: a `health` event on
  every change), `GET /api/approvals`, `POST /api/approvals/:id`, `POST /api/pin`, `POST /api/forget`.
- **The app download**: `GET /forge.apk` serves `forge-<version>-android.apk` (or `forge.apk`) when Forge finds it
  beside its binary or in a `dist/` folder up to two levels above it; otherwise get it from the release page.
- **The app**: a health list (a dot per project, problems first), open alerts, approvals with Allow / Deny (also
  from the notification), unpair. A foreground service holds the stream open and posts a notification for every new
  alert and approval (no Firebase, no push service).
- **Approvals**: what agents wait on the person for (in every `health` payload too) and Allow / Deny one
  (`POST /api/approvals/:id {allow, digest, pin?}`), exactly as the window's click. One meant for the computer itself
  (`here_only`: a new command, values leaving the engine) is allowed from the phone only with the phone's PIN (set in
  the app); Deny needs nothing more.
- **Pairing**: Settings > Phone > Pair a phone shows a QR code, `http://<address>:<port>/#pair=<one-time code>`
  (10 minutes), that the app scans. The phone gets its own key (the engine stores only its hash); Revoke cuts it off
  at once.
- **Alerts**: crash, crash loop, health check failing, deploy failed, disk nearly full, secret found. One alert per
  incident; only the kinds in `alerts` reach the phone. One-shot incidents (a failed deploy, a secret, a test) stay
  open ten minutes so a connected app sees them.

## Window

Settings > Phone: the listener's address (or why there is none), network, where to get the Android app, Pair a phone
(QR), paired phones (connected now or last seen, PIN or not) with Revoke, which alerts reach the phone, Send a test
alert.

## MCP tools

- `phone_status`: listener, app download, paired phones (names, connected now, PIN), open incidents, settings. Never
  keys.
- `phone_test_alert`: opens a test alert; every phone whose app is connected notifies. Returns `delivered` (those
  phones) and why none did.

## Tables

`phone_devices`, `phone_pairings`, `phone_incidents`, `phone_digests` (no longer written).

## Config (`packages/phone.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `network` | lan \| tailscale \| off | `lan` | where the phone reaches Forge |
| `port` | int | `7791` | the phone listener's port |
| `alerts` | list | `[crash, crash-loop, health, deploy-failed, disk-low, secret-found]` | what the phone alerts on |
| `disk_low_percent` | int | `10` | alert when Forge's drive has less free space |

Older keys (`https`, `quiet_hours`, `digest_time`) are ignored and dropped on the next save. Never a secret value.

## Setup

- [ ] Ask the person to install the Forge Android app on their phone: Forge > Settings > Phone shows where to get it (forge-<version>-android.apk). The phone and this computer must both be on Tailscale (or the same home network with network: lan).
- [ ] Ask them to pair it: Settings > Phone > Pair a phone shows a QR code; they scan it in the app (never put the code in chat).
- [ ] Have them allow notifications when the app asks (it keeps a quiet "Watching" notification while connected).
- [ ] Call phone_test_alert: delivered must be at least 1 (the phone shows "Forge: test alert"). If it is 0, read its problem to them.
- [ ] Finish with package_config_set {done: true}: done means a paired phone got the test alert.
