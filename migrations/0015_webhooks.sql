-- Outgoing webhooks. A delivery holds only its type and ids: the body is built
-- when it is sent, so the log keeps no customer details and a deleted contact leaks nothing.
CREATE TABLE webhooks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  url TEXT NOT NULL UNIQUE CHECK (length(url) BETWEEN 1 AND 2000),
  -- A list of event types, or ["*"] for everything.
  events TEXT NOT NULL CHECK (json_valid(events) AND length(events) <= 1000),
  secret_sealed BLOB NOT NULL,
  state TEXT NOT NULL DEFAULT 'on' CHECK (state IN ('on', 'off')),
  off_reason TEXT CHECK (off_reason IN ('person', 'failing', 'full', 'gone', 'secret')),
  succeeded_at INTEGER,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE webhook_deliveries (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  webhook_id INTEGER NOT NULL REFERENCES webhooks(id) ON DELETE CASCADE,
  -- 16 random bytes, never a row number: a number reused after a restore would make a
  -- receiver drop a new event as a repeat.
  msg_id TEXT NOT NULL,
  type TEXT NOT NULL,
  contact_id INTEGER,
  deal_id INTEGER,
  form_id INTEGER,
  channel TEXT,
  actor TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  state TEXT NOT NULL DEFAULT 'waiting' CHECK (state IN ('waiting', 'delivered', 'gave_up', 'not_sent')),
  attempts INTEGER NOT NULL DEFAULT 0,
  due_at INTEGER,
  -- A status number, or a short code for why there was none. Never anything the answer said.
  result TEXT CHECK (length(result) <= 20),
  CHECK ((state = 'waiting') = (due_at IS NOT NULL))
) STRICT;
CREATE INDEX webhook_deliveries_due ON webhook_deliveries (webhook_id, due_at, id) WHERE state = 'waiting';
CREATE INDEX webhook_deliveries_log ON webhook_deliveries (webhook_id, id DESC);
CREATE INDEX webhook_deliveries_old ON webhook_deliveries (created_at) WHERE state != 'waiting';

-- Queued in the same transaction as the change, so no code path can change a record and
-- forget the webhook.
CREATE TRIGGER webhook_events AFTER INSERT ON events
WHEN new.type IN ('contact_added', 'tag_added', 'deal_created', 'deal_moved', 'form_submitted', 'contact_replied')
BEGIN
  INSERT INTO webhook_deliveries (webhook_id, msg_id, type, contact_id, deal_id, form_id, channel, actor, created_at, due_at)
  SELECT w.id, 'msg_' || lower(hex(randomblob(16))), t.type, new.contact_id, new.deal_id,
    CASE WHEN new.type = 'form_submitted' THEN json_extract(new.data, '$.formId') END,
    CASE WHEN new.type = 'contact_replied' THEN json_extract(new.data, '$.channel') END,
    new.actor, new.created_at, new.created_at
  FROM webhooks w, (SELECT CASE new.type
      WHEN 'contact_added' THEN 'contact.created'
      WHEN 'tag_added' THEN 'contact.tagged'
      WHEN 'deal_created' THEN 'deal.created'
      WHEN 'deal_moved' THEN 'deal.moved'
      WHEN 'form_submitted' THEN 'form.submitted'
      ELSE 'message.received'
    END AS type) t
  WHERE w.state = 'on' AND EXISTS (SELECT 1 FROM json_each(w.events) e WHERE e.value IN ('*', t.type));
END;
