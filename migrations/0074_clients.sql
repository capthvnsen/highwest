-- Other HighWests an admin here looks after. The key is one of theirs that can only read, sealed
-- as provider keys are; answer holds the counts it last gave, and problem why it gave none.
CREATE TABLE clients (
  id INTEGER PRIMARY KEY,
  url TEXT NOT NULL UNIQUE CHECK (url LIKE 'https://%'),
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  key_sealed BLOB NOT NULL,
  added_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  asked_at INTEGER NOT NULL,
  seen_at INTEGER NOT NULL,
  answer TEXT CHECK (length(answer) <= 1000),
  problem TEXT
) STRICT;
