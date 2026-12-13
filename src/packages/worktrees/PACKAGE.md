# Worktrees

Forge-owned worktrees: base branch per environment, ahead/behind, QA, merge and cleanup (PLAN-v5 §3, §11 "seeded
database per worktree", "limits per project").

## Needs

`git`

## What it adds

- **New worktree** (`worktree_new`, `forge worktree new <name> [--env dev]`, the Worktrees tab): branch `<name>` from
  the environment's base branch (`NewOpts::base` starts it from another branch, tag or commit: agent jobs use the
  branch the project is on), worktree under `<Forge data>/worktrees/<project>/<slug>`, its own ports and database
  tenant (a worktree instance), an owner (person, agent, or a T3 / Claude Code thread). A missing base branch falls
  back to the repo's current branch, with a note. Refused beyond `max_worktrees`.
- **Adoption**: a background scan (every minute) of `git worktree list` in every project's repo. Worktrees made by
  plain `git worktree add`, Claude Code (`.claude/worktrees`), T3, Codex, Cursor or Forge's instances show up in
  that scan (origin `adopted`, `source` says who made them), with their owner when Forge can tell
  (`core::owner_of`), else "unknown":
  - a branch of an agent job (`agents` package): that job's thread (kind `thread`);
  - T3 Code (`~/.t3/worktrees/<repo>/t3-<id>`): the thread T3's own database (`userdata/statev2.sqlite`,
    `projection_threads.worktree_path`, read-only) records for that folder;
  - Claude Code (`.claude/worktrees/<name>`): `claude:<session id>` when the name holds a session id (kind
    `thread`), else `claude-code:<name>` (subagents: `agent-<id>`, kind `agent`).
  Adopted ones still "unknown" get their owner in a later scan once Forge can tell; `core::claim` fills it by branch
  (the agents package claims a T3 job's worktree right after the thread starts). Gone ones are dropped.
- **Tracking** per worktree: ahead / behind its base and its upstream, uncommitted files, last commit, owner, running,
  stale (no commit for `stale_after_days`), merged, last Check.
- **Check**: runs `check_commands` (else picked from the stack: `npm test` / `pnpm run lint` / `cargo test` /
  `go test ./...` / `python -m pytest` / `make test`) in the worktree and records passed / failed with each command's
  tail. `qaReview` hands a QA review to an agent (recorded as `handoff`; with the `agents` package installed a `qa`
  agent job, conflicts a `merge_conflict` job, its id in `handoff.job`).
- **Merge**: preview (commits, diff stats, conflicts from `git merge-tree --write-tree`, git 2.38+), then merge,
  squash or rebase into the base, several in order, stopping at the first conflict (which can be handed to an agent).
  The base is checkpointed first: a checkpoint of the checkpoints package when it is installed and on for the
  project, else a ref `refs/forge/checkpoints/<base>-<ms>`. A base checked out somewhere is merged in that folder
  (refused while it has uncommitted changes); otherwise the branch ref is moved without touching any folder. A merge
  never pushes. `mode: pr` opens a pull / merge request through the git package (`create_pr` with `head`: it pushes
  the branch, never forced).
- **Ready to merge**: `core::mark_ready` (the agents hook, after an agent's checks passed) and `waiting_for_merge`
  (the phone's digest).
- **Cleanup**: remove a worktree with its instance (stopped, ports freed, own database dropped), its folder (never
  with uncommitted changes) and its branch when merged; bulk "remove merged" and "remove stale".
- **Seeded database**: `seed_script` runs in a new worktree with its own database URLs; `seed_from_checkpoint` restores the
  parent's newest checkpoint with a Postgres copy into the worktree's own tenant (`checkpoints::seed_database`;
  Postgres only: MySQL and Mongo copies name their source database).
- Window: the project's **Worktrees** tab (table, chips, Check / Preview / Merge / Remove, bulk actions, base-branch
  editor) and a global **Worktrees** page.

## MCP tools

| tool | what | gate |
| --- | --- | --- |
| `worktree_new` | `{projectId, name, env?, owner?, thread?}` | free |
| `worktrees` | `{projectId?, rescan?}` list with status | free |
| `worktree_check` | `{id, wait?, qaReview?}` | free |
| `worktree_merge` | `{id \| ids, mode?, preview?, handConflicts?, cleanup?}` | asks the person (preview and `pr` free) |
| `worktree_remove` | `{id, keepBranch?}` or `{projectId?, merged \| stale}` | asks the person |

## Config (`packages/worktrees.md`, per project `.forge/worktrees.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `status` | not-set-up \| setting-up \| ready \| needs-attention | | Forge's: set by install and checks |
| `base_branches` | map | `{ dev: develop, staging: staging, prod: main }` | the branch each environment's worktrees start from |
| `max_worktrees` | whole number | `20` | most worktrees at once (per project) |
| `stale_after_days` | whole number | `7` | a worktree with no commit for this long counts as stale |
| `check_commands` | list | `[]` | commands Check runs (empty: picked from the stack) |
| `seed_script` | text | | fills a new worktree's own database |
| `seed_from_checkpoint` | yes/no | `false` | seed from the latest checkpoint's dump (checkpoints package) |
| `merge_mode` | merge \| squash \| rebase | `merge` | how Merge puts a branch into its base |
| `secrets` | vault names | `[]` | vault names it uses (names only) |

The project's file wins over the global one, key by key. Never a secret value: only vault names, in `secrets`.

## Setup

- [ ] List the repo's long-lived branches (`git branch -r`) and pick the base branch for dev, staging and prod.
- [ ] Save them with package_config_set {name: "worktrees", values: {base_branches: {...}}}.
- [ ] List existing worktrees (`git worktree list`) and note in the log which ones Forge should adopt.
- [ ] Finish with package_config_set {done: true}: done means every environment has an existing base branch.
