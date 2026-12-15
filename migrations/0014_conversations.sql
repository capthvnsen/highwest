-- Conversations: personal read markers, the two narrow indexes its list uses,
-- and the one-row-per-contact activity table that keeps the list inside the server-time budget.
CREATE TABLE conversation_reads (
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  user_email TEXT NOT NULL CHECK (user_email = lower(user_email) AND length(user_email) <= 320),
  last_read_message_id INTEGER NOT NULL DEFAULT 0,
  read_at INTEGER NOT NULL,
  PRIMARY KEY (contact_id, user_email)
) STRICT, WITHOUT ROWID;

CREATE INDEX messages_contact_activity ON messages (contact_id, (coalesce(sent_at, created_at)) DESC, id DESC) WHERE state != 'discarded';

CREATE INDEX messages_reply_contact ON messages (contact_id, id)
WHERE direction = 'in' AND state = 'received' AND handled_at IS NULL AND NOT (coalesce(flag, '') = 'asked_stop' AND flag_done_at IS NULL);

-- The latest non-discarded message for each contact, maintained by the triggers below. Scanning
-- or sorting every message on each list page cannot meet the two-millisecond budget at 10,000
-- contacts; this derived table is the bounded input the page can scan in display order.
CREATE TABLE conversation_activity (
  contact_id INTEGER PRIMARY KEY REFERENCES contacts(id) ON DELETE CASCADE,
  activity_at INTEGER NOT NULL,
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX conversation_activity_order ON conversation_activity (activity_at DESC, message_id DESC, contact_id DESC);

INSERT INTO conversation_activity (contact_id, activity_at, message_id)
SELECT contact_id, activity_at, message_id FROM (
  SELECT contact_id, coalesce(sent_at, created_at) AS activity_at, id AS message_id,
         row_number() OVER (
           PARTITION BY contact_id
           ORDER BY coalesce(sent_at, created_at) DESC, id DESC
         ) AS row_no
  FROM messages
  WHERE contact_id IS NOT NULL AND state != 'discarded'
)
WHERE row_no = 1;

CREATE TRIGGER messages_conversation_insert AFTER INSERT ON messages
WHEN new.contact_id IS NOT NULL AND new.state != 'discarded'
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = new.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT new.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE contact_id = new.contact_id AND state != 'discarded'
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;

CREATE TRIGGER messages_conversation_update AFTER UPDATE OF contact_id, state, created_at, sent_at ON messages
WHEN old.contact_id IS NOT NULL OR new.contact_id IS NOT NULL
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT old.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE old.contact_id IS NOT NULL AND contact_id = old.contact_id AND state != 'discarded'
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;

  DELETE FROM conversation_activity WHERE contact_id = new.contact_id AND new.contact_id IS NOT old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT new.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE new.contact_id IS NOT NULL AND new.contact_id IS NOT old.contact_id
    AND contact_id = new.contact_id AND state != 'discarded'
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;

CREATE TRIGGER messages_conversation_delete AFTER DELETE ON messages
WHEN old.contact_id IS NOT NULL
BEGIN
  DELETE FROM conversation_activity WHERE contact_id = old.contact_id;
  INSERT INTO conversation_activity (contact_id, activity_at, message_id)
  SELECT old.contact_id, coalesce(sent_at, created_at), id
  FROM messages INDEXED BY messages_contact_activity
  WHERE contact_id = old.contact_id AND state != 'discarded'
  ORDER BY coalesce(sent_at, created_at) DESC, id DESC LIMIT 1;
END;
