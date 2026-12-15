-- Rebuild the H1 table once, before anything references it: AUTOINCREMENT means a
-- deleted contact's id can never come back carrying that person's history.
CREATE TABLE contacts_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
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
INSERT INTO contacts_new (id, first_name, last_name, email, phone, company, owner_email, source, text_consent, text_consent_note, created_at, updated_at, archived_at)
SELECT id, first_name, last_name, email, phone, company, owner_email, source, text_consent, text_consent_note, created_at, updated_at, archived_at FROM contacts;
DROP TABLE contacts;
ALTER TABLE contacts_new RENAME TO contacts;
CREATE INDEX contacts_recent ON contacts (updated_at DESC, id DESC) WHERE archived_at IS NULL;

CREATE TABLE staff (
  email TEXT PRIMARY KEY CHECK (email = lower(email)),
  name TEXT NOT NULL,
  last_seen_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE contact_tags (
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  tag TEXT NOT NULL CHECK (tag != '' AND tag = lower(tag)),
  PRIMARY KEY (contact_id, tag)
) STRICT;
CREATE INDEX contact_tags_tag ON contact_tags (tag, contact_id);

CREATE VIRTUAL TABLE contacts_fts USING fts5(name, email, phone, company, tokenize = 'trigram');

INSERT INTO contacts_fts (rowid, name, email, phone, company)
SELECT id, trim(first_name || ' ' || last_name), coalesce(email, ''), coalesce(phone, ''), company FROM contacts;

CREATE TRIGGER contacts_fts_insert AFTER INSERT ON contacts BEGIN
  INSERT INTO contacts_fts (rowid, name, email, phone, company)
  VALUES (new.id, trim(new.first_name || ' ' || new.last_name), coalesce(new.email, ''), coalesce(new.phone, ''), new.company);
END;

CREATE TRIGGER contacts_fts_update AFTER UPDATE OF first_name, last_name, email, phone, company ON contacts BEGIN
  UPDATE contacts_fts SET
    name = trim(new.first_name || ' ' || new.last_name),
    email = coalesce(new.email, ''),
    phone = coalesce(new.phone, ''),
    company = new.company
  WHERE rowid = old.id;
END;

CREATE TRIGGER contacts_fts_delete AFTER DELETE ON contacts BEGIN
  DELETE FROM contacts_fts WHERE rowid = old.id;
END;

CREATE TABLE notes (
  id INTEGER PRIMARY KEY,
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  deal_id INTEGER,
  body TEXT NOT NULL CHECK (length(body) <= 10000),
  author TEXT NOT NULL,
  created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX notes_contact ON notes (contact_id, created_at DESC, id DESC);

CREATE TABLE opt_outs (
  channel TEXT NOT NULL CHECK (channel IN ('email', 'text')),
  address TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('out', 'in')),
  source TEXT NOT NULL CHECK (source IN ('unsubscribe', 'keyword', 'provider', 'staff')),
  event_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  note TEXT,
  PRIMARY KEY (channel, address)
) STRICT, WITHOUT ROWID;

CREATE TABLE activity (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  object TEXT NOT NULL,
  detail TEXT CHECK (length(detail) <= 1024)
) STRICT;
CREATE INDEX activity_at ON activity (at DESC, id DESC);
CREATE INDEX activity_object ON activity (object, at DESC, id DESC);
