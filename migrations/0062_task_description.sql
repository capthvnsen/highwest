-- What a workflow says about a task beside its title.
ALTER TABLE tasks ADD COLUMN body TEXT NOT NULL DEFAULT '' CHECK (length(body) <= 2000);
