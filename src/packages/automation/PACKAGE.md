# Automation

New projects, crashes and dotenv files handled by agents on their own.

Plan: PLAN-v5 §5, §11 (agent dependency updates).

## Needs

`agents`

## What it adds

Off by default: `enabled: true` globally, or in a project's `.forge/automation.md` (which wins for that project).
Each event is `agent` (Forge does it now), `ask` (an offer on the project's Activity tab; the person presses "Do it")
or `off`.

| Event | What happens |
| --- | --- |
| a new project | env / secret files into the vault (after a checkpoint, envplus move), git identity from the profiles, a setup brief, a `setup` agent job, Make it work |
| a service crashes | the crash report (hook) goes to a `crash_fix` job on its own branch (one per service per hour, also when crashes come in together) |
| an agent finished on its branch | the worktree's checks (hook), then marked ready to merge |
| a dotenv file appears later | checkpoint, then the move into the vault (each file once) |
| weekly (`dep_updates: weekly`) | a `dep_update` job on its own branch |

Limits: agents never see secret values (files move into the vault without an agent; briefs are scrubbed), never
merge into a base branch, never deploy to production. Every action is on the project's timeline, with its undo
(the checkpoint, or Forge's own undo of an env file move).

- **Settings > Automation**: the switch, the mode per event, weekly dependency updates.
- **Table** `automation_offers`. **Background**: crashes as they happen (core `health::subscribe`, event `crashed`,
  handled in a thread of their own); a round every 15 s for the rest (new projects, env files, finished jobs, the
  weekly schedule). Its first round only notes what is there: nothing from before is acted on.
- **HTTP**: `GET /api/automation`, `GET /api/automation/offers?project=`, `POST /api/automation/offers/:id/do|dismiss`,
  `POST /api/automation/run {projectId, event, subject?}` (the person's).
- No MCP tools: agents see its work through `agent_jobs` and `activity`.

### Wiring for other packages

Uses `agents::hooks` (checkpoints, crash reports, worktrees): when those packages register, automation uses them
with no change here. Crashes come from the core health event (`health::subscribe("automation", on_health)`, kind
`crashed`); the hour's limit per service is kept in memory per engine and by the jobs already recorded.

## Config (`packages/automation.md`, per project `.forge/automation.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `enabled` | true / false | `false` | automation on (a project's file switches it for that project) |
| `on_new_project` | one of agent \| ask \| off | `ask` | a new project: an agent sets it up, ask first, or nothing |
| `on_crash` | one of agent \| ask \| off | `ask` | a service crashes |
| `on_dotenv` | one of agent \| ask \| off | `ask` | a dotenv file appears on disk |
| `on_worktree_done` | one of agent \| ask \| off | `agent` | an agent finished on its own branch: checks, ready |
| `dep_updates` | one of off \| weekly | `off` | a dep_update agent job every week |

Never a secret value in this file.

## Setup

- [ ] Ask the person which events an agent may handle on its own and which ones should ask first.
- [ ] Save on_new_project, on_crash, on_dotenv, on_worktree_done and dep_updates with package_config_set.
- [ ] Switch it on with enabled: true (globally, or in one project's config with projectId).
- [ ] Finish with package_config_set {done: true}.
