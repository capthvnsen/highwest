-- The Agent activity page lists what keys and agents did, newest first, for everyone or for one.
CREATE INDEX activity_agent_at ON activity (at DESC, id DESC) WHERE substr(actor, 1, 6) = 'agent:';
CREATE INDEX activity_agent_actor ON activity (actor, at DESC, id DESC) WHERE substr(actor, 1, 6) = 'agent:';
