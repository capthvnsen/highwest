-- The output a run followed from a step. Empty while a step waits, when it
-- failed and at a Stop. Rows written before this hold nothing and are read from `result`.
ALTER TABLE run_steps ADD COLUMN took TEXT CHECK (length(took) <= 20);
