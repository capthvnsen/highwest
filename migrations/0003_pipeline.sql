CREATE TABLE stages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  position REAL NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('open', 'won', 'lost'))
) STRICT;

INSERT INTO stages (name, position, kind) VALUES
  ('New', 1024.0, 'open'),
  ('Talking', 2048.0, 'open'),
  ('Won', 3072.0, 'won'),
  ('Lost', 4096.0, 'lost');

CREATE TABLE deals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  title TEXT NOT NULL CHECK (title != '' AND length(title) <= 200),
  value_cents INTEGER NOT NULL DEFAULT 0 CHECK (value_cents >= 0),
  currency TEXT NOT NULL DEFAULT 'USD' CHECK (length(currency) = 3 AND currency = upper(currency)),
  stage_id INTEGER NOT NULL REFERENCES stages(id),
  owner_email TEXT,
  position REAL NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  closed_at INTEGER
) STRICT;
CREATE INDEX deals_stage ON deals (stage_id, position, id);
CREATE INDEX deals_contact ON deals (contact_id, updated_at DESC, id DESC);

CREATE TABLE events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  type TEXT NOT NULL,
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  deal_id INTEGER REFERENCES deals(id) ON DELETE CASCADE,
  data TEXT NOT NULL CHECK (length(data) <= 4096),
  actor TEXT NOT NULL,
  cause TEXT NOT NULL CHECK (cause IN ('person', 'agent', 'form', 'inbound', 'system')),
  cause_run_id INTEGER,
  depth INTEGER NOT NULL DEFAULT 0 CHECK (depth >= 0),
  created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX events_contact ON events (contact_id, created_at DESC, id DESC);
CREATE INDEX events_deal ON events (deal_id, created_at DESC, id DESC);

-- SQLite's trigram tokenizer can fold accents in both indexed text and queries.
-- Rebuild the H2 index with that option, then backfill rows an H2 database already holds.
DROP TRIGGER contacts_fts_insert;
DROP TRIGGER contacts_fts_update;
DROP TRIGGER contacts_fts_delete;
DROP TABLE contacts_fts;
CREATE VIRTUAL TABLE contacts_fts USING fts5(name, email, phone, company, tokenize = 'trigram remove_diacritics 1');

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
