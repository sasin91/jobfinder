-- Task manager history: every finished job and every child step underneath it, with timing and
-- resource totals (inclusive of descendants on parent rows).
CREATE TABLE task_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  parent_id INTEGER REFERENCES task_history(id) ON DELETE CASCADE,
  root_id INTEGER,
  depth INTEGER NOT NULL DEFAULT 0,
  kind TEXT NOT NULL,
  what TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'completed' CHECK (status IN ('completed', 'failed', 'stopped')),
  started_at INTEGER NOT NULL,
  finished_at INTEGER NOT NULL,
  duration_ms INTEGER NOT NULL DEFAULT 0,
  paused_ms INTEGER NOT NULL DEFAULT 0,
  provider TEXT,
  model TEXT,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  bytes INTEGER NOT NULL DEFAULT 0,
  cpu_ms INTEGER NOT NULL DEFAULT 0,
  peak_rss_kb INTEGER NOT NULL DEFAULT 0,
  child_count INTEGER NOT NULL DEFAULT 0,
  model_calls INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_task_history_roots ON task_history(parent_id, started_at DESC, id DESC);
CREATE INDEX idx_task_history_root ON task_history(root_id, id ASC);
