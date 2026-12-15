#!/bin/sh
# Rebuilds tests/fixtures/h10-highwest.db with the migrations and schema code exactly as they
# were at the previous release commit. The seeded rows are fixed example data; nothing is random
# except the timestamps the old migrations themselves write when they seed the first workflows.
set -eu
cd "$(dirname "$0")/.."

COMMIT=5ec429755d92f9eca84f2dbb2d68c36acbd0ecc8
OUT=tests/fixtures/h10-highwest.db
tmp=$(mktemp -d .h10-fixture-build.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/source" "$tmp/out" .cargo-home
git archive "$COMMIT" | tar -x -C "$tmp/source"
mkdir -p "$tmp/source/src/bin" "$tmp/source/.cargo-home"
cat > "$tmp/source/src/bin/build_h10_fixture.rs" <<'RS'
use highwest::db;
use rusqlite::Connection;
use std::path::PathBuf;

fn seed(c: &mut Connection) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    tx.execute_batch(r#"
INSERT INTO settings (key, value) VALUES
  ('business_name', 'Fixture Bakery');
INSERT INTO staff (email, name, last_seen_at) VALUES
  ('admin@example.com', 'Admin Lane', 10);
INSERT INTO seen_statements (jti, exp) VALUES
  ('fixture-statement', 999999);
INSERT INTO agents (id, name, seen_at) VALUES
  ('fixture-agent', 'Fixture Agent', 10);
INSERT INTO agent_calls (id, at, agent, person, tool, result, contact_rows, drafts) VALUES
  (1, 10, 'agent:fixture-agent:admin@example.com', 'admin@example.com', 'search_contacts', 'ok', 1, 0);
INSERT INTO contacts (id, first_name, last_name, email, phone, company, owner_email, source,
  text_consent, text_consent_note, created_at, updated_at, archived_at, text_consent_phone, text_consent_at)
VALUES
  (1, 'Ada', 'Lane', 'ada@example.com', '+14155550123', 'Lane Bakery', 'admin@example.com', 'manual',
   'yes', 'Asked in person', 10, 10, NULL, '+14155550123', 10);
INSERT INTO activity (id, at, actor, action, object, detail) VALUES
  (1, 10, 'person:admin@example.com', 'created contact', 'contact:1', '');
INSERT INTO contact_tags (contact_id, tag) VALUES (1, 'customer');
INSERT INTO notes (id, contact_id, deal_id, body, author, created_at) VALUES
  (1, 1, NULL, 'Fixture note', 'person:admin@example.com', 10);
INSERT INTO opt_outs (channel, address, state, source, event_at, created_at, note) VALUES
  ('email', 'out@example.com', 'out', 'staff', 10, 10, 'Fixture opt-out');
INSERT INTO deals (id, contact_id, title, value_cents, currency, stage_id, owner_email, position, created_at, updated_at, closed_at) VALUES
  (1, 1, 'Fixture deal', 1200, 'USD', 1, 'admin@example.com', 1024.0, 10, 10, NULL);
INSERT INTO events (id, type, contact_id, deal_id, data, actor, cause, cause_run_id, depth, created_at) VALUES
  (1, 'contact_added', 1, NULL, '{"source":"manual"}', 'person:admin@example.com', 'person', NULL, 0, 10);
INSERT INTO tasks (id, contact_id, deal_id, title, owner_email, done_at, created_by, created_at, due_date) VALUES
  (1, 1, NULL, 'Call Ada', 'admin@example.com', NULL, 'person:admin@example.com', 10, '2030-01-02');
INSERT INTO connections (id, channel, provider, key, settings, secret_sealed, state, last_error_code, created_by, created_at, updated_at) VALUES
  (1, 'email', 'mailgun', 'eeeeeeeeeeeeeeeeeeeeee', '{}', x'00', 'connected', NULL, 'person:admin@example.com', 10, 10),
  (2, 'text', 'twilio', 'tttttttttttttttttttttt', '{}', x'00', 'connected', NULL, 'person:admin@example.com', 10, 10);
INSERT INTO seen_hook_tokens (connection_id, token, at) VALUES (1, 'hook-token', 10);
INSERT INTO unsubscribe_tokens (token, channel, address, created_at) VALUES
  ('uuuuuuuuuuuuuuuuuuuuuu', 'email', 'ada@example.com', 10);
INSERT INTO forms (id, key, name, fields, consent_id, enabled, created_at, updated_at) VALUES
  (1, 'ffffffffffffffffffffff', 'Fixture form', '{"name":"required","email":"required","phone":"off","company":"optional","message":"off"}', NULL, 1, 10, 10);
INSERT INTO form_consents (id, form_id, text, created_at) VALUES
  (1, 1, 'I agree to texts', 10);
UPDATE forms SET consent_id = 1 WHERE id = 1;
INSERT INTO inbox_items (id, class, received_at, applied_at, outcome) VALUES
  ('fixture-inbox', 'form', 10, 10, 'created');
UPDATE inbox_state SET started_at = 10, drained_at = 10, texts_caught_up_at = 10 WHERE one = 1;
INSERT INTO submissions (id, form_id, inbox_id, contact_id, email_match_id, phone_match_id, answers, consent_id, outcome, received_at, resolved_by, resolved_at) VALUES
  (1, 1, 'fixture-inbox', 1, NULL, NULL, '{"email":"ada@example.com"}', NULL, 'created', 10, NULL, NULL);
INSERT INTO workflow_versions (id, workflow_id, number, definition, published_by, published_at) VALUES
  (1, 1, 1, '{"v":1,"triggers":[{"type":"contact_added"}],"start":"a","nodes":{"a":{"type":"stop"}}}', 'person:admin@example.com', 10);
INSERT INTO runs (id, workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, waiting_for, attempt, started_at, ended_at, end_reason) VALUES
  (1, 1, 1, 1, 1, 'person', 'done', 'a', NULL, NULL, 0, 10, 11, 'stopped by a step');
UPDATE workflows SET state = 'on', live_version_id = 1 WHERE id = 1;
INSERT INTO run_steps (run_id, node_id, state, started_at, ended_at, late_ms, result, error_code) VALUES
  (1, 'a', 'done', 10, 11, 0, '', NULL);
INSERT INTO messages (id, contact_id, channel, direction, connection_id, provider_id, our_id, from_addr, to_addr, subject, body, state, waiting_reason, error_code, author, run_id, node_id, approved_by, created_at, sent_at, due_at, attempt, status_at, handled_at, sender_checked, flag, flag_done_at) VALUES
  (1, 1, 'email', 'out', 1, 'provider-1', 'oooooooooooooooooooooo', NULL, 'ada@example.com', 'Fixture', 'Fixture body', 'sent', NULL, NULL, 'workflow:1', 1, 'a', 'person:admin@example.com', 10, 11, NULL, 0, 11, NULL, 0, NULL, NULL),
  (2, 1, 'email', 'in', NULL, 'reply-1', NULL, 'ada@example.com', NULL, NULL, 'Fixture reply', 'received', NULL, NULL, NULL, NULL, NULL, NULL, 12, NULL, NULL, 0, 12, NULL, 1, NULL, NULL);
"#)?;
    tx.commit()
}

fn main() -> rusqlite::Result<()> {
    let path = PathBuf::from(std::env::args_os().nth(1).expect("output path"));
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.clone().into_os_string();
        name.push(suffix);
        let _ = std::fs::remove_file(name);
    }
    let mut c = db::open(&path)?;
    db::migrate(&mut c, &path, db::MIGRATIONS)?;
    seed(&mut c)?;
    c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0))?;
    c.execute_batch("PRAGMA journal_mode=DELETE; VACUUM;")?;
    c.close().map_err(|(_, e)| e)
}
RS

