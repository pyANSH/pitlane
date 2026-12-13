# Forge user guide

Forge is one window for every project you work on. It starts your apps, shows their output, gives them databases,
keeps their secrets, and lets Claude Code do all of that for you without ever seeing a secret value.

Nothing runs in the background until you need it: the engine starts when you open Forge (or when Claude asks for it)
and stops by itself when nothing has been running for a while.

## Install

| | |
| --- | --- |
| Windows | Unzip `forge-<version>-windows-x86_64.zip` anywhere (for example `C:\Tools\Forge`) and run `forge.exe`. Keep `forge-linux-x86_64` next to it: Forge uses it if you choose to run your projects inside WSL. |
| Linux | Unpack `forge-<version>-linux-x86_64.tar.gz` and run `./forge` (put it on your PATH, e.g. `~/.local/bin`). |
| macOS | Run `forge` from the macOS download. |

Databases need Docker (Docker Desktop on Windows and macOS, Docker Engine or Podman on Linux). Everything else is
optional: Forge tells you what a project needs and can install it for you.

## The welcome tour

The first time you open Forge it walks you through setup in about a minute. You can skip it at any time; everything
it sets is also in **Settings**, which has **Show the welcome tour** to see it again.

1. **Where should your projects run?** (Windows only) Pick **Windows**, or **WSL (Linux)** and the distro. With WSL,
   the window stays on Windows while your projects, toolchains and databases run inside Linux, next to your code.
   Forge installs its Linux engine in the distro if it isn't there yet. You can switch later in **Settings > Where
   Forge runs**, or from a terminal with `forge wsl use <distro>` / `forge wsl off`.
2. **Where do your projects live?** The folders that hold your projects (by default `~/projects/personal` and
   `~/projects/work`). **Find projects now** adds every project inside them. New folders you create there later are
   added by themselves.
3. **Your toolbox**: what this computer already has (Git, Node.js, Python, Docker…). **Install what's missing** does
   it for you, or skip it: a project asks when it needs something.
4. **Where env values live**: on this computer, sealed in Forge's own vault (nothing to set up).
5. **Bring Claude Code along**: copy the one command shown and run it in a terminal.

## Home: Running now

Forge opens on **Home**. One glance answers what is running, where, and what needs you.

