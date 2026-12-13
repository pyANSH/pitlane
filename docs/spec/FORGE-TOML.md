# `forge.toml`: the file format (phase 0 of RETHINK-2, 2026-12-03)

Status: draft for review. No engine code reads this yet. Plan and reasons: `../RETHINK-2.md`.

One `forge.toml` describes one project: what runs, what it needs, where, and which values are secret. Forge keeps
no second copy. Values of secrets are never in this file.

## 1. Where the file lives

- In the project root, committed, so a teammate or an agent gets the same setup.
- **Private mode** for repos where you don't want to commit it (a work repo): Forge adds `forge.toml` and
  `.forge/` to `.git/info/exclude`. The files are still in the folder and still editable; git ignores them.
  storefront starts in private mode.
- A folder of several repos (storefront holds `shop-api`, `shop-web`, `shop-mcp`) has one file in the outer
  folder. Each app names its own sub-folder with `dir`.

Next to it:

```
forge.toml
.forge/
  compose.yaml      containers, standard Docker Compose
  scripts/*.sh      longer scripts
  data/             SQLite files and other local data (never committed)
```

## 2. Sections

### Top

```toml
name = "storefront"            # slug: lower-case letters, digits, dashes
default_env = "local"     # optional, "local" when missing
```

### `[app.<name>]`: something that keeps running

| Key | Meaning | Default |
| --- | --- | --- |
| `dir` | folder from the project root | `.` |
| `run` | the command (section 4) | required |
| `port` | the port it listens on; Forge sets `PORT` and gives it a stable address | none (a worker) |
| `open` | `true` on the one app a person opens in a browser | `false` |
| `health` | path that answers when it is ready, like `/health` | none |
| `needs` | apps and resources that start first | `[]` |
| `limits` | `{ cpus = 2, memory = "4g" }` | none |
| `runner` | `host` or `container` | `host` |
| `image` / `dockerfile` | for `runner = "container"` | Forge picks from the stack |
| `values` | plain settings, `{ LOG_LEVEL = "debug" }` | `{}` |
| `envs` | environments it exists in | all |

Limits are enforced by Docker for container apps on every system. For host apps: Linux control groups, Windows
job objects; on macOS they are advice only and the window says so.

### `[job.<name>]`: something that runs once and ends

Seeds, migrations, benchmarks, end-to-end tests. Same keys as an app without `port`, `open`, `health`, plus
`timeout_seconds`. A job has a Run button and a last result. It never starts by itself unless an environment
lists it in `before`.

### `[resource.<name>]`: a container Forge runs for you

```toml
[resource.postgres]
use = "postgres@17"                  # built-in recipe and version
gives = { DATABASE_URL = "{url}" }   # names the apps get; also {host} {port} {user} {password} {database}
keep = "persistent"                  # or "session": data deleted every time the environment stops

[resource.search]
compose = "opensearch"               # your own service in .forge/compose.yaml
gives = { ELASTICSEARCH_URL = "http://{host}:{port}" }

[resource.files]
use = "s3"
buckets = ["uploads", "$EXPORT_BUCKET"]   # $NAME takes the bucket name from a setting
```

Recipes: `postgres`, `mysql`, `mongo`, `valkey`, `opensearch`, `s3`, `mailpit`, `kafka`, `rabbitmq`, `nats`,
`meilisearch`, `clickhouse`. `forge add postgres` writes both the block here and the service in
`.forge/compose.yaml`. `sqlite` is a recipe without a container: a file under `.forge/data/`.

### `[env.<name>]`: where it runs

```toml
[env.local]
resources = ["postgres", "valkey", "search", "files"]
before = ["migrate", "seed"]         # jobs, in order, before the apps

[env.links-test]                     # a second local environment with its own containers and data
resources = ["postgres", "valkey"]
before = ["links-seed"]
app.api.run = ".forge/scripts/api-links.sh"    # a per-environment change to one app

[env.sandbox]
safety = "shared"
aws = { profile = "shop-sandbox", region = "us-east-2" }
tunnels = ["sandbox-postgres", "sandbox-search"]
```

- `safety`: `local`, `shared` or `production`. When missing: `local`, `dev`, `test` and any environment that
  lists `resources` are local; `prod`, `production`, `live` are production; everything else is shared.
  An agent can raise it, never lower it.
- Each environment is its own Compose project, `forge-<project>-<env>`. Two local environments never share data.
- `before` jobs run only where safety is local.
- `resources` is not allowed in a shared or production environment: those reach real services through
  secrets and tunnels.

### `[tunnel.<name>]`: a private cloud address on a local port

```toml
[tunnel.sandbox-postgres]
kind = "aws-ssm"
via = "i-033700eec2e4d93ab"          # the server that can reach it (the window fills this from a picker)
host = "$SANDBOX_DB_HOST"            # a setting, so the address is not in the file
port = 5432
local_port = 5432
```

A tunnel opens when an environment that lists it starts, or when you press Connect. Never when Forge starts.
It closes when that environment stops.

### `[secret]`: names of hidden values

```toml
[secret]
OPENAI_API_KEY = { apps = ["api"], required = true, note = "LLM calls" }
JWT_SECRET     = { apps = ["api", "mcp"], required = true, local = "generate" }
```

`local = "generate"` lets Forge make a random value for local environments, so a new project starts with nothing
to type. Values are set in the window, on the phone or with `forge env set NAME` (a hidden prompt; it refuses
when no person is at the terminal).

### `[check.<name>]`

```toml
[check.node]
before = true
needs_tool = "node>=20"

[check.api-up]
after = "api"
run = "curl -fsS http://localhost:$PORT/health"
```

Built in, with no entry needed: Docker answers when a resource is used, ports are free, required secrets have a
value, the AWS sign-in is valid when the environment has `aws` or `tunnels`.

