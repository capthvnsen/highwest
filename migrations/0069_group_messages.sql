-- One email or text to everyone in a chosen group of contacts. The filters say who while it is a
-- draft; confirming it writes the people down, and nobody joins them after that.
CREATE TABLE group_messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  state TEXT NOT NULL DEFAULT 'draft' CHECK (state IN ('draft', 'sending', 'paused', 'stopped', 'done')),
  q TEXT NOT NULL,
  tag TEXT NOT NULL,
  owner TEXT NOT NULL,
  subject TEXT NOT NULL,
  preview TEXT NOT NULL,
  body TEXT NOT NULL,
  designed INTEGER NOT NULL CHECK (designed IN (0, 1)),
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  confirmed_by TEXT,
  confirmed_at INTEGER,
  -- The address or number the person who confirmed it was shown.
  from_addr TEXT,
  people INTEGER NOT NULL DEFAULT 0,
  -- When it last put a message in the outbox.
  fed_at INTEGER NOT NULL DEFAULT 0,
  -- Why it paused or stopped; NULL when a person stopped it.
  why TEXT,
  ended_at INTEGER
) STRICT;
CREATE INDEX group_messages_going ON group_messages (channel, confirmed_at, id) WHERE state = 'sending';

-- Each person once. With neither a message nor a reason they were left out, their turn is to come.
-- message_id is no reference: a message row that went would otherwise make it their turn again.
CREATE TABLE group_people (
  group_id INTEGER NOT NULL REFERENCES group_messages(id) ON DELETE CASCADE,
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  message_id INTEGER,
  skipped TEXT,
  try_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (group_id, contact_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX group_people_left ON group_people (group_id, try_at, contact_id)
WHERE message_id IS NULL AND skipped IS NULL;
CREATE INDEX group_people_contact ON group_people (contact_id);

ALTER TABLE messages ADD COLUMN group_id INTEGER;
-- When its reader reported it as spam, which an ordinary unsubscribe is not.
ALTER TABLE messages ADD COLUMN complained_at INTEGER;
CREATE INDEX messages_group ON messages (group_id, to_addr, state) WHERE group_id IS NOT NULL;
