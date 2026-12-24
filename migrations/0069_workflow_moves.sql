-- Workflows being moved from another system: the list a person ticks off, which draft each became,
-- and what is still to check in it (a JSON list of notes). old_id is the other system's own id.
CREATE TABLE workflow_moves (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  old_id TEXT UNIQUE,
  workflow_id INTEGER,
  notes TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL
);
