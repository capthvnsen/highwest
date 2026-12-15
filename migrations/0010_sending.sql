-- Sending email: the outbox lives in `messages`.
-- `due_at`: when a queued message may go (retries, sending hours). `sent_at`: when the call was
-- made, which also counts toward the daily limits. `handled_at`: a reply a person has seen.
ALTER TABLE messages ADD COLUMN due_at INTEGER;
ALTER TABLE messages ADD COLUMN attempt INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN status_at INTEGER;
ALTER TABLE messages ADD COLUMN handled_at INTEGER;
CREATE INDEX messages_queue ON messages (due_at, id) WHERE state = 'queued';
CREATE INDEX messages_waiting ON messages (id) WHERE state IN ('waiting', 'unconfirmed');
CREATE INDEX messages_sent ON messages (sent_at) WHERE sent_at IS NOT NULL;
CREATE INDEX messages_failed ON messages (created_at) WHERE state = 'failed';
CREATE INDEX messages_replies ON messages (id) WHERE direction = 'in' AND state = 'received' AND contact_id IS NOT NULL AND handled_at IS NULL;
CREATE INDEX messages_run ON messages (run_id) WHERE run_id IS NOT NULL;
CREATE UNIQUE INDEX messages_provider ON messages (connection_id, direction, provider_id) WHERE provider_id IS NOT NULL;

INSERT OR IGNORE INTO settings (key, value) VALUES ('sending_hours', '08:00-20:00');
INSERT OR IGNORE INTO settings (key, value) VALUES ('email_daily_limit', '300');

-- A message waiting for a person goes with its run: a run that ends (turned off, stopped,
-- its contact gone) leaves nothing on Today that could still be sent. A stopped run also takes
-- its queued mail (waiting for sending hours or a retry); a run that simply finished does not.
CREATE TRIGGER runs_end_discards_waiting AFTER UPDATE OF state ON runs
WHEN new.state NOT IN ('running', 'waiting') BEGIN
  UPDATE messages SET state = 'discarded' WHERE run_id = new.id
    AND (state = 'waiting' OR (state = 'queued' AND new.state = 'stopped'));
END;

-- Runs an older version parked at a send step (H5 review M8) take the step again, from the
-- time they parked, so the 24-hour rule and the waiting-for-a-person rules apply to them.
UPDATE runs SET state = 'running', waiting_for = NULL,
  due_at = coalesce((SELECT s.started_at FROM run_steps s WHERE s.run_id = runs.id AND s.node_id = runs.node_id), started_at)
WHERE state = 'waiting' AND waiting_for = 'person'
  AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.run_id = runs.id AND m.node_id = runs.node_id);
DELETE FROM run_steps WHERE state = 'waiting' AND result = 'Waiting for a person on Today'
  AND EXISTS (SELECT 1 FROM runs r WHERE r.id = run_steps.run_id AND r.node_id = run_steps.node_id AND r.state = 'running' AND r.waiting_for IS NULL);
