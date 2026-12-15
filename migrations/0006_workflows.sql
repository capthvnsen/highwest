-- Workflows. Ids use AUTOINCREMENT so a run, version or workflow id is
-- never reused. A published version never changes; runs stay on the version they started on.
CREATE TABLE workflows (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  state TEXT NOT NULL DEFAULT 'off' CHECK (state IN ('off', 'on')),
  draft TEXT NOT NULL CHECK (length(draft) <= 65536),
  draft_changed_by TEXT,
  live_version_id INTEGER,
  settings TEXT NOT NULL DEFAULT '{"reentry":false}',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  CHECK (state = 'off' OR live_version_id IS NOT NULL)
) STRICT;

CREATE TABLE workflow_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  number INTEGER NOT NULL CHECK (number > 0),
  definition TEXT NOT NULL,
  published_by TEXT NOT NULL,
  published_at INTEGER NOT NULL,
  UNIQUE (workflow_id, number)
) STRICT;

CREATE TRIGGER workflow_versions_immutable BEFORE UPDATE ON workflow_versions BEGIN
  SELECT RAISE(ABORT, 'a published version never changes');
END;
CREATE TRIGGER workflow_versions_kept BEFORE DELETE ON workflow_versions BEGIN
  SELECT RAISE(ABORT, 'a published version is never deleted');
END;

CREATE TABLE runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  workflow_id INTEGER NOT NULL REFERENCES workflows(id),
  version_id INTEGER NOT NULL REFERENCES workflow_versions(id),
  contact_id INTEGER NOT NULL REFERENCES contacts(id) ON DELETE CASCADE,
  event_id INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
  cause TEXT NOT NULL CHECK (cause IN ('person', 'agent', 'form', 'inbound', 'system')),
  -- refused: a start the caps or the depth limit refused, kept so history can show it.
  state TEXT NOT NULL CHECK (state IN ('running', 'waiting', 'done', 'stopped', 'failed', 'refused')),
  node_id TEXT NOT NULL,
  due_at INTEGER,
  waiting_for TEXT CHECK (waiting_for IN ('time', 'reply', 'person')),
  attempt INTEGER NOT NULL DEFAULT 0,
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  end_reason TEXT,
  UNIQUE (workflow_id, event_id),
  CHECK ((state IN ('running', 'waiting')) = (ended_at IS NULL)),
  CHECK (due_at IS NULL OR state IN ('running', 'waiting'))
) STRICT;
CREATE INDEX runs_due ON runs (due_at, id) WHERE due_at IS NOT NULL;
CREATE INDEX runs_workflow ON runs (workflow_id, id DESC);
CREATE INDEX runs_active ON runs (workflow_id, contact_id) WHERE state IN ('running', 'waiting');
CREATE INDEX runs_workflow_started ON runs (workflow_id, started_at) WHERE state != 'refused';

-- With no loops a node runs at most once per run: the key is what makes a retried step a no-op.
CREATE TABLE run_steps (
  run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  node_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('done', 'skipped', 'waiting', 'failed')),
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  late_ms INTEGER,
  result TEXT CHECK (length(result) <= 200),
  error_code TEXT,
  PRIMARY KEY (run_id, node_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX events_cause_run ON events (cause_run_id) WHERE cause_run_id IS NOT NULL;

-- The three starters ship as drafts. Two send email, so they cannot be
-- published until email is connected; Quiet deal can be published as it is.
INSERT INTO workflows (name, draft, created_at, updated_at) VALUES
('New form lead', json('{"v":1,"triggers":[{"type":"form_submitted"}],"start":"a","nodes":{
  "a":{"type":"send_email","subject":"Thanks for getting in touch","body":"Hi {first_name}, thanks for your message. We will be in touch soon.","next":"b"},
  "b":{"type":"wait","reply":{"days":1},"replied":null,"next":"c"},
  "c":{"type":"add_task","title":"Follow up with this new lead","dueInDays":0,"next":null}}}'),
  unixepoch() * 1000, unixepoch() * 1000),
('Deal won', json_set('{"v":1,"triggers":[{"type":"deal_moved","stageId":0}],"start":"a","nodes":{
  "a":{"type":"send_email","subject":"Thank you","body":"Hi {first_name}, thank you for your business.","next":"b"},
  "b":{"type":"add_tag","tag":"customer","next":null}}}',
  '$.triggers[0].stageId', (SELECT min(id) FROM stages WHERE kind = 'won')),
  unixepoch() * 1000, unixepoch() * 1000),
('Quiet deal', json_set(json_set('{"v":1,"triggers":[{"type":"deal_moved","stageId":0}],"start":"a","nodes":{
  "a":{"type":"wait","for":{"days":7},"next":"b"},
  "b":{"type":"if","when":{"all":[{"field":"deal_stage","op":"is","value":0}]},"yes":"c","no":null},
  "c":{"type":"add_task","title":"Check in on this deal","dueInDays":0,"next":null}}}',
  '$.triggers[0].stageId', (SELECT min(id) FROM stages WHERE name = 'Talking')),
  '$.nodes.b.when.all[0].value', (SELECT min(id) FROM stages WHERE name = 'Talking')),
  unixepoch() * 1000, unixepoch() * 1000);
