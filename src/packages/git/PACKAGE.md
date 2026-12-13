# Git

Everything git, zero config (PLAN-v5 §2, §11 "Keys safe"):

- **Profiles**: an author, an SSH key, hosts, folder rules and remote rules. Apply writes them, after showing the
  plan and keeping a backup, as `includeIf` entries in the global gitconfig and SSH host aliases in
  `~/.ssh/config`, inside Forge's markers. Private keys never leave `~/.ssh`: Forge reads `.pub` files only.
- **Auto setup**: reads the global gitconfig (and its includeIf files), `~/.ssh/*.pub`, gh and glab sign-ins,
  credential helpers and every project's remotes, and proposes profiles with the reasons. The person applies them
  on the Git page (backup kept), or an agent asks to with `git_setup_apply`: the approval card shows the plan (each
  profile's author, key, hosts, folders, remote rules, signing and why) and the approved run writes exactly that.
- **Accounts** on GitHub, GitLab and Bitbucket: browser sign-in (OAuth device flow; GitHub and GitLab, when this
  build has Forge's sign-in apps: `FORGE_GITHUB_CLIENT_ID` / `FORGE_GITLAB_CLIENT_ID`), a token the person types in
  the window (Bitbucket: user name + app password), or the token gh / glab is already signed in with. Tokens live
  only in Forge's sealed vault (owner `package:git`, environment `accounts`, names like `GIT_GITHUB_ADA`); agents
  and the database see names only.
- **Profile check**: each profile on each host is *valid*, *key missing*, *no account*, *key not on account* or
  *email not verified*. **Fix** adds the profile's public key to its account through the host's API.
- **Sync** per project: background fetch on a timer, ahead / behind per branch, pull (fast-forward only unless the
  person picks rebase or merge), push (never forced), publish a local folder as a new GitHub / GitLab / Bitbucket
  repo (secret-looking files stop it), pull / merge requests listed with their checks and created from the current
  branch.
- **Clone and join**: pick an account, search its repos, clone into the projects folder of the matching profile
  with that profile's author and SSH alias, added as a project.
- **Secret commit hook**: a `pre-commit` hook in every project's repo (on by default) runs `forge git-hook
  pre-commit`, which blocks staged dotenv files, private keys and lines that look like secrets (token prefixes,
  private key blocks, JWTs, passwords in URLs, secret-named keys with real-looking values). A line with
  `forge:allow-secret` passes; `--no-verify` skips once. Forge never replaces a hook it didn't write and leaves
  repos with `core.hooksPath` (husky, lefthook) alone. The hook never starts Forge: with an engine running it asks it
  for the config (the package uninstalled: the commit passes); without one it reads `<data>/packages/git.md` itself and
  scans offline. Exit codes stay: 3 from Forge blocks (the hook exits 1), anything else passes. The rules are `packages::git::secrets::{scan_text,
  scan_line, secret_file}`, plus the `security` package's rules (`security::rules`, high and critical) on each added
  line, so one set of token shapes stops a commit and shows in a security scan.
- **Push** (`git_sync push`, `create_pr`): with the `security` package installed its gate runs first
  (`security::gate(e, project, "push")`); findings at its `block_at` stop the push.
- **Pull requests from another branch**: `create_pr` takes `head` (the worktrees package's `mode: pr` uses it).

## What it adds

- Window: the **Git** page (accounts, profiles with their state and Fix, auto setup, clone, the hook), a **Git**
  project tab (branches, ahead / behind, fetch / pull / push / publish, pull requests), **Settings > Git profiles**.
- MCP: `git_status`, `git_sync`, `git_pr`, `git_accounts`, `git_clone`, `git_setup_apply` (asks the person, with
  the plan in the card) (under `more`, topic "Git").
- HTTP: `/api/git/*` (see `src/packages/git/mod.rs`).
- CLI: `forge git-hook pre-commit` (what the hook runs; exit 3 blocks; an offline verb: never starts the engine).
- Tables: `git_profiles`, `git_accounts`, `git_fetches` (emptied by uninstall with `delete: true`).
- Background: fetch of projects due (`fetch_minutes`), hooks kept in place every 10 minutes, accounts re-checked
  every 6 hours.

## Config (`packages/git.md`)

| key | type | default | about |
| --- | --- | --- | --- |
| `secret_hook` | yes / no | `true` | install the pre-commit hook in every project's repo (off: Forge removes its hooks) |
| `secret_hook_allow` | list | `[]` | path globs the hook lets through (`fixtures/*.pem`) |
| `auto_fetch` | yes / no | `true` | fetch every project's remotes in the background |
| `fetch_minutes` | whole number | `15` | minutes between background fetches of a project |
| `pull_mode` | ff-only \| rebase \| merge | `ff-only` | how Pull joins the remote's commits |

Never a secret value: only vault names.

## Setup

None: ready on install. Agents can help: `git_accounts {action: "propose"}` shows what auto setup would do,
`git_setup_apply {profiles?}` applies it once the person allows it (or they apply it on the Git page), `git_accounts {action: "sign_in", host}` starts a browser sign-in (show the
person the code), `git_accounts {action: "list"}` shows which profiles need a fix and `fix_key` fixes one.
