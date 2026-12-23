-- 0056, run on a database that had contacts (one from before v0.1.0), set the next contact number
-- back to the highest one still in use, so a new contact could get a deleted one's number and their
-- timeline with it. Every deletion has a line in `activity`, so the highest number named there is
-- where to go on from.
INSERT INTO sqlite_sequence (name, seq)
SELECT 'contacts', 0 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'contacts');
UPDATE sqlite_sequence SET seq = max(seq, coalesce((
  SELECT max(CAST(substr(object, 9) AS INTEGER)) FROM activity
  WHERE object >= 'contact:' AND object < 'contact;'), 0))
WHERE name = 'contacts';

-- Where a number was already given out again, what is from before the deletion leaves the new
-- contact's timeline. The lines are kept, under a name no contact has.
UPDATE activity SET object = 'deleted-' || object
WHERE object IN (
    SELECT d.object FROM activity d JOIN contacts k ON k.id = CAST(substr(d.object, 9) AS INTEGER)
    WHERE d.action = 'deleted contact')
  AND id <= (SELECT max(d.id) FROM activity d
    WHERE d.object = activity.object AND d.action = 'deleted contact');

-- `migrate_tags` in src/db.rs then gives every tag the one spelling new ones get.
