# Pitlane

**Your coding agent writes the code. Pitlane runs everything around it.**

Pitlane is one native app (Windows, macOS, Linux) that runs your projects' infrastructure while you and your coding
agent (Claude Code, or any MCP client) work on the code:

- **Run** every app of every project: start, stop, restart, auto-restart on crash, free ports picked for you.
- **Logs**: live output of every app, searchable (plain text or `/regex/`), kept on disk per day.
- **Databases in Docker**: PostgreSQL (with pgvector), Redis (Valkey), MongoDB, MySQL, Mailpit, Kafka, RabbitMQ, NATS,
  Meilisearch, ClickHouse. Started the first time a project needs one, stopped when nothing uses it.
- **Env vars and keys in a sealed vault** that agents can't read: agents see names (and lengths), never values. When
  an agent needs a value it asks you, and you type it into the app.
- **Environments**: Local, Sandbox, Production (or your own names), each with its own values; production actions
  need your click in the window.
- **Sharing over Tailscale**: send a running app to your own devices, one person, or anyone with a link.
- **Git profiles**: work and personal identities (name, email, SSH key) applied per folder, so every repo commits as
  the right person.
- **Deploy** to your own servers over SSH (Docker or static), with rollback.
- Optional packages: worktrees, checkpoints, security scans, cleanup, local HTTPS domains, pipelines, a phone app.

Nothing runs in the background until you need it: the engine starts when you open the window (or when an agent asks)
and exits by itself when nothing has run for a while. It is one binary (about 12 MB), with no Node, no browser and no
always-on containers.

> **The command is `forge`.** Pitlane was called Forge while it was private. The program, its command, its data
> folder and the Rust crate are still named `forge`, so everything below says `forge`.

![Projects](docs/screenshots/projects.png)

