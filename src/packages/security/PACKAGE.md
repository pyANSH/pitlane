# Security

Checks for secrets in code and config, dotenv files on disk, vulnerable dependencies, open ports and images.

Plan: PLAN-v5 §1. Code: `src/packages/security/` (rules in `rules.rs`, checks in `checks.rs`, OSV in `osv.rs`).

## Needs

Nothing. The `dependencies` check asks https://api.osv.dev (package names and versions from the lock files, never
code). `ports` and `images` ask Docker when it is there.

## What it adds

- **Checks** (each can be switched off in `checks`):
  - `secrets`: the working tree (git's tracked and untracked-not-ignored files) against Forge's own gitleaks-style
    rules: known token shapes (GitHub, GitLab, AWS, Stripe, Slack, Google, OpenAI, Anthropic, npm, PyPI...), private
    key blocks, JWTs, `user:password@` URLs, and `NAME = "value"` assignments whose name says secret and whose value
    is random enough. A line with `forge:allow` or `gitleaks:allow` is skipped.
  - `history`: the same rules over lines added in the last 300 commits of every branch.
  - `dotenv`: env files on disk (their values belong in the vault; "Move to vault" in the window).
  - `config`: `.forge/*.md` package configs holding a secret value (only vault names belong there).
  - `dependencies`: OSV advisories for package-lock.json, Cargo.lock, poetry.lock / uv.lock, requirements*.txt, go.sum.
  - `ports`: services and the project's containers listening on every interface (0.0.0.0 / ::).
  - `images`: the project's containers running as root.
- **When**: when a project is added (first round of the background job), every `schedule_hours`, on demand (window,
  `security_scan`), and before a deploy (`security::gate`; a push calls the same gate once the git package pushes).
- **Findings**: check, rule, severity (critical / high / medium / low), file and line, a masked preview (a few leading
  characters and the length: **never the value**), a fingerprint. The person can ignore one (kept per project).
- **Window**: the Security page (every project's last scan) and a Security tab on each project.
- **MCP**: `security_scan {projectId?, checks?}` (read; no values). Ignoring findings is the person's, in the window.
- **HTTP**: `GET /api/security`, `GET /api/projects/:id/security`, `POST .../security/scan`, `POST .../security/ignore
  {fingerprint, ignore}`, `POST .../security/move-to-vault {files}` (the last three: the person's).
- **Tables**: `security_scans` (last scan per project), `security_ignored`.
- **Events**: `security.secret` (a new secret found), `security.blocked` (the gate stopped a deploy or push).

## Config (`packages/security.md`, per project `.forge/security.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `checks` | list | `[secrets, history, dotenv, config, dependencies, ports, images]` | which checks run (a project's list replaces the global one) |
| `block_commits` | true / false | `true` | refuse commits that add a secret (with the git package) |
| `ignore` | list | `[]` | paths the checks skip (`fixtures`, `*.test.ts`); a project's list adds to the global one |
| `schedule_hours` | whole number | `24` | hours between scheduled scans (0: only on add and on demand) |
| `block_at` | one of critical \| high \| medium \| low | `high` | findings this severe or worse stop a push or deploy |

Never a secret value: only vault names, in `secrets`.

## Setup

None: ready on install.
