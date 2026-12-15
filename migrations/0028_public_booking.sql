-- Public booking and manage links. Only a booking a visitor
-- made has a link; the address and number it was made with are what its messages will go to.
ALTER TABLE bookings ADD COLUMN token TEXT CHECK (length(token) = 22);
ALTER TABLE bookings ADD COLUMN email TEXT CHECK (length(email) <= 254);
ALTER TABLE bookings ADD COLUMN phone TEXT CHECK (length(phone) <= 16);
ALTER TABLE bookings ADD COLUMN visitor_zone TEXT CHECK (length(visitor_zone) <= 100);
CREATE UNIQUE INDEX bookings_token ON bookings (token) WHERE token IS NOT NULL;
-- The caps on public bookings.
CREATE INDEX bookings_public_made ON bookings (created_at) WHERE token IS NOT NULL;
CREATE INDEX bookings_public_email ON bookings (email, start_at) WHERE token IS NOT NULL;
CREATE INDEX bookings_public_phone ON bookings (phone, start_at) WHERE token IS NOT NULL;
