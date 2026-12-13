# Writing a Forge package

PLAN-v5 §0: the core is small (projects, run / stop / restart, logs, health, vault, the window, `doctor`, base MCP,
the package manager). Every other feature is a **package** the person installs or leaves out. Phase A: first-party
packages are Rust modules compiled into `forge`, behind one trait. Code: `src/packages/`.

## Where things go

```
src/packages/
  mod.rs            the Package trait, the registry (ALL), install / uninstall, gating, HTTP, MCP and CLI of the manager
  config.rs         config files: paths, validation, secret refusal, log lines
  frontmatter.rs    the YAML front-matter subset (parse / write, body kept)
  setup.rs          setup requests and request_agent_setup (the T3 hook)
  registry/         the package registry on GitHub (index, sources, verification, install --all); mocked for now
  tests.rs          the manager's tests
  <name>/mod.rs     ONE package: its struct and `impl Package`   (git_insights/, local_domains/ for hyphenated names)
  <name>/PACKAGE.md what it does, its config, its tools, its setup brief (returned by package_doc)
src/ui/packages.rs  Settings > Packages, sidebar pages and project tabs of installed packages
src/ui/registry.rs  Settings > Packages > Browse (the registry)
```

Work only inside your package's folder plus, when you need them, new files of your own elsewhere (`src/ui/<yours>.rs`,
`src/ext/<yours>/`). The shared files you may touch are listed under "Registering" below; keep those edits to one line.

## The trait

```rust
pub trait Package: Sync + Send {
    fn name(&self) -> &'static str;                 // "worktrees": file names, MCP args, CLI
    fn title(&self) -> &'static str;                // "Worktrees"
    fn summary(&self) -> &'static str;              // one line
    fn doc(&self) -> &'static str;                  // include_str!("PACKAGE.md")
    fn needs(&self) -> &'static [&'static str]      // ["git"]: installed with it, can't be uninstalled under it
    fn version(&self) -> u32                        // config `version:`
    fn config(&self) -> &'static [Field]            // front-matter schema
    fn needs_setup(&self) -> bool                   // install opens a setup (status setting-up)
    fn setup_brief(&self) -> &'static str           // "- [ ] step" lines = the checklist
    fn migrations(&self) -> &'static [Migration]    // its own tables
    fn tables(&self) -> &'static [&'static str]     // emptied by uninstall {delete: true}
    fn tool_names(&self) -> &'static [&'static str] // MCP tools it owns (gated)
    fn tools(&self) -> Vec<Value>                   // their definitions (mcp::tool)
    fn call(&self, e, name, args) -> Option<Result<Value, String>>
    fn claims_route(&self, m, seg) -> bool          // its routes: 404 "not installed" while it isn't
    fn route(&self, e, m, seg, q, body) -> Routed
    fn background(&self, e)                         // spawn its threads (once per engine and install), with packages::job
    fn cli_verbs(&self) -> &'static [&'static str]
    fn offline_verbs(&self) -> &'static [&'static str] // verbs that never start the engine (a git hook)
    fn cli(&self, cmd, rest) -> Option<i32>
    fn ui(&self) -> UiHooks                         // pages, project_tab, settings
    fn phone_widgets(&self) -> &'static [&'static str]
    fn checks(&self, e, config) -> Vec<Check>       // its idea of "works": all ok = ready
    #[cfg(feature = "ui")] fn page(&self, id, app, ui)
    #[cfg(feature = "ui")] fn settings_ui(&self, app, ui)
    #[cfg(feature = "ui")] fn project_tab(&self, app, ui, project)
}
```

Everything but `name`, `title`, `summary` and `doc` has a default that does nothing. Start from a stub
(`src/packages/worktrees/mod.rs`) and fill in what you need.

## Gating: what "installed" switches

Installed state is the `packages` table (`packages::installed(e, name)`, `installed_set(e)`). Nothing of a package
exists for agents or the window while it is not installed:

| What | How it is gated (you do nothing beyond declaring it) |
| --- | --- |
| MCP tools | `tool_names()`: hidden from `tools/list` and `more`, refused by name and through `more` (agents and the person), `call` only reached while installed |
| HTTP routes | `route()` only called while installed; `claims_route()` makes `api::route` answer 404 with the sentence (also for core routes you own) |
| Background | `background()` runs at engine start while installed, or at install. Every loop takes `packages::job(e, name)` first and runs `while job.alive()`, sleeping with `job.sleep(d)` (wakes each second, false once cancelled): uninstall cancels it at once, no engine restart; an install again starts a new generation |
| CLI verbs | `cli_verbs()`: the CLI asks the engine and prints the sentence when not installed. `offline_verbs()` (a subset) never start the engine: they run as they are and check for themselves when an engine is up |
| Window | `ui().pages` in the sidebar, `ui().project_tab` after the core tabs, `ui().settings` in Settings, only while installed |

