-- The phones and browsers people turned notifications on for: the address their browser gave,
-- the keys that make a notification readable to it alone, and the built-in sign-in it was
-- turned on under.
CREATE TABLE phones (
  id INTEGER PRIMARY KEY,
  email TEXT NOT NULL,
  session BLOB,
  name TEXT NOT NULL,
  endpoint TEXT NOT NULL UNIQUE,
  p256dh BLOB NOT NULL,
  auth BLOB NOT NULL,
  words INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX phones_email ON phones (email);
CREATE INDEX phones_session ON phones (session) WHERE session IS NOT NULL;

-- Messages somebody may want to hear of, until it is worked out who.
CREATE TABLE phone_news (
  message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
  at INTEGER NOT NULL
) STRICT;

CREATE TABLE phone_notices (
  id INTEGER PRIMARY KEY,
  phone_id INTEGER NOT NULL REFERENCES phones(id) ON DELETE CASCADE,
  message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  approval INTEGER NOT NULL,
  -- When it is to go; none once it went or never will.
  due_at INTEGER,
  attempt INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  UNIQUE (phone_id, message_id, approval)
) STRICT;
CREATE INDEX phone_notices_due ON phone_notices (due_at) WHERE due_at IS NOT NULL;
CREATE INDEX phone_notices_message ON phone_notices (message_id);
CREATE INDEX phone_notices_created ON phone_notices (created_at);

-- However a message comes in or comes to wait, and only while a phone would hear of it. What a
-- restore parks is no news, nor is what a group message sends.
CREATE TRIGGER phones_hear_in AFTER INSERT ON messages
WHEN (NEW.direction = 'in' AND NEW.state = 'received'
    OR NEW.state = 'waiting' AND NEW.waiting_reason IS NOT 'restore')
  AND EXISTS (SELECT 1 FROM phones)
BEGIN
  INSERT OR IGNORE INTO phone_news (message_id, at) VALUES (NEW.id, unixepoch() * 1000);
END;
CREATE TRIGGER phones_hear_waiting AFTER UPDATE OF state ON messages
WHEN NEW.state = 'waiting' AND OLD.state != 'waiting' AND NEW.waiting_reason IS NOT 'restore' AND NEW.group_id IS NULL
  AND EXISTS (SELECT 1 FROM phones)
BEGIN
  INSERT OR IGNORE INTO phone_news (message_id, at) VALUES (NEW.id, unixepoch() * 1000);
END;
-- Signed out, removed or signed out everywhere: that phone hears no more.
CREATE TRIGGER phones_sign_out AFTER DELETE ON sessions
BEGIN
  DELETE FROM phones WHERE session = OLD.hash;
END;
