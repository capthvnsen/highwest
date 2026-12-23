-- Posts to a workflow's address that could not be read, and when the last came. Nothing of what
-- they held is kept.
ALTER TABLE workflow_hooks ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workflow_hooks ADD COLUMN unread_at INTEGER;
