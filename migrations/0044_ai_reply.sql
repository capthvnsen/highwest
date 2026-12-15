-- The "AI reply" step (workflow canvas C9). A run waits here while Cx Agent answers the contact's
-- newest message through its own pipeline, one turn a message.

-- inbound_id: the message the step asked about, none when the contact never wrote.
-- turns_before: the last turn there was then, so an answer made earlier is known.
-- since: when the step was due, so one from before a restore is known.
CREATE TABLE step_asks (
  run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  node_id TEXT NOT NULL,
  inbound_id INTEGER,
  goal TEXT NOT NULL CHECK (length(goal) <= 300),
  turns_before INTEGER NOT NULL,
  since INTEGER NOT NULL,
  PRIMARY KEY (run_id, node_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX step_asks_inbound ON step_asks (inbound_id);

-- A run that ends, however it ends, asks for nothing more.
CREATE TRIGGER runs_end_drops_asks AFTER UPDATE OF state ON runs
WHEN new.state NOT IN ('running', 'waiting') BEGIN
  DELETE FROM step_asks WHERE run_id = new.id;
END;

-- Set when anything but a person or a reply released a wait in the run: its AI replies are drafts.
ALTER TABLE runs ADD COLUMN drafts_only INTEGER CHECK (drafts_only IN (0, 1));

-- Set on a turn an "AI reply" step asked for: 1 where it may go by itself, 0 where it only drafts.
ALTER TABLE cx_turns ADD COLUMN step_auto INTEGER CHECK (step_auto IN (0, 1));
