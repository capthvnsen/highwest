-- Keys an admin makes for other apps. Only the SHA-256 of a key is kept: a key
-- is 32 random bytes, so there is nothing for a slow hash to protect. To the rest of HighWest a
-- key is an agent (its row in agents carries the name).
CREATE TABLE api_keys (
  id TEXT PRIMARY KEY CHECK (id GLOB 'key-*' AND length(id) = 16),
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
  hash BLOB NOT NULL UNIQUE CHECK (length(hash) = 32),
  -- The first characters of the key, to tell two apart in the list.
  hint TEXT NOT NULL CHECK (length(hint) = 6),
  writes INTEGER NOT NULL CHECK (writes IN (0, 1)),
  starts INTEGER NOT NULL CHECK (starts IN (0, 1) AND starts <= writes),
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  used_at INTEGER,
  revoked_at INTEGER,
  revoked_why TEXT CHECK (revoked_why IN ('person', 'restore')),
  CHECK ((revoked_at IS NULL) = (revoked_why IS NULL))
) STRICT;

-- The hourly limits count one key's calls.
CREATE INDEX agent_calls_agent ON agent_calls (agent, at);