## 3. Instances: a second checkout of the same project

Not in the file. `forge instance add tkt4908 --app web=.wt-tkt4908-web` means "run this project again, with the
`web` app from that folder". An instance has its own port block (main's ports plus 100 per instance), its own
environment containers (`forge-storefront-local-tkt4908`) and its own row on the Running screen. Apps without an
override are shared with main unless you ask for a copy.

## 4. Commands and scripts

A `run` value is one of:

1. **A line for the built-in shell.** Runs the same on Windows, macOS and Linux, no bash needed.
2. **A script path** ending in `.sh`. Runs in bash: native on macOS and Linux, Git Bash or WSL on Windows,
   always available inside a container.

### What the built-in shell can do (tested 2026-12-03)

Candidate: the `deno_task_shell` crate, version 0.33.3 (the shell behind `deno task`). I ran the same 18 lines
on Linux and on native Windows (cross-built, run outside WSL).

| Works the same on both | |
| --- | --- |
| `a && b`, `a \|\| b`, `a ; b`, `a \| b`, `a &` | yes |
| `NAME=value cmd`, `export NAME=value`, `$NAME`, `$(cmd)` | yes |
| `mkdir -p`, `cp`, `mv`, `rm -rf`, `cat`, `echo`, `sleep`, `test -f / -d / -e`, `exit n`, `false` | yes, built in |
| programs on the PATH (`git`, `node`, `npm`, `docker`) | yes; a missing one gives exit 127 |
| one redirect (`> file`) | yes |

| Does not work | What Forge does |
| --- | --- |
| `if`, `for`, `while`, `case`, functions | The validator says "this line needs bash: move it to a script" |
| two redirects on one command (`> f 2>&1`) | same message |
| `[ -f x ]` | Worked on Linux only by accident (the system's own `[`). Forge registers `[` as a built-in so it is the same everywhere. |

So short lines are safe everywhere and anything with logic is a `.sh` file. That matches how storefront already
works: 11 of its 12 entries are `.sh` files.

Not tested yet: the crate inside Forge's engine (it needs an async runtime Forge does not use today), signals
when stopping a process tree on Windows, and macOS.

## 5. What Forge refuses

- A secret value written in `forge.toml`, `.forge/compose.yaml` or a script (only `$NAME` and `${NAME}`).
- Two apps with the same port in one environment.
- `needs` that names nothing, or a circle.
- `resources` or `before` in an environment that is not local.
- A `run` line the built-in shell can't run.

`forge check` prints each problem with the line number. Agents get the same list from the validate tool.

## 6. storefront, mapped

Every entry Forge has for storefront today, and where it goes. Taken from the live engine's own list; I did not read
the scripts (the env guard blocks that, correctly).

| Today | In the new file |
| --- | --- |
| `shop-api`, port 8080, wrapped in `systemd-run` for limits | `[app.api]` with `limits`; its script moves to `.forge/scripts/api.sh` |
| `shop-web`, port 3007, same wrapper | `[app.web]`, `open = true`, `limits` |
| `shop-mcp`, port 3030 | `[app.mcp]` |
| `api-links-test`, port 8080 again | not a second app: `[app.api]` started in `[env.links-test]`, which has its own database |
| `web-links-test`, port 3000 | `[app.web]` in `[env.links-test]` |
| `api-table-candidates` (another checkout, seed then start) | an instance with `--app api=shop-api-table-candidates`, and a `[job.table-candidates-seed]` in that environment's `before` |
| `web-tkt4908` (worktree `.wt-tkt4908-web`, port 3008) | an instance with `--app web=.wt-tkt4908-web` |
| `dedup-bench`, `dedup-onetime`, `table-candidates-e2e` | `[job.*]` |
| `opensearch-links` (a script on port 19202) | `[resource.search]`, recipe `opensearch@2.19.1` |
| `redis` (a `redis-server` on the host) | `[resource.valkey]` |
| project `storefront-local` (OpenSearch and S3 from scripts) | `[resource.search]`, `[resource.files]`; the project goes away |
| projects `shop-api`, `shop-web`, `shop-mcp`, group "storefront" | go away: they are the three apps |
| `docker-compose.yml` in storefront (Postgres with pgvector, version 16) | adopted as `[resource.postgres]` with `compose = "postgres"` |
| 3 AWS tunnels, auto-start | `[tunnel.*]`, listed in `[env.sandbox]`; open only with it |
| shared `forge-postgres`, database `storefront_dev` (30 GB) | `forge-storefront-local` with its own volume |

Result: 12 services, 5 projects and 1 group become 3 apps, 4 jobs, 4 resources, 3 environments and 2 instances
in one file. Nothing is left without a place. Three entries used port 8080 at once; in the new shape that can't
happen, because they are one app in different environments or instances.

## 7. Two small projects

A backend and a frontend (`ai-workflow`):

```toml
name = "ai-workflow"

[app.web]
dir = "ai-workflow-fe"
run = "npm run dev"
port = 5173
open = true
needs = ["api"]

[app.api]
dir = "ai-workflow-be"
run = "npm run dev"
port = 3000
```

Python and a web app (`datakit`):

```toml
name = "datakit"

[app.api]
run = "uvicorn main:app --reload --host 127.0.0.1 --port $PORT"
port = 8002

[app.web]
dir = "web"
run = "npm run dev"
port = 5173
open = true
needs = ["api"]
```

For a project like these, `forge init` writes the file from what it finds, as "Open a folder" does today.

## 8. Questions this draft leaves for phase 1

- Async runtime: bring one in for the built-in shell, or run it on its own thread with a small runtime.
- Whether an instance may override `values`, not only folders.
- The exact words of each validator message.
