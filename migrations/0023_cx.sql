-- Cx Agent, drafts only: its settings, its sealed model key, what the owner typed for it to
-- answer from, and what it did with each message. Nothing here changes a row that exists.

-- One row, written on the first save; no row means everything as it starts.
CREATE TABLE cx_settings (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  mode TEXT NOT NULL CHECK (mode IN ('off', 'suggest', 'auto')),
  questions INTEGER NOT NULL CHECK (questions IN (0, 1)),
  sales INTEGER NOT NULL CHECK (sales IN (0, 1)),
  email INTEGER NOT NULL CHECK (email IN (0, 1)),
  texts INTEGER NOT NULL CHECK (texts IN (0, 1)),
  model TEXT NOT NULL CHECK (length(model) BETWEEN 3 AND 100),
  about TEXT NOT NULL CHECK (length(about) <= 1000),
  never TEXT NOT NULL CHECK (length(never) <= 1700),
  daily_limit INTEGER NOT NULL CHECK (daily_limit BETWEEN 1 AND 2000),
  quiet_days INTEGER NOT NULL CHECK (quiet_days BETWEEN 1 AND 30),
  -- Messages up to this id have been looked at, so turning the agent on answers nothing older.
  seen_message_id INTEGER NOT NULL,
  changed_at INTEGER NOT NULL,
  changed_by TEXT NOT NULL
) STRICT;

CREATE TABLE cx_model (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  secret_sealed BLOB NOT NULL,
  last4 TEXT NOT NULL CHECK (length(last4) <= 4),
  state TEXT NOT NULL CHECK (state IN ('connected', 'needs_attention')),
  last_error_code TEXT CHECK (length(last_error_code) <= 40),
  updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE cx_knowledge (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL CHECK (kind IN ('text', 'qa')),
  title TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 300),
  body TEXT NOT NULL CHECK (length(body) BETWEEN 1 AND 4000),
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL
) STRICT;

-- What the agent did with one message in. The draft is only ever words for a person to send.
CREATE TABLE cx_turns (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  inbound_id INTEGER NOT NULL UNIQUE REFERENCES messages(id) ON DELETE CASCADE,
  at INTEGER NOT NULL,
  outcome TEXT NOT NULL CHECK (outcome IN ('calling', 'suggested', 'queued', 'handed_off', 'skipped', 'error')),
  reason TEXT CHECK (length(reason) <= 40),
  used TEXT CHECK (json_valid(used) AND length(used) <= 1000),
  draft TEXT CHECK (length(draft) <= 1200),
  model TEXT CHECK (length(model) <= 100),
  prompt_version INTEGER,
  input_chars INTEGER,
  ms INTEGER,
  error_code TEXT CHECK (length(error_code) <= 40)
) STRICT;
CREATE INDEX cx_turns_contact ON cx_turns (contact_id, id);

-- One row per request to the model, kept a day: the daily limits are counted here, so neither a
-- restart nor a deleted contact gives any of them back.
CREATE TABLE cx_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  contact_id INTEGER NOT NULL,
  at INTEGER NOT NULL
) STRICT;
CREATE INDEX cx_calls_at ON cx_calls (at, contact_id);

-- Set on an email that says a machine sent it (an out-of-office, a list): it gets no draft.
ALTER TABLE messages ADD COLUMN automated INTEGER CHECK (automated IN (0, 1));
