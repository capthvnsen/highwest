-- Built-in sign-in (HW_SIGN_IN=built-in): the people who may sign in, the links emailed or
-- printed to them, and their sessions. Links and sessions are kept only as SHA-256.
CREATE TABLE people (
  id INTEGER PRIMARY KEY,
  email TEXT NOT NULL CHECK (email = lower(email) AND length(email) BETWEEN 3 AND 320),
  role TEXT NOT NULL CHECK (role IN ('viewer', 'member', 'admin')),
  added_by TEXT NOT NULL,
  added_at INTEGER NOT NULL,
  removed_at INTEGER
) STRICT;
CREATE UNIQUE INDEX people_current ON people (email) WHERE removed_at IS NULL;

CREATE TABLE sign_in_links (
  hash BLOB PRIMARY KEY CHECK (length(hash) = 32),
  person_id INTEGER NOT NULL REFERENCES people(id),
  -- The first admin's link, printed to the log; it lives a day instead of 15 minutes.
  setup INTEGER NOT NULL CHECK (setup IN (0, 1)),
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER
) STRICT;
CREATE INDEX sign_in_links_person ON sign_in_links (person_id, created_at);
CREATE INDEX sign_in_links_created ON sign_in_links (created_at);

CREATE TABLE sessions (
  hash BLOB PRIMARY KEY CHECK (length(hash) = 32),
  person_id INTEGER NOT NULL REFERENCES people(id),
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX sessions_person ON sessions (person_id);
