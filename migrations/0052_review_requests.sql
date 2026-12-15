-- One row per booking end that has started its runs: a restart or a second scheduler pass finds
-- the row and starts nothing again. A booking moved to a new end has a new row.
CREATE TABLE booking_ends (
  booking_id INTEGER NOT NULL REFERENCES bookings(id) ON DELETE CASCADE,
  end_at INTEGER NOT NULL,
  fired_at INTEGER NOT NULL,
  PRIMARY KEY (booking_id, end_at)
) STRICT, WITHOUT ROWID;

-- The starter review request: a draft, off, and made only here, so a deleted or edited one stays so.
INSERT INTO workflows (name, draft, settings, created_at, updated_at) VALUES
('Review request', json('{"v":1,"triggers":[{"type":"booking_ended"}],"start":"a","nodes":{
  "a":{"type":"wait","for":{"hours":2},"next":"b"},
  "b":{"type":"if","when":{"all":[{"field":"text_consent","op":"yes"}]},"yes":"c","no":"d"},
  "c":{"type":"send_text","body":"Thanks for coming in to {business_name}. Would you leave us a review? {review_link}","next":null},
  "d":{"type":"send_email","subject":"Would you leave us a review?","body":"Hi {first_name},\n\nThanks for coming in to {business_name}. Would you leave us a review? {review_link}\n\n{business_name}","next":null}}}'),
  '{"reentry":true}', unixepoch() * 1000, unixepoch() * 1000);
