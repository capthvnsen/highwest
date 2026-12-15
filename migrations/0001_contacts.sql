CREATE TABLE contacts (
  id INTEGER PRIMARY KEY,
  first_name TEXT NOT NULL DEFAULT '',
  last_name TEXT NOT NULL DEFAULT '',
  email TEXT UNIQUE CHECK (email = lower(email)),
  phone TEXT UNIQUE,
  company TEXT NOT NULL DEFAULT '',
  owner_email TEXT,
  source TEXT NOT NULL CHECK (source IN ('manual', 'form', 'import', 'agent', 'inbound')),
  text_consent TEXT NOT NULL DEFAULT 'none' CHECK (text_consent IN ('none', 'yes')),
  text_consent_note TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  archived_at INTEGER
) STRICT;

CREATE INDEX contacts_recent ON contacts (updated_at DESC, id DESC) WHERE archived_at IS NULL;

-- jti of every agent and platform statement until it expires, so a repeat is refused.
CREATE TABLE seen_statements (
  jti TEXT PRIMARY KEY,
  exp INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
