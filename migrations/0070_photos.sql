-- Photos in texts, kept here and not beside the database, so a backup of it holds them too.
-- One waits with the provider's address until it is fetched. One a person has added to a reply
-- not sent yet names the contact; from then on it is its message's.
-- An id is never used twice: a browser that kept a photo by its id would show the old one.
CREATE TABLE photos (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  message_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK (state IN ('waiting', 'kept', 'failed')),
  url TEXT,
  error TEXT,
  attempt INTEGER NOT NULL DEFAULT 0,
  due_at INTEGER,
  created_at INTEGER NOT NULL,
  kind TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  bytes BLOB
) STRICT;
CREATE INDEX photos_message ON photos (message_id);
CREATE INDEX photos_contact ON photos (contact_id) WHERE contact_id IS NOT NULL;
CREATE INDEX photos_waiting ON photos (due_at) WHERE state = 'waiting';
CREATE INDEX photos_size ON photos (size);

-- The address a text provider fetches a photo from: only its hash, and only for a short time.
CREATE TABLE photo_links (
  hash BLOB PRIMARY KEY,
  photo_id INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
  until INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX photo_links_photo ON photo_links (photo_id);
