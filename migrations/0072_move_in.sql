-- Moving in from an old account (Settings, Import, Move to HighWest).
-- The one move there is: its key, sealed until the move is finished or cancelled, and how far it is.
CREATE TABLE moves (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  location TEXT NOT NULL,
  secret_sealed BLOB,
  state TEXT NOT NULL CHECK (state IN ('checking', 'ready', 'moving', 'stopped', 'done', 'finished')),
  -- Why it stopped, in a sentence.
  problem TEXT,
  data TEXT NOT NULL,
  started_by TEXT NOT NULL,
  -- Another check or another press starts another one: work begun for an earlier one is dropped.
  round INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL
) STRICT;

-- What each record of the old account became here, so that running it again adds nothing twice.
-- new_id is empty for a contact deleted here since: it doesn't come back.
CREATE TABLE moved (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL,
  old_id TEXT NOT NULL,
  new_id INTEGER,
  -- 1 when the move made it, 0 when it was here already, or for a booking rescheduled here since.
  made INTEGER NOT NULL DEFAULT 1,
  UNIQUE (kind, old_id)
) STRICT;
-- Who the old account says agreed to texts, by the tag or field the admin picked: read before the
-- move starts, recorded once every opt-out is in, and emptied then. 0 is a number whose answers
-- there differ, or that can't be recorded.
CREATE TABLE move_consents (
  phone TEXT PRIMARY KEY,
  old_contact TEXT NOT NULL,
  agreed INTEGER NOT NULL
) STRICT;
CREATE INDEX moved_new ON moved (kind, new_id);
CREATE TRIGGER moved_contact_deleted AFTER DELETE ON contacts
BEGIN
  UPDATE moved SET new_id = NULL WHERE kind = 'contact' AND new_id = old.id;
END;

-- A message from the old account is history: it is kept as discarded, which nothing that sends,
-- answers, counts, limits or tells anyone of messages looks at, and only what shows a conversation
-- reads it by this mark.
ALTER TABLE messages ADD COLUMN moved INTEGER CHECK (moved IN (1));

DROP TRIGGER messages_conversation_insert;
DROP TRIGGER messages_conversation_update;
DROP TRIGGER messages_conversation_delete;
DROP INDEX messages_contact_activity;
CREATE INDEX messages_contact_activity ON messages (contact_id, (coalesce(sent_at, created_at)) DESC, id DESC)
WHERE (state != 'discarded' OR moved IS NOT NULL);

-- As in 0014, with that mark.
CREATE TRIGGER messages_conversation_insert AFTER INSERT ON messages
WHEN new.contact_id IS NOT NULL AND (new.state != 'discarded' OR new.moved IS NOT NULL)
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = new.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT new.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE contact_id = new.contact_id AND (state != 'discarded' OR moved IS NOT NULL)
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;

CREATE TRIGGER messages_conversation_update AFTER UPDATE OF contact_id, state, created_at, sent_at ON messages
WHEN old.contact_id IS NOT NULL OR new.contact_id IS NOT NULL
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT old.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE old.contact_id IS NOT NULL AND contact_id = old.contact_id AND (state != 'discarded' OR moved IS NOT NULL)
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;

  DELETE FROM conversation_activity WHERE contact_id = new.contact_id AND new.contact_id IS NOT old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT new.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE new.contact_id IS NOT NULL AND new.contact_id IS NOT old.contact_id
    AND contact_id = new.contact_id AND (state != 'discarded' OR moved IS NOT NULL)
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;

CREATE TRIGGER messages_conversation_delete AFTER DELETE ON messages
WHEN old.contact_id IS NOT NULL
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT old.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE contact_id = old.contact_id AND (state != 'discarded' OR moved IS NOT NULL)
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;
