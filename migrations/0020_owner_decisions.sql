-- A deleted form leaves its row: the answers it took and the consent wordings it showed stay.
ALTER TABLE forms ADD COLUMN removed_at INTEGER;

-- A reply a person wrote that didn't go puts its conversation back on Needs reply, until one a person
-- wrote after it reaches the contact or someone presses Done (which marks the failed row handled).
-- Only from this upgrade on: one that had already failed is marked handled here.
UPDATE messages SET handled_at = unixepoch() * 1000
WHERE direction = 'out' AND state = 'failed' AND handled_at IS NULL AND substr(author, 1, 7) = 'person:';

CREATE INDEX messages_failed_reply ON messages (contact_id, id)
WHERE direction = 'out' AND state = 'failed' AND handled_at IS NULL AND substr(author, 1, 7) = 'person:';
CREATE INDEX messages_reached ON messages (contact_id, id)
WHERE direction = 'out' AND state IN ('sent', 'delivered') AND substr(author, 1, 7) = 'person:';

-- Runs after conversation_activity_facts has set reply_id from the messages in. The failed reply
-- counts as the newest message in before it, so Done's marker stays a message in; one to a contact
-- who had not written is not a reply.
CREATE TRIGGER conversation_activity_failed_reply AFTER UPDATE OF reply_id ON conversation_activity
BEGIN
  UPDATE conversation_activity SET reply_id = max(new.reply_id, coalesce((
    SELECT max(id) FROM messages INDEXED BY messages_inbound_contact
    WHERE contact_id = new.contact_id AND direction = 'in' AND state = 'received' AND coalesce(flag, '') != 'stop'
      AND id < (SELECT max(id) FROM messages INDEXED BY messages_failed_reply
        WHERE contact_id = new.contact_id AND direction = 'out' AND state = 'failed' AND handled_at IS NULL
          AND substr(author, 1, 7) = 'person:'
          AND id > coalesce((SELECT max(id) FROM messages INDEXED BY messages_reached
            WHERE contact_id = new.contact_id AND direction = 'out' AND state IN ('sent', 'delivered')
              AND substr(author, 1, 7) = 'person:'), 0))), 0))
  WHERE contact_id = new.contact_id;
END;
