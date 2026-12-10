ALTER TABLE application_inbox ADD COLUMN source TEXT NOT NULL DEFAULT 'imap'
    CHECK (source IN ('imap', 'tidemail'));
