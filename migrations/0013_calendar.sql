-- The team calendar. Bookings and blocked time share one table,
-- so there is one overlap rule.
CREATE TABLE booking_types (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  key TEXT NOT NULL UNIQUE CHECK (length(key) = 22),
  name TEXT NOT NULL CHECK (name != '' AND length(name) <= 100),
  minutes INTEGER NOT NULL CHECK (minutes BETWEEN 5 AND 480),
  gap_minutes INTEGER NOT NULL DEFAULT 0 CHECK (gap_minutes BETWEEN 0 AND 1440),
  notice_minutes INTEGER NOT NULL DEFAULT 240 CHECK (notice_minutes BETWEEN 0 AND 43200),
  days_ahead INTEGER NOT NULL DEFAULT 60 CHECK (days_ahead BETWEEN 1 AND 365),
  details TEXT NOT NULL DEFAULT '' CHECK (length(details) <= 500),
  place TEXT NOT NULL DEFAULT '' CHECK (length(place) <= 200),
  -- NULL is off. Reminders are sent from K3 on.
  reminder_minutes INTEGER DEFAULT 1440 CHECK (reminder_minutes IN (120, 1440)),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE booking_type_people (
  type_id INTEGER NOT NULL REFERENCES booking_types(id) ON DELETE CASCADE,
  email TEXT NOT NULL CHECK (email = lower(email)),
  PRIMARY KEY (type_id, email)
) STRICT, WITHOUT ROWID;

CREATE TABLE calendar_people (
  email TEXT PRIMARY KEY CHECK (email = lower(email)),
  takes_bookings INTEGER NOT NULL DEFAULT 0 CHECK (takes_bookings IN (0, 1)),
  last_assigned_at INTEGER
) STRICT, WITHOUT ROWID;

-- Clock times in the business time zone; weekday 0 is Monday, 1440 is the end of the day.
CREATE TABLE hours (
  email TEXT NOT NULL,
  weekday INTEGER NOT NULL CHECK (weekday BETWEEN 0 AND 6),
  from_min INTEGER NOT NULL CHECK (from_min BETWEEN 0 AND 1439),
  to_min INTEGER NOT NULL CHECK (to_min BETWEEN 1 AND 1440 AND to_min > from_min),
  PRIMARY KEY (email, weekday, from_min)
) STRICT, WITHOUT ROWID;

CREATE TABLE bookings (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL CHECK (kind IN ('booking', 'block')),
  type_id INTEGER REFERENCES booking_types(id),
  person_email TEXT NOT NULL CHECK (person_email = lower(person_email)),
  contact_id INTEGER REFERENCES contacts(id) ON DELETE CASCADE,
  start_at INTEGER NOT NULL,
  end_at INTEGER NOT NULL CHECK (end_at > start_at),
  -- Free time this row asks for on both sides; a block asks for none.
  gap_minutes INTEGER NOT NULL DEFAULT 0 CHECK (gap_minutes BETWEEN 0 AND 1440),
  revision INTEGER NOT NULL DEFAULT 1,
  note TEXT NOT NULL DEFAULT '' CHECK (length(note) <= 200),
  source TEXT NOT NULL CHECK (source IN ('staff', 'public')),
  -- One per form shown: a double tap books once.
  request_key TEXT UNIQUE CHECK (length(request_key) BETWEEN 16 AND 64),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  cancelled_at INTEGER,
  cancelled_by TEXT,
  CHECK (CASE kind WHEN 'booking' THEN type_id IS NOT NULL AND contact_id IS NOT NULL
         ELSE type_id IS NULL AND contact_id IS NULL AND gap_minutes = 0 END)
) STRICT;
CREATE INDEX bookings_person_start ON bookings (person_email, start_at) WHERE cancelled_at IS NULL;
CREATE INDEX bookings_person_end ON bookings (person_email, end_at) WHERE cancelled_at IS NULL;
CREATE INDEX bookings_end ON bookings (end_at) WHERE cancelled_at IS NULL;
CREATE INDEX bookings_contact ON bookings (contact_id, start_at);

-- Never double booked, whatever code writes: no two live rows of one person may be closer than
-- the larger of their two gaps. Ends are exclusive. A gap is at most a day, hence 86400000.
CREATE TRIGGER bookings_no_overlap_insert BEFORE INSERT ON bookings
WHEN NEW.cancelled_at IS NULL
BEGIN
  SELECT RAISE(ABORT, 'booking overlaps') WHERE EXISTS (
    SELECT 1 FROM bookings b
    WHERE b.person_email = NEW.person_email AND b.cancelled_at IS NULL
      AND b.end_at > NEW.start_at - 86400000
      AND b.start_at < NEW.end_at + max(NEW.gap_minutes, b.gap_minutes) * 60000
      AND NEW.start_at < b.end_at + max(NEW.gap_minutes, b.gap_minutes) * 60000);
END;

CREATE TRIGGER bookings_no_overlap_update BEFORE UPDATE ON bookings
WHEN NEW.cancelled_at IS NULL
BEGIN
  SELECT RAISE(ABORT, 'booking overlaps') WHERE EXISTS (
    SELECT 1 FROM bookings b
    WHERE b.person_email = NEW.person_email AND b.cancelled_at IS NULL AND b.id != OLD.id
      AND b.end_at > NEW.start_at - 86400000
      AND b.start_at < NEW.end_at + max(NEW.gap_minutes, b.gap_minutes) * 60000
      AND NEW.start_at < b.end_at + max(NEW.gap_minutes, b.gap_minutes) * 60000);
END;
