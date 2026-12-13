# Checkpoints

One switch: Forge keeps the last working version; one button goes back to it and tries again.

Plan: PLAN-v5 §1.1. The person thinks "the app stopped working, go back to when it worked and try again".

## Needs

Nothing. Uses core health checks to know what "working" means, and git to keep files.

## What a checkpoint is

- **Files**: the project's folder as it is, uncommitted changes and untracked files that aren't ignored included
  (untracked files over 25 MB are left out), as a hidden git ref `refs/forge/checkpoints/<id>` in each of its repos.
  Built in a temporary index: the branch, the index and HEAD are never touched, and a normal push never carries it.
- **Env names** of the environment it runs in (never values: the vault keeps its own history) and the **manifest**
  (its services and environment).
- **Databases**: a copy of each of its own databases in Forge's containers (Postgres, MySQL, MongoDB), in Forge's
  data folder.

States: **pending** (just taken), **working** (every service stayed healthy `working_after_minutes` after it with the
folder as it was), **broken** (a service went down with the folder as it was, or it is how the project was before
going back), **unverified** (the folder changed before it could be judged).

Taken: every `every_minutes` while files change; before going back; and before an agent run, a merge, a cleanup or a
deploy when those packages call `packages::checkpoints::checkpoint_before(e, project, reason)`.

## Going back and trying again

- **Go back to last working version** (the project page when it is red, the Checkpoints tab, MCP `go_back`): shows
  what changes (files, databases, dependencies), keeps the current state as a broken checkpoint, stops the project,
  puts files and databases back, starts it and checks its health. Still red: offers the working checkpoint before.
- **Try again**: hands the diff from the working checkpoint to the broken one (secrets redacted) and the crash report
  to an agent (`checkpoints::request_agent_task`: a `try_again` job of the `agents` package when installed, else a
  recorded request), which redoes the change in its own worktree.
- **For other packages**: `checkpoint_before(e, project, reason)` (cleanup before removing data, worktrees before a
  merge, deploys before they start, pipelines' `checkpoint` step, the agents / automation hooks) and
  `seed_database(e, from, into)` (a worktree's database from a Postgres copy).

## What it adds

- Window: project tab **Checkpoints** (switch, advanced options, list with working / broken badges, go back with
  preview, try again), the red-project banner "Go back to last working version", Settings section **Checkpoints**.
- MCP: `checkpoint` (take one now), `checkpoints` (list, last working, last go back), `go_back` (asks the person;
  `preview: true` only shows what would change).
- HTTP: `GET|POST /api/projects/:id/checkpoints`, `PUT .../checkpoints/settings`, `GET .../checkpoints/:cid/preview`,
  `POST .../checkpoints/:cid/go-back`, `POST .../checkpoints/try-again`, `GET|PUT /api/checkpoints/settings`.
- Tables: `checkpoint_points`, `checkpoint_projects`, `checkpoint_runs`.
- Background: every minute, judge pending checkpoints, take the due ones, prune hourly (older than `keep_days`; the
  last working one and the newest always stay). Ends at uninstall (`packages::Job`).

## Config (`packages/checkpoints.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `new_projects` | true / false | `true` | keep checkpoints of a project nobody switched (the per-project switch wins) |
| `every_minutes` | whole number | `30` | minutes between checkpoints, taken only while files change |
| `keep_days` | whole number | `7` | days a checkpoint is kept (the last working one always stays) |
| `include_databases` | true / false | `true` | copy the project's databases into each checkpoint |
| `working_after_minutes` | whole number | `3` | minutes every service must stay healthy before a checkpoint counts as working |
| `enabled` | true / false / empty | empty | per project only: keep checkpoints of this project |

`enabled` is per project only (empty in the global file: `new_projects` decides).

## Per project (`<repo>/.forge/checkpoints.md`)

The project's switch and advanced options live in its own file's front matter (PLAN-v5 §0.4; committable, so a
teammate gets the same): `enabled`, `every_minutes`, `keep_days`, `include_databases`. A key left out (or null) takes
the default above. The Checkpoints tab writes it (`PUT .../checkpoints/settings {enabled?, everyMinutes?, keepDays?,
includeDatabases?}`), an agent with `package_config_set {name: "checkpoints", projectId, values}`, a person by hand.

- The file wins; table `checkpoint_projects` is its cache, read only when the project's folder can't be (gone, a drive
  not there). No file: the defaults.
- Settings saved in the database before the files existed are written to each project's file once, at the first
  read (recorded in `_migrations` as `pkg:checkpoints:settings-files`); a file already there is kept.
- Never a secret value: only vault names.

## Uninstalling other packages

Uninstalling a package without `delete: true` takes a checkpoint first (when this package is installed) of every
project holding its data (`<repo>/.forge/<package>.md`, or rows of its tables naming the project); the answer lists
them under `checkpoints`. `delete: true` (which the person confirms) takes none.

## Setup

None: ready on install (needs git on this computer; the package's check says so).
