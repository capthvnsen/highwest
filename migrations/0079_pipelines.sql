-- Several pipelines, each with its own stages. Stages keep their ids: workflow definitions hold
-- them. Those already here go into the first one.
CREATE TABLE pipelines (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  position REAL NOT NULL
) STRICT;
INSERT INTO pipelines (id, name, position) VALUES (1, 'Sales', 1024.0);
-- No REFERENCES: SQLite can't add a column with one and a value while foreign keys are on.
ALTER TABLE stages ADD COLUMN pipeline_id INTEGER NOT NULL DEFAULT 1;
