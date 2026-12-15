-- Cx Agent, auto-reply (issue 21): the message a turn made, why a draft did not go by itself,
-- and when Try it last answered. Nothing here changes a row that exists.
ALTER TABLE cx_turns ADD COLUMN message_id INTEGER;
ALTER TABLE cx_turns ADD COLUMN held TEXT CHECK (length(held) <= 40);
-- Cleared when Knowledge or any setting but the mode changes: auto-reply is only turned on
-- over what was tried.
ALTER TABLE cx_settings ADD COLUMN tried_at INTEGER;
CREATE INDEX cx_turns_message ON cx_turns (message_id) WHERE message_id IS NOT NULL;
-- What the agent sent or queued by itself, counted against its own limits.
CREATE INDEX messages_cx ON messages (created_at) WHERE author = 'cx';