Every MCP tool also needs a gate in `authority::tool_rule` (reads `Free`; changes `Free` or an ask). A test fails
when one is missing. Give it a topic: `more {}` lists a package's tools under the package's title automatically.

## Tables: migrations

```rust
fn migrations(&self) -> &'static [Migration] {
    &[
        Migration { id: "1", sql: "CREATE TABLE IF NOT EXISTS worktrees (id TEXT PRIMARY KEY, ...);" },
        Migration { id: "2-stale", sql: "ALTER TABLE worktrees ADD COLUMN stale_at INTEGER;" },
    ]
}
fn tables(&self) -> &'static [&'static str] { &["worktrees"] }
```

- Each runs once, in a transaction, recorded in `_migrations` as `pkg:<name>:<id>`; at install and at every engine
  start while installed (so a new Forge can add one to an installed package). Ids are forever: append only.
- Never touch `ext::NAMES` / `ext::SCHEMAS` / `store::migrations()` for a package: those core slots are fixed.
- Prefix table names with your package (`worktree_*`) so packages never collide.
- `tables()`: emptied (rows deleted, schema kept) by `uninstall {delete: true}`; kept otherwise.
- Give per-project rows a `project_id` (or `project`) column: uninstall without `delete` finds the projects holding
  the package's data through it (and `<repo>/.forge/<name>.md`) and, with `checkpoints` installed, takes a checkpoint
  of each first (`packages::projects_with_data`; the answer lists them under `checkpoints`, the approval card says how
  many). `delete: true`, which the person confirms, takes none.

## Config: Markdown + YAML front matter

Global: `<data dir>/packages/<name>.md`. Per project: `<repo>/.forge/<name>.md` (committable). Front matter is the
machine part, the body is notes, the setup brief and a `## Log`:

```rust
fn config(&self) -> &'static [Field] {
    &[
        Field { key: "base_branches", kind: Kind::Map, default: "{ dev: develop, prod: main }", about: "..." },
        Field { key: "max_worktrees", kind: Kind::Int, default: "20", about: "..." },
        Field { key: "mode", kind: Kind::OneOf(&["ask", "auto", "off"]), default: "ask", about: "..." },
        Field { key: "secrets", kind: Kind::Secrets, default: "[]", about: "vault names only" },
    ]
}
```

- Kinds: `Text`, `Int`, `Bool`, `List`, `Map`, `OneOf(words)`, `Secrets` (vault names). `default` is inline YAML.
- `package`, `version`, `status` are Forge's (status: `not-set-up | setting-up | ready | needs-attention`).
- Validation refuses unknown keys, wrong types, and **any value that looks like a secret** (token prefixes, JWTs,
  private keys, `user:password@` URLs, long random strings, a non-name under a key named like `password` / `token` /
  `key`). Only vault names go in config; values go in the vault (`set_env_from_user`).
- Read and write with `packages::config::read` / `config::write` (validates, atomic, keeps the body) or the
  manager's `config_set`. The YAML subset: scalars, quoted strings, flow `[..]` / `{..}`, block lists and maps,
  comments. No anchors, tags or multi-line scalars (long text goes in the body).
- Read your package's settings at run time with `config::read(&config::global_path(e, "<name>"))`.
- Per-project settings go in `<repo>/.forge/<name>.md` (same schema; write only the keys the project sets: a key
  left out takes the global default). A table may cache them for when the folder can't be read, never the other way
  round (`checkpoints` does this, with a one-time move of its old rows to the files).

## Setup (done by an agent, §0.3)

`needs_setup() = true` and a `setup_brief()` whose steps are `- [ ] ...` lines. On install Forge writes the config
(defaults, the brief in the body, status `setting-up`) and calls `setup::request_agent_setup(e, pkg, project, brief)`:
it records the request; the window shows the checklist with "Copy brief" and "Check again". **The T3 integration
(PLAN-v5 step 5) starts the agent thread inside `request_agent_setup` and records its link with
`setup::set_thread`.** The agent reads `package_doc`, does the work, saves with
`package_config_set {name, values, log}` and ends with `done: true`: Forge validates, runs `checks()`, and marks the
package `ready` (closing the request) or `needs-attention`.

