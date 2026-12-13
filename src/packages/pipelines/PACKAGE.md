# Pipelines

AI-configurable pipelines: build, test and release steps an agent sets up and Forge runs.

Plan: PLAN-v5 §9. A project's pipelines live in its repo as `.forge/pipeline.yml` (committable, so teammates get
them). Forge runs them in the project's runner, keeps a run history with each step's result and log, and starts them
on their triggers. Agents read the file and propose changes; the person accepts the diff in the window.

## Needs

`agents`

## What it adds

- **Window**: a **Pipeline** tab on every project: an agent's proposal as a diff (Accept / Reject), the step list
  editor (pipelines, triggers, steps: kind, command, keep going if it fails, move, remove), Save, Run, and the runs
  with their status, steps and log.
- **MCP tools**:
  - `pipeline_get {projectId}`: the file's text, its pipelines, problems reading it, open proposals, last runs, and
    the default commands Forge would use. Free.
  - `pipeline_propose {projectId, yaml, why}`: the whole new file; checked, stored, shown to the person as a diff.
    Written only when they accept. Free.
  - `pipeline_run {projectId, pipeline?}`: runs a pipeline now. **Asks the person** (the card lists the steps and
    says when it merges or deploys). Returns the run id.
  - `pipeline_runs {projectId, limit?}`: runs, newest first, each step's status and one line. Free.
- **HTTP** (the window's): `GET|PUT /api/projects/:id/pipeline`, `POST .../pipeline/run`, `GET .../pipeline/runs`,
  `GET .../pipeline/runs/:run`, `POST .../pipeline/proposals/:pid/accept|reject`.
- **Tables**: `pipeline_runs`, `pipeline_steps`, `pipeline_proposals`. Logs: `<data>/pipelines/<project>/<run>.log`
  (the newest 50 runs per project are kept).
- **Background**: one thread every 30 s: `push` (the branch's HEAD moved), `worktree` (more git worktrees),
  `schedule` (daily at its time, local). One run at a time per project. Ends at uninstall (`packages::Job`).
- **Phone**: widget `pipeline-runs` (`pipelines::recent_runs(e, since_ms)`, also used by the daily digest).

## The file: `.forge/pipeline.yml`

```yaml
version: 1
pipelines:
  - name: ci
    triggers: [push, manual]          # push | worktree | schedule | manual (default: manual)
    steps:
      - scan
      - install                        # command picked from the project's files (npm/pnpm/yarn/bun, cargo, go, uv/pip)
      - test: { command: "npm test -- --ci", continue_on_error: true }
      - kind: deploy
        target: prod                   # a deploy target; default: the project's default target
        timeout: 600                   # seconds (1 to 7200)
  - name: nightly
    triggers: [schedule]
    schedule: "02:00"                  # local time; runs once a day, up to an hour late
    steps: [install, test, security]
```

Steps: `scan`, `install`, `test`, `security`, `qa-agent`, `build`, `checkpoint`, `merge`, `deploy`. Options:
`command` (install, test, build, scan, security), `continue_on_error`, `timeout`, `target` (deploy), `environment`
(command steps: whose vault values the command gets; default the project's environment). The first failed
step stops the run unless it says `continue_on_error`. **Never a secret value in the file**: Forge refuses commands
that look like they hold one; values live in Forge's vault.

Where steps run: `install`, `test`, `build` (and `scan` / `security` with a `command`) run in the project's container
when one of its services runs in a container that is up (`runner: container`), else in the project folder on this
computer. They get the vault values of the step's `environment` (default: the project's) in their process
environment, read as a service start reads them (group, then project layer, each environment's bases first; names
resolved per environment) plus `FORGE_ENV` / `FORGE_ENV_SAFETY`; in a container through `docker exec -e NAME`, so a
value is never on a command line. A production environment is refused (its values reach a process only from a start
in the window). The stored log is redacted as it is written (`run::Redacting`, whole lines through `redact`): no vault
value reaches `<data>/pipelines/...` in any form `redact` knows. `scan` / `security` run the security package's gate (fail at its
`block_at`; `scan` includes the git history), `qa-agent` makes a `qa` agent job (of the run's worktree when it is
one), `checkpoint` takes a checkpoint, `merge` merges the run's worktree with its `merge_mode` (conflicts go to an
agent); each is **skipped** with a sentence while its package is not installed. `deploy` uses the deploy package (fails with a sentence when it is not installed) and
waits until the deploy is healthy, failed or rolled back.

## Config (`packages/pipelines.md`, per project `.forge/pipelines.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `runner` | one of local \| container | `container` | where command steps run: the project's running container when it has one (else this computer), or always this computer |
| `pipelines` | list | `[]` | projects (ids) whose .forge/pipeline.yml the setup wrote or checked |

Checks: each project in `pipelines` has a `.forge/pipeline.yml` that reads without problems.

Never a secret value: only vault names, in `secrets`.

## Setup

- [ ] Read the project's existing CI files (GitHub Actions, GitLab CI, Bitbucket Pipelines) and the scripts it has.
- [ ] Write its pipelines with pipeline_propose {projectId, yaml, why} (format: package_doc pipelines); the person accepts the diff in the project's Pipeline tab.
- [ ] Finish with package_config_set {values: {pipelines: [<project id>]}, done: true}: done means each listed project's .forge/pipeline.yml reads without problems.
