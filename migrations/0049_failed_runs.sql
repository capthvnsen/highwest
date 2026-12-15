-- Today lists the last day's failed runs on every load; without this it reads every run.
CREATE INDEX runs_failed ON runs (ended_at) WHERE state = 'failed';
