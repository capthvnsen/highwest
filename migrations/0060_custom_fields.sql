-- Fields a business adds to its contacts. A row is never deleted: archiving one hides it and
-- keeps every value.
CREATE TABLE custom_fields (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  -- Made from the first name and never changed: messages, forms and the API name the field by it.
  key TEXT NOT NULL UNIQUE CHECK (key != '' AND length(key) <= 40),
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 60),
  kind TEXT NOT NULL CHECK (kind IN ('text', 'long', 'number', 'date', 'choice', 'yesno')),
  -- What a choice field offers, a JSON list; empty for the others.
  options TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(options)),
  created_at INTEGER NOT NULL,
  archived_at INTEGER
) STRICT;

CREATE TABLE contact_fields (
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  field_id INTEGER NOT NULL REFERENCES custom_fields(id),
  value TEXT NOT NULL CHECK (value != '' AND length(value) <= 5000),
  -- 1 when a person or the business's own key wrote it: only then does a message keep its links
  -- and line breaks.
  trusted INTEGER NOT NULL CHECK (trusted IN (0, 1)),
  PRIMARY KEY (contact_id, field_id)
) STRICT;

-- {"<field key>": "optional" | "required"} for the custom fields a form shows.
ALTER TABLE forms ADD COLUMN custom TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(custom));
