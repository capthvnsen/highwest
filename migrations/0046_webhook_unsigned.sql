-- Only a delivery nobody has tried to send can still be waiting to hear who made the change: an
-- older unsigned row must not take the next unrelated save's person and time.
DROP TRIGGER webhook_changed_by;
CREATE TRIGGER webhook_changed_by AFTER INSERT ON activity
WHEN new.action IN ('edited contact', 'filled in details', 'removed tag', 'archived contact',
  'restored contact', 'deleted contact', 'stopped texts after a reply', 'finished task', 'booked',
  'rescheduled a booking')
BEGIN
  UPDATE webhook_deliveries SET actor = new.actor, created_at = new.at, due_at = new.at
  WHERE actor = '' AND +state = 'waiting' AND attempts = 0;
END;
