-- Cx Agent, booking (issue 21): the switch, which booking types it may offer, and the free times
-- a draft rests on. Nothing here changes a row that exists.
ALTER TABLE cx_settings ADD COLUMN booking INTEGER NOT NULL DEFAULT 0 CHECK (booking IN (0, 1));
ALTER TABLE cx_settings ADD COLUMN booking_types TEXT NOT NULL DEFAULT '[]'
  CHECK (json_valid(booking_types) AND length(booking_types) <= 4000);
-- The times a draft names, checked again before it is shown and before anything is booked.
ALTER TABLE cx_turns ADD COLUMN book TEXT CHECK (json_valid(book) AND length(book) <= 600);
-- When the person who sent the draft made its booking.
ALTER TABLE cx_turns ADD COLUMN booked_at INTEGER;
