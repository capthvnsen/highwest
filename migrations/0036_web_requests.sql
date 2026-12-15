-- The "Web request" step. Values saved from an answer stay with the step that saved them.
ALTER TABLE run_steps ADD COLUMN output TEXT CHECK (length(output) <= 4096);
CREATE INDEX run_steps_output ON run_steps (run_id) WHERE output IS NOT NULL;

-- Header values a person typed, sealed. Each belongs to one workflow and one host.
CREATE TABLE step_secrets (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  host TEXT NOT NULL,
  sealed BLOB NOT NULL
) STRICT;

-- A request a run is waiting on. 'sending' is committed before anything leaves.
-- since: when the step was due, so one from before a restore is known.
CREATE TABLE step_jobs (
  run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  node_id TEXT NOT NULL,
  workflow_id INTEGER NOT NULL,
  host TEXT NOT NULL,
  method TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'sending')),
  attempts INTEGER NOT NULL DEFAULT 0,
  due_at INTEGER NOT NULL,
  since INTEGER NOT NULL,
  PRIMARY KEY (run_id, node_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX step_jobs_due ON step_jobs (state, due_at);

-- A run that ends, however it ends, asks for nothing more.
CREATE TRIGGER runs_end_drops_jobs AFTER UPDATE OF state ON runs
WHEN new.state NOT IN ('running', 'waiting') BEGIN
  DELETE FROM step_jobs WHERE run_id = new.id;
END;

-- One row per request made, kept a day, for the bounds.
CREATE TABLE web_sends (workflow_id INTEGER NOT NULL, at INTEGER NOT NULL) STRICT;
CREATE INDEX web_sends_at ON web_sends (at);

-- The fields of the answer to a test request, for choosing values and for sample tests.
CREATE TABLE workflow_examples (
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  node_id TEXT NOT NULL,
  answer TEXT NOT NULL CHECK (length(answer) <= 4096),
  PRIMARY KEY (workflow_id, node_id)
) STRICT, WITHOUT ROWID;