- **On top, what needs you**: an agent waiting for your answer, a value an agent asked for, an app that stopped with
  an error (**What's wrong?**), an AWS sign-in that ran out (**Sign in**), Docker not running (**Start Docker**).
- **Then one card per running project**, with where it runs: **Local** (this computer), **Shared** (a server others
  use) or **Live** (real users). Each card lists its apps (state, address, **Open**, **Logs**), the databases Forge
  runs for it in Docker (with their size, **Browse**), its private connections to AWS (open or closed) and its share
  links. **Stop** and **Share** are on the card.
- **Nothing running**: Home says so and lists your recent projects with **Start**.

## The sidebar

**Home**, **Projects**, **Needs you** (questions and approvals agents are waiting on; the number is how many),
**Logs**, **Databases**. Under **This computer**: **Ports**, **Sharing**, **AWS**, **Other computers**, **Git**,
**Tools** (what Forge needs installed; it moves up with a count when something is missing). **Settings** is the gear
at the bottom. The meters at the bottom open **This computer** (what each project uses). **Data** (inside a
database) opens from **Browse** on a database.

**Extras**: features most people don't need are hidden until you switch them on in **Settings > Extras**, one switch
each: Deploy, Objectives and plans, Design, Insights (Portfolio, History, Agents and what they cost), Android,
Templates, Code index. Switched on, they show under **Extras** in the sidebar and in the project's **More** menu.
Nothing is deleted when you switch one off. A feature you already used on this computer starts switched on.

## Projects

The **Projects** page lists every project with its state (green dot: running, red: crashed), its services and their
ports. Each card has one main button: **Start** when it's stopped, **Open** (opens it in your browser) and **Stop**
when it's running, or **What's wrong?** when it crashed. The **•••** menu has the rest: Restart, Start with staging
or prod values, Logs, Env vars, Open in editor, Open a terminal, Show the folder, Remove from Forge.

**+ Add project** offers these ways in:

- **New from a template** (when **Templates** is on in Settings > Extras): Next.js, React (Vite), Node API, FastAPI,
  Go, Django, Rails, Laravel and more. Forge creates the folder, makes the first git commit and adds it.
- **Open a folder**: a project already on your computer. Forge reads it (it changes nothing) to find how to run it.
- **Clone from git**: paste a GitHub, GitLab or any git link. Forge clones it with the right git identity (work or
  personal) and adds it.

The first time you start a project whose dependencies were never installed, Forge runs the install first (`npm
install`, `pnpm install`, `yarn`, `bun install` or `uv sync`, following the lockfile). If a project's usual port is
taken, Forge moves it to the next free one and tells you in its logs.

Click a project to open it. It has five tabs:

- **Overview**: its apps (state, port, command; Start/Stop/Restart; **•••** for What's wrong? and editing the
  command, folder or port), **Add an app**, the connections map (**Map connections**: an agent labels everything the
  project talks to), **Databases and group**.
- **Logs**: live output; filter with the search box and All / Warnings / Errors.
- **Keys and settings**: the values your app gets, per place it runs. Only names are shown, never values. Every
  project starts with three; **Rename** gives any of them your own name (its values stay) and **New environment**
  adds more.
- **Data**: the databases Forge runs for it, their size, and **Browse** to look inside.
- **Settings**: what it needs on this computer, with a switch for **Make it work** (an agent sets it up).

**More** holds the rest: **Terminal**, **Sharing**, **Setup file** (how it runs, `forge.toml`), **Safety and
backups**, **History** (what happened, with switches for crashes and key changes), **GitHub**. Extras that are on add
their tabs here too: Deploy, Objective, Decisions, MCP, Runner, Agents.

## When something crashes

A red toast tells you, wherever you are. Open the project and press **What's wrong?**: Forge reads the recent output
and explains the likely cause in plain words (a missing env var, a missing dependency, a taken port, a command that
isn't installed…). When the cause is a missing env var, a **Set NAME** button takes you straight to Env vars with
the name filled in; save the value with **Save and restart**.

## Env vars and secrets

Values go into Forge's vault and only into your app's environment when it starts. They are never shown in
Forge and never given to Claude: Claude sees names and lengths only, and when it needs a value it asks you, and you
type it into Forge. **Bring in values you already have** imports `.env` files from the project folder or pasted
`KEY=value` lines.

## Databases

**Databases** lists the shared databases and queues: PostgreSQL, Redis (Valkey), MongoDB, MySQL, Mailpit (catches the
emails your app sends), Kafka, RabbitMQ, NATS, Meilisearch, ClickHouse. Give a project one from its **Overview** tab
(**Databases and queues > Add**): it gets its own database and user, and the connection URL goes into an env var
(`DATABASE_URL`, `REDIS_URL`…). A database starts when an app that uses it starts and stops when nothing has used it
for a while (Settings).

## Claude Code

Run this once in a terminal (Windows with WSL: in your WSL terminal; the tour shows the exact command):

```sh
claude mcp add --scope user forge -- <path to forge> mcp
```

Then ask Claude things like "start the shop backend and tell me why it crashes" or "give this project a Postgres".

Claude sees a short list of everyday agent tools: list, start, stop and restart apps, read their logs, find out why one
fails, key names (never values), ask you to type a value, give an app a database and look inside it, share an app, AWS
sign-in state, switch where a project runs, add or make a project, search code, read and propose the setup file, and
wait for your OK. One more tool, `more`, lists the rest by topic and runs them with the same checks.

**Settings > Extras** switches parked features on or off: Deploy, Objectives, Design, Insights, Android, Templates and
the code index tools. A feature you already use starts on; the rest start off. When one is off, Claude doesn't see its
tools and is told to ask you to switch it on. Code search always works. **Agent tools: all** in the same place lists
every tool to Claude, as before.

## The rest of the sidebar

- **Ports**: what is listening on this computer.
- **Sharing**: share links, your devices, gateways.
- **AWS**: sign in to your AWS accounts and open private connections to databases there.
- **Other computers**: your other computers running Forge. To **use another computer completely**, on that computer
  set **Use this Forge completely** to Allow for the one you sit at; picking it in the switcher then runs this whole
  window there. **Updates**: a new Forge reaches your paired computers by itself and installs once nothing is
  running there.
- **Git**: your git identities (work, personal), so each repo commits with the right name, email and SSH key.
- **Tools**: what Forge and your projects need installed, with Install buttons.
- Extras, when on: **Deploy** (where projects deploy), **Objectives** (what a project should achieve and the checks
  that prove it), **Design** (new apps sketched before they exist), **Portfolio**, **History**, **Agents** and
  **Agent costs** (Insights), **Android**, **Code index**.

**Workspaces** (top of the sidebar) show only some projects and features, each with its own git identity, for
example "Work" and "Personal".

## Keyboard

| Keys | |
| --- | --- |
| Ctrl K (Cmd K) | command palette: go anywhere, start/stop/restart anything |
| g then g / p / w / l / d / o / s | Home, Projects, Needs you, Logs, Databases, Ports, Settings |
| / | search |
| j k, arrows, Enter | move, open (Projects) |
| s · S · r · o | start/stop · start with another environment · restart · open the app |
| l · e · z · t | logs · env vars · editor · terminal |
| 1-9 · Backspace | project tabs · back |
| ? | all shortcuts |

## Troubleshooting

- **"waking up…" for a long time**: the engine didn't start. Run `forge daemon` in a terminal to see why.
- **WSL: the engine doesn't start**: run `forge wsl` to see which distro is used, and `forge wsl off` to go back to
  Windows. The first start of a distro can take a few seconds.
- **A database won't start**: is Docker running? The **Databases** page says when Docker isn't installed.
- **Wrong port opens**: edit the service's port in **Overview > ••• > Edit command, folder, port**.
- **Start over**: Settings > **Stop everything and the engine**; Forge's data lives in `%APPDATA%\Forge` (Windows),
  `~/Library/Application Support/Forge` (macOS) or `~/.local/share/forge` (Linux).
