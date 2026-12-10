ALTER TABLE scan_preferences ADD COLUMN auto_write_top_matches INTEGER NOT NULL DEFAULT 3 CHECK (auto_write_top_matches >= 0);