id=$(printf %s "$PWD" | shasum | cut -c1-8)
IMAGE=highwest-build:1.95.0
TARGET=highwest-target-$id
docker build -q -t "$IMAGE" -f dev/build.Dockerfile dev >/dev/null 2>&1
echo "== fetch fixture build crates"
docker run --rm --name "highwest-h10-fixture-fetch-$$" -v "$PWD/$tmp/source":/work:ro -v "$PWD/.cargo-home":/work/.cargo-home -w /work \
  -e CARGO_HOME=/work/.cargo-home -e CARGO_TERM_COLOR=never "$IMAGE" sh -c 'cargo fetch --locked'
echo "== build fixture from $COMMIT"
docker run --rm --name "highwest-h10-fixture-build-$$" --network none -v "$PWD/$tmp/source":/work:ro -v "$PWD/$tmp/out":/out \
  -v "$TARGET":/target -v "$PWD/.cargo-home":/cargo-fetch:ro -w /work \
  -e CARGO_TARGET_DIR=/target -e CARGO_HOME=/cargo -e CARGO_TERM_COLOR=never "$IMAGE" \
  sh -c 'scripts/verify-crates.sh /cargo-fetch /cargo >/dev/null && cargo run --offline --locked --bin build_h10_fixture -- /out/highwest.db'
cp "$tmp/out/highwest.db" "$OUT"
chmod 644 "$OUT"
echo "ok: rebuilt $OUT from $COMMIT"
