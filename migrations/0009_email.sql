-- Email and text provider connections. The key is sealed; settings hold nothing secret.
CREATE TABLE connections (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  provider TEXT NOT NULL CHECK (provider IN ('mailgun', 'postmark', 'twilio', 'telnyx')),
  key TEXT NOT NULL UNIQUE CHECK (length(key) = 22),
  settings TEXT NOT NULL CHECK (json_valid(settings) AND length(settings) <= 4000),
  secret_sealed BLOB,
  state TEXT NOT NULL CHECK (state IN ('connected', 'needs_attention', 'removed')),
  last_error_code TEXT CHECK (length(last_error_code) <= 40),
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  CHECK (state = 'removed' OR secret_sealed IS NOT NULL),
  CHECK (state != 'removed' OR secret_sealed IS NULL)
) STRICT;
CREATE UNIQUE INDEX connections_one_per_channel ON connections (channel) WHERE state != 'removed';

-- Values a provider signs once (Mailgun's webhook token), kept so a replayed webhook is dropped.
CREATE TABLE seen_hook_tokens (
  connection_id INTEGER NOT NULL,
  token TEXT NOT NULL CHECK (length(token) BETWEEN 1 AND 200),
  at INTEGER NOT NULL,
  PRIMARY KEY (connection_id, token)
) STRICT, WITHOUT ROWID;
