-- Saved lists on Contacts: a name for a search, filters and sort, shared by the team.
CREATE TABLE contact_lists (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK (name != '' AND length(name) <= 40),
  query TEXT NOT NULL CHECK (query != '' AND length(query) <= 2000),
  created_at INTEGER NOT NULL
) STRICT;
