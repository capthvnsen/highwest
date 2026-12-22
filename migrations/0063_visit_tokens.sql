-- The "Visits the website" trigger: which contact a browser that sent a form belongs to. Only the
-- token's SHA-256, and when it last counted as a visit: no page, address or browser detail.
CREATE TABLE visit_tokens (
  token_hash BLOB PRIMARY KEY,
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  made_at INTEGER NOT NULL,
  seen_at INTEGER
) STRICT, WITHOUT ROWID;
CREATE INDEX visit_tokens_contact ON visit_tokens (contact_id);
