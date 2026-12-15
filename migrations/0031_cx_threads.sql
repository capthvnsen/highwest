-- Cx Agent, taking a conversation over: what a person pressed to keep it out or let it back.
-- A missing row means nothing was pressed. Replies and approvals are read from messages.
CREATE TABLE cx_threads (
  contact_id INTEGER PRIMARY KEY REFERENCES contacts(id) ON DELETE CASCADE,
  -- Pause agent: out until Hand back to agent, or the owner's days pass.
  paused_at INTEGER,
  -- Hand back to agent: nothing before this keeps it out.
  back_at INTEGER NOT NULL DEFAULT 0,
  -- The last Done on a conversation it had looked at.
  done_at INTEGER,
  changed_at INTEGER NOT NULL,
  changed_by TEXT NOT NULL
) STRICT;
