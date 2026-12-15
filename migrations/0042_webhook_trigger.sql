-- The "Webhook received" trigger. A workflow's secret address is kept here, never in its
-- definition. `example` holds the fields of the last post, for choosing which to use.
-- `unmatched` counts posts with no email or phone; `dropped` those past the limits.
CREATE TABLE workflow_hooks (
  workflow_id INTEGER PRIMARY KEY REFERENCES workflows(id),
  key TEXT NOT NULL UNIQUE CHECK (length(key) = 22),
  example TEXT CHECK (length(example) <= 4096),
  example_at INTEGER,
  unmatched INTEGER NOT NULL DEFAULT 0,
  dropped INTEGER NOT NULL DEFAULT 0,
  dropped_at INTEGER
) STRICT;

-- Each post taken in, kept a day: its fingerprint for repeats, its time for the limits.
CREATE TABLE hook_posts (workflow_id INTEGER NOT NULL, digest BLOB NOT NULL, at INTEGER NOT NULL) STRICT;
CREATE INDEX hook_posts_workflow ON hook_posts (workflow_id, at);
CREATE INDEX hook_posts_at ON hook_posts (at);

-- Posts whose contact a person has to choose, on Today.
CREATE TABLE hook_reviews (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  email_match_id INTEGER REFERENCES contacts(id) ON DELETE SET NULL,
  phone_match_id INTEGER REFERENCES contacts(id) ON DELETE SET NULL,
  answers TEXT NOT NULL CHECK (length(answers) <= 4096),
  saved TEXT NOT NULL CHECK (length(saved) <= 4096),
  received_at INTEGER NOT NULL
) STRICT;

-- For clearing the values a post saved once its runs are long over.
CREATE INDEX events_hook_values ON events (created_at) WHERE type = 'webhook';
