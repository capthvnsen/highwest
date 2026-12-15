-- What a sender calls themselves, from their email's From line. Shown, never matched on.
ALTER TABLE messages ADD COLUMN from_name TEXT;
