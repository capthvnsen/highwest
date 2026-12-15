-- Booking emails and booking workflows.

-- A customer's booking email, in the one outbox. One per booking, kind and revision, so a retried
-- or repeated booking write never queues a second. `booking_at` is the time it speaks of.
ALTER TABLE messages ADD COLUMN booking_id INTEGER REFERENCES bookings(id) ON DELETE SET NULL;
ALTER TABLE messages ADD COLUMN booking_mail TEXT CHECK (booking_mail IN ('booked', 'moved', 'cancelled'));
ALTER TABLE messages ADD COLUMN booking_revision INTEGER;
ALTER TABLE messages ADD COLUMN booking_at INTEGER;
CREATE UNIQUE INDEX messages_booking ON messages (booking_id, booking_mail, booking_revision)
  WHERE booking_id IS NOT NULL;
CREATE INDEX messages_booking_visitor ON messages (created_at) WHERE author = 'calendar:visitor';

-- A retry or an approval never sends a booking email its booking has moved on from.
CREATE TRIGGER messages_booking_stale AFTER UPDATE OF state ON messages
WHEN new.state = 'queued' AND new.booking_id IS NOT NULL AND EXISTS (
  SELECT 1 FROM bookings b WHERE b.id = new.booking_id
    AND (b.start_at != new.booking_at OR (b.cancelled_at IS NOT NULL AND new.booking_mail != 'cancelled')))
BEGIN
  UPDATE messages SET state = 'discarded' WHERE id = new.id;
END;

-- The assigned person's emails. They have no contact, which the outbox needs, so they wait here.
CREATE TABLE booking_notices (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  booking_id INTEGER NOT NULL REFERENCES bookings(id) ON DELETE CASCADE,
  mail TEXT NOT NULL CHECK (mail IN ('new', 'moved', 'cancelled')),
  revision INTEGER NOT NULL,
  to_addr TEXT NOT NULL CHECK (length(to_addr) <= 320),
  subject TEXT NOT NULL CHECK (length(subject) <= 1000),
  body TEXT NOT NULL CHECK (length(body) <= 4000),
  visitor INTEGER NOT NULL CHECK (visitor IN (0, 1)),
  state TEXT NOT NULL DEFAULT 'queued'
    CHECK (state IN ('queued', 'sending', 'sent', 'failed', 'unconfirmed', 'discarded')),
  error_code TEXT,
  attempt INTEGER NOT NULL DEFAULT 0,
  -- NULL while a restore pause holds it.
  due_at INTEGER,
  sent_at INTEGER,
  created_at INTEGER NOT NULL,
  UNIQUE (booking_id, mail, revision, to_addr)
) STRICT;
CREATE INDEX booking_notices_queued ON booking_notices (due_at) WHERE state = 'queued';
CREATE INDEX booking_notices_visitor ON booking_notices (created_at) WHERE visitor = 1;

-- The booking a run is about and, once it has waited until before it, the booking's start.
ALTER TABLE runs ADD COLUMN booking_id INTEGER;
ALTER TABLE runs ADD COLUMN booking_by INTEGER;
CREATE INDEX runs_booking ON runs (booking_id) WHERE state IN ('running', 'waiting');

-- A message such a run wrote carries that start in `booking_at`. It never goes after it, nor once
-- the booking is cancelled or moved: not by a retry, a wait for sending hours or an approval.
CREATE INDEX messages_deadline ON messages (booking_at)
  WHERE run_id IS NOT NULL AND state IN ('waiting', 'queued');
CREATE TRIGGER messages_deadline_passed AFTER UPDATE OF state, due_at ON messages
WHEN new.state = 'queued' AND new.run_id IS NOT NULL AND new.booking_at IS NOT NULL
  AND (new.booking_at <= new.due_at OR NOT EXISTS (
    SELECT 1 FROM runs r JOIN bookings b ON b.id = r.booking_id
    WHERE r.id = new.run_id AND b.cancelled_at IS NULL AND b.start_at = new.booking_at))
BEGIN
  UPDATE messages SET state = 'discarded' WHERE id = new.id;
END;

-- The starter reminder: a draft, off, and made only here, so a deleted or edited one stays so.
INSERT INTO workflows (name, draft, settings, created_at, updated_at) VALUES
('Booking reminder', json('{"v":2,"triggers":[{"type":"booking_made"},{"type":"booking_moved"}],"start":"a","nodes":{
  "a":{"type":"wait","before":{"days":1},"next":"b"},
  "b":{"type":"send_email","subject":"Reminder of your upcoming booking","body":"Hello,\n\nThis is a reminder of your upcoming booking.\n\n{business_name}","next":null}}}'),
  '{"reentry":true,"stopOnReply":false}', unixepoch() * 1000, unixepoch() * 1000);
