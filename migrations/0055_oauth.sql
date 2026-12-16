-- Tools that connect to MCP by OAuth. A client is only its name and redirect addresses;
-- its approval codes are hashes, and the access token one makes is an ordinary API key.
CREATE TABLE oauth_clients (
  id TEXT PRIMARY KEY CHECK (id GLOB 'client-*' AND length(id) = 29),
  name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
  -- The registered redirect URIs as JSON, checked exactly when a sign-in starts.
  redirects TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  -- Set when the client first finishes a code exchange; clients without it are short-lived.
  token_at INTEGER
) STRICT;

CREATE TABLE oauth_codes (
  hash BLOB PRIMARY KEY CHECK (length(hash) = 32),
  client_id TEXT NOT NULL,
  redirect_uri TEXT NOT NULL,
  challenge TEXT NOT NULL,
  person TEXT NOT NULL,
  writes INTEGER NOT NULL CHECK (writes IN (0, 1)),
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  used_at INTEGER,
  key_id TEXT,
  CHECK ((used_at IS NULL) = (key_id IS NULL))
) STRICT;

CREATE INDEX oauth_codes_client ON oauth_codes (client_id, created_at);

-- A key made by OAuth is marked with its client, so the keys list can say where it came from.
ALTER TABLE api_keys ADD COLUMN oauth_client TEXT;
CREATE INDEX api_keys_oauth_client ON api_keys (oauth_client) WHERE oauth_client IS NOT NULL AND revoked_at IS NULL;
