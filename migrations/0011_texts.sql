-- Texts. Consent belongs to one number and is kept with its words and
-- its time; a text goes only to the number the consent was given for.
ALTER TABLE contacts ADD COLUMN text_consent_phone TEXT;
ALTER TABLE contacts ADD COLUMN text_consent_at INTEGER;
-- Consent recorded before now is for the number the contact has: a phone change always cleared it.
-- Its time is the activity line that recorded it; 0 when there is none (shown without a time).
UPDATE contacts SET text_consent_phone = phone,
  text_consent_at = coalesce((SELECT max(a.at) FROM activity a
    WHERE a.object = 'contact:' || contacts.id AND a.action = 'set text consent'), 0)
WHERE text_consent = 'yes' AND phone IS NOT NULL;

-- 1 when the sender of a message in was confirmed: an email whose sender checks passed, or a
-- signed text to the business's own number. Only a confirmed reply acts on workflows.
ALTER TABLE messages ADD COLUMN sender_checked INTEGER NOT NULL DEFAULT 0 CHECK (sender_checked IN (0, 1));
-- stop, start: a stop or start word. asked_stop: words that may mean stop, until a person decides.
ALTER TABLE messages ADD COLUMN flag TEXT CHECK (flag IN ('stop', 'start', 'asked_stop'));
ALTER TABLE messages ADD COLUMN flag_done_at INTEGER;
CREATE INDEX messages_asked_stop ON messages (id) WHERE flag = 'asked_stop' AND flag_done_at IS NULL;

-- When the start-up look at the text provider's own list finished; NULL until then,
-- and no text goes while it is NULL.
ALTER TABLE inbox_state ADD COLUMN texts_caught_up_at INTEGER;

INSERT OR IGNORE INTO settings (key, value) VALUES ('text_daily_limit', '100');

-- Runs H8 parked at "Send text" (it waited for a person with no message to approve) take the
-- step again from when they parked, so consent, the 24-hour rule and approval apply to them.
UPDATE runs SET state = 'running', waiting_for = NULL,
  due_at = coalesce((SELECT s.started_at FROM run_steps s WHERE s.run_id = runs.id AND s.node_id = runs.node_id), started_at)
WHERE state = 'waiting' AND waiting_for = 'person'
  AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.run_id = runs.id AND m.node_id = runs.node_id);
DELETE FROM run_steps WHERE state = 'waiting' AND result = 'Waiting for a person on Today'
  AND EXISTS (SELECT 1 FROM runs r WHERE r.id = run_steps.run_id AND r.node_id = run_steps.node_id AND r.state = 'running' AND r.waiting_for IS NULL);
