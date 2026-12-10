CREATE TABLE mail_preferences (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  driver TEXT NOT NULL DEFAULT 'auto',
  driver_config TEXT NOT NULL DEFAULT '{}',
  digest_enabled INTEGER NOT NULL DEFAULT 0,
  digest_to TEXT NOT NULL DEFAULT '',
  digest_min_score INTEGER NOT NULL DEFAULT 70,
  digest_include_closed INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL DEFAULT 0
);
INSERT INTO mail_preferences(id) VALUES (1);
