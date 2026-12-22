-- A designed email as it was written, its values filled in: its pieces and the business's look
-- then, from which the sender makes the HTML and the plain copy. `body` holds the readable words.
-- NULL for a plain message, and for one whose words a person changed before sending it.
ALTER TABLE messages ADD COLUMN design TEXT;