| | |
| --- | --- |
| ![A project's apps](docs/screenshots/overview.png) | ![Live logs](docs/screenshots/logs.png) |
| ![Keys: names only, never values](docs/screenshots/keys.png) | ![Databases in Docker](docs/screenshots/databases.png) |

## Install

Download from the [latest release](https://github.com/pyANSH/pitlane/releases/latest). Each release lists SHA-256 sums
in `SHA256SUMS`. The builds are not signed with a paid certificate yet, so Windows shows a warning the first time
(**More info**, then **Run anyway**).

| System | Download | How |
| --- | --- | --- |
| Windows (installer) | [pitlane-4.0.0-windows-x64-setup.exe](https://github.com/pyANSH/pitlane/releases/latest/download/pitlane-4.0.0-windows-x64-setup.exe) | Run it. Installs for you only (no admin rights) and can add `forge` to your PATH. |
| Windows (zip) | [pitlane-4.0.0-windows-x64.zip](https://github.com/pyANSH/pitlane/releases/latest/download/pitlane-4.0.0-windows-x64.zip) | Unzip anywhere and run `forge.exe`. Keep `forge-linux-x86_64` next to it: it is the engine Pitlane installs into WSL if you choose to run your projects there. |
| Linux x86_64 | [pitlane-4.0.0-linux-x64.tar.gz](https://github.com/pyANSH/pitlane/releases/latest/download/pitlane-4.0.0-linux-x64.tar.gz) | `tar xzf pitlane-4.0.0-linux-x64.tar.gz`, then run `./forge` (put it on your PATH, for example `~/.local/bin`). The window needs X11 or Wayland and OpenGL. |
| Android | [pitlane-4.0.0-android.apk](https://github.com/pyANSH/pitlane/releases/latest/download/pitlane-4.0.0-android.apk) | The phone companion (Phone package): pair it with a QR code from the window. |

macOS: build from source for now (below); there is no macOS download in this release.

Databases need Docker (Docker Desktop on Windows and macOS, Docker Engine or Podman on Linux). Sharing needs
[Tailscale](https://tailscale.com). Everything else is optional: Pitlane tells you what a project needs and can install
it for you.

## Use

```sh
forge                       # open the window (starts the engine if needed)
forge ls                    # projects and their apps
forge add <folder>          # add a project (folders inside your project folders are added by themselves)
forge start <project> [app] [--env staging]
forge stop|restart <project> [app]
forge logs <project> [app]
forge status
forge shutdown              # stop everything, including the engine
```

The [user guide](docs/GUIDE.md) walks through the window: the welcome tour, adding projects, crashes, keys,
databases, sharing and the keyboard. [docs/spec/FORGE-TOML.md](docs/spec/FORGE-TOML.md) describes the optional setup
file (`forge.toml`), and [docs/PACKAGES.md](docs/PACKAGES.md) the packages and how to write one.

## Claude Code (MCP)

Pitlane is an MCP server over stdio: `forge mcp`. Either:

- **Plugin** (MCP server, the hook that keeps `.env` values away from the agent, and two skills):
  ```
  /plugin marketplace add pyANSH/pitlane
  /plugin install forge@pitlane
  ```
  The plugin lives in [`plugin/`](plugin) and expects `forge` on your PATH.
- **Just the MCP server**:
  ```sh
  claude mcp add --scope user forge -- forge mcp
  ```
- **From the window**: Settings > Packages > Agents > **Connect Claude Code** writes the same configuration for you
  (it also knows T3 Code and Codex).

Then ask things like "start the shop backend and tell me why it crashes" or "give this project a Postgres". Agents see
a short list of everyday tools (list, start, stop, restart, logs, why it fails, env var names, ask you for a value,
databases, share, search code); one more tool, `more`, lists the rest by topic.

Other MCP clients: run `forge mcp` as a stdio server.

## Security model

- **Agents never see values.** Env values live in Pitlane's vault, sealed with a key in the data folder that only your
  user can read (`secret.key`). They go into an app's environment only when it starts. Agents get names and lengths;
  log lines and tool output pass a redactor that replaces every vault value (also base64, hex and URL-encoded) and
  anything shaped like a key, token or password.
- **The guard hook** (`forge hook guard-env`, installed with the plugin) refuses tool calls that would open `.env`
  files, Pitlane's key, database or raw logs, cloud credentials or private SSH keys, or print an environment. It
  stops accidents and the obvious tries; the engine's own checks (who is calling, what you approved) are the control.
- **Your click for what matters.** Production starts, deleting data, lifting limits and similar actions only work from
  the window; an agent's request waits for your approval there.
- **Local only by default.** The engine listens on `127.0.0.1`. Every request needs a credential: the window signs with
  its own key, the CLI and `forge mcp` send a token from the data folder. Sharing goes through Tailscale, never an open
  port.
- **Signed updates.** Self-updates are checked against the release public key compiled in (`keys/update-current.pub`).

Found a security problem? See [SECURITY.md](SECURITY.md): please report it privately.

## Data

`FORGE_HOME`, or: Windows `%APPDATA%\Forge`, macOS `~/Library/Application Support/Forge`, Linux
`~/.local/share/forge`. It holds `forge.db` (SQLite), `secret.key` (seals the vault) and `logs/`.

## Build from source

Needs Rust (edition 2024, a recent stable toolchain). On Linux the window also needs the usual X11/Wayland and OpenGL
development libraries.

```sh
cargo build --release                         # forge with its window: target/release/forge
cargo build --release --no-default-features   # engine, CLI and MCP only (no window)
cargo test
cargo clippy --all-targets -- -D warnings
```

- Windows from Linux: `cargo zigbuild --release --target x86_64-pc-windows-gnu` (needs [zig](https://ziglang.org) and
  [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild)).
- Linux packages from a built binary: `scripts/package-linux.sh --arch x86_64 --bin <forge> --out <dir>` (.deb and
  AppImage). macOS: `scripts/package-macos.sh --arch aarch64 --bin <forge> --out <dir>` (on a Mac).
- Android app: `mobile/android` (`./gradlew assembleRelease`; set `PITLANE_SIGNING` to a properties file with
  `storeFile`, `storePassword`, `keyAlias`, `keyPassword` to sign with your own key).
- Screenshots of every screen, without opening a window: `FORGE_SHOTS=/tmp/shots cargo test shots -- --ignored`.
- The website (`site/`): `python3 site/build.py` writes `site/index.html`.

Builds without `FORGE_UPDATE_KEY` set trust no update key, so they never self-update; that is fine for your own
builds.

## Layout

`src/engine.rs` projects, environments, databases, lifecycle · `store.rs` SQLite · `supervisor.rs` process trees ·
`logs.rs` · `vault.rs` sealing · `containers.rs` on-demand containers · `scout.rs` stack detection · `mcp.rs` ·
`api.rs` · `redact.rs` · `hook.rs` · `platform.rs` (every OS difference) · `ui/` the window (egui) · `ext/` feature
modules · `packages/` optional packages · `crates/` the setup file parser and per-environment containers ·
`mobile/android` the phone app · `site/` the website.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE).
