-- Missed-call text-back: a caller is a contact source of its own, and the starter ships as a
-- draft, off, made only here. Deleting or editing it leaves it so.
-- The contacts table is rebuilt only to widen its source check; every id, row, index and trigger
-- is carried over unchanged. `migrate` reads the pragma below before it opens the transaction.
PRAGMA foreign_keys=OFF;

CREATE TABLE contacts_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  first_name TEXT NOT NULL DEFAULT '',
  last_name TEXT NOT NULL DEFAULT '',
  email TEXT UNIQUE CHECK (email = lower(email)),
  phone TEXT UNIQUE,
  company TEXT NOT NULL DEFAULT '',
  owner_email TEXT,
  source TEXT NOT NULL CHECK (source IN ('manual', 'form', 'import', 'agent', 'inbound', 'call')),
  text_consent TEXT NOT NULL DEFAULT 'none' CHECK (text_consent IN ('none', 'yes')),
  text_consent_note TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  archived_at INTEGER,
  text_consent_phone TEXT,
  text_consent_at INTEGER,
  email_from_agent INTEGER NOT NULL DEFAULT 0 CHECK (email_from_agent IN (0, 1))
) STRICT;

INSERT INTO contacts_new (id, first_name, last_name, email, phone, company, owner_email, source,
  text_consent, text_consent_note, created_at, updated_at, archived_at,
  text_consent_phone, text_consent_at, email_from_agent)
SELECT id, first_name, last_name, email, phone, company, owner_email, source,
  text_consent, text_consent_note, created_at, updated_at, archived_at,
  text_consent_phone, text_consent_at, email_from_agent FROM contacts;

-- These three triggers are on other tables but look contacts up, so they must not exist while
-- the table is missing. The triggers on contacts itself are recreated below too.
DROP TRIGGER webhook_tag_removed;
DROP TRIGGER webhook_opted_out_new;
DROP TRIGGER webhook_opted_out_again;

-- The next id carries over too: a deleted contact's id would otherwise come back with their
-- history on someone new.
DELETE FROM sqlite_sequence WHERE name = 'contacts_new';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'contacts_new', seq FROM sqlite_sequence WHERE name = 'contacts';

DROP TABLE contacts;
ALTER TABLE contacts_new RENAME TO contacts;
CREATE INDEX contacts_recent ON contacts (updated_at DESC, id DESC) WHERE archived_at IS NULL;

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

CREATE TRIGGER webhook_contact_updated
AFTER UPDATE OF first_name, last_name, email, phone, company, owner_email, archived_at ON contacts
WHEN old.first_name IS NOT new.first_name OR old.last_name IS NOT new.last_name
  OR old.email IS NOT new.email OR old.phone IS NOT new.phone OR old.company IS NOT new.company
  OR old.owner_email IS NOT new.owner_email OR (old.archived_at IS NULL) != (new.archived_at IS NULL)
BEGIN
  INSERT INTO webhook_changes VALUES ('contact.updated', new.id, NULL, '', new.updated_at);
END;

CREATE TRIGGER webhook_contact_deleted AFTER DELETE ON contacts
BEGIN
  INSERT INTO webhook_changes VALUES ('contact.deleted', old.id, NULL, '', old.updated_at);
END;

CREATE TRIGGER webhook_tag_removed AFTER DELETE ON contact_tags
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.updated', id, NULL, '', updated_at FROM contacts WHERE id = old.contact_id;
END;

CREATE TRIGGER webhook_opted_out_new AFTER INSERT ON opt_outs
WHEN new.state = 'out'
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.opted_out', k.id, NULL, CASE new.source WHEN 'staff' THEN '' ELSE 'system' END, new.created_at
  FROM contacts k
  WHERE k.email = CASE new.channel WHEN 'email' THEN new.address END
     OR k.phone = CASE new.channel WHEN 'text' THEN new.address END;
END;

CREATE TRIGGER webhook_opted_out_again AFTER UPDATE OF state ON opt_outs
WHEN new.state = 'out' AND old.state != 'out'
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.opted_out', k.id, NULL, CASE new.source WHEN 'staff' THEN '' ELSE 'system' END, new.created_at
  FROM contacts k
  WHERE k.email = CASE new.channel WHEN 'email' THEN new.address END
     OR k.phone = CASE new.channel WHEN 'text' THEN new.address END;
END;

INSERT INTO workflows (name, draft, created_at, updated_at) VALUES
('Text back missed calls', json('{"v":1,"triggers":[{"type":"call_missed"}],"start":"a","nodes":{
  "a":{"type":"send_text","body":"Sorry we missed your call — this is {business_name}. How can we help?","next":null}}}'),
  unixepoch() * 1000, unixepoch() * 1000);
