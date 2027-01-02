-- Phones hear of more than messages: new leads, bookings, missed calls, tasks that are due and
-- messages that failed. Each kind is on for every phone until its person turns it off there.
ALTER TABLE phones ADD COLUMN quiet TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(quiet));
-- When its push service last took one, and when the last one failed (none once one goes through).
ALTER TABLE phones ADD COLUMN reached_at INTEGER;
ALTER TABLE phones ADD COLUMN failed_at INTEGER;
-- Its push service no longer knows it. Nothing is sent; opening HighWest on it puts it right.
ALTER TABLE phones ADD COLUMN gone INTEGER NOT NULL DEFAULT 0 CHECK (gone IN (0, 1));

DROP TRIGGER phones_hear_in;
DROP TRIGGER phones_hear_waiting;

-- Both tables are rebuilt so that a row can be about something other than a message. The release
-- before this one still reads and writes them: it passes over what is not a message.
CREATE TABLE phone_news_new (
  id INTEGER PRIMARY KEY,
  message_id INTEGER UNIQUE REFERENCES messages(id) ON DELETE CASCADE,
  event_id INTEGER UNIQUE REFERENCES events(id) ON DELETE CASCADE,
  at INTEGER NOT NULL
) STRICT;
INSERT INTO phone_news_new (message_id, at) SELECT message_id, at FROM phone_news;
DROP TABLE phone_news;
ALTER TABLE phone_news_new RENAME TO phone_news;

CREATE TABLE phone_notices_new (
  id INTEGER PRIMARY KEY,
  phone_id INTEGER NOT NULL REFERENCES phones(id) ON DELETE CASCADE,
  -- What it is about: one of these three.
  message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
  event_id INTEGER REFERENCES events(id) ON DELETE CASCADE,
  task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
  kind TEXT NOT NULL DEFAULT 'messages',
  -- Whether the kind is approvals, for the release before this one.
  approval INTEGER NOT NULL,
  -- When it is to go; none once it went or never will.
  due_at INTEGER,
  attempt INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  UNIQUE (phone_id, message_id, approval),
  UNIQUE (event_id, phone_id),
  UNIQUE (task_id, phone_id)
) STRICT;
INSERT INTO phone_notices_new (id, phone_id, message_id, kind, approval, due_at, attempt, created_at)
SELECT id, phone_id, message_id, iif(approval, 'approvals', 'messages'), approval, due_at, attempt, created_at
FROM phone_notices;
DROP TABLE phone_notices;
ALTER TABLE phone_notices_new RENAME TO phone_notices;
CREATE INDEX phone_notices_due ON phone_notices (due_at) WHERE due_at IS NOT NULL;
CREATE INDEX phone_notices_message ON phone_notices (message_id);
CREATE INDEX phone_notices_created ON phone_notices (created_at);

-- As in 0071, and a message that failed. Group messages have a page that says who they didn't reach.
CREATE TRIGGER phones_hear_in AFTER INSERT ON messages
WHEN (NEW.direction = 'in' AND NEW.state = 'received'
    OR NEW.state = 'waiting' AND NEW.waiting_reason IS NOT 'restore')
  AND EXISTS (SELECT 1 FROM phones)
BEGIN
  INSERT OR IGNORE INTO phone_news (message_id, at) VALUES (NEW.id, unixepoch() * 1000);
END;
CREATE TRIGGER phones_hear_state AFTER UPDATE OF state ON messages
WHEN NEW.state != OLD.state
  AND (NEW.state = 'waiting' AND NEW.waiting_reason IS NOT 'restore' OR NEW.state = 'failed')
  AND NEW.group_id IS NULL AND EXISTS (SELECT 1 FROM phones)
BEGIN
  INSERT OR IGNORE INTO phone_news (message_id, at) VALUES (NEW.id, unixepoch() * 1000);
END;
-- What a customer did, on a page, by phone or with either assistant; never what a person, an
-- import, a workflow or somebody's agent did.
CREATE TRIGGER phones_hear_event AFTER INSERT ON events
WHEN (NEW.cause IN ('form', 'inbound') OR NEW.actor IN ('cx', 'voice')) AND NEW.cause_run_id IS NULL
  AND CASE NEW.type
    WHEN 'contact_added' THEN NEW.data ->> 'source' IN ('form', 'call', 'inbound')
    ELSE NEW.type IN ('call_missed', 'booking_made', 'booking_moved', 'booking_cancelled') END
  AND EXISTS (SELECT 1 FROM phones)
BEGIN
  INSERT OR IGNORE INTO phone_news (event_id, at) VALUES (NEW.id, unixepoch() * 1000);
END;
