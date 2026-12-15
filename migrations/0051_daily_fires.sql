-- One row per daily trigger and local day it has started its runs: a restart or a second
-- scheduler pass finds the row and starts nothing again.
CREATE TABLE daily_fires (
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  trigger INTEGER NOT NULL,
  day TEXT NOT NULL,
  fired_at INTEGER NOT NULL,
  PRIMARY KEY (workflow_id, trigger, day)
) STRICT, WITHOUT ROWID;
