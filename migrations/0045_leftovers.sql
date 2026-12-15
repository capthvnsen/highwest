-- The starter reminder says when the booking is, unless someone has already changed or published it.
UPDATE workflows
SET draft = json_set(draft, '$.nodes.b.body',
  'Hello,' || char(10) || char(10) || 'This is a reminder of your booking on {booking_time}.' || char(10) || char(10) || '{business_name}')
WHERE name = 'Booking reminder' AND live_version_id IS NULL AND draft_changed_by IS NULL
  AND json_extract(draft, '$.nodes.b.body') =
    'Hello,' || char(10) || char(10) || 'This is a reminder of your upcoming booking.' || char(10) || char(10) || '{business_name}';

-- Changes a key makes that are hard to put back (an opt-out added, a booking moved or cancelled),
-- counted apart from the other daily caps.
ALTER TABLE agent_calls ADD COLUMN hard INTEGER NOT NULL DEFAULT 0 CHECK (hard IN (0, 1));
CREATE INDEX agent_calls_hard ON agent_calls (agent, at) WHERE hard = 1;

-- Listing tasks by state, contact, deal or owner reads no more rows than it returns.
CREATE INDEX tasks_state ON tasks ((done_at IS NOT NULL), id);
CREATE INDEX tasks_contact_state ON tasks (contact_id, (done_at IS NOT NULL), id);
CREATE INDEX tasks_deal_state ON tasks (deal_id, (done_at IS NOT NULL), id);
CREATE INDEX tasks_owner ON tasks (owner_email, (done_at IS NOT NULL), id);
