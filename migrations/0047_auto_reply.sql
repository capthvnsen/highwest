-- Set on an email whose headers say it is a machine's answer to mail it got (an out-of-office,
-- an auto-responder). Only this, not the wider automated mark that list and bulk mail carry, keeps
-- an email from counting as the contact writing back. Nothing here changes a row that exists.
ALTER TABLE messages ADD COLUMN auto_reply INTEGER CHECK (auto_reply IN (1));
