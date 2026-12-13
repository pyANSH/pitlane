//! # forge-manifest: `forge.toml`, the project setup file
//!
//! A pure library (no async runtime leaks out, no dependency on the main crate). Spec:
//! `docs/spec/FORGE-TOML.md`. Examples: `docs/spec/examples/*.forge.toml`.
//!
//! ## Read and check
//! - [`parse`]`(src) -> Result<Manifest, Problem>`: typed read; unknown keys are errors naming the key.
//! - [`load`]`(project_root)`: reads `<root>/forge.toml` ([`FILE_NAME`]).
//! - [`Manifest::validate`]`() -> Vec<Problem>`: everything Forge refuses (secret values written in the
//!   file, same port twice in one environment, `needs` naming nothing or a circle, `resources`/`before`
//!   outside a local environment, a `run` line the built-in shell can't run, `open = true` twice,
//!   unknown recipe, names that point at nothing...). [`check`]`(src)` = parse + validate.
//! - [`Problem`]` { line, path, message, fix }`: `line` is 1-based (0 = not from a file); `Display`
//!   prints "Line 12: <message> <fix>".
//!
//! ## Model ([`model`])
//! `Manifest { name, default_env, app, job, resource, env, tunnel, secret, check }`, maps keep file
//! order. `Env { safety, resources, before, aws, tunnels, values, app: Map<Override>, job: Map<Override> }`.
//!
//! ## Resolve (for the engine)
//! - [`Manifest::safety`]`(env) -> Safety` (Local < Shared < Production; the spec's default rule).
//! - [`Manifest::plan`]`(env, only: Option<&[&str]>) -> Result<StartPlan, Problem>`:
//!   `StartPlan { env, safety, aws, resources, tunnels, tunnel_ports, before: Vec<PlannedJob>,
//!   apps: Vec<PlannedApp> }`, apps in start order (needs first), per-environment changes applied.
//!   `PlannedApp { name, dir, run, kind: RunKind, port, open, health, needs, limits, runner, image,
//!   dockerfile, values (plain, incl. PORT), secrets (names only), gives (resource templates) }`.
//!   `plan.ports()`, `plan.open_app()`.
//! - [`Manifest::planned_app`] / [`Manifest::planned_job`]`(name, env)` for one app or a Run button.
//! - [`Manifest::secrets_for`], [`Manifest::open_app`], [`Manifest::env_names`], [`Manifest::default_env`].
//!
//! ## Built-in shell ([`shell`])
//! - [`classify`]`(run) -> RunKind { Builtin, Script { path, args }, NeedsBash(reason) }`.
//! - `shell::Command::new(line)`, then `.cwd(dir)`, `.env(name, value)`, `.inherit_env(bool)`, then
//!   `.spawn(|stream, line| ..) -> Result<Handle, String>`; `Handle::{wait() -> i32, try_wait(),
//!   is_running(), stop(), kill()}`. Output arrives line by line on reader threads (log and redact
//!   there). `.output()` collects it. Each command runs on its own thread (current-thread tokio +
//!   LocalSet). `[` is built in (same as `test`). Scripts (`x.sh`, `bash x.sh`) run in bash found by
//!   [`shell::find_bash`]: PATH on Linux/macOS; Git Bash, then `wsl.exe`, on Windows; else an error
//!   sentence.
//!
//! ## Private mode ([`private`])
//! - [`ensure_private`]`(root) -> io::Result<PrivateReport>`: adds `/forge.toml` and `/.forge/` to
//!   `.git/info/exclude` (enclosing repo and repos directly inside `root`); never runs git commands
//!   that change anything. [`is_private`]`(root) -> bool`, [`allow_commit`]`(root) -> io::Result<usize>`.
//!
//! ## Write
//! - [`to_toml`]`(&Manifest) -> String`: tidy, commented file; `parse(&to_toml(&m)) == Ok(m)`.

pub mod model;
pub mod parse;
pub mod plan;
pub mod private;
pub mod shell;
pub mod validate;
pub mod write;

pub use model::*;
pub use parse::{FILE_NAME, Problem, Spans, check, load, parse};
pub use plan::{Given, PlannedApp, PlannedJob, PortUse, StartPlan};
pub use private::{PrivateReport, allow_commit, ensure_private, is_private};
pub use shell::{RunKind, classify};
pub use validate::{looks_secret_name, looks_secret_value, url_has_password};
pub use write::to_toml;
