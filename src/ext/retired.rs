//! Migrations of feature modules that are gone (objectives, portfolio, agents, crashes). Databases
//! that ran them keep their history, so the SQL stays here, byte for byte. Nothing reads these tables any more.

pub const OBJECTIVES: &str = r#"
CREATE TABLE objectives (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, title TEXT NOT NULL,
  statement TEXT NOT NULL DEFAULT '', success_metrics TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','paused','done')),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX objectives_project ON objectives(project_id, created_at);
CREATE TABLE milestones (
  id TEXT PRIMARY KEY, objective_id TEXT NOT NULL REFERENCES objectives(id) ON DELETE CASCADE, title TEXT NOT NULL,
  position INTEGER NOT NULL DEFAULT 0, due TEXT, created_at INTEGER NOT NULL);
CREATE INDEX milestones_objective ON milestones(objective_id, position);
CREATE TABLE tasks (
  id TEXT PRIMARY KEY, objective_id TEXT NOT NULL REFERENCES objectives(id) ON DELETE CASCADE,
  milestone_id TEXT REFERENCES milestones(id) ON DELETE SET NULL,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, title TEXT NOT NULL, brief TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo','doing','blocked','done')),
  position INTEGER NOT NULL DEFAULT 0, depends_on TEXT NOT NULL DEFAULT '[]', slug TEXT NOT NULL,
  branch TEXT, worktree_path TEXT, copy_project_id TEXT REFERENCES projects(id) ON DELETE SET NULL, t3_thread_id TEXT,
  db_branch TEXT NOT NULL DEFAULT '[]', preview_url TEXT, blocked_by TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, started_at INTEGER, done_at INTEGER, finish_requested_at INTEGER);
CREATE INDEX tasks_objective ON tasks(objective_id, position);
CREATE INDEX tasks_project ON tasks(project_id);
CREATE INDEX tasks_copy ON tasks(copy_project_id);
CREATE UNIQUE INDEX tasks_project_slug ON tasks(project_id, slug);
CREATE TABLE task_checks (
  id TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE, title TEXT NOT NULL,
  kind TEXT NOT NULL, spec TEXT NOT NULL, position INTEGER NOT NULL DEFAULT 0,
  last_status TEXT NOT NULL DEFAULT 'unknown' CHECK (last_status IN ('pass','fail','unknown')),
  last_run INTEGER, last_output_excerpt TEXT, approved INTEGER NOT NULL DEFAULT 1);
CREATE INDEX task_checks_task ON task_checks(task_id, position);
CREATE TABLE check_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT, check_id TEXT NOT NULL REFERENCES task_checks(id) ON DELETE CASCADE,
  status TEXT NOT NULL CHECK (status IN ('pass','fail','unknown')), output_excerpt TEXT, ms INTEGER, at INTEGER NOT NULL);
CREATE INDEX check_runs_check ON check_runs(check_id, at DESC);
CREATE TABLE plan_proposals (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  status TEXT NOT NULL CHECK (status IN ('proposed','accepted','rejected','superseded')),
  plan TEXT NOT NULL, created_at INTEGER NOT NULL, decided_at INTEGER);
CREATE INDEX plan_proposals_project ON plan_proposals(project_id, created_at DESC);
CREATE TABLE task_usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, at INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, cost_usd REAL,
  note TEXT NOT NULL DEFAULT '');
CREATE INDEX task_usage_task ON task_usage(task_id);
CREATE INDEX task_usage_project ON task_usage(project_id);
"#;

pub const PORTFOLIO: &str = "
CREATE TABLE project_scans (
  id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, ok INTEGER NOT NULL, error TEXT, summary TEXT, tools TEXT NOT NULL DEFAULT '{}', ms INTEGER);
