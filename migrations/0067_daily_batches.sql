-- How far a daily start has got through the contacts, by id. Null: everyone it picked has been
-- looked at. One over the hour's limit goes on from here later.
ALTER TABLE daily_fires ADD COLUMN up_to INTEGER;
-- Where the list before it had got to when this one took its place. It begins after that contact
-- and goes round to them, so a list too long for a day never leaves out the same people.
ALTER TABLE daily_fires ADD COLUMN began INTEGER NOT NULL DEFAULT 0;
CREATE INDEX daily_fires_going ON daily_fires (workflow_id, trigger) WHERE up_to IS NOT NULL;
