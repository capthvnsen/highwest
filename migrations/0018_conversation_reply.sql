-- Replying from Conversations: the ids an email came in with (kept only when well shaped), and
-- the message a reply answers, so it lands under that email in the customer's mailbox.
ALTER TABLE messages ADD COLUMN mail_id TEXT CHECK (length(mail_id) <= 300);
ALTER TABLE messages ADD COLUMN mail_refs TEXT CHECK (length(mail_refs) <= 1000);
ALTER TABLE messages ADD COLUMN answers INTEGER;

-- The reply box asks on every thread whether a text from this number may mean stop.
CREATE INDEX messages_asked ON messages (from_addr) WHERE flag = 'asked_stop' AND flag_done_at IS NULL;
