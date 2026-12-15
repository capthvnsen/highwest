-- Outgoing webhooks, the other events. Each is queued by a trigger on the table
-- that changes, in the same transaction. Nothing here touches a row that already exists.

-- The task, note, message, booking or run an event is about.
ALTER TABLE webhook_deliveries ADD COLUMN record_id INTEGER;
-- When Send again queued a delivery again; created_at stays when the event happened.
ALTER TABLE webhook_deliveries ADD COLUMN queued_at INTEGER;
-- Rows still waiting to be told who made the change (see webhook_changed_by).
CREATE INDEX webhook_deliveries_unsigned ON webhook_deliveries (actor) WHERE actor = '';

-- Not a table: inserting here queues one delivery for every webhook that is on and ticked it.
CREATE VIEW webhook_changes AS
  SELECT '' AS type, 0 AS contact_id, 0 AS record_id, '' AS actor, 0 AS at WHERE 0;

CREATE TRIGGER webhook_change INSTEAD OF INSERT ON webhook_changes
BEGIN
  INSERT INTO webhook_deliveries (webhook_id, msg_id, type, contact_id, record_id, actor, created_at, due_at)
  SELECT w.id, 'msg_' || lower(hex(randomblob(16))), new.type, new.contact_id, new.record_id, new.actor, new.at, new.at
  FROM webhooks w
  WHERE w.state = 'on' AND EXISTS (SELECT 1 FROM json_each(w.events) e WHERE e.value IN ('*', new.type));
END;

-- Some tables do not say who changed them. Those triggers leave the actor empty, and the line
-- the same transaction then writes in the activity log fills in who and when.
-- Only a waiting row has a time it is due: one already settled is left alone, so no save can fail
-- here. The + keeps SQLite on the small index of unsigned rows, however long the queue is.
CREATE TRIGGER webhook_changed_by AFTER INSERT ON activity
WHEN new.action IN ('edited contact', 'filled in details', 'removed tag', 'archived contact',
  'restored contact', 'deleted contact', 'stopped texts after a reply', 'finished task', 'booked',
  'rescheduled a booking')
BEGIN
  UPDATE webhook_deliveries SET actor = new.actor, created_at = new.at, due_at = new.at
  WHERE actor = '' AND +state = 'waiting';
END;

-- A save that leaves these as they were says nothing. Consent to texts is not among them.
CREATE TRIGGER webhook_contact_updated
AFTER UPDATE OF first_name, last_name, email, phone, company, owner_email, archived_at ON contacts
WHEN old.first_name IS NOT new.first_name OR old.last_name IS NOT new.last_name
  OR old.email IS NOT new.email OR old.phone IS NOT new.phone OR old.company IS NOT new.company
  OR old.owner_email IS NOT new.owner_email OR (old.archived_at IS NULL) != (new.archived_at IS NULL)
BEGIN
  INSERT INTO webhook_changes VALUES ('contact.updated', new.id, NULL, '', new.updated_at);
END;

-- Adding a tag is contact.tagged; taking one off changes the contact. A deleted contact's tags
-- go with it and say nothing of their own.
CREATE TRIGGER webhook_tag_removed AFTER DELETE ON contact_tags
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.updated', id, NULL, '', updated_at FROM contacts WHERE id = old.contact_id;
END;

CREATE TRIGGER webhook_contact_deleted AFTER DELETE ON contacts
BEGIN
  INSERT INTO webhook_changes VALUES ('contact.deleted', old.id, NULL, '', old.updated_at);
END;

-- An opt-out belongs to an address: it is told only for the contact who has that address.
CREATE TRIGGER webhook_opted_out_new AFTER INSERT ON opt_outs
WHEN new.state = 'out'
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.opted_out', k.id, NULL, CASE new.source WHEN 'staff' THEN '' ELSE 'system' END, new.created_at
  FROM contacts k
  WHERE k.email = CASE new.channel WHEN 'email' THEN new.address END
     OR k.phone = CASE new.channel WHEN 'text' THEN new.address END;
END;

CREATE TRIGGER webhook_opted_out_again AFTER UPDATE OF state ON opt_outs
WHEN new.state = 'out' AND old.state != 'out'
BEGIN
  INSERT INTO webhook_changes
  SELECT 'contact.opted_out', k.id, NULL, CASE new.source WHEN 'staff' THEN '' ELSE 'system' END, new.created_at
  FROM contacts k
  WHERE k.email = CASE new.channel WHEN 'email' THEN new.address END
     OR k.phone = CASE new.channel WHEN 'text' THEN new.address END;
