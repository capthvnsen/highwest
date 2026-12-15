-- A task typed against a calendar date keeps that date when the business time zone
-- changes. Rust backfills these dates from the old instants, then removes those instants.
ALTER TABLE tasks ADD COLUMN due_date TEXT
  CHECK (due_date IS NULL OR due_date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]');
