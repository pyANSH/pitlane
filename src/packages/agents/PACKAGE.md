# Agents

T3 Code and Claude Code connected in one click, agent jobs handed out by Forge, agentic workflow settings, and an
activity timeline per project.

Plan: PLAN-v5 §6, §8, §11.

## Needs

Nothing.

## What it adds

- **Settings > Agents**: "Connect Claude Code" and "Connect T3 Code" (preview of every change, file by file; each file
  backed up first; "Undo the last connect"), the preferred agent, and per job kind the agent tool, model and effort,
  and the agent limit per project.
- **Project tab "Activity"**: agent threads of the project (status, open the T3 thread, stop, start / try again,
  copy the brief), automation offers (when `automation` is installed), and the timeline (who, what, when, Undo when
  a checkpoint covers it).
- **CLI**: `forge connect claude|t3 [--yes]` (shows the changes, asks, writes with a backup), `forge connect --undo`.
- **Tables**: `agent_jobs`, `agent_activity`. **Background**: every 20 s it follows running threads and starts
  queued jobs when a slot frees; with `auto_connect` on, at engine start and then every minute it connects Claude
  Code and T3 Code where Forge's entry is missing (below).

### Connect: where each tool keeps its config

| Tool | What Forge writes |
| --- | --- |
| Claude Code | `$CLAUDE_CONFIG_DIR/.claude.json` (else `~/.claude.json`) `mcpServers.forge`; `settings.json` hooks (SessionStart `forge hook prompt`, PreToolUse `forge hook guard-env`); `skills/forge-share/SKILL.md` and `skills/forge-agents/SKILL.md` (`plugin/skills/`). Nothing when the `forge` plugin is enabled there. |
| T3 Code | every provider home in `~/.t3/userdata/settings.json` (`$T3CODE_HOME`): `claudeAgent` instances get the Claude Code writes in their `config.homePath`; `codex` instances get `[mcp_servers.forge]` in `$CODEX_HOME/config.toml` (`~/.codex`). T3's own environment-wide MCP list is not written. Paths: `connect::T3_SETTINGS`, `connect::CODEX_CONFIG`. |
| Claude Code in WSL, Forge on Windows | the same three writes in that Claude's home, through `\\wsl$\<distro>\home\<you>` (`.claude.json`, `.claude\settings.json`, `.claude\skills\`); the command is this `forge.exe` as WSL reaches it (`/mnt/c/.../forge.exe`, Windows interop). The distro and home come from the welcome's WSL probe (`ext::setup::agent::wsl_claude`). |
| Claude Code on Windows, engine in WSL | every Windows user folder with a Claude home (`/mnt/c/Users/<u>/.claude` or `.claude.json`): the same writes there, with the command `wsl.exe -d <distro> --exec <this forge>` before `mcp` / `hook prompt` / `hook guard-env`. |