Write `checks()` so they test the real thing (a branch exists, a name answers over HTTPS), not what the agent says.

## MCP and HTTP of the manager (core)

- MCP: `packages`, `package_search`, `package_install` (from the registry) and `package_uninstall` (both ask the
  person: `authority::Rule::Package`, cards from `registry::install_gate` and `packages::gate`), `package_config_get`,
  `package_config_set`, `package_doc`. All under `more` topic
  "Packages".
- HTTP: `GET /api/packages`, `GET /api/packages/:name`, `GET /api/packages/:name/config[?project=]` (agents may
  read); `POST .../install`, `POST .../uninstall {delete?}`, `PUT .../config {project?, values, log?, done?}`,
  `POST .../check` (the person's).
- CLI: `forge package list | search [words] | install <name> ... | --all [--yes] | uninstall <name> [--delete] | config <name>`.
- Registry: `GET /api/packages/registry`, `POST .../registry/refresh`, `PUT .../registry/sources`, `POST .../registry/install` (see Registry).

## Registry: finding packages on GitHub

Code: `src/packages/registry/` (`mod.rs` index, verification, install, gate, routes, CLI; `source.rs` the sources),
window: `src/ui/registry.rs` (Settings > Packages > Browse).

**Sources.** GitHub repos, in order (a name found in an earlier one wins). Default `pyANSH/pitlane`
(`source::DEFAULT_REPO`); the person adds and removes repos under Browse > Sources (setting
`packages.registry.sources`, `owner/repo` only). A repo publishes its index as the asset `forge-packages.json` of its
latest release: `https://github.com/<owner>/<repo>/releases/latest/download/forge-packages.json`
(`source::index_url`).

**Index format** (`format: 1`):

```json
{"format": 1, "packages": [{
  "name": "worktrees", "title": "Worktrees", "summary": "...", "version": 1, "needs": ["git"],
  "min_forge_version": "4.0.0",
  "download_url": "https://github.com/pyANSH/pitlane/releases/download/v4.0.0/worktrees-1.forgepkg",
  "sha256": "<hex of the bundle>", "signature": "<hex Ed25519 over the entry's statement>",
  "permissions": {"docker": true, "network": false, "vault": ["GITHUB_TOKEN"], "git": true},
  "changelog": "..."
}]}
```

The signature covers `Entry::statement()`: name, version, the bundle's SHA-256, needs, min_forge_version and the
permissions, so what the person is shown before installing is what was signed. It is checked with the release keys
compiled into Forge (`update::release_keys`, `update::manifest::verify`: the same check as updates); then the bundle is
downloaded and must match its SHA-256; a Forge older than `min_forge_version` refuses it.

**Mocked for now.** `RegistrySource` has two sources: `GitHubSource` (HTTPS through ureq, only github.com hosts) and
`MockGitHubSource`, the default while `FORGE_REGISTRY` is unset or `mock` (`FORGE_REGISTRY=github` uses the real one).
The mock's index is built from the compiled-in packages as if downloaded from `pyANSH/pitlane` (fake URLs under its
releases, each package's own version, bundles signed by a key made for that process); other repos publish nothing in
the mock. "Downloading" verifies the mock entry and enables the compiled-in module. In real mode a compiled-in package's
bundle is downloaded and verified, then the module is enabled; a package that is not compiled in is refused (Phase B
bundles are not supported yet). The window and `package_search` say `mock: true` (a "mock registry" chip).

**States.** `available`, `installed`, `update` (the index has a later version than the installed row: Update runs its
new migrations and records the version), `unsupported` (not compiled in).

**Installing.** Needs are resolved from the index, needs first (`registry::plan`).

- Window: Browse > Install / Update (`POST /api/packages/registry/install`, the person's).
- MCP: `package_search {query?}` (free read). `package_install {name | names: [..] | all: true, projectId?}` asks the
  person: the card lists each package with its version, source and permissions, and what it brings along.
- CLI: `forge package search [words]`, `forge package install <a> <b> ... | --all [--project <id>] [--yes]`. The CLI
  talks to the engine as an agent (the agent token), so it asks in the window and waits for the answer. `--yes` counts
  only when stdin is a terminal: the CLI then writes a one-use grant (`<data>/packages/terminal-grant.json`: the hash of
  a fresh nonce, the exact request, two minutes) and sends the nonce; the gate lets that exact request through once.
  No MCP tool or route writes that file, so an agent's call (with or without a made-up nonce) still asks.

## UI

Draw with `src/ui/theme.rs` only (`card_fit`, `section`, `item`, `btn`, `badge`, `callout`, `note`, `empty_state`,
`tok()` colours). Declare where you show up in `ui()`, then implement the matching method:

```rust
fn ui(&self) -> UiHooks {
    UiHooks { pages: &[PageHook { id: "worktrees", title: "Worktrees" }], project_tab: Some("Worktrees"), settings: None }
}
#[cfg(feature = "ui")]
fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) { crate::ui::worktrees::page(app, ui) }
```

Put the drawing code in your own file (`src/ui/<name>.rs`, registered with one `pub(crate) mod` line in
`src/ui/mod.rs`); fetch from the engine with `app.fetch(key, "/api/...", every)` and act with `app.act(...)`. The
screenshot test (`src/ui/shot.rs`, ignored by default) reads canned data: add yours there to see it.

## Registering a package

1. `src/packages/<dir>/mod.rs` + `PACKAGE.md`.
2. `pub mod <dir>;` and one line in `ALL` in `src/packages/mod.rs` (alphabetical module list; `ALL` in window order).
3. Gates for new tools in `authority::tool_rule`.

Tests every package gets for free (`packages::tests::every_package_is_consistent`): unique name, PACKAGE.md, known
needs without loops, valid defaults, owned tools exist and have a gate, a checklist when it needs setup. Add your own
tests in your folder (`#[cfg(test)] mod tests;`), creating engines with `Engine::open(tmp)` and
`packages::install(&e, "<name>", None)`.

## Packages today

| Package | State | Wraps |
| --- | --- | --- |
| `databases` | built (was core) | `containers.rs`, `connect` (mcp.rs), `ext::dbguard` routes and `database_sizes`, the Databases page. The disk guard's watch stays in core. |
| `deploy` | built (was the Deploy extra) | `ext::deploys` |
| `share` | built (was core) | `ext::network` (Tailscale shares), the Sharing page and project tab |
| `git` | built (was core) | `ext::git` profiles; accounts (GitHub / GitLab / Bitbucket), sync, publish, pull requests, auto setup applied by an agent with the person's approval (`git_setup_apply`), secret commit hook (its rules plus `security::rules`; offline, never starts the engine); Git page and tab |
| `git-insights` | built | commit graph, calendar, frequency (GitHub / GitLab activity APIs, Bitbucket best effort from owned repos' commits); Insights tab |
| `worktrees` | built | Forge-owned worktrees, base branch per env, checks, merge (checkpoint first; `pr` through git), cleanup, seeding from a checkpoint; adopted worktrees get their owner (agent job thread, T3 thread from T3's database, Claude session / subagent from `.claude/worktrees/<name>`) in the scan that finds them |
| `agents` | built | T3 Code / Claude Code connect (also across WSL; `auto_connect`; skills `forge-share` and `forge-agents`), `request_agent(e, AgentJob)` for every package (Claude Code jobs in their own Forge worktree, T3 jobs' worktrees claimed), activity timeline; hooks into checkpoints, health, worktrees |
| `automation` | built | new project / crash (core `health::subscribe`, one job per service per hour) / dotenv events handled by agent jobs |
| `checkpoints` | built | core health checks (`src/health.rs`) for "working", hidden git refs, `docker exec` database copies; `checkpoint_before(e, project, reason)` for other packages; per-project settings in `.forge/checkpoints.md`; a checkpoint before another package's uninstall |
| `security` | built | own secret rules (`security/rules.rs`), OSV, `envplus::files` move to vault; `security::gate` before deploy / push |
| `cleanup` | built (was 3.10's dockerclean) | Docker list and removal, archive, disk view, log retention; `cleanup::checkpoint_before` hook for checkpoints |
| `local-domains` | built (HTTP + HTTPS) | own name proxy; local CA (`rcgen`, name-constrained) + rustls listener on 443 / 18443; Trust button (person only); `Engine::service_view` URLs |
| `team` | built | `.forge/project.yml`, join links, key sharing (X25519), key expiry; Team page and project tab |
| `pipelines` | built | `.forge/pipeline.yml`, runner (command steps get the vault values of their environment; logs redacted as stored), run history, triggers; Pipeline project tab |
| `phone` | built | its own Tailscale / LAN listener for the Forge Android app (`mobile/android`): pairing QR, health, approvals, alerts over SSE, `/forge.apk`; Settings > Phone |

Upgrades: a database from before packages gets `databases`, `share` and `git` installed (and `deploy` when the old
Deploy extra was on: switched on, or it had targets or deploys), once, by the `core-packages` migration
(`packages::seed_existing`). A fresh install starts with none.
