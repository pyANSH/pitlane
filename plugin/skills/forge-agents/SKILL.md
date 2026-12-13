---
name: forge-agents
description: How to work as an agent in a project Forge runs. Use when starting parallel work, a subagent, a worktree or a branch, when finishing the setup of a Forge package, or when a task touches keys, tokens, passwords or env files.
---
<!-- forge-managed:forge-agents (Forge updates this file; remove this line to keep your own copy) -->

# Working in a project Forge runs

Forge runs the user's projects and keeps track of every worktree, branch and agent. Use its MCP tools so the user
sees your work in the Forge window. Tools that aren't in your tool list are behind `more`
(`more {tool: "<name>", args: {...}}`).

## Parallel work: one Forge worktree each

- Before you start work in parallel (a subagent, a second task, an experiment), make a worktree with Forge:
  `worktree_new {projectId, name: "<branch>", owner: "<you or your thread>"}`. It makes the branch from the
  environment's base branch, gives it its own ports and database, and shows it in Forge with you as its owner.
  Work and commit inside the folder it returns.
- Don't make worktrees with `git worktree add`, and don't switch the branch of the main checkout. A worktree Forge
  didn't make still shows up in Forge, but without its own ports and database.
- `worktrees {projectId}` lists them with ahead / behind, uncommitted files and their last check;
  `worktree_check {id}` runs the project's checks in one.
- Never merge into a base branch (main, develop, the environment branches) and never remove a worktree you didn't
  make. Leave your branch ready and say so: the user merges (`worktree_merge` asks them).

## Setting up a Forge package

- Read the package's doc first: `package_doc {name}`. Follow its checklist.
- Save every result with `package_config_set {name, values: {...}}` as soon as you have it (add `projectId` for a
  project's own config), and finish with `package_config_set {name, done: true}`. Forge then runs the package's
  checks and marks it ready.
- Only vault names go in a config, never a value.

## Secrets

- Never read, print, copy or search env files, key files or credential stores (`.env*`, `*.pem`, `id_*`,
  `credentials.json` and the like). Forge blocks most of these reads anyway.
- You only ever see names: `env_names {projectId}`. When a value is needed, ask the user for it with
  `set_env_from_user` (they type it into Forge, not into the chat).
- Never put a secret value in a brief, a commit, a log line or a config file.

## Running things

Start, stop and watch apps with Forge (`start`, `restart`, `service_logs`, `diagnose`), not with dev servers in a
shell. Never deploy to production.
