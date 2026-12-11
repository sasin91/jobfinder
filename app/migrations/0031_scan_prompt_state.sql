ALTER TABLE scan_preferences ADD COLUMN last_scan INTEGER NOT NULL DEFAULT 0;
ALTER TABLE scan_preferences ADD COLUMN manual_only INTEGER NOT NULL DEFAULT 0 CHECK (manual_only IN (0, 1));
UPDATE scan_preferences
SET last_scan = COALESCE((SELECT MAX(finished_at) FROM job_search_runs WHERE finished_at IS NOT NULL), 0)
WHERE id = 1;
