-- Agent tools. The name each agent connection last showed, so screens can say
-- "<agent> for <person>".
CREATE TABLE agents (
  id TEXT PRIMARY KEY CHECK (length(id) BETWEEN 1 AND 128),
  name TEXT NOT NULL CHECK (length(name) <= 400),
  seen_at INTEGER NOT NULL
) STRICT;

-- Every tool call: the agent, the person it acts for, the tool and what came of it, and what the
-- call counts toward the daily caps. No message text: a draft is its own row in messages.
CREATE TABLE agent_calls (
  id INTEGER PRIMARY KEY,
  at INTEGER NOT NULL,
  agent TEXT NOT NULL,
  person TEXT NOT NULL,
  tool TEXT NOT NULL CHECK (length(tool) <= 64),
  result TEXT NOT NULL CHECK (length(result) <= 32),
  contact_rows INTEGER NOT NULL DEFAULT 0 CHECK (contact_rows >= 0),
  drafts INTEGER NOT NULL DEFAULT 0 CHECK (drafts IN (0, 1))
) STRICT;
CREATE INDEX agent_calls_at ON agent_calls (at);
CREATE INDEX agent_calls_rows ON agent_calls (at) WHERE contact_rows > 0;
CREATE INDEX agent_calls_drafts ON agent_calls (at) WHERE drafts > 0;
CREATE INDEX agent_calls_person ON agent_calls (person, at);
CREATE INDEX agent_calls_limits ON agent_calls (at) WHERE result = 'limit_reached';

-- An email address an agent wrote (adding or editing a contact) that no person has looked at
-- since: any workflow email to it waits on Today, even from a person's workflow (H10 review).
-- A person saving the contact, or sending a message to that address, clears it.
ALTER TABLE contacts ADD COLUMN email_from_agent INTEGER NOT NULL DEFAULT 0
  CHECK (email_from_agent IN (0, 1));
