-- Set on an email that asks for no automatic answer (Exchange's header, an auto-reply's
-- subject) without saying a machine sent it: a person still gets a draft, auto-reply never
-- answers it. Nothing here changes a row that exists.
ALTER TABLE messages ADD COLUMN no_auto INTEGER CHECK (no_auto IN (1));
