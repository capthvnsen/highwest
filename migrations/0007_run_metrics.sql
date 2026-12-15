-- Covering index for the workflow list's state counts and last-run time.
CREATE INDEX runs_metrics ON runs (workflow_id, state, started_at);
