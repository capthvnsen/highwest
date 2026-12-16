-- The AI receptionist's per-call state. It is all HighWest keeps of a call: Twilio's speech
-- text as caller lines and the assistant's written replies, never audio. Rows are pruned after
-- a day; the transcript a call leaves behind is an ordinary note on the contact.
CREATE TABLE voice_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  connection_id INTEGER NOT NULL REFERENCES connections(id),
  provider_sid TEXT NOT NULL CHECK (length(provider_sid) BETWEEN 1 AND 100),
  caller TEXT NOT NULL CHECK (length(caller) <= 40),
  called TEXT NOT NULL CHECK (length(called) <= 40),
  outcome TEXT NOT NULL CHECK (outcome IN ('active', 'message', 'booked', 'hungup', 'limited')),
  -- Small JSON: the booking type, what the caller gave, and the times last offered.
  state TEXT NOT NULL CHECK (json_valid(state) AND length(state) <= 4000),
  transcript TEXT NOT NULL CHECK (length(transcript) <= 20000),
  contact_id INTEGER,
  started_at INTEGER NOT NULL,
  finished_at INTEGER,
  handed_off_at INTEGER,
  UNIQUE (connection_id, provider_sid)
) STRICT;
CREATE INDEX voice_calls_started ON voice_calls (connection_id, started_at);

-- One provider post in a call, answered once. `answer` is a complete TwiML document, so a
-- retry of the same CallSid and turn gets exactly the same bytes and nothing is done again.
CREATE TABLE voice_turns (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  call_id INTEGER NOT NULL REFERENCES voice_calls(id) ON DELETE CASCADE,
  turn INTEGER NOT NULL CHECK (turn BETWEEN 0 AND 100),
  speech TEXT NOT NULL DEFAULT '' CHECK (length(speech) <= 1200),
  answer TEXT CHECK (length(answer) <= 5000),
  error_code TEXT CHECK (length(error_code) <= 40),
  created_at INTEGER NOT NULL,
  answered_at INTEGER,
  UNIQUE (call_id, turn)
) STRICT;
