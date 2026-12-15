-- The Unread and Needs reply filters read an index and never scan messages.
-- inbound_id: newest inbound message that counts as unread. reply_id: newest one still needing a
-- reply.
ALTER TABLE conversation_activity ADD COLUMN inbound_id INTEGER NOT NULL DEFAULT 0;
ALTER TABLE conversation_activity ADD COLUMN reply_id INTEGER NOT NULL DEFAULT 0;

CREATE INDEX conversation_activity_inbound ON conversation_activity (activity_at DESC, message_id DESC, contact_id DESC) WHERE inbound_id > 0;
CREATE INDEX conversation_activity_reply ON conversation_activity (activity_at DESC, message_id DESC, contact_id DESC) WHERE reply_id > 0;

-- A conversation's values are worked out once per changed message, so neither lookup may read the
-- thread. messages_reply_contact (0014) already serves reply_id.
CREATE INDEX messages_inbound_contact ON messages (contact_id, id)
WHERE direction = 'in' AND state = 'received' AND coalesce(flag, '') != 'stop';
-- Removing a message looks up the conversation naming it (the 0014 foreign key).
CREATE INDEX conversation_activity_message ON conversation_activity (message_id);

-- Unread is personal. For everyone who has marked anything, their unread conversations in list
-- order; checking each conversation against its marker breaks the budget at 10,000 contacts.
-- Someone with no marker yet has everything inbound unread and reads conversation_activity_inbound.
CREATE TABLE conversation_readers (
  user_email TEXT PRIMARY KEY
) STRICT, WITHOUT ROWID;

CREATE TABLE conversation_unread (
  user_email TEXT NOT NULL,
  activity_at INTEGER NOT NULL,
  message_id INTEGER NOT NULL,
  contact_id INTEGER NOT NULL REFERENCES conversation_activity(contact_id) ON DELETE CASCADE,
  PRIMARY KEY (user_email, activity_at DESC, message_id DESC, contact_id DESC)
) STRICT, WITHOUT ROWID;
CREATE INDEX conversation_unread_contact ON conversation_unread (contact_id);

-- The one place a conversation's values are worked out. Everything that can change them touches
-- activity_at, itself unchanged, to run it.
CREATE TRIGGER conversation_activity_facts AFTER UPDATE OF activity_at ON conversation_activity
BEGIN
  UPDATE conversation_activity SET
    inbound_id = coalesce((SELECT max(id) FROM messages INDEXED BY messages_inbound_contact
      WHERE contact_id = new.contact_id AND direction = 'in' AND state = 'received' AND coalesce(flag, '') != 'stop'), 0),
    reply_id = coalesce((SELECT max(id) FROM messages INDEXED BY messages_reply_contact
      WHERE contact_id = new.contact_id AND direction = 'in' AND state = 'received' AND handled_at IS NULL
        AND NOT (coalesce(flag, '') = 'asked_stop' AND flag_done_at IS NULL)), 0)
  WHERE contact_id = new.contact_id;
  DELETE FROM conversation_unread WHERE contact_id = new.contact_id;
  INSERT INTO conversation_unread (user_email, activity_at, message_id, contact_id)
  SELECT p.user_email, a.activity_at, a.message_id, a.contact_id
  FROM conversation_activity a CROSS JOIN conversation_readers p
  WHERE a.contact_id = new.contact_id AND a.inbound_id > coalesce((SELECT last_read_message_id
    FROM conversation_reads WHERE contact_id = a.contact_id AND user_email = p.user_email), 0);
END;

CREATE TRIGGER conversation_activity_new AFTER INSERT ON conversation_activity
BEGIN
  UPDATE conversation_activity SET activity_at = activity_at WHERE contact_id = new.contact_id;
END;

CREATE TRIGGER conversation_readers_new AFTER INSERT ON conversation_readers
BEGIN
  INSERT INTO conversation_unread (user_email, activity_at, message_id, contact_id)
  SELECT new.user_email, a.activity_at, a.message_id, a.contact_id
  FROM conversation_activity a
  WHERE a.inbound_id > coalesce((SELECT last_read_message_id
    FROM conversation_reads WHERE contact_id = a.contact_id AND user_email = new.user_email), 0);
END;

CREATE TRIGGER messages_conversation_facts AFTER UPDATE OF handled_at, flag, flag_done_at ON messages
WHEN new.contact_id IS NOT NULL
BEGIN
  UPDATE conversation_activity SET activity_at = activity_at WHERE contact_id = new.contact_id;
END;

CREATE TRIGGER conversation_reads_insert AFTER INSERT ON conversation_reads
BEGIN
  INSERT INTO conversation_readers (user_email)
  SELECT new.user_email WHERE NOT EXISTS (SELECT 1 FROM conversation_readers WHERE user_email = new.user_email);
  UPDATE conversation_activity SET activity_at = activity_at WHERE contact_id = new.contact_id;
END;

CREATE TRIGGER conversation_reads_update AFTER UPDATE OF last_read_message_id ON conversation_reads
BEGIN
  UPDATE conversation_activity SET activity_at = activity_at WHERE contact_id = new.contact_id;
END;

CREATE TRIGGER conversation_reads_delete AFTER DELETE ON conversation_reads
BEGIN
  UPDATE conversation_activity SET activity_at = activity_at WHERE contact_id = old.contact_id;
END;

-- Existing rows get their values from the same triggers.
UPDATE conversation_activity SET activity_at = activity_at;
INSERT INTO conversation_readers (user_email) SELECT DISTINCT user_email FROM conversation_reads;
