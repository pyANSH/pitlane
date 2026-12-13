# Team

`.forge/project.yml`, join links, key sharing between teammates and key expiry reminders.

Plan: PLAN-v5 §11 ("Easy to join", "Keys safe").

## Needs

`git` (clones for join links go through its profiles and SSH aliases).

## What it adds

- **Project file** `.forge/project.yml` (path: `project_file`): services (command, cwd, port, kind), databases
  (connection name -> kind; Forge writes those values itself on `connect`), env **names** per environment, base
  branches (the worktrees package's, else the default branch), and the pipeline file when there is one. Never a value:
  writing refuses anything that looks like one (a token in a command). Commit it.
- **On clone or import**: a background job (every minute while installed) reads each project's file once per version
  (table `team_imports`): it adds the services Forge lacks (as an agent would, so each command asks the person at its
  first start) and asks only for the keys missing in the environment the project runs in.
- **Join link** `forge://join/<base64url json {repo, branch, hash, from, key}>`. Team page > Join a project: the git
  package clones it into the projects folder with the right profile, Forge imports it, compares the project file with
  the link's hash (warns when it changed) and applies it.
- **Key sharing**: each Forge has a static X25519 key (sealed in the vault's secret settings). Team tab > Share keys
  seals an environment's values to a teammate's public key (ephemeral X25519, HKDF-SHA256, ChaCha20-Poly1305; header
  bound as associated data) into one `forge-keys:` line, safe to send over chat. Team page > Import shared keys opens
  it with this Forge's key, shows the names, and puts the values in the vault. The person's window only; never MCP.
- **Key expiry**: any vault entry can carry an expiry date (table `team_key_expiry`). Every 6 hours Forge adds one
  event when a key comes within `key_expiry_days` of it (`team.key-expiring`) and one when it passes
  (`team.key-expired`). `expiry::expiring(e, days)` feeds the phone's digest.
- Window: a **Team** page (this Forge's key and fingerprint, join a project, import shared keys, keys expiring soon)
  and a **Team** project tab (project file status, write / read it, join link, share keys, expiry dates).

## MCP tools

| tool | what | gate |
| --- | --- | --- |
| `team_project_file {projectId, write?}` | the file on disk vs what Forge would write; `write: true` writes it | free |
| `team_join_link {projectId}` | the join link (needs a remote and a written file) | free |
| `team_missing_keys {projectId, ask?}` | names the file lists that the vault lacks; `ask` queues them for the person | free |
| `team_key_expiry {projectId, env?, name?, expires?, note?}` | list, set (`YYYY-MM-DD`) or clear (`null`) expiry dates | free |

## HTTP (the person's)

`GET /api/team`, `POST /api/team/join {link}`, `POST /api/team/keys/open {blob}`,
`POST /api/team/keys/import {blob, projectId, env?}`, `PUT /api/team/expiry`, `GET /api/projects/:id/team`,
`POST /api/projects/:id/team/project-file`, `POST /api/projects/:id/team/apply`, `GET /api/projects/:id/team/link`,
`POST /api/projects/:id/team/share {env, to, names?}`.

## Config (`packages/team.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `project_file` | text | `.forge/project.yml` | the committed file teammates join from (relative to the repo) |
| `key_expiry_days` | int | `14` | warn this many days before a key's expiry date |
| `share_keys` | bool | `false` | share vault keys with teammates (sealed per person) |

Never a secret value: only vault names.

## Setup

- [ ] For each project the person works on with others, write the project file: team_project_file {projectId, write: true} (names only; it refuses anything that looks like a value).
- [ ] Ask the person whether keys are shared with teammates; save share_keys. Sharing itself is done by the person in the window (Team tab), never through you.
- [ ] Finish with package_config_set {done: true}: done means this Forge has its team key and the config validates.
