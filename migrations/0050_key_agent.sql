-- A platform-made key belongs to one of the platform's agents, so a rotation or removal can
-- revoke that agent's keys without touching any other.
ALTER TABLE api_keys ADD COLUMN for_agent TEXT;
CREATE INDEX api_keys_agent ON api_keys (for_agent) WHERE for_agent IS NOT NULL AND revoked_at IS NULL;
