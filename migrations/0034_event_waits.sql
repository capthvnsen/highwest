-- A contact's runs waiting on the clock: an event looks here for a wait it answers.
CREATE INDEX runs_waiting_event ON runs (contact_id) WHERE state = 'waiting' AND waiting_for = 'time';
