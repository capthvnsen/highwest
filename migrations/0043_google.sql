-- Google Calendar free and busy times.

-- A person's own connection. A new one is a new row, so a row's id says which connection an
-- answer from Google was asked with. `secret_sealed` is the only Google secret kept.
CREATE TABLE google_connections (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  person_email TEXT NOT NULL UNIQUE CHECK (length(person_email) <= 320),
  account_email TEXT NOT NULL CHECK (length(account_email) <= 320),
  secret_sealed BLOB NOT NULL CHECK (length(secret_sealed) <= 4096),
  state TEXT NOT NULL DEFAULT 'connected' CHECK (state IN ('connected', 'needs_attention')),
  last_error_code TEXT,
  connected_at INTEGER NOT NULL
) STRICT;

-- A connection someone started and has not finished: the hash of its `state`, who started it and
-- the hash of what their browser holds. One use, ten minutes.
CREATE TABLE google_states (
  hash BLOB PRIMARY KEY,
  person_email TEXT NOT NULL UNIQUE,
  challenge TEXT NOT NULL,
  expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
