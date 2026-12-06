CREATE TABLE scan_preferences (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  gaming_provider TEXT REFERENCES llm_keys(provider) ON DELETE SET NULL
    CHECK (gaming_provider IN ('openai', 'anthropic')),
  snooze_until INTEGER NOT NULL DEFAULT 0,
  origin TEXT,
  started_at INTEGER,
  last_provider TEXT
);
INSERT INTO scan_preferences(id) VALUES (1);
