CREATE TABLE mail_processed_replies (
  message_id TEXT PRIMARY KEY,
  match_id INTEGER REFERENCES matches(id) ON DELETE SET NULL,
  detected_status TEXT NOT NULL DEFAULT '',
  applied_status TEXT NOT NULL DEFAULT '',
  sender TEXT NOT NULL DEFAULT '',
  subject TEXT NOT NULL DEFAULT '',
  processed_at INTEGER NOT NULL
);
CREATE INDEX mail_processed_replies_match ON mail_processed_replies (match_id);
