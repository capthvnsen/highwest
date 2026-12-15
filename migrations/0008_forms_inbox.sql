-- Forms, the held inbox's deliveries and messages in (contract/platform-calls.md).
CREATE TABLE forms (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  key TEXT NOT NULL UNIQUE CHECK (length(key) = 22),
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  -- {"name": "off" | "optional" | "required", ...} for name, email, phone, company, message.
  fields TEXT NOT NULL CHECK (json_valid(fields) AND length(fields) <= 1000),
  -- The wording the consent box shows now; NULL when the form has no box.
  consent_id INTEGER REFERENCES form_consents(id),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
) STRICT;

-- Every consent wording a form has shown. The box's value names one, so a submission records
-- the exact words on the page the visitor ticked, even after the wording changes.
CREATE TABLE form_consents (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  form_id INTEGER NOT NULL REFERENCES forms(id),
  text TEXT NOT NULL CHECK (text != '' AND length(text) <= 500),
  created_at INTEGER NOT NULL
) STRICT;
CREATE TRIGGER form_consents_immutable BEFORE UPDATE ON form_consents BEGIN
  SELECT RAISE(ABORT, 'a consent wording never changes');
END;
CREATE TRIGGER form_consents_kept BEFORE DELETE ON form_consents BEGIN
  SELECT RAISE(ABORT, 'a consent wording is never deleted');
END;

-- Every item the platform delivered, recorded in the same transaction that applies it,
-- so a redelivered item is a no-op.
-- shortcut: never pruned; a row is about 100 bytes. Prune with events in H10.
CREATE TABLE inbox_items (
  id TEXT PRIMARY KEY CHECK (length(id) BETWEEN 1 AND 64),
  class TEXT NOT NULL CHECK (class IN ('form', 'unsubscribe', 'hook')),
  received_at INTEGER NOT NULL,
  applied_at INTEGER NOT NULL,
  outcome TEXT NOT NULL CHECK (length(outcome) <= 40)
) STRICT, WITHOUT ROWID;

-- One row. started_at: this process. drained_at: issue time of the last more:false delivery
-- issued after started_at; NULL until then, and nothing may be sent while it is NULL.
CREATE TABLE inbox_state (
  one INTEGER PRIMARY KEY CHECK (one = 1),
  started_at INTEGER NOT NULL,
  drained_at INTEGER
) STRICT;
INSERT INTO inbox_state (one, started_at, drained_at) VALUES (1, 0, NULL);

CREATE TABLE submissions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  form_id INTEGER NOT NULL REFERENCES forms(id),
  inbox_id TEXT NOT NULL UNIQUE,
  -- The contact it was applied to. A deleted contact takes its submissions with it.
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  -- needs_review: the contact the email matched and the one the phone matched.
  email_match_id INTEGER REFERENCES contacts(id) ON DELETE SET NULL,
  phone_match_id INTEGER REFERENCES contacts(id) ON DELETE SET NULL,
  answers TEXT NOT NULL CHECK (json_valid(answers) AND length(answers) <= 16384),
  -- Set only when the box was ticked with a wording this form showed.
  consent_id INTEGER REFERENCES form_consents(id),
  -- held: past the hourly limit, kept whole and untouched until a person looks (30 days).
  -- limited: past the ceiling of held ones, dropped with no answers kept.
  outcome TEXT NOT NULL CHECK (outcome IN ('created', 'filled', 'needs_review', 'spam', 'held', 'limited', 'ignored')),
  received_at INTEGER NOT NULL,
  resolved_by TEXT,
  resolved_at INTEGER
) STRICT;
CREATE INDEX submissions_recent ON submissions (form_id, received_at) WHERE outcome NOT IN ('spam', 'limited', 'held');
CREATE INDEX submissions_waiting ON submissions (form_id, outcome, received_at) WHERE resolved_at IS NULL;
CREATE INDEX submissions_expiring ON submissions (received_at) WHERE outcome IN ('held', 'limited');
CREATE INDEX submissions_review ON submissions (id DESC) WHERE outcome = 'needs_review';
CREATE INDEX submissions_contact ON submissions (contact_id) WHERE contact_id IS NOT NULL;

-- One random token per address and channel, reused; links in sent mail carry it (H8 sends).
CREATE TABLE unsubscribe_tokens (
  token TEXT PRIMARY KEY CHECK (length(token) = 22),
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  address TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  UNIQUE (channel, address)
) STRICT, WITHOUT ROWID;

-- Messages in and out. H7 only stores replies in; sending arrives with H8.
-- from_addr is the sender of a message in, which an unknown sender's row needs.
CREATE TABLE messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  direction TEXT NOT NULL CHECK (direction IN ('in', 'out')),
  connection_id INTEGER,
  provider_id TEXT,
  our_id TEXT UNIQUE,
  from_addr TEXT CHECK (length(from_addr) <= 320),
  to_addr TEXT CHECK (length(to_addr) <= 320),
  subject TEXT CHECK (length(subject) <= 1000),
  body TEXT NOT NULL CHECK (length(body) <= 65536),
  state TEXT NOT NULL CHECK (state IN ('waiting', 'queued', 'sending', 'sent', 'delivered', 'failed', 'unconfirmed', 'discarded', 'received')),
  waiting_reason TEXT CHECK (waiting_reason IN ('agent', 'form', 'late', 'unconfirmed', 'restore')),
  error_code TEXT,
  author TEXT,
  run_id INTEGER REFERENCES runs(id) ON DELETE SET NULL,
  node_id TEXT,
  approved_by TEXT,
  created_at INTEGER NOT NULL,
  sent_at INTEGER,
  UNIQUE (run_id, node_id),
  CHECK (direction = 'out' OR (from_addr IS NOT NULL AND state IN ('received', 'discarded')))
) STRICT;
CREATE INDEX messages_contact ON messages (contact_id, created_at DESC, id DESC);
CREATE INDEX messages_unknown ON messages (id DESC) WHERE contact_id IS NULL AND direction = 'in' AND state = 'received';
CREATE INDEX messages_sender ON messages (channel, from_addr) WHERE contact_id IS NULL AND direction = 'in';
