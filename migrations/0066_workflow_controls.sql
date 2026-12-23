-- A deleted workflow keeps its row, versions and runs: messages, contacts and runs still name it.
-- Deleting it empties its draft and unpublishes it, so nothing can start or change it again.
ALTER TABLE workflows ADD COLUMN deleted_at INTEGER;