CREATE INDEX project_scans_project ON project_scans(project_id, at DESC);
CREATE TABLE snapshots (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, created_at INTEGER NOT NULL,
  created_by TEXT NOT NULL CHECK (created_by IN ('auto','user')), note TEXT NOT NULL DEFAULT '', git_sha TEXT,
  branch TEXT, dirty INTEGER NOT NULL DEFAULT 0, tools TEXT NOT NULL DEFAULT '{}', env_names TEXT NOT NULL DEFAULT '[]',
  env_hash TEXT NOT NULL DEFAULT '', manifest TEXT, databases TEXT NOT NULL DEFAULT '[]', seq INTEGER NOT NULL DEFAULT 0);
CREATE INDEX snapshots_project ON snapshots(project_id, created_at DESC);
CREATE TABLE snapshot_restores (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  snapshot_id TEXT NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
  status TEXT NOT NULL CHECK (status IN ('pending','accepted','rejected','done','failed')),
  requested_by TEXT NOT NULL CHECK (requested_by IN ('mcp','user')), created_at INTEGER NOT NULL, decided_at INTEGER,
  result TEXT);
CREATE INDEX snapshot_restores_project ON snapshot_restores(project_id, created_at DESC);
CREATE TABLE routines (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, objective_id TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('run-checks','scan','deps-update','snapshot','checkpoint')),
  schedule TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, last_run INTEGER,
  last_status TEXT CHECK (last_status IN ('ok','failed')), last_summary TEXT, last_result TEXT,
  created_at INTEGER NOT NULL);
CREATE INDEX routines_project ON routines(project_id);
CREATE TABLE project_checkpoints (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE, enabled INTEGER NOT NULL DEFAULT 0,
  every_minutes INTEGER NOT NULL DEFAULT 15 CHECK (every_minutes BETWEEN 5 AND 1440),
  keep_days INTEGER NOT NULL DEFAULT 7 CHECK (keep_days BETWEEN 1 AND 90), last_at INTEGER, last_result TEXT,
  pruned_at INTEGER, updated_at INTEGER NOT NULL);
";

pub const AGENTS: &str = r#"
CREATE TABLE agent_sessions (
  id TEXT PRIMARY KEY, agent TEXT NOT NULL, origin TEXT NOT NULL, project_id TEXT, task_id TEXT, cwd TEXT,
  title TEXT NOT NULL DEFAULT '', state TEXT NOT NULL DEFAULT 'unknown', doing TEXT NOT NULL DEFAULT '',
  branch TEXT, worktree TEXT, base_branch TEXT, base_commit TEXT, thread TEXT, link TEXT, marker TEXT, claude_session TEXT,
  started_at INTEGER, updated_at INTEGER NOT NULL, ended_at INTEGER, merged_at INTEGER, cleaned_at INTEGER);
CREATE INDEX agent_sessions_updated ON agent_sessions(updated_at DESC);
CREATE INDEX agent_sessions_claude ON agent_sessions(claude_session);
CREATE TABLE agent_usage (
  day TEXT NOT NULL, cwd TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0, cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_write_5m INTEGER NOT NULL DEFAULT 0,
  cache_write_1h INTEGER NOT NULL DEFAULT 0, messages INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (day, cwd, model)) WITHOUT ROWID;
CREATE TABLE agent_usage_files (path TEXT PRIMARY KEY, size INTEGER NOT NULL, offset INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE agent_usage_seen (
  id INTEGER PRIMARY KEY, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, cache_read_tokens INTEGER NOT NULL,
  cache_write_5m INTEGER NOT NULL, cache_write_1h INTEGER NOT NULL) WITHOUT ROWID;
"#;

pub const CRASHES: &str = r#"
CREATE TABLE crash_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  service TEXT NOT NULL, at INTEGER NOT NULL, exit_code INTEGER, watcher INTEGER NOT NULL DEFAULT 0, up_ms INTEGER,
  restarts INTEGER NOT NULL DEFAULT 0, environment TEXT NOT NULL DEFAULT '', lines TEXT NOT NULL DEFAULT '[]');
CREATE INDEX crash_events_project ON crash_events(project_id, at DESC);
"#;
