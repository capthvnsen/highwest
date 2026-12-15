-- Tasks and the business time zone they are dated in. Ids use AUTOINCREMENT so a
-- deleted task's id never comes back with another task's history.
CREATE TABLE settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL CHECK (length(value) <= 1000)
) STRICT, WITHOUT ROWID;

INSERT INTO settings (key, value) VALUES ('time_zone', 'Etc/UTC');

CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  deal_id INTEGER REFERENCES deals(id) ON DELETE CASCADE,
  title TEXT NOT NULL CHECK (title != '' AND length(title) <= 200),
  due_at INTEGER,
  owner_email TEXT,
  done_at INTEGER,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  CHECK (contact_id IS NOT NULL OR deal_id IS NOT NULL)
) STRICT;
CREATE INDEX tasks_open_due ON tasks (due_at, id) WHERE done_at IS NULL AND due_at IS NOT NULL;
CREATE INDEX tasks_contact ON tasks (contact_id, done_at, due_at, id);
CREATE INDEX tasks_deal ON tasks (deal_id, done_at, due_at, id);
