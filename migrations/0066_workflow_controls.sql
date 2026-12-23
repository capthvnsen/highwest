-- A deleted workflow keeps its row, versions and runs: messages, contacts and runs still name it.
-- Deleting it empties its draft and unpublishes it, so nothing can start or change it again.
ALTER TABLE workflows ADD COLUMN deleted_at INTEGER;

-- While `paused_at` is set a workflow that is on starts nobody, moves nobody on and sends
-- nothing. `resumed_at` is when the last pause ended: what fell due before it is not late.
ALTER TABLE workflows ADD COLUMN paused_at INTEGER;
ALTER TABLE workflows ADD COLUMN resumed_at INTEGER;

-- When someone marked a past booking as a no-show; null when they came, or nobody has said.
ALTER TABLE bookings ADD COLUMN no_show_at INTEGER;

-- The starter review request asks nobody who missed their booking. One that a person has changed
-- or published stays as they left it.
UPDATE workflows SET draft = json_set(draft, '$.nodes.a.next', 'e', '$.nodes.e',
  json('{"type":"if","when":{"all":[{"field":"no_show","op":"no"}]},"yes":"b","no":null}'))
WHERE name = 'Review request' AND draft_changed_by IS NULL AND live_version_id IS NULL;
