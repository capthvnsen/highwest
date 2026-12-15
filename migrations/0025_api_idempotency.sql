-- What a write sent with an Idempotency-Key was answered, kept 24 hours. A row
-- commits in the same transaction as the write it answers.
CREATE TABLE api_idempotency (
  key_id TEXT NOT NULL,
  value TEXT NOT NULL CHECK (length(value) BETWEEN 1 AND 255),
  -- SHA-256 of the tool's name and the body, so another call under the same value is refused.
  request BLOB NOT NULL CHECK (length(request) = 32),
  status INTEGER NOT NULL,
  answer TEXT NOT NULL,
  at INTEGER NOT NULL,
  PRIMARY KEY (key_id, value)
) STRICT;
CREATE INDEX api_idempotency_at ON api_idempotency (at);
