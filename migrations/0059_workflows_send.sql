-- Workflow messages send by themselves, except what an import or an agent causes.

-- 1 where an import, or an actor this build doesn't know, started the run, moved it on, or began
-- the chain of workflows that did: its messages wait for a person. An agent is the run's cause.
ALTER TABLE runs ADD COLUMN held INTEGER CHECK (held IN (0, 1));

-- Runs under way: from an import, directly or through other workflows. One that something other
-- than a person or a reply moved on waits too, for whether it was an agent was never kept.
WITH RECURSIVE imported (run) AS (
  SELECT r.id FROM runs r JOIN events e ON e.id = r.event_id WHERE e.actor LIKE 'import:%'
  UNION
  SELECT r.id FROM imported i JOIN events e ON e.cause_run_id = i.run JOIN runs r ON r.event_id = e.id
)
UPDATE runs SET held = 1
WHERE state IN ('running', 'waiting') AND (drafts_only = 1 OR id IN (SELECT run FROM imported));

-- Set on a message that queued by itself because of a stranger; counted by the hour.
ALTER TABLE messages ADD COLUMN by_stranger INTEGER CHECK (by_stranger IN (1));
CREATE INDEX messages_by_stranger ON messages (created_at) WHERE by_stranger = 1;

-- A run that finishes or fails keeps an earlier step's message that has come to wait on Today
-- (late, or days at a limit): a person decides. Only a stopped run takes its messages with it.
DROP TRIGGER runs_end_discards_waiting;
CREATE TRIGGER runs_end_discards_waiting AFTER UPDATE OF state ON runs
WHEN new.state = 'stopped' BEGIN
  UPDATE messages SET state = 'discarded' WHERE run_id = new.id AND state IN ('waiting', 'queued');
END;