END;

CREATE TRIGGER webhook_task_created AFTER INSERT ON tasks
BEGIN
  INSERT INTO webhook_changes VALUES ('task.created', new.contact_id, new.id, new.created_by, new.created_at);
END;

CREATE TRIGGER webhook_task_completed AFTER UPDATE OF done_at ON tasks
WHEN old.done_at IS NULL AND new.done_at IS NOT NULL
BEGIN
  INSERT INTO webhook_changes VALUES ('task.completed', new.contact_id, new.id, '', new.done_at);
END;

CREATE TRIGGER webhook_note_added AFTER INSERT ON notes
BEGIN
  INSERT INTO webhook_changes VALUES ('note.added', new.contact_id, new.id, new.author, new.created_at);
END;

-- A message out waits on Today ('waiting', or 'unconfirmed' when a person must say whether it
-- went), is sent (a provider may report delivery before the send is recorded), or fails. One
-- that came in is only ever received or discarded, so none of these speak of it.
CREATE TRIGGER webhook_message_new AFTER INSERT ON messages
WHEN new.state IN ('waiting', 'unconfirmed', 'sent', 'delivered', 'failed')
BEGIN
  INSERT INTO webhook_changes VALUES (
    CASE WHEN new.state IN ('waiting', 'unconfirmed') THEN 'message.waiting'
      WHEN new.state = 'failed' THEN 'message.failed' ELSE 'message.sent' END,
    new.contact_id, new.id, coalesce(new.author, 'system'), new.created_at);
END;

CREATE TRIGGER webhook_message_state AFTER UPDATE OF state ON messages
WHEN new.state != old.state
BEGIN
  INSERT INTO webhook_changes
  SELECT t.type, new.contact_id, new.id, coalesce(new.approved_by, new.author, 'system'),
    CAST(unixepoch('subsec') * 1000 AS INTEGER)
  FROM (SELECT CASE
      WHEN new.state IN ('waiting', 'unconfirmed') AND old.state NOT IN ('waiting', 'unconfirmed') THEN 'message.waiting'
      WHEN new.state IN ('sent', 'delivered') AND old.state NOT IN ('sent', 'delivered') THEN 'message.sent'
      WHEN new.state = 'failed' THEN 'message.failed'
    END AS type) t
  WHERE t.type IS NOT NULL;
END;

-- Blocked time is not a booking.
CREATE TRIGGER webhook_booking_created AFTER INSERT ON bookings
WHEN new.kind = 'booking'
BEGIN
  INSERT INTO webhook_changes VALUES ('booking.created', new.contact_id, new.id, '', new.created_at);
END;

CREATE TRIGGER webhook_booking_rescheduled AFTER UPDATE OF start_at, end_at, person_email ON bookings
WHEN new.kind = 'booking' AND new.cancelled_at IS NULL
  AND (old.start_at != new.start_at OR old.end_at != new.end_at OR old.person_email != new.person_email)
BEGIN
  INSERT INTO webhook_changes VALUES ('booking.rescheduled', new.contact_id, new.id, '', new.updated_at);
END;

CREATE TRIGGER webhook_booking_cancelled AFTER UPDATE OF cancelled_at ON bookings
WHEN new.kind = 'booking' AND old.cancelled_at IS NULL AND new.cancelled_at IS NOT NULL
BEGIN
  INSERT INTO webhook_changes VALUES ('booking.cancelled', new.contact_id, new.id, coalesce(new.cancelled_by, 'system'), new.cancelled_at);
END;

-- A run a person or an agent stopped names them in its reason; every other end is HighWest's own.
CREATE TRIGGER webhook_run_ended AFTER UPDATE OF state ON runs
WHEN old.state IN ('running', 'waiting') AND new.state IN ('done', 'stopped', 'failed')
BEGIN
  INSERT INTO webhook_changes VALUES ('workflow.run_ended', new.contact_id, new.id,
    CASE WHEN new.end_reason LIKE 'stopped by %:%' THEN substr(new.end_reason, 12) ELSE 'system' END,
    new.ended_at);
END;
