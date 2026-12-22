-- The "Alert the team" workflow step.

-- A number a workflow names a person by, so no definition holds an address, and the mobile an
-- admin saved for their alerts by text: who saved it, and when they said the person agreed.
ALTER TABLE staff ADD COLUMN id INTEGER;
ALTER TABLE staff ADD COLUMN mobile TEXT;
ALTER TABLE staff ADD COLUMN mobile_by TEXT;
ALTER TABLE staff ADD COLUMN mobile_at INTEGER;
UPDATE staff SET id = (SELECT count(*) FROM staff s WHERE s.email <= staff.email);
CREATE UNIQUE INDEX staff_id ON staff (id);
CREATE TRIGGER staff_numbered AFTER INSERT ON staff WHEN new.id IS NULL
BEGIN
  UPDATE staff SET id = (SELECT coalesce(max(id), 0) + 1 FROM staff) WHERE email = new.email;
END;

-- One row for each person a step alerts. They have no contact, which the outbox needs, so they
-- wait here, are counted apart from customer messages and show in no conversation.
CREATE TABLE team_alerts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  node_id TEXT NOT NULL,
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  person TEXT NOT NULL,
  to_addr TEXT NOT NULL DEFAULT '',
  subject TEXT NOT NULL,
  body TEXT NOT NULL,
  -- Who set the run off: each has its own share of a person's hour and day.
  cause TEXT NOT NULL CHECK (cause IN ('team', 'outside', 'agent')),
  state TEXT NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued', 'sending', 'sent', 'failed', 'unconfirmed', 'discarded')),
  error_code TEXT,
  attempt INTEGER NOT NULL DEFAULT 0,
  due_at INTEGER NOT NULL,
  sent_at INTEGER,
  created_at INTEGER NOT NULL,
  UNIQUE (run_id, node_id, person)
) STRICT;
CREATE INDEX team_alerts_queued ON team_alerts (channel, due_at) WHERE state = 'queued';
CREATE INDEX team_alerts_person ON team_alerts (person, channel, created_at);
CREATE INDEX team_alerts_made ON team_alerts (created_at);
