-- A booking type with several people may hand bookings out in turn: to the free person whose
-- last booking of the type is oldest. Off keeps the old way: the free person with the fewest
-- bookings that day.
ALTER TABLE booking_types ADD COLUMN take_turns INTEGER NOT NULL DEFAULT 0 CHECK (take_turns IN (0, 1));

-- When this person was given the booking: its creation, or the move that handed it over.
-- Bookings from before it have none, and are read as created.
ALTER TABLE bookings ADD COLUMN assigned_at INTEGER;