`connect::Homes::with_bridges` finds the WSL side (the window's connect, `forge connect claude`, `auto_connect`);
`GET /api/agents` shows only this side's homes. T3 Code across WSL is not written (T3 keeps its own WSL runtime).

JSON files are edited in place: only the changed member is replaced; a file that isn't valid JSON is left alone.

**auto_connect** (`auto_connect: true`): what Forge wrote last for every entry is kept in
`<data>/agents/connected.json` (path, entry: `mcp`, `hooks`, `skill:<name>`, `codex`). An entry is written on its
own only when the tool's home is on this computer and the entry is missing and Forge never wrote it there, or when
it is still exactly what Forge wrote last (Forge updates its own entry). An entry the person changed, or took out
after Forge wrote it (Undo included), stays as it is. Every write is backed up first (same backups and Undo as the
button) and is a timeline line.

### Agent jobs (for other packages)

```rust
use crate::packages::agents::{AgentJob, JobKind, request_agent, record, Actor};
let mut job = AgentJob::new(JobKind::CrashFix, Some(&project_id), "Fix the crash of `api`", &brief);
job.worktree = Some("main".into());   // base of its own worktree (kinds that change code get one anyway)
job.source = "automation".into();
let v = request_agent(&e, job)?;       // {id, status, tool, thread, link, branch, ...}
record(&e, Some(&project_id), Actor::Automation, "Did something", Some(&checkpoint_id));
```

Kinds: `setup`, `crash_fix`, `qa`, `merge_conflict`, `dep_update`, `try_again`. Statuses: `manual` (no tool chosen:
the brief to copy), `queued` (the project's limit is reached), `starting`, `running`, `waiting` (needs an answer),
`done`, `failed`, `cancelled`. Every brief ends with Forge's rules (no secret values, never merge into a base branch,
never deploy to production) and is scrubbed of anything that looks like a secret.

How an agent is started (`launch.rs`, behind the `Launcher` trait): T3 Code with `t3 thread start --json [--provider
--model --option effort=] [--worktree BASE --branch B] <project> -` (the brief on stdin; a folder T3 doesn't know, "No
T3 Code project matches", is added with `t3 project add`), followed with `t3 thread show --json --messages 0`. The `t3`
CLI (PATH, else T3's selected runtime `~/.t3/wsl-runtime/<hash>/t3`) is T3's own trusted local client: as the same user
on the same computer it reaches the running T3 server (`userdata/server-runtime.json`) with T3's own local
credentials, so Forge never reads a T3 token and nothing needs pairing (`t3 pair` is for other devices). Claude Code
with `claude -p --output-format json [--model] [--effort] --permission-mode acceptEdits --allowedTools
mcp__forge,mcp__plugin_forge_forge [--mcp-config <forge>]` in the project folder, under the person's own Claude home
(`launch::claude_run_home`: `$CLAUDE_CONFIG_DIR`, the default home, T3's Claude provider homes; the first with Forge's
tools, else Forge's server is added for the run with `--mcp-config`).

Reach and Test (`Launcher::available` / `probe`): `GET /api/agents` `reach` says per tool whether Forge can start it
(how, or why not); `POST /api/agents/test/:tool` proves it and starts nothing (T3: `t3 thread list --json --project`
answers; Claude: `claude --version`). The window's "Set up with T3 Code" / "Set up with Claude Code"
(`POST /api/packages/:name/setup/agent {tool}`) and "Start in ..." on jobs (`POST /api/agents/jobs/:id/start {tool}`)
show only the tools that can be started; "Copy brief" stays as the fallback.

Worktrees of jobs that work on a branch: with the `worktrees` package installed, a Claude Code job gets a Forge
worktree first (`hooks::Worktrees::create`: branch B from BASE, its own ports and database, owner `claude:<job>`,
kind `thread`); `claude -p` starts in the project's folder inside it and the brief starts with where it works (and
the worktree's Forge project id). Without the package (or when making it fails) the brief starts with "make your own
worktree" (`git worktree add -b B ../<name> BASE`, never switch the checkout). T3 Code makes its worktree itself;
Forge adopts it right after the thread starts with the thread id as owner (`hooks::Worktrees::claim`), and the
worktrees scan gives any worktree on a job's branch that job's thread (`jobs::thread_for_branch`).

Package setups: `setup::request_agent_setup` calls `agents::request_setup`, which starts a `setup` job when a tool is
chosen for setups (or the person picked one) and records its thread on the setup request (`setup::set_thread`); the
package's `setup.job` is that job, read live (status, tool, link, since when).

### Hook points (`hooks.rs`)

Each uses the real package when it is installed on the engine, else a fallback:

| Hook | Real thing | Fallback |
| --- | --- | --- |
| `Checkpoints { take, restore }` | `checkpoints::checkpoint_before` / `go_back` | none taken; Undo only for env file moves (Forge's own undo) |
| `CrashReports { report }` | core `health::crash_reports` (log tail, commits, env names) plus `diagnose` | `diagnose` (redacted) |
| `Worktrees { run_checks, mark_ready, create, claim }` | `worktrees::core::check` / `mark_ready` (the phone's "waiting for a merge") / `new` (with `base`) / `scan` + `claim` | no checks; "ready" is a timeline line; no worktree (the brief asks for one); nothing to claim |

## MCP tools

| Tool | Gate | What |
| --- | --- | --- |
| `agent_jobs {projectId?, status?}` | free | the jobs and their threads |
| `agent_job {kind, projectId?, title, brief, worktree?}` | asks the person | hand a job to another agent |
| `activity {projectId, limit?}` | free | the project's timeline |

All behind `more` (topic "Agents"), only while the package is installed.

## HTTP

`GET /api/agents`, `GET|POST /api/agents/connect/:tool`, `POST /api/agents/connect-undo`, `GET|POST /api/agents/jobs`,
`GET /api/agents/jobs/:id`, `POST /api/agents/jobs/:id/start {tool?}|cancel`, `POST /api/agents/test/:tool`, `GET /api/agents/activity?project=`, `POST /api/agents/activity/:id/undo`.
Changes are the person's (the window).

## Config (`packages/agents.md`, per project `.forge/agents.md` on top)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `preferred` | one of t3 \| claude-code \| none | `none` | the agent Forge hands work to |
| `auto_connect` | true / false | `false` | connect Claude Code and T3 Code on their own where Forge's entry is missing (backup first; never over the person's changes) |
| `workflow` | text | `` | notes on how agents should work in these projects |
| `agent_for` | map | `{}` | per job kind: t3 \| claude-code \| preferred \| none |
| `model_for` | map | `{}` | per job kind: the model slug (empty: the tool's default) |
| `effort_for` | map | `{}` | per job kind: low \| medium \| high \| xhigh \| max |
| `max_agents_per_project` | number | `2` | agents running at once in one project (more wait in a queue) |
| `t3_provider` | text | `` | T3 Code provider instance used with a model (claudeAgent, codex...) |
| `secrets` | vault names | `[]` | vault names it uses (names only) |

Never a secret value: only vault names, in `secrets`. Checks: `agent_for`, `model_for` and `effort_for` name known job
kinds and valid values.

## Setup

- [ ] Find which agents are installed (T3 Code, Claude Code) and which one the person wants Forge to use.
- [ ] Connect Forge's MCP server to it and check that `packages` answers from inside a session.
- [ ] Save the choice with package_config_set {name: "agents", values: {preferred: ...}}.
- [ ] Finish with package_config_set {done: true}.

## Skill for agents

`plugin/skills/forge-agents/SKILL.md` (installed by connect next to `forge-share`, marked `forge-managed:forge-agents`;
a copy without the marker is the person's and stays): parallel work in a Forge worktree (`worktree_new`, never
`git worktree add` or a branch switch of the checkout), `package_config_set` after a package's setup steps (then
`done: true`), never read secrets (`env_names`, `set_env_from_user`), never merge into a base branch or deploy.

## Not built yet

- Codex (T3's `codex` provider) and T3 Code across WSL: connect writes only this side's Codex config.
- The Windows-side `guard-env` hook of an engine in WSL gets Windows paths (`C:\...`) it matches as text only.
