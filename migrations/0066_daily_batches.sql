-- How far a daily start has got through the contacts, by id. Null: everyone it picked has been
-- looked at. One over the hour's limit goes on from here later.
ALTER TABLE daily_fires ADD COLUMN up_to INTEGER;
CREATE INDEX daily_fires_going ON daily_fires (workflow_id, trigger) WHERE up_to IS NOT NULL;
