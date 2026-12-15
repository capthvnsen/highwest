-- A message a person changed before sending it: who and when, and the words as they were first.
ALTER TABLE messages ADD COLUMN edited_by TEXT;
ALTER TABLE messages ADD COLUMN edited_at INTEGER;
ALTER TABLE messages ADD COLUMN original_subject TEXT CHECK (length(original_subject) <= 1000);
ALTER TABLE messages ADD COLUMN original_body TEXT CHECK (length(original_body) <= 65536);

-- Pruning: deleting an old event looks up the runs that name it, and every agent or platform
-- statement drops the seen ids that are long expired.
CREATE INDEX runs_event ON runs (event_id);
CREATE INDEX seen_statements_exp ON seen_statements (exp);
