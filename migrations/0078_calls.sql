-- Calls people make and take in HighWest. A row is kept two days, for the limits: what stays of a
-- call is a line in its contact's history.
CREATE TABLE calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  connection_id INTEGER NOT NULL REFERENCES connections(id),
  direction TEXT NOT NULL CHECK (direction IN ('in', 'out')),
  -- The customer's number, empty for a caller who hides it.
  phone TEXT NOT NULL CHECK (length(phone) <= 40),
  -- The provider's id for a caller's own line. A call out has none: its lines are in call_legs.
  provider_sid TEXT CHECK (length(provider_sid) BETWEEN 1 AND 200),
  -- Names the room a caller and a person meet in; nobody can guess it.
  room TEXT NOT NULL UNIQUE,
  -- In: ringing, claimed (somebody tapped Answer), talking, or passed to what answers when no
  -- person does. Out: starting, dialling, talking.
  state TEXT NOT NULL CHECK (state IN ('ringing', 'claimed', 'passed', 'starting', 'dialling', 'talking', 'over')),
  outcome TEXT CHECK (outcome IN ('talked', 'missed', 'passed', 'busy', 'no_answer', 'no_cell', 'stopped', 'failed')),
  person TEXT,
  -- Whose pages, phones and cells ring.
  rings TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(rings)),
  rung INTEGER NOT NULL DEFAULT 0 CHECK (rung IN (0, 1)),
  -- When a ringing or claimed call goes on without people, or a passed one is tried again.
  deadline_at INTEGER,
  tries INTEGER NOT NULL DEFAULT 0,
  -- The provider has come back for what answers a passed call.
  handed INTEGER NOT NULL DEFAULT 0 CHECK (handed IN (0, 1)),
  created_at INTEGER NOT NULL,
  answered_at INTEGER,
  ended_at INTEGER,
  UNIQUE (connection_id, provider_sid)
) STRICT;
CREATE INDEX calls_open ON calls (state) WHERE state != 'over';
CREATE INDEX calls_person ON calls (person, created_at);

-- HighWest's own calls to a person, in their browser or on their cell.
CREATE TABLE call_legs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  call_id INTEGER NOT NULL REFERENCES calls(id) ON DELETE CASCADE,
  person TEXT NOT NULL,
  way TEXT NOT NULL CHECK (way IN ('browser', 'cell')),
  -- In the address the provider posts to about it.
  token TEXT NOT NULL UNIQUE,
  provider_sid TEXT CHECK (length(provider_sid) BETWEEN 1 AND 200),
  -- hang: to be ended as soon as its id is known.
  state TEXT NOT NULL CHECK (state IN ('ringing', 'up', 'hang', 'over')),
  created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX call_legs_call ON call_legs (call_id);

-- How each person wants to be rung. No row is the same as one with nothing but ring on.
CREATE TABLE callers (
  email TEXT PRIMARY KEY CHECK (email = lower(email)),
  ring INTEGER NOT NULL DEFAULT 1 CHECK (ring IN (0, 1)),
  cell TEXT,
  ring_cell INTEGER NOT NULL DEFAULT 0 CHECK (ring_cell IN (0, 1)),
  -- When a page of theirs last said it was open.
  page_at INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;

-- What HighWest made in the provider account for these calls, sealed: it is removed again when
-- calls are turned off, and nothing else in the account is.
CREATE TABLE call_setup (
  connection_id INTEGER PRIMARY KEY REFERENCES connections(id),
  made_sealed BLOB NOT NULL
) STRICT;
