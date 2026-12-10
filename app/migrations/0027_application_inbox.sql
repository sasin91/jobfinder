CREATE TABLE application_inbox (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    username TEXT NOT NULL,
    uid_validity INTEGER NOT NULL DEFAULT 0,
    last_uid INTEGER NOT NULL DEFAULT 0
);

-- A digest of the Message-ID (or message bytes when it has none) survives mailbox resets
-- and keeps an already processed confirmation from being imported again.
CREATE TABLE application_inbox_receipts (
    receipt TEXT PRIMARY KEY
) WITHOUT ROWID;
