//! C1: the workflow canvas.

use super::*;

type Fields = Vec<(String, String)>;
type Answer = (StatusCode, axum::http::HeaderMap, String);

/// What a browser would send if the person pressed the form's button without touching anything.
pub fn browser_fields(page: &str, marker: &str) -> Vec<(String, String)> {
    let at = page
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker}: {page}"));
    let start = page[..at].rfind("<form").unwrap();
    let end = start + page[start..].find("</form>").unwrap();
    let mut out = Vec::new();
    let mut rest = &page[start..end];
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let close = rest.find('>').unwrap();
        let (tag, after) = (&rest[..close], &rest[close + 1..]);
        let (kind, attrs) = tag.split_once(' ').unwrap_or((tag, ""));
        let a = attributes(attrs);
        let get = |k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        rest = after;
        let Some(name) = get("name") else { continue };
        if get("disabled").is_some() {
            continue;
        }
        match kind {
            "input" => {
                let ty = get("type").unwrap_or_else(|| "text".into());
                let mut value = get("value").unwrap_or_default();
                match ty.as_str() {
                    "submit" | "button" => continue,
                    "checkbox" if get("checked").is_none() => continue,
                    "number" if value.parse::<f64>().is_err() => value.clear(),
                    "time" if !is_time(&value) => value.clear(),
                    "text" => value.retain(|c| c != '\r' && c != '\n'),
                    _ => {}
                }
                out.push((name, value));
            }
            "textarea" => {
                let text = &after[..after.find("</textarea>").unwrap()];
                // The HTML parser drops one newline right after the tag and reads CR as LF.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                let text = text.strip_prefix('\n').unwrap_or(&text);
                out.push((name, unescape(text).replace('\n', "\r\n")));
            }
            "select" => {
                let options = &after[..after.find("</select>").unwrap()];
                let mut first = None;
                let mut picked = None;
                for option in options.split("<option").skip(1) {
                    let a = attributes(&option[..option.find('>').unwrap()]);
                    let value = a
                        .iter()
                        .find(|(n, _)| n == "value")
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    first.get_or_insert(value.clone());
                    if a.iter().any(|(n, _)| n == "selected") {
                        picked = Some(value);
                    }
                }
                out.push((name, picked.or(first).unwrap_or_default()));
            }
            _ => {}
        }
    }
    out
}

fn attributes(mut s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start_matches([' ', '/']);
        if s.is_empty() {
            return out;
        }
        let end = s.find([' ', '=']).unwrap_or(s.len());
        let name = s[..end].to_owned();
        s = &s[end..];
        if let Some(value) = s.strip_prefix("=\"") {
            let close = value.find('"').unwrap();
            out.push((name, unescape(&value[..close])));
            s = &value[close + 1..];
        } else {
            out.push((name, String::new()));
        }
    }
}

pub fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

fn is_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && s[..2].parse::<u8>().is_ok_and(|h| h < 24)
        && s[3..].parse::<u8>().is_ok_and(|m| m < 60)
}

pub fn encode(fields: &[(String, String)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

pub async fn post(t: &T, tok: &str, path: &str, fields: &[(String, String)]) -> Answer {
    t.post_form(path, tok, Some(ISS), Some("same-origin"), &encode(fields))
        .await
}

pub fn set(fields: &mut Fields, name: &str, value: &str) {
    match fields.iter_mut().find(|(n, _)| n == name) {
        Some(field) => field.1 = value.into(),
        None => fields.push((name.into(), value.into())),
    }
}

/// The form holding `marker` on the page at `path`, as it would be sent untouched.
async fn form_at(t: &T, tok: &str, path: &str, marker: &str) -> Fields {
    let (status, _, page) = t.get(path, Some(tok)).await;
    assert_eq!(status, StatusCode::OK, "{path}");
    browser_fields(&page, marker)
}

pub async fn step_form(t: &T, tok: &str, id: i64, node: &str) -> Fields {
    let path = format!("/workflows/{id}?step={}", encode_one(node));
    form_at(t, tok, &path, "name=\"step\"").await
}

async fn trigger_form(t: &T, tok: &str, id: i64, n: usize) -> Fields {
    let path = format!("/workflows/{id}?trigger={n}");
    form_at(t, tok, &path, "name=\"n\"").await
}

async fn name_form(t: &T, tok: &str, id: i64) -> Fields {
    form_at(t, tok, &format!("/workflows/{id}"), "aria-label=\"Name\"").await
}

/// The step panel saved with `changes`, from a page opened just before.
pub async fn save_step(t: &T, tok: &str, id: i64, node: &str, changes: &[(&str, &str)]) -> Answer {
    let mut fields = step_form(t, &t.person("admin"), id, node).await;
    for (name, value) in changes {
        set(&mut fields, name, value);
    }
    post(t, tok, &format!("/workflows/{id}/step"), &fields).await
}

pub async fn save_trigger(t: &T, tok: &str, id: i64, n: usize, changes: &[(&str, &str)]) -> Answer {
    let mut fields = trigger_form(t, &t.person("admin"), id, n).await;
    for (name, value) in changes {
        set(&mut fields, name, value);
    }
    post(t, tok, &format!("/workflows/{id}/trigger"), &fields).await
}

/// What the add and remove buttons send as "the draft I saw".
async fn draft_seen(t: &T, id: i64) -> String {
    let path = format!("/workflows/{id}?after=&key=start");
    let fields = form_at(t, &t.person("admin"), &path, "value=\"add_tag\"").await;
    fields.into_iter().find(|f| f.0 == "seen").unwrap().1
}

async fn add_form(t: &T, id: i64, after: &str, key: &str, kind: &str) -> Fields {
    let seen = draft_seen(t, id).await;
    [
        ("after", after),
        ("key", key),
        ("type", kind),
        ("seen", &seen),
    ]
    .map(|(n, v)| (n.to_owned(), v.to_owned()))
    .into()
}

pub async fn add(t: &T, tok: &str, id: i64, after: &str, key: &str, kind: &str) -> StatusCode {
    let fields = add_form(t, id, after, key, kind).await;
    post(t, tok, &format!("/workflows/{id}/add"), &fields)
        .await
        .0
}

async fn remove_form(t: &T, id: i64, node: &str) -> Fields {
    let seen = draft_seen(t, id).await;
    vec![("step".into(), node.into()), ("seen".into(), seen)]
}

pub async fn remove(t: &T, tok: &str, id: i64, node: &str) -> StatusCode {
    let fields = remove_form(t, id, node).await;
    post(t, tok, &format!("/workflows/{id}/remove"), &fields)
        .await
        .0
}

fn encode_one(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Everything about a workflow a save could touch.
async fn stored(t: &T, id: i64) -> String {
    t.sql_text(&format!(
        "SELECT json_array(name, state, draft, draft_changed_by, updated_at, settings, live_version_id,
           (SELECT group_concat(definition) FROM workflow_versions WHERE workflow_id = {id}))
         FROM workflows WHERE id = {id}"
    ))
    .await
}

/// A draft written in a layout the app never produces, so any rewrite shows.
pub async fn store_draft(t: &T, id: i64, def: &Value) {
    let text = serde_json::to_string_pretty(def).unwrap();
    t.db.call(move |c| {
        c.execute(
            "UPDATE workflows SET draft = ?1, draft_changed_by = 'agent:a1' WHERE id = ?2",
            params![text, id],
        )
    })
    .await
    .unwrap();
}

/// Opens every panel of a workflow and presses Save without touching anything.
async fn save_everything_unedited(t: &T, tok: &str, id: i64) {
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), tok).await;
    let draft = view["draft"].clone();
    let before = stored(t, id).await;
    for node in draft["nodes"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|n| n.0)
    {
        let fields = step_form(t, tok, id, node).await;
        let (status, _, page) = post(t, tok, &format!("/workflows/{id}/step"), &fields).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "{node} {fields:?} {page}\n{draft}"
        );
        assert_eq!(
            stored(t, id).await,
            before,
            "step {node} {fields:?}\n{draft}"
        );
    }
    for n in 0..draft["triggers"].as_array().map_or(0, Vec::len) {
        let fields = trigger_form(t, tok, id, n).await;
        let (status, _, page) = post(t, tok, &format!("/workflows/{id}/trigger"), &fields).await;
        assert_eq!(
            status,
            StatusCode::SEE_OTHER,
            "trigger {fields:?} {page}\n{draft}"
        );
        assert_eq!(stored(t, id).await, before, "trigger {fields:?}\n{draft}");
    }
    let fields = name_form(t, tok, id).await;
    let (status, _, _) = post(t, tok, &format!("/workflows/{id}/name"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "name {fields:?}");
    assert_eq!(stored(t, id).await, before, "name {fields:?}");
}

const TWO_FORMS: &str = "INSERT INTO forms (key, name, fields, created_at, updated_at) VALUES
    ('aaaaaaaaaaaaaaaaaaaaaa', 'Contact us', '{}', 1, 1), ('bbbbbbbbbbbbbbbbbbbbbb', 'Quote', '{}', 1, 1)";

fn any_triggers() -> Vec<Value> {
    vec![
        json!({ "type": "contact_added" }),
        json!({ "type": "started_by_hand", "note": 1 }),
        json!({ "type": "tag_added", "tag": "  vip \"gold\" <b>" }),
        json!({ "type": "tag_added", "tag": "two\r\nlines" }),
        json!({ "type": "tag_added" }),
        json!({ "type": "deal_moved", "stageId": 2 }),
        json!({ "type": "deal_moved", "stageId": 999 }),
        json!({ "type": "deal_moved", "stageId": "2" }),
        json!({ "type": "deal_moved" }),
        json!({ "type": "form_submitted", "formId": 2 }),
        json!({ "type": "form_submitted", "formId": 777 }),
        json!({ "type": "form_submitted", "formId": "x" }),
        json!({ "type": "form_submitted", "formId": null }),
        json!({ "type": "form_submitted" }),
        json!({ "type": "contact_replied", "channel": "text" }),
        json!({ "type": "contact_replied", "channel": "any" }),
        json!({ "type": "contact_replied", "channel": "sms" }),
        json!({ "type": "contact_replied" }),
        json!({ "type": "webhook", "url": "x" }),
        json!({}),
    ]
}

/// Every kind of step, including shapes the panels cannot show as they are stored.
fn any_steps() -> Vec<Value> {
    let when = |rows: Value| json!({ "type": "if", "when": { "all": rows } });
    let mut out = vec![
        json!({ "type": "add_tag", "tag": "lead", "extra": { "kept": true } }),
        json!({ "type": "add_tag", "tag": " spaced & <i> " }),
        json!({ "type": "add_tag", "tag": "a\nb" }),
        json!({ "type": "add_tag" }),
        json!({ "type": "add_tag", "tag": 7 }),
        json!({ "type": "remove_tag", "tag": "" }),
        json!({ "type": "send_email", "subject": "Hi {first_name}", "body": "\nOne\r\nTwo\rThree\n" }),
        json!({ "type": "send_email" }),
        json!({ "type": "send_text", "body": "x".repeat(1700) }),
        json!({ "type": "add_task", "title": "Call", "dueInDays": 0 }),
        json!({ "type": "add_task", "title": "t".repeat(300), "dueInDays": "3" }),
        json!({ "type": "add_task", "title": "Call", "dueInDays": 2.5 }),
        json!({ "type": "add_task", "title": "Call", "dueInDays": 400 }),
        json!({ "type": "add_task" }),
        json!({ "type": "add_note", "body": "</textarea><script>" }),
        json!({ "type": "add_note", "body": "\r\n\r\nlast\r\n" }),
        json!({ "type": "move_deal", "stageId": 3 }),
        json!({ "type": "move_deal", "stageId": 999 }),
        json!({ "type": "move_deal" }),
        json!({ "type": "assign_owner", "owner": "gone@example.com" }),
        json!({ "type": "assign_owner" }),
        json!({ "type": "notify", "to": "x", "body": "y" }),
        json!({ "type": "create_deal", "title": "Deal" }),
        json!({ "type": "webhook", "url": "x" }),
        json!({ "type": "stop" }),
        json!({ "type": "wait", "for": { "minutes": 90 } }),
        json!({ "type": "wait", "for": { "hours": 1, "minutes": 30 } }),
        json!({ "type": "wait", "for": { "days": 7 } }),
        json!({ "type": "wait", "for": { "days": 0 } }),
        json!({ "type": "wait", "for": {} }),
        json!({ "type": "wait", "for": "junk" }),
        json!({ "type": "wait" }),
        json!({ "type": "wait", "until": "09:00" }),
        json!({ "type": "wait", "until": "9:00" }),
        json!({ "type": "wait", "until": "25:00" }),
        json!({ "type": "wait", "until": "" }),
        json!({ "type": "wait", "reply": { "hours": 4 } }),
        json!({ "type": "wait", "reply": { "minutes": 1500 }, "for": { "days": 1 } }),
        json!({ "type": "if" }),
        when(json!([])),
        when(json!([{ "field": "tag", "op": "has", "value": "vip" }])),
        when(json!([{ "field": "tag", "op": "odd", "value": 5 }])),
        when(
            json!([{ "field": "email", "op": "set" }, { "field": "phone", "op": "unset", "value": "left over" }]),
        ),
        when(json!([{ "field": "owner", "op": "is", "value": "gone@example.com" }, 5])),
        when(
            json!([{ "field": "deal_stage", "op": "is", "value": 2 }, { "field": "deal_stage", "op": "is", "value": "2" }]),
        ),
        when(
            json!([{ "field": "weird", "op": "is" }, { "field": "text_consent", "op": "yes" }, {}]),
        ),
    ];
    out.push(json!({ "type": "if", "when": { "any": [{ "field": "email", "op": "set" }] } }));
    out.push(json!({ "type": "if", "when": { "any": [{ "field": "email", "op": "set" }, { "field": "tag", "op": "lacks", "value": "x" }] } }));
    out.push(when(Value::Array(vec![
        json!({ "field": "email", "op": "set" });
        12
    ])));
    out
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn outputs_of(n: &Value) -> &'static [&'static str] {
    match n["type"].as_str().unwrap_or("") {
        "stop" => &[],
        "if" => &["yes", "no"],
        "wait" if !n["reply"].is_null() => &["replied", "next"],
        _ => &["next"],
    }
}

/// A tree of `count` steps taken in turn from every kind there is, with some lines left broken
/// the way old drafts can be.
fn random_definition(r: &mut Rng, count: usize, steps: &mut usize, triggers: &mut usize) -> Value {
    let (kinds, starts) = (any_steps(), any_triggers());
    let mut nodes: Vec<(String, Value)> = (0..count)
        .map(|i| {
            *steps += 1;
            let id = if i == 2 {
                "x y&=#".into()
            } else {
                format!("n{i}")
            };
            (id, kinds[*steps % kinds.len()].clone())
        })
        .collect();
    let mut open: Vec<(usize, &str)> = Vec::new();
    for i in 0..count {
        if i > 0 && !open.is_empty() {
            let (parent, key) = open.remove(r.below(open.len()));
            nodes[parent].1[key] = nodes[i].0.clone().into();
        }
        open.extend(outputs_of(&nodes[i].1).iter().map(|k| (i, *k)));
    }
    for (parent, key) in open {
        let value = match r.below(6) {
            0 => continue,
            1 => "gone".into(),
            2 => nodes[parent].0.clone().into(),
            3 => nodes[r.below(count)].0.clone().into(),
            _ => Value::Null,
        };
        nodes[parent].1[key] = value;
    }
    let triggers: Vec<Value> = (0..1 + r.below(3))
        .map(|_| {
            *triggers += 1;
            starts[*triggers % starts.len()].clone()
        })
        .collect();
    let start = nodes[0].0.clone();
    let nodes: serde_json::Map<String, Value> = nodes.into_iter().collect();
    json!({ "v": 1, "triggers": triggers, "start": start, "nodes": nodes, "unknown": [1] })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_and_saving_unedited_changes_nothing_in_any_definition() {
    let t = setup().await;
    let member = t.person("member");
    t.sql(TWO_FORMS).await;
    // The six starters, exactly as they ship.
    assert_eq!(t.sql_i64("SELECT count(*) FROM workflows").await, 6);
    for id in 1..=6 {
        save_everything_unedited(&t, &member, id).await;
    }
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut steps, mut triggers) = (0, 0);
    for round in 0..40 {
        let id = review_workflow(&t, &member, "Any \"name\" <b> & co", two_tags()).await;
        let def = random_definition(&mut r, 3 + round % 10, &mut steps, &mut triggers);
        store_draft(&t, id, &def).await;
        save_everything_unedited(&t, &member, id).await;
    }
    assert!(
        steps > 3 * any_steps().len(),
        "every step kind, several times"
    );
    assert!(
        triggers > 3 * any_triggers().len(),
        "every trigger, several times"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_flight_carries_on_while_the_workflow_is_opened_saved_and_edited() {
    let t = setup().await;
    let admin = t.person("admin");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "w" },
        "w": { "type": "wait", "for": { "hours": 1, "minutes": 30 }, "next": "b" },
        "b": { "type": "add_tag", "tag": "two", "next": null } } });
    let id = t.live_workflow(def).await;
    let contact = t.contact_at("flight@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    assert_eq!(t.tags(contact).await, ["one"]);
    let before = stored(&t, id).await;
    save_everything_unedited(&t, &admin, id).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    let (status, _, _) = t
        .post_form(
            &format!("/workflows/{id}/publish"),
            &admin,
            Some(ISS),
            Some("same-origin"),
            &format!("seen={}", seen_of(&page)),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        stored(&t, id).await,
        before,
        "publishing it again makes no new version"
    );
    // An edit stays in the draft: the run keeps the version it started on.
    assert_eq!(
        save_step(&t, &admin, id, "b", &[("tag", "three")]).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(remove(&t, &admin, id, "w").await, StatusCode::SEE_OTHER);
    t.drain(T0 + DAY_MS).await;
    assert_eq!(t.tags(contact).await, ["one", "two"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_save_on_the_way_out_answers_with_what_was_saved_and_no_page() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Auto", two_tags()).await;
    let mut fields = step_form(&t, &member, id, "a").await;
    set(&mut fields, "tag", "typed");
    let send = |fields: &Fields| {
        let req = Request::post(format!("/workflows/{id}/step"))
            .header("x-tent-identity", &member)
            .header(header::ORIGIN, ISS)
            .header("sec-fetch-site", "same-origin")
            .header("x-hw-auto", "1")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(encode(fields)))
            .unwrap();
        t.send(req)
    };
    let (status, headers, body) = send(&fields).await;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    // The next save, made with the answer, is not refused as stale.
    set(&mut fields, "seen", headers["x-hw-seen"].to_str().unwrap());
    set(&mut fields, "tag", "typed more");
    assert_eq!(send(&fields).await.0, StatusCode::NO_CONTENT);
    assert_eq!(
        review_draft(&t, id).await["nodes"]["a"]["tag"],
        "typed more"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_change_made_against_an_old_page_is_refused_and_writes_nothing() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Old", two_tags()).await;
    let step = step_form(&t, &member, id, "a").await;
    let trigger = trigger_form(&t, &member, id, 0).await;
    let name = name_form(&t, &member, id).await;
    let added = add_form(&t, id, "a", "next", "add_note").await;
    let removed = remove_form(&t, id, "b").await;
    for (node, changes) in [("a", [("tag", "newer")]), ("b", [("tag", "newer too")])] {
        assert_eq!(
            save_step(&t, &member, id, node, &changes).await.0,
            StatusCode::SEE_OTHER
        );
    }
    save_trigger(&t, &member, id, 0, &[("type", "started_by_hand")]).await;
    let mut renamed = name.clone();
    set(&mut renamed, "name", "Newer");
    post(&t, &member, &format!("/workflows/{id}/name"), &renamed).await;
    let before = stored(&t, id).await;
    for (path, mut fields) in [
        ("step", step),
        ("trigger", trigger),
        ("name", name),
        ("add", added),
        ("remove", removed),
    ] {
        if path == "name" {
            set(&mut fields, "name", "Older");
        }
        let (status, _, page) =
            post(&t, &member, &format!("/workflows/{id}/{path}"), &fields).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert!(
            page.contains(
                "This workflow changed in another tab. Reload the page and make your edit again."
            ),
            "{page}"
        );
        assert_eq!(stored(&t, id).await, before, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_people_editing_different_steps_both_keep_their_work() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Both", two_tags()).await;
    let mut first = step_form(&t, &member, id, "a").await;
    let mut second = step_form(&t, &member, id, "b").await;
    set(&mut first, "tag", "mine");
    set(&mut second, "tag", "yours");
    for fields in [first, second] {
        let (status, _, _) = post(&t, &member, &format!("/workflows/{id}/step"), &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    let draft = review_draft(&t, id).await;
    assert_eq!(draft["nodes"]["a"]["tag"], "mine");
    assert_eq!(draft["nodes"]["b"]["tag"], "yours");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forged_ids_and_values_are_refused_and_write_nothing() {
    let t = setup().await;
    let member = t.person("member");
    t.sql(TWO_FORMS).await;
    let def = json!({ "v": 1,
        "triggers": [{ "type": "deal_moved", "stageId": 2 }, { "type": "form_submitted" }, { "type": "contact_replied" }],
        "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "m" },
        "m": { "type": "move_deal", "stageId": 2, "next": "i" },
        "i": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": null, "no": null } } });
    let id = review_workflow(&t, &member, "Mine", def).await;
    let other = review_workflow(
        &t,
        &member,
        "Other",
        json!({ "v": 1, "triggers": [{ "type": "contact_added" }],
        "start": "zz", "nodes": { "zz": { "type": "add_tag", "tag": "theirs", "next": null } } }),
    )
    .await;
    let before = (stored(&t, id).await, stored(&t, other).await);
    // Another workflow's step, sent with the very seal its own page showed.
    let theirs = step_form(&t, &member, other, "zz").await;
    let (status, _, _) = post(&t, &member, &format!("/workflows/{id}/step"), &theirs).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let long = "x".repeat(101);
    for (node, changes) in [
        ("a", ("next", "zz")),
        ("a", ("next", "a")),
        ("a", ("tag", long.as_str())),
        ("m", ("stageId", "999")),
        ("m", ("stageId", "two")),
        ("i", ("cond", "remove:7")),
        ("i", ("cond", "nonsense")),
        ("i", ("cond.0.field", "weird")),
    ] {
        let (status, _, page) = save_step(&t, &member, id, node, &[changes]).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{changes:?} {page}"
        );
    }
    for (n, changes) in [
        (0, ("stageId", "999")),
        (0, ("type", "nonsense")),
        (1, ("formId", "999")),
        (2, ("channel", "sms")),
    ] {
        let status = save_trigger(&t, &member, id, n, &[changes]).await.0;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{changes:?}");
    }
    for (n, expect) in [
        ("9", StatusCode::CONFLICT),
        ("x", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        assert_eq!(
            save_trigger(&t, &member, id, 0, &[("n", n)]).await.0,
            expect
        );
    }
    for (after, key) in [("zz", "next"), ("a", "yes"), ("a", "start"), ("", "next")] {
        assert_eq!(
            add(&t, &member, id, after, key, "add_note").await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{after} {key}"
        );
    }
    assert_eq!(
        remove(&t, &member, id, "zz").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!((stored(&t, id).await, stored(&t, other).await), before);
    let fields = step_form(&t, &member, id, "a").await;
    assert_eq!(
        post(&t, &member, "/workflows/999999/step", &fields).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bug_saving_unedited_keeps_the_chosen_form() {
    let t = setup().await;
    let member = t.person("member");
    t.sql(TWO_FORMS).await;
    let def = json!({ "v": 1, "triggers": [{ "type": "form_submitted", "formId": 2 }], "start": "a",
        "nodes": { "a": { "type": "add_tag", "tag": "lead", "next": null } } });
    let id = review_workflow(&t, &member, "Form", def.clone()).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?trigger=0"), Some(&member))
        .await;
    assert!(
        page.contains("<option value=\"2\" selected>Quote</option>"),
        "{page}"
    );
    save_everything_unedited(&t, &member, id).await;
    // Saving something else keeps it too.
    save_step(&t, &member, id, "a", &[("tag", "hot")]).await;
    assert_eq!(review_draft(&t, id).await["triggers"], def["triggers"]);
    for (changes, expect) in [
        (
            ("formId", "1"),
            json!({ "type": "form_submitted", "formId": 1 }),
        ),
        (("formId", ""), json!({ "type": "form_submitted" })),
        (
            ("type", "tag_added"),
            json!({ "type": "tag_added", "tag": "" }),
        ),
    ] {
        let status = save_trigger(&t, &member, id, 0, &[changes]).await.0;
        assert_eq!(status, StatusCode::SEE_OTHER, "{changes:?}");
        assert_eq!(review_draft(&t, id).await["triggers"][0], expect);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bug_removing_a_step_reconnects_yes_no_and_replied_lines() {
    let t = setup().await;
    let member = t.person("member");
    for (key, head) in [
        (
            "yes",
            json!({ "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "no": null }),
        ),
        (
            "no",
            json!({ "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": null }),
        ),
        (
            "replied",
            json!({ "type": "wait", "reply": { "days": 1 }, "next": null }),
        ),
        ("next", json!({ "type": "add_note", "body": "x" })),
    ] {
        let mut head = head;
        head[key] = "b".into();
        // "d" is a second line into "b", as a hand-built draft can have.
        let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": head,
            "b": { "type": "add_tag", "tag": "one", "next": "c" },
            "c": { "type": "add_tag", "tag": "two", "next": null },
            "d": { "type": "add_tag", "tag": "three", "next": "b" } } });
        let id = review_workflow(&t, &member, "Remove", def).await;
        assert_eq!(remove(&t, &member, id, "b").await, StatusCode::SEE_OTHER);
        let draft = review_draft(&t, id).await;
        assert_eq!(draft["nodes"]["a"][key], "c", "{key}");
        assert_eq!(draft["nodes"]["d"]["next"], "c", "{key}");
        assert!(!draft.to_string().contains("\"b\""), "{draft}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_step_rewires_the_start_and_says_where_lines_will_go() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "i" },
        "i": { "type": "if", "when": { "all": [] }, "yes": null, "no": "c" },
        "c": { "type": "add_tag", "tag": "two", "next": "i" } } });
    let id = review_workflow(&t, &member, "Remove", def).await;
    let confirm = |node: &str| format!("/workflows/{id}?step={node}&remove=1");
    let (_, _, page) = t.get(&confirm("a"), Some(&member)).await;
    assert!(page.contains("Remove step 1?"), "{page}");
    assert!(
        page.contains("Anything leading here will go on to step 2."),
        "{page}"
    );
    // The page's own button.
    let fields = browser_fields(&page, "name=\"step\"");
    let (status, _, _) = post(&t, &member, &format!("/workflows/{id}/remove"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(review_draft(&t, id).await["start"], "i");
    // A loop of two never becomes a step that leads to itself.
    assert_eq!(remove(&t, &member, id, "i").await, StatusCode::SEE_OTHER);
    let draft = review_draft(&t, id).await;
    assert_eq!(draft["start"], "c");
    assert!(draft["nodes"]["c"]["next"].is_null(), "{draft}");
    let (_, _, page) = t.get(&confirm("c"), Some(&member)).await;
    assert!(
        page.contains("Anything leading here will stop instead."),
        "{page}"
    );
    assert_eq!(remove(&t, &member, id, "c").await, StatusCode::SEE_OTHER);
    let draft = review_draft(&t, id).await;
    assert_eq!(
        (&draft["start"], &draft["nodes"]),
        (&Value::Null, &json!({}))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_with_two_used_paths_is_not_removed() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "i", "nodes": {
        "i": { "type": "if", "when": { "all": [] }, "yes": "a", "no": "b" },
        "a": { "type": "stop" }, "b": { "type": "stop" } } });
    let id = review_workflow(&t, &member, "Two", def).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=i&remove=1"), Some(&member))
        .await;
    let two = "This step has two paths. Choose which one to keep.";
    assert!(
        page.contains(two) && !page.contains("Yes, remove"),
        "{page}"
    );
    let before = stored(&t, id).await;
    let fields = remove_form(&t, id, "i").await;
    let (status, _, page) = post(&t, &member, &format!("/workflows/{id}/remove"), &fields).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(page.contains(two), "{page}");
    assert_eq!(stored(&t, id).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_reply_is_not_dropped_while_steps_hang_under_it() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "w", "nodes": {
        "w": { "type": "wait", "reply": { "days": 1 }, "replied": "a", "next": null },
        "a": { "type": "stop" } } });
    let id = review_workflow(&t, &member, "Reply", def).await;
    let before = stored(&t, id).await;
    let (status, _, page) = save_step(&t, &member, id, "w", &[("waitKind", "for")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Remove the steps under \u{201c}If they reply\u{201d} first."),
        "{page}"
    );
    assert_eq!(stored(&t, id).await, before);
    assert_eq!(remove(&t, &member, id, "a").await, StatusCode::SEE_OTHER);
    let (status, _, _) = save_step(&t, &member, id, "w", &[("waitKind", "for")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        review_draft(&t, id).await["nodes"]["w"],
        json!({ "type": "wait", "for": { "days": 1 }, "next": null })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_goes_on_any_line_and_stop_only_at_the_end_of_a_path() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Add", two_tags()).await;
    let (_, _, picker) = t
        .get(&format!("/workflows/{id}?after=a&key=next"), Some(&member))
        .await;
    assert!(
        picker.contains("value=\"if\"") && !picker.contains("value=\"stop\""),
        "{picker}"
    );
    let before = stored(&t, id).await;
    let fields = add_form(&t, id, "a", "next", "stop").await;
    let (status, _, page) = post(&t, &member, &format!("/workflows/{id}/add"), &fields).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        page.contains("Stop can only go at the end of a path."),
        "{page}"
    );
    assert_eq!(stored(&t, id).await, before);
    // What the line led to hangs off the new step.
    assert_eq!(
        add(&t, &member, id, "a", "next", "if").await,
        StatusCode::SEE_OTHER
    );
    let draft = review_draft(&t, id).await;
    let new = draft["nodes"]["a"]["next"].as_str().unwrap();
    assert_eq!(draft["nodes"][new]["yes"], "b");
    assert!(draft["nodes"][new]["no"].is_null());
    assert_eq!(
        add(&t, &member, id, "", "start", "wait").await,
        StatusCode::SEE_OTHER
    );
    let draft = review_draft(&t, id).await;
    let first = draft["start"].as_str().unwrap();
    assert_eq!(draft["nodes"][first]["next"], "a");
    let (_, _, picker) = t
        .get(&format!("/workflows/{id}?after=b&key=next"), Some(&member))
        .await;
    assert!(picker.contains("value=\"stop\""), "{picker}");
    assert_eq!(
        add(&t, &member, id, "b", "next", "stop").await,
        StatusCode::SEE_OTHER
    );
}

const EVERY_POST: usize = 16;

fn two_steps() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "b" },
        "b": { "type": "add_tag", "tag": "two", "next": null } } })
}

/// Tags a new contact, waits an hour, tags them again.
fn waiter() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "one", "next": "w" },
        "w": { "type": "wait", "for": { "hours": 1 }, "next": "b" },
        "b": { "type": "add_tag", "tag": "two", "next": null } } })
}

/// Every POST the editor makes, each with a body that would change something right now.
async fn every_post(t: &T) -> Vec<(String, Fields, bool)> {
    let admin = t.person("admin");
    let def = two_steps();
    let id = review_workflow(t, &admin, "Roles", def.clone()).await;
    let live = t.live_workflow(def.clone()).await;
    let resting = t.live_workflow(def).await;
    t.sql(&format!(
        "UPDATE workflows SET state = 'off' WHERE id = {resting}"
    ))
    .await;
    let mut step = step_form(t, &admin, id, "a").await;
    set(&mut step, "tag", "changed");
    let mut trigger = trigger_form(t, &admin, id, 0).await;
    set(&mut trigger, "type", "contact_added");
    let mut name = name_form(t, &admin, id).await;
    set(&mut name, "name", "Changed");
    let (_, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    let publish = vec![("seen".to_owned(), seen_of(&page).to_owned())];
    let settings = vec![("reentry".to_owned(), "true".to_owned())];
    let add = add_form(t, id, "a", "next", "add_note").await;
    let remove = remove_form(t, id, "a").await;
    let mut shift = move_form(t, id, "a").await;
    set(&mut shift, "to", "next:b");
    let new_trigger = add_trigger_form(t, id, "contact_added").await;
    let old_trigger = trigger_form(t, &admin, id, 0).await;
    let changed = t.live_workflow(two_steps()).await;
    store_draft(t, changed, &tagger("lead", "hot")).await;
    let discard = discard_form(t, changed).await;
    let busy = t.live_workflow(waiter()).await;
    t.contact_at(&format!("busy{busy}@example.com"), ADMIN, T0)
        .await;
    t.drain(T0).await;
    let confirm = vec![("confirm".to_owned(), "yes".to_owned())];
    let open = review_workflow(
        t,
        &admin,
        "Joins",
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [] }, "yes": "b", "no": null },
            "b": { "type": "add_tag", "tag": "one", "next": null } } }),
    )
    .await;
    let seen = draft_seen_of(t, open).await;
    let join = [("after", "a"), ("key", "no"), ("to", "b"), ("seen", &seen)]
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .into();
    // (path, body, only an admin may)
    vec![
        ("/workflows".into(), Vec::new(), false),
        (format!("/workflows/{id}/step"), step, false),
        (format!("/workflows/{id}/trigger"), trigger, false),
        (format!("/workflows/{id}/name"), name, false),
        (format!("/workflows/{id}/add"), add, false),
        (format!("/workflows/{id}/remove"), remove, false),
        (format!("/workflows/{id}/settings"), settings, true),
        (format!("/workflows/{id}/publish"), publish, true),
        (format!("/workflows/{live}/off"), Vec::new(), true),
        (format!("/workflows/{resting}/on"), Vec::new(), true),
        (format!("/workflows/{id}/move"), shift, false),
        (format!("/workflows/{id}/add-trigger"), new_trigger, false),
        (
            format!("/workflows/{id}/remove-trigger"),
            old_trigger,
            false,
        ),
        (format!("/workflows/{changed}/discard"), discard, false),
        (format!("/workflows/{busy}/off"), confirm, true),
        (format!("/workflows/{open}/join"), join, false),
    ]
}

async fn everything(t: &T) -> String {
    t.sql_text(
        "SELECT json_array(
           (SELECT group_concat(json_array(id, name, state, draft, settings, live_version_id)) FROM workflows),
           (SELECT count(*) FROM workflow_versions))",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_editor_post_keeps_its_role_rule() {
    let t = setup().await;
    for role in ["viewer", "member", "admin", "agent"] {
        for i in 0..EVERY_POST {
            let (path, fields, admin_only) = every_post(&t).await.swap_remove(i);
            let tok = if role == "agent" {
                t.agent(&format!("j{i}"), "admin")
            } else {
                t.person(role)
            };
            let before = everything(&t).await;
            let status = post(&t, &tok, &path, &fields).await.0;
            if role == "admin" || (role == "member" && !admin_only) {
                assert_eq!(status, StatusCode::SEE_OTHER, "{role} {path}");
                assert_ne!(everything(&t).await, before, "{role} {path}");
            } else {
                let refusal = if role == "agent" {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                };
                assert_eq!(status, refusal, "{role} {path}");
                assert_eq!(everything(&t).await, before, "{role} {path}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_editor_post_from_another_site_is_refused() {
    let t = setup().await;
    let admin = t.person("admin");
    for i in 0..EVERY_POST {
        let (path, fields, _) = every_post(&t).await.swap_remove(i);
        let before = everything(&t).await;
        for (name, origin, site) in [
            ("no origin", None, None),
            ("sibling app", Some("https://other.tents.dev"), None),
            ("same-site", Some(ISS), Some("same-site")),
            ("cross-site", Some(ISS), Some("cross-site")),
        ] {
            let (status, _, _) = t
                .post_form(&path, &admin, origin, site, &encode(&fields))
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{name} {path}");
        }
        assert_eq!(everything(&t).await, before, "{path}");
        // The same body from our own pages is the change it claims to be.
        assert_eq!(
            post(&t, &admin, &path, &fields).await.0,
            StatusCode::SEE_OTHER,
            "{path}"
        );
        assert_ne!(everything(&t).await, before, "{path}");
    }
}

const HOSTILE: &str =
    "</title><script>alert(1)</script>\" onload=\"x' &amp; \u{202e}\u{5d0}\u{5d1}";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_person_typed_is_escaped_in_the_drawing_and_everywhere_else() {
    let t = setup().await;
    let admin = t.person("admin");
    let long = format!("{HOSTILE}{}", "w".repeat(400));
    let def = json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": long }], "start": "<b a=\"1\">", "nodes": {
        "<b a=\"1\">": { "type": "add_tag", "tag": long, "next": "q" },
        "q": { "type": "add_task", "title": long, "next": HOSTILE },
        } });
    let id = review_workflow(&t, &admin, "<script>n()</script>", two_tags()).await;
    store_draft(&t, id, &def).await;
    let node = encode_one("<b a=\"1\">");
    for query in [
        String::new(),
        format!("?step={node}"),
        format!("?step={node}&remove=1"),
        "?step=q".into(),
        "?trigger=0".into(),
        format!("?after={node}&key=next"),
        "?after=%22%3E%3Cscript%3E&key=next".into(),
        "?step=%22%3E%3Cscript%3E&zoom=%22%3E&view=%22%3E".into(),
    ] {
        let (status, _, page) = t
            .get(&format!("/workflows/{id}{query}"), Some(&admin))
            .await;
        assert_eq!(status, StatusCode::OK, "{query}");
        for raw in [
            "<script>alert",
            "<script>n()",
            "<b a=",
            "onload=\"x",
            "\"><script>",
        ] {
            assert!(!page.contains(raw), "{query} {raw}: {page}");
        }
        let svg = &page[page.find("<svg class=\"flow-svg").unwrap()
            ..page.find("<ol class=\"flow-list").unwrap()];
        // Spoken names and tooltips carry the words in full; the box clips its own.
        assert!(
            svg.contains("aria-label=\"Step 1, Add a tag: &lt;/title&gt;&lt;script&gt;"),
            "{svg}"
        );
        assert!(
            svg.contains("<title>Add a tag: &lt;/title&gt;&lt;script&gt;"),
            "{svg}"
        );
        assert!(
            !svg.contains(&format!("{}</text>", "w".repeat(30))),
            "{svg}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_box_and_line_is_named_in_order_and_the_panel_announced() {
    let t = setup().await;
    let member = t.person("member");
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }, { "type": "started_by_hand" }], "start": "i", "nodes": {
        "i": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "a", "no": "b" },
        "b": { "type": "add_tag", "tag": "no", "next": null },
        "a": { "type": "wait", "for": { "days": 1 }, "next": null } } });
    let id = review_workflow(&t, &member, "Named", def).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?step=a"), Some(&member))
        .await;
    let svg = &page
        [page.find("<svg class=\"flow-svg").unwrap()..page.find("<ol class=\"flow-list").unwrap()];
    let names = |class: &str| -> Vec<String> {
        svg.split(&format!("<a class=\"{class}"))
            .skip(1)
            .map(|rest| {
                let rest = &rest[rest.find('"').unwrap() + 1..];
                let tag = &rest[..rest.find('>').unwrap()];
                let a = attributes(tag);
                let get = |k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                assert!(get("href").is_some(), "{tag}");
                get("aria-label").unwrap_or_else(|| panic!("unnamed {tag}"))
            })
            .collect()
    };
    assert_eq!(
        names("node"),
        [
            "Trigger, Contact added, Any new contact, then step 1",
            "Trigger, Started by hand, One contact at a time, then step 1",
            "Step 1, If email is set, Yes: step 2, No: step 3",
            "Step 2, Wait 1 day, then the enrollment ends",
            "Step 3, Add a tag: no, then the enrollment ends",
        ]
    );
    let mut plus = names("plus");
    plus.sort();
    assert_eq!(
        plus,
        [
            "Add a step after step 1, No",
            "Add a step after step 1, Yes",
            "Add a step after step 2",
            "Add a step after step 3",
            "Add a step before step 1",
        ]
    );
    assert!(svg.contains("aria-current=\"true\""), "{svg}");
    assert!(
        page.contains("<aside class=\"panel\" id=\"panel\" role=\"region\" aria-labelledby=\"panel-title\" tabindex=\"-1\" autofocus>"),
        "{page}"
    );
    assert!(page.contains("id=\"panel-title\">2  Wait</h2>"), "{page}");
    // The same boxes as plain links, top to bottom.
    let list = &page[page.find("<ol class=\"flow-list").unwrap()..page.find("</ol>").unwrap()];
    assert_eq!(list.matches("<a href=").count(), 5);
    assert!(
        list.find("1. If") < list.find("2. Wait")
            && list.find("2. Wait") < list.find("3. Add a tag")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_drafts_are_drawn_without_hanging() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Odd", two_tags()).await;
    let mut many = serde_json::Map::new();
    for i in 0..60 {
        many.insert(
            format!("n{i}"),
            json!({ "type": "if", "yes": "n0", "no": format!("n{}", i + 1) }),
        );
    }
    for (def, boxes) in [
        (
            json!({ "v": 1, "triggers": [], "start": "a", "nodes": {
            "a": { "type": "add_tag", "next": "b" }, "b": { "type": "add_tag", "next": "a" } } }),
            2,
        ),
        (
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
            "a": { "type": "add_tag", "next": "a", "yes": 5 }, "b": 7, "c": { "type": "if", "yes": 3 } } }),
            4,
        ),
        (
            json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "n0", "nodes": many }),
            61,
        ),
        (
            json!({ "v": 1, "triggers": "no", "start": 5, "nodes": [] }),
            0,
        ),
        (json!(null), 0),
    ] {
        store_draft(&t, id, &def).await;
        let (status, _, page) = t.get(&format!("/workflows/{id}"), Some(&member)).await;
        assert_eq!(status, StatusCode::OK, "{def}");
        assert_eq!(page.matches("<a class=\"node\"").count(), boxes, "{def}");
    }
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&member)).await;
    assert!(
        page.contains("No steps yet") && page.contains("Add the first step"),
        "{page}"
    );
    store_draft(
        &t,
        id,
        &json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": null, "nodes": {} }),
    )
    .await;
    let (_, _, page) = t.get(&format!("/workflows/{id}"), Some(&member)).await;
    assert!(
        page.contains("No steps yet") && !page.contains("Add a step."),
        "{page}"
    );
}

/// The address of the first link on the page whose text or spoken name is `name`.
pub fn link(page: &str, name: &str) -> String {
    page.split("<a ")
        .skip(1)
        .find(|rest| {
            let (tag, after) = rest.split_once('>').unwrap();
            after.starts_with(&format!("{name}<"))
                || tag.contains(&format!("aria-label=\"{name}\""))
        })
        .map(|rest| attributes(&rest[..rest.find('>').unwrap()]))
        .and_then(|a| a.into_iter().find(|(n, _)| n == "href"))
        .unwrap_or_else(|| panic!("no link {name}: {page}"))
        .1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_is_built_and_published_with_links_and_forms_alone() {
    let t = setup().await;
    let admin = t.person("admin");
    let follow = |answer: Answer| {
        assert_eq!(answer.0, StatusCode::SEE_OTHER, "{}", answer.2);
        answer.1[header::LOCATION].to_str().unwrap().to_owned()
    };
    let at = follow(post(&t, &admin, "/workflows", &[]).await);
    let open = async |path: &str| t.get(path, Some(&admin)).await.2;
    // The starting Stop goes, from the list view, which keeps being the view.
    let page = open(&format!("{at}?view=list")).await;
    let page = open(&link(&page, "Settings")).await;
    assert!(page.contains("view-list"), "{page}");
    let page = open(&format!("{at}?step=a&view=list")).await;
    let page = open(&link(&page, "Remove step")).await;
    let remove = browser_fields(&page, "name=\"step\"");
    let to = follow(post(&t, &admin, &format!("{at}/remove?view=list"), &remove).await);
    assert_eq!(to, format!("{at}?view=list"));
    let page = open(&to).await;
    assert!(page.contains("No steps yet"), "{page}");
    let page = open(&link(&page, "Add the first step")).await;
    let add = browser_fields(&page, "value=\"add_tag\"");
    let to = follow(post(&t, &admin, &format!("{at}/add?view=list"), &add).await);
    // The new step says it was added; no banner pushes the canvas down.
    let page = open(&to).await;
    assert!(!page.contains("Draft saved."), "{page}");
    let mut step = browser_fields(&page, "name=\"step\"");
    set(&mut step, "tag", "welcomed");
    follow(post(&t, &admin, &format!("{at}/step?view=list"), &step).await);
    let page = open(&at).await;
    let mut name = browser_fields(&page, "aria-label=\"Name\"");
    set(&mut name, "name", "By hand");
    follow(post(&t, &admin, &format!("{at}/name"), &name).await);
    let page = open(&link(&open(&at).await, "Publish")).await;
    let publish = browser_fields(&page, "name=\"seen\"");
    follow(post(&t, &admin, &format!("{at}/publish"), &publish).await);
    follow(post(&t, &admin, &format!("{at}/on"), &[]).await);
    let page = open(&at).await;
    assert!(
        page.contains(">Turn off</button>") && page.contains("By hand"),
        "{page}"
    );
    follow(post(&t, &admin, &format!("{at}/off"), &[]).await);
    assert!(open(&at).await.contains(">Turn on</button>"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_builder_tab_from_before_the_canvas_is_told_to_reload_and_writes_nothing() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Old tab", two_tags()).await;
    let before = stored(&t, id).await;
    for path in ["draft", "condition", "delete-step"] {
        let fields = vec![("node".to_owned(), "a".to_owned())];
        let (status, _, page) =
            post(&t, &member, &format!("/workflows/{id}/{path}"), &fields).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert!(page.contains("Reload the page"), "{path} {page}");
    }
    let (status, headers, _) = t
        .get(&format!("/workflows/{id}/add?after=a"), Some(&member))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers["location"], format!("/workflows/{id}"));
    assert_eq!(stored(&t, id).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_added_after_a_step_that_is_not_a_step_is_refused() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Odd", two_tags()).await;
    let def = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": { "a": 7 } });
    store_draft(&t, id, &def).await;
    let before = stored(&t, id).await;
    assert_eq!(
        add(&t, &member, id, "a", "next", "add_tag").await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(stored(&t, id).await, before);
}

// ---- C2: move, triggers, keeping one path, discard, turning off -------------------------

/// The hidden fields of the form a step is moved with, without the place.
async fn move_form(t: &T, id: i64, node: &str) -> Fields {
    let path = format!("/workflows/{id}?step={}&move=1", encode_one(node));
    let mut fields = form_at(t, &t.person("admin"), &path, "class=\"flow-move\"").await;
    fields.retain(|f| f.0 != "once");
    fields
}

async fn add_trigger_form(t: &T, id: i64, kind: &str) -> Fields {
    let path = format!("/workflows/{id}?panel=trigger");
    let marker = format!("value=\"{kind}\"");
    form_at(t, &t.person("admin"), &path, &marker).await
}

async fn discard_form(t: &T, id: i64) -> Fields {
    let path = format!("/workflows/{id}?panel=discard");
    form_at(t, &t.person("admin"), &path, "Yes, discard").await
}

fn with(fields: &Fields, name: &str, value: &str) -> Fields {
    let mut fields = fields.clone();
    set(&mut fields, name, value);
    fields
}

/// What each "Put it here" button on the page sends, canvas first and then the list.
fn offered(page: &str) -> (Vec<String>, Vec<String>) {
    let values = |part: &str| -> Vec<String> {
        part.split("name=\"to\" value=\"")
            .skip(1)
            .map(|s| s[..s.find('"').unwrap()].to_owned())
            .collect()
    };
    let list = page.find("<ol class=\"flow-list").unwrap();
    (values(&page[..list]), values(&page[list..]))
}

/// A refusal: the status, its sentence on the page, and nothing written anywhere.
async fn refused(t: &T, path: &str, fields: &Fields, status: StatusCode, sentence: &str) {
    let before = everything(t).await;
    let answer = post(t, &t.person("member"), path, fields).await;
    assert_eq!(answer.0, status, "{path} {fields:?} {}", answer.2);
    assert!(
        answer.2.contains(sentence),
        "{path} {sentence} {}",
        answer.2
    );
    assert_eq!(everything(t).await, before, "{path} {fields:?}");
}

const NO_STEP_TEXT: &str = "That step doesn't exist.";
const STALE: &str = "This workflow changed in another tab.";
const BAD: &str = "That couldn't be saved.";

/// Every new route answers a workflow that isn't here, and another workspace's statement.
async fn refused_for_strangers(t: &T, id: i64, action: &str, fields: &Fields) {
    let before = everything(t).await;
    let (status, _, page) = post(
        t,
        &t.person("admin"),
        &format!("/workflows/987654/{action}"),
        fields,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{action} {page}");
    assert!(page.contains("exist."), "{page}");
    let mut claims = person_claims("admin");
    claims["aud"] = "install-2".into();
    let stranger = sign(&t.key, head("bw-person+jwt"), claims);
    let status = post(t, &stranger, &format!("/workflows/{id}/{action}"), fields)
        .await
        .0;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{action}");
    assert_eq!(everything(t).await, before, "{action}");
}

fn branching() -> Value {
    json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "first", "next": "i" },
        "i": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "y", "no": "n" },
        "y": { "type": "add_tag", "tag": "yes", "next": null },
        "n": { "type": "add_tag", "tag": "no", "next": "m" },
        "m": { "type": "add_note", "body": "later", "next": null } } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_is_moved_with_a_link_and_a_button_alone() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Move", branching()).await;
    let open = async |path: &str| t.get(path, Some(&member)).await.2;
    let page = open(&format!("/workflows/{id}?step=a")).await;
    let page = open(&link(&page, "Move")).await;
    assert!(page.contains("Choose where step 1 goes."), "{page}");
    assert_eq!(link(&page, "Cancel"), format!("/workflows/{id}?step=a"));
    assert!(!page.contains("class=\"plus"), "{page}");
    // Every line but the one into it and the one out of it, the same on the canvas and list.
    let (canvas, list) = offered(&page);
    let mut all = ["yes:i", "no:i", "next:y", "next:n", "next:m"];
    all.sort();
    for mut found in [canvas, list] {
        found.sort();
        assert_eq!(found, all);
    }
    for words in [
        "aria-label=\"Put it here, after step 2, Yes\"",
        "<span class=\"picker-note\">after step 2, No</span>",
    ] {
        assert!(page.contains(words), "{words} {page}");
    }
    let mut fields = browser_fields(&page, "class=\"flow-move\"");
    set(&mut fields, "to", "no:i");
    let (status, headers, page) =
        post(&t, &member, &format!("/workflows/{id}/move"), &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(
        headers["location"],
        format!("/workflows/{id}?step=a&saved=1")
    );
    let mut expect = branching();
    expect["start"] = "i".into();
    expect["nodes"]["i"]["no"] = "a".into();
    expect["nodes"]["a"]["next"] = "n".into();
    assert_eq!(review_draft(&t, id).await, expect);
    let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
    assert_eq!(view["problems"], json!([]));
    // And back to the very start.
    let fields = with(&move_form(&t, id, "a").await, "to", "start:");
    let status = post(&t, &member, &format!("/workflows/{id}/move"), &fields)
        .await
        .0;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(review_draft(&t, id).await, branching());

    // No Move where there is nothing to do: two paths out, a Stop, or nowhere else to go.
    let page = open(&format!("/workflows/{id}?step=i")).await;
    assert!(!page.contains(">Move</a>"), "{page}");
    let alone = json!({ "v": 1, "triggers": [], "start": "a", "nodes": { "a": { "type": "add_tag", "next": null } } });
    let alone = review_workflow(&t, &member, "Alone", alone).await;
    let page = open(&format!("/workflows/{alone}?step=a")).await;
    assert!(
        page.contains("Remove step") && !page.contains(">Move</a>"),
        "{page}"
    );
    // A viewer is offered nothing, even by the address.
    let (_, _, page) = t
        .get(
            &format!("/workflows/{id}?step=a&move=1"),
            Some(&t.person("viewer")),
        )
        .await;
    assert!(
        !page.contains("Put it here") && !page.contains("flow-move"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_move_is_refused_in_a_sentence_and_writes_nothing() {
    let t = setup().await;
    let member = t.person("member");
    let mut def = branching();
    def["nodes"]["z"] = json!(7);
    def["nodes"]["y"] = json!({ "type": "stop" });
    def["nodes"]["o"] = json!({ "type": "add_tag", "tag": "orphan", "next": null });
    let id = review_workflow(&t, &member, "Move", branching()).await;
    store_draft(&t, id, &def).await;
    let other = review_workflow(&t, &member, "Other", two_steps()).await;
    let good = with(&move_form(&t, id, "a").await, "to", "no:i");
    let path = format!("/workflows/{id}/move");
    let unready = StatusCode::UNPROCESSABLE_ENTITY;
    for (step, to, sentence) in [
        ("nope", "no:i", NO_STEP_TEXT),
        ("z", "no:i", NO_STEP_TEXT),
        ("", "no:i", NO_STEP_TEXT),
        ("a", "next:nope", NO_STEP_TEXT),
        ("a", "sideways:i", NO_STEP_TEXT),
        ("a", "start:i", NO_STEP_TEXT),
        ("a", "nonsense", BAD),
        ("a", "", BAD),
        ("a", "next:a", "A step can't be moved after itself."),
        ("a", "start:", "The step is already there."),
        ("n", "no:i", "The step is already there."),
        (
            "i",
            "next:m",
            "Only a step with one path after it can be moved.",
        ),
        (
            "y",
            "next:m",
            "Only a step with one path after it can be moved.",
        ),
        (
            "a",
            "next:o",
            "That move would leave steps nothing leads to, or a loop.",
        ),
    ] {
        let fields = with(&with(&good, "step", step), "to", to);
        refused(&t, &path, &fields, unready, sentence).await;
    }
    // Another workflow's step, and what another workflow's page sent.
    let theirs = move_form(&t, other, "a").await;
    refused(
        &t,
        &path,
        &with(&theirs, "to", "no:i"),
        StatusCode::CONFLICT,
        STALE,
    )
    .await;
    refused(
        &t,
        &format!("/workflows/{other}/move"),
        &with(&with(&theirs, "step", "i"), "to", "next:b"),
        unready,
        NO_STEP_TEXT,
    )
    .await;
    for seen in ["", "00000000000000000000000000000000"] {
        refused(
            &t,
            &path,
            &with(&good, "seen", seen),
            StatusCode::CONFLICT,
            STALE,
        )
        .await;
    }
    refused_for_strangers(&t, id, "move", &good).await;
    // The page it came from goes stale with the next change.
    assert_eq!(
        save_step(&t, &member, id, "m", &[("body", "changed")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    refused(&t, &path, &good, StatusCode::CONFLICT, STALE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn triggers_are_added_up_to_five_and_removed_down_to_none() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = review_workflow(&t, &admin, "Starts", two_steps()).await;
    let open = async |path: &str| t.get(path, Some(&admin)).await.2;
    let kinds = [
        "contact_added",
        "tag_added",
        "deal_moved",
        "contact_replied",
    ];
    let mut expect = vec![json!({ "type": "started_by_hand" })];
    for (i, kind) in kinds.iter().enumerate() {
        let page = open(&format!("/workflows/{id}")).await;
        let page = open(&link(&page, "Add trigger")).await;
        let marker = format!("value=\"{kind}\"");
        let fields = browser_fields(&page, &marker);
        let (status, headers, page) =
            post(&t, &admin, &format!("/workflows/{id}/add-trigger"), &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(
            headers["location"],
            format!("/workflows/{id}?trigger={}&saved=1&added=1", i + 1)
        );
        expect.push(match *kind {
            "tag_added" => json!({ "type": kind, "tag": "" }),
            "contact_replied" => json!({ "type": kind, "channel": "any" }),
            _ => json!({ "type": kind }),
        });
        let draft = review_draft(&t, id).await;
        assert_eq!(draft["triggers"], Value::Array(expect.clone()));
        assert_eq!(draft["nodes"], two_steps()["nodes"]);
        assert_eq!(draft["start"], "a");
    }
    // Five is the most: no link, no list, and a hand-sent sixth is refused.
    let page = open(&format!("/workflows/{id}?panel=trigger")).await;
    assert!(
        !page.contains("Add trigger") && !page.contains("Add a trigger"),
        "{page}"
    );
    let sixth = vec![
        ("type".to_owned(), "contact_added".to_owned()),
        ("seen".to_owned(), draft_seen(&t, id).await),
    ];
    refused(
        &t,
        &format!("/workflows/{id}/add-trigger"),
        &sixth,
        StatusCode::UNPROCESSABLE_ENTITY,
        "A workflow can have 5 triggers at most.",
    )
    .await;
    // Each goes from its own panel, by the button there, which names where it sends.
    for index in [2, 0, 0, 0, 0] {
        let page = open(&format!("/workflows/{id}?trigger={index}")).await;
        let to = format!("formaction=\"/workflows/{id}/remove-trigger\">Remove trigger</button>");
        assert!(page.contains(&to), "{page}");
        let fields = browser_fields(&page, "name=\"n\"");
        let (status, headers, page) = post(
            &t,
            &admin,
            &format!("/workflows/{id}/remove-trigger"),
            &fields,
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        assert_eq!(headers["location"], format!("/workflows/{id}"));
        expect.remove(index);
        let draft = review_draft(&t, id).await;
        assert_eq!(draft["triggers"], Value::Array(expect.clone()));
        assert_eq!(draft["nodes"], two_steps()["nodes"]);
    }
    let (status, view) = t
        .api_post(&format!("/api/workflows/{id}/publish"), &admin, json!({}))
        .await;
    assert_ne!(view["problems"], json!([]), "{status} {view}");
    let page = open(&format!("/workflows/{id}")).await;
    assert!(
        page.contains("Pick a trigger.") && page.contains("Add trigger"),
        "{page}"
    );
    let (_, _, page) = t
        .get(
            &format!("/workflows/{id}?panel=trigger"),
            Some(&t.person("viewer")),
        )
        .await;
    assert!(
        !page.contains("Add trigger") && !page.contains("Add a trigger"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_trigger_change_is_refused_in_a_sentence_and_writes_nothing() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Starts", branching()).await;
    let unready = StatusCode::UNPROCESSABLE_ENTITY;
    let add = add_trigger_form(&t, id, "contact_added").await;
    let path = format!("/workflows/{id}/add-trigger");
    for kind in ["", "nonsense", "<script>"] {
        refused(&t, &path, &with(&add, "type", kind), unready, BAD).await;
    }
    refused(
        &t,
        &path,
        &with(&add, "seen", "old"),
        StatusCode::CONFLICT,
        STALE,
    )
    .await;
    refused_for_strangers(&t, id, "add-trigger", &add).await;

    let remove = trigger_form(&t, &member, id, 0).await;
    let path = format!("/workflows/{id}/remove-trigger");
    for n in ["", "-1", "first"] {
        refused(&t, &path, &with(&remove, "n", n), unready, BAD).await;
    }
    for (name, value) in [("n", "1"), ("n", "99999999"), ("seen", "old"), ("seen", "")] {
        refused(
            &t,
            &path,
            &with(&remove, name, value),
            StatusCode::CONFLICT,
            STALE,
        )
        .await;
    }
    refused_for_strangers(&t, id, "remove-trigger", &remove).await;
    // The trigger changed since the panel was opened.
    assert_eq!(
        save_trigger(&t, &member, id, 0, &[("type", "started_by_hand")])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    refused(&t, &path, &remove, StatusCode::CONFLICT, STALE).await;

    // A draft written through the API with something else where the triggers go.
    let odd = json!({ "v": 1, "triggers": "no", "start": "a", "nodes": two_steps()["nodes"] });
    store_draft(&t, id, &odd).await;
    let add = add_trigger_form(&t, id, "contact_added").await;
    refused(
        &t,
        &format!("/workflows/{id}/add-trigger"),
        &add,
        unready,
        BAD,
    )
    .await;
    refused(&t, &path, &remove, StatusCode::CONFLICT, STALE).await;
    let add = add_trigger_form(&t, id, "contact_added").await;
    store_draft(&t, id, &json!("not a workflow")).await;
    let seen = draft_seen_of(&t, id).await;
    refused(
        &t,
        &format!("/workflows/{id}/add-trigger"),
        &with(&add, "seen", &seen),
        unready,
        BAD,
    )
    .await;
    // A viewer's trigger panel offers no way to remove it.
    store_draft(&t, id, &two_steps()).await;
    let (_, _, page) = t
        .get(
            &format!("/workflows/{id}?trigger=0"),
            Some(&t.person("viewer")),
        )
        .await;
    assert!(
        page.contains("Starts when") && !page.contains("remove-trigger"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_two_path_step_keeps_the_chosen_path_exactly() {
    let t = setup().await;
    let member = t.person("member");
    let open = async |path: &str| t.get(path, Some(&member)).await.2;
    let waiting = json!({ "v": 1, "triggers": [{ "type": "contact_added" }], "start": "i", "nodes": {
        "i": { "type": "wait", "reply": { "days": 1 }, "replied": "r", "next": "n" },
        "r": { "type": "add_tag", "tag": "replied", "next": null },
        "n": { "type": "add_tag", "tag": "quiet", "next": null } } });
    for (def, node, keep, label, loses, expect) in [
        (
            branching(),
            "i",
            "yes",
            "Keep the Yes path",
            "Removes this step and 2 others.",
            json!({ "a": { "type": "add_tag", "tag": "first", "next": "y" },
                "y": { "type": "add_tag", "tag": "yes", "next": null } }),
        ),
        (
            branching(),
            "i",
            "no",
            "Keep the No path",
            "Removes this step and 1 other.",
            json!({ "a": { "type": "add_tag", "tag": "first", "next": "n" },
                "n": { "type": "add_tag", "tag": "no", "next": "m" },
                "m": { "type": "add_note", "body": "later", "next": null } }),
        ),
        (
            waiting.clone(),
            "i",
            "replied",
            "Keep the \u{201c}They replied\u{201d} path",
            "Removes this step and 1 other.",
            json!({ "r": { "type": "add_tag", "tag": "replied", "next": null } }),
        ),
        (
            waiting,
            "i",
            "next",
            "Keep the \u{201c}Time ran out\u{201d} path",
            "Removes this step and 1 other.",
            json!({ "n": { "type": "add_tag", "tag": "quiet", "next": null } }),
        ),
    ] {
        let id = review_workflow(&t, &member, "Keep", def.clone()).await;
        let page = open(&format!("/workflows/{id}?step={node}")).await;
        let page = open(&link(&page, "Remove step")).await;
        assert!(
            page.contains(label) && page.contains(loses),
            "{keep} {page}"
        );
        let marker = format!("name=\"keep\" value=\"{keep}\"");
        let fields = browser_fields(&page, &marker);
        let (status, _, page) =
            post(&t, &member, &format!("/workflows/{id}/remove"), &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let draft = review_draft(&t, id).await;
        assert_eq!(draft["nodes"], expect, "{keep}");
        let start = if def["start"] == "i" {
            keep_target(&def, keep)
        } else {
            "a".into()
        };
        assert_eq!(draft["start"], start);
        assert_eq!(draft["triggers"], def["triggers"]);
        let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &member).await;
        assert_eq!(view["problems"], json!([]), "{keep}");
    }
}

fn keep_target(def: &Value, keep: &str) -> Value {
    def["nodes"]["i"][keep].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_choice_of_path_is_refused_and_writes_nothing() {
    let t = setup().await;
    let member = t.person("member");
    let id = review_workflow(&t, &member, "Keep", branching()).await;
    let path = format!("/workflows/{id}/remove");
    let unready = StatusCode::UNPROCESSABLE_ENTITY;
    let fields = remove_form(&t, id, "i").await;
    for keep in ["", "next", "replied", "maybe"] {
        refused(
            &t,
            &path,
            &with(&fields, "keep", keep),
            unready,
            "That path doesn't exist.",
        )
        .await;
    }
    for (step, sentence) in [("a", "That path doesn't exist."), ("nope", NO_STEP_TEXT)] {
        let fields = with(&with(&fields, "step", step), "keep", "yes");
        refused(&t, &path, &fields, unready, sentence).await;
    }
    let good = with(&fields, "keep", "yes");
    refused(
        &t,
        &path,
        &with(&good, "seen", "old"),
        StatusCode::CONFLICT,
        STALE,
    )
    .await;
    refused_for_strangers(&t, id, "remove", &good).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_puts_the_draft_back_to_the_published_version_and_edits_never_touch_it() {
    let t = setup().await;
    let admin = t.person("admin");
    let member = t.person("member");
    let id = t.live_workflow(waiter()).await;
    let contact = t.contact_at("flight@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    let live = format!(
        "SELECT json_array(w.state, w.live_version_id, v.definition, v.number,
           (SELECT count(*) FROM workflow_versions),
           (SELECT group_concat(json_array(id, version_id, state, node_id, due_at)) FROM runs))
         FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id WHERE w.id = {id}"
    );
    let published = t.sql_text(&live).await;
    let open = async |path: &str| t.get(path, Some(&member)).await.2;
    let page = open(&format!("/workflows/{id}")).await;
    assert!(!page.contains(">Discard</a>"), "{page}");

    // One of each C2 edit: the live version and the run stay exactly as they were.
    let fields = with(&move_form(&t, id, "a").await, "to", "next:b");
    let moved = post(&t, &member, &format!("/workflows/{id}/move"), &fields).await;
    assert_eq!(moved.0, StatusCode::SEE_OTHER, "{}", moved.2);
    let fields = add_trigger_form(&t, id, "started_by_hand").await;
    let path = format!("/workflows/{id}/add-trigger");
    assert_eq!(
        post(&t, &member, &path, &fields).await.0,
        StatusCode::SEE_OTHER
    );
    let fields = trigger_form(&t, &member, id, 0).await;
    let path = format!("/workflows/{id}/remove-trigger");
    assert_eq!(
        post(&t, &member, &path, &fields).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(remove(&t, &member, id, "w").await, StatusCode::SEE_OTHER);
    assert_eq!(t.sql_text(&live).await, published);
    assert_ne!(review_draft(&t, id).await, waiter());

    let (_, _, page) = t
        .get(
            &format!("/workflows/{id}?panel=discard"),
            Some(&t.person("viewer")),
        )
        .await;
    assert!(
        !page.contains("Yes, discard") && !page.contains(">Discard</a>"),
        "{page}"
    );
    let page = open(&format!("/workflows/{id}")).await;
    let page = open(&link(&page, "Discard")).await;
    let fields = browser_fields(&page, "Yes, discard");
    let path = format!("/workflows/{id}/discard");
    refused(
        &t,
        &path,
        &with(&fields, "seen", "old"),
        StatusCode::CONFLICT,
        STALE,
    )
    .await;
    refused_for_strangers(&t, id, "discard", &fields).await;
    let (status, headers, page) = post(&t, &member, &path, &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(headers["location"], format!("/workflows/{id}"));
    let same = format!(
        "SELECT CASE WHEN w.draft = v.definition THEN w.draft_changed_by ELSE 'differs' END
         FROM workflows w JOIN workflow_versions v ON v.id = w.live_version_id WHERE w.id = {id}"
    );
    assert_eq!(t.sql_text(&same).await, "person:member@example.com");
    assert_eq!(t.sql_text(&live).await, published);
    // Sent again, from the page now stale, and from a fresh one with nothing to discard.
    refused(&t, &path, &fields, StatusCode::CONFLICT, STALE).await;
    let page = open(&format!("/workflows/{id}?panel=discard")).await;
    assert!(
        !page.contains("Yes, discard") && !page.contains(">Discard</a>"),
        "{page}"
    );
    let before = stored(&t, id).await;
    let fields = vec![("seen".to_owned(), draft_seen(&t, id).await)];
    assert_eq!(
        post(&t, &admin, &path, &fields).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(stored(&t, id).await, before);
    t.drain(T0 + DAY_MS).await;
    assert_eq!(t.tags(contact).await, ["one", "two"]);

    let draft = review_workflow(&t, &member, "Never published", two_steps()).await;
    let page = open(&format!("/workflows/{draft}?panel=discard")).await;
    assert!(!page.contains(">Discard</a>"), "{page}");
    let fields = vec![("seen".to_owned(), draft_seen(&t, draft).await)];
    refused(
        &t,
        &format!("/workflows/{draft}/discard"),
        &fields,
        StatusCode::UNPROCESSABLE_ENTITY,
        "There is no published version to go back to.",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_off_with_people_partway_asks_first() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = t.live_workflow(waiter()).await;
    t.sql(&format!(
        "UPDATE workflows SET settings = '{{\"reentry\":true}}' WHERE id = {id}"
    ))
    .await;
    let ada = t.contact_at("ada@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    // A second run of the same person is still one person.
    t.sql(&format!(
        "INSERT INTO runs (workflow_id, version_id, contact_id, event_id, cause, state, node_id, due_at, started_at)
         SELECT workflow_id, version_id, contact_id,
           (SELECT max(id) FROM events WHERE id != runs.event_id), cause, state, node_id, due_at, started_at
         FROM runs WHERE workflow_id = {id}"
    ))
    .await;
    let running = format!(
        "SELECT count(*) FROM runs WHERE workflow_id = {id} AND state IN ('running', 'waiting')"
    );
    let on = format!("SELECT count(*) FROM workflows WHERE id = {id} AND state = 'on'");
    assert_eq!(t.sql_i64(&running).await, 2);
    let off = format!("/workflows/{id}/off");
    let asked = async |fields: &[(String, String)]| {
        let before = everything(&t).await;
        let (status, headers, _) = post(&t, &admin, &off, fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(headers["location"], format!("/workflows/{id}?panel=off"));
        assert_eq!((t.sql_i64(&on).await, t.sql_i64(&running).await), (1, 2));
        assert_eq!(everything(&t).await, before);
        t.get(&format!("/workflows/{id}?panel=off"), Some(&admin))
            .await
            .2
    };
    let page = asked(&[]).await;
    assert!(
        page.contains("1 person is partway through. They will be stopped. Turning it on again won't bring them back.")
            && page.contains(">Yes, turn off</button>")
            && page.contains(">Keep on</a>"),
        "{page}"
    );
    for confirm in ["", "no", "true"] {
        asked(&[("confirm".to_owned(), confirm.to_owned())]).await;
    }
    t.contact_at("bea@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?panel=off"), Some(&admin))
        .await;
    assert!(
        page.contains("2 people are partway through. They will be stopped."),
        "{page}"
    );
    for role in ["viewer", "member"] {
        let (_, _, page) = t
            .get(&format!("/workflows/{id}?panel=off"), Some(&t.person(role)))
            .await;
        assert!(!page.contains("partway"), "{role} {page}");
    }
    let confirmed = browser_fields(&page, "name=\"confirm\"");
    refused_for_strangers(&t, id, "off", &confirmed).await;
    let (status, headers, _) = post(&t, &admin, &off, &confirmed).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers["location"], format!("/workflows/{id}"));
    assert_eq!((t.sql_i64(&on).await, t.sql_i64(&running).await), (0, 0));
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM runs WHERE contact_id = {ada} AND end_reason = 'turned off'"
        ))
        .await,
        2
    );
    // Nobody partway: nothing to ask, and nothing left to say.
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?panel=off"), Some(&admin))
        .await;
    assert!(!page.contains("partway"), "{page}");
    assert_eq!(
        post(&t, &admin, &format!("/workflows/{id}/on"), &[])
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (_, headers, _) = post(&t, &admin, &off, &[]).await;
    assert_eq!(headers["location"], format!("/workflows/{id}"));
    assert_eq!(t.sql_i64(&on).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_publish_page_compares_a_wait_that_changed_what_it_waits_for() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = t.live_workflow(waiter()).await;
    let (status, _, page) = save_step(
        &t,
        &admin,
        id,
        "w",
        &[
            ("waitKind", "reply"),
            ("waitValue", "3"),
            ("waitUnit", "days"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let (status, _, page) = t
        .get(&format!("/workflows/{id}/publish"), Some(&admin))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page.contains(
            "Wait changed from 1 hour to nothing; wait for a reply, at most changed from nothing to 3 days"
        ),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_off_still_says_something_when_the_last_person_finishes_before_the_page_loads() {
    let t = setup().await;
    let admin = t.person("admin");
    let id = t.live_workflow(waiter()).await;
    t.contact_at("ada@example.com", ADMIN, T0).await;
    t.drain(T0).await;
    let off = format!("/workflows/{id}/off");
    let (_, headers, _) = post(&t, &admin, &off, &[]).await;
    assert_eq!(headers["location"], format!("/workflows/{id}?panel=off"));
    // They finish before the page asked for arrives.
    t.drain(T0 + DAY_MS).await;
    let (_, _, page) = t
        .get(&format!("/workflows/{id}?panel=off"), Some(&admin))
        .await;
    // The panel's own form: a plain turn-off, with nothing confirmed.
    let plain = format!(
        "<div class=\"panel-foot\"><form method=\"post\" action=\"{off}\"><button class=\"btn btn-danger-solid\" type=\"submit\">Yes, turn off</button></form>"
    );
    assert!(
        page.contains("Nobody is partway through now.")
            && page.contains(&plain)
            && page.contains(">Keep on</a>"),
        "{page}"
    );
    // Someone who joins before the button is pressed is still asked about.
    t.contact_at("bea@example.com", ADMIN, T0 + DAY_MS).await;
    t.drain(T0 + DAY_MS).await;
    let (_, headers, _) = post(&t, &admin, &off, &[]).await;
    assert_eq!(headers["location"], format!("/workflows/{id}?panel=off"));
    t.drain(T0 + 3 * DAY_MS).await;
    let (status, headers, _) = post(&t, &admin, &off, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers["location"], format!("/workflows/{id}"));
    assert_eq!(
        t.sql_i64(&format!(
            "SELECT count(*) FROM workflows WHERE id = {id} AND state = 'off'"
        ))
        .await,
        1
    );
}

/// The seal the add buttons send, read from a page that has no step to hang them on.
pub async fn draft_seen_of(t: &T, id: i64) -> String {
    let path = format!("/workflows/{id}?panel=trigger");
    let fields = form_at(t, &t.person("admin"), &path, "value=\"contact_added\"").await;
    fields.into_iter().find(|f| f.0 == "seen").unwrap().1
}

// ---- The list and the Draft / Publish switch ------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_changed_and_off_read_apart_and_only_an_admin_switches() {
    let t = setup().await;
    let admin = t.person("admin");
    let waits = |days: i64| {
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "wait", "for": { "days": days }, "next": null } } })
    };
    let live = t.live_workflow(waits(1)).await;
    let changed = t.live_workflow(waits(1)).await;
    let off = t.live_workflow(waits(1)).await;
    let next = waits(2);
    t.db.call(move |c| {
        engine::save_draft(c, changed, None, &next, ADMIN, T0)?;
        Ok(())
    })
    .await
    .unwrap();
    for (id, name) in [(live, "Alpha"), (changed, "Bravo"), (off, "Charlie")] {
        t.sql(&format!(
            "UPDATE workflows SET name = '{name}' WHERE id = {id}"
        ))
        .await;
    }
    let answer = post(&t, &admin, &format!("/workflows/{off}/off"), &[]).await;
    assert_eq!(answer.0, StatusCode::SEE_OTHER, "{}", answer.2);
    let contact = t.contact_at("ada@example.com", ADMIN, T0).await;
    let (status, started) = t
        .api_post(
            &format!("/api/workflows/{live}/start"),
            &admin,
            json!({ "contactId": contact }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");

    let open = async |path: &str| t.get(path, Some(&admin)).await.2;
    let row = |page: &str, id: i64| {
        let at = page
            .find(&format!("href=\"/workflows/{id}\""))
            .unwrap_or_else(|| panic!("no row {id}: {page}"));
        page[at..at + page[at..].find("</tr>").unwrap()].to_owned()
    };
    let list = open("/workflows").await;
    let alpha = row(&list, live);
    assert!(alpha.contains(">Published<") && !alpha.contains("Unpublished changes"));
    assert!(
        alpha.contains("data-label=\"Total enrolled\">1</td>"),
        "{alpha}"
    );
    assert!(
        alpha.contains("data-label=\"Active enrolled\">1</td>"),
        "{alpha}"
    );
    let bravo = row(&list, changed);
    assert!(bravo.contains(">Published<") && bravo.contains(">Unpublished changes<"));
    assert!(
        bravo.contains("data-label=\"Total enrolled\">0</td>"),
        "{bravo}"
    );
    let charlie = row(&list, off);
    assert!(
        charlie.contains(">Draft<") && !charlie.contains("Published<"),
        "{charlie}"
    );

    let here = |page: &str, id: i64| page.contains(&format!("href=\"/workflows/{id}\""));
    let published = open("/workflows?show=published").await;
    assert!(here(&published, live) && here(&published, changed) && !here(&published, off));
    let drafts = open("/workflows?show=draft").await;
    assert!(!here(&drafts, live) && !here(&drafts, changed) && here(&drafts, off));
    let found = open("/workflows?q=brav").await;
    assert!(here(&found, changed) && !here(&found, live), "{found}");
    assert!(
        open("/workflows?q=nothing")
            .await
            .contains("No workflows match.")
    );

    let page = open(&format!("/workflows/{live}")).await;
    assert!(
        page.contains("class=\"flow-switch on\" type=\"submit\">Turn off<"),
        "{page}"
    );
    assert!(!page.contains("Unpublished changes"), "{page}");
    let page = open(&format!("/workflows/{changed}")).await;
    assert!(page.contains(">Unpublished changes<") && page.contains(">Publish changes</a>"));
    let page = open(&format!("/workflows/{off}")).await;
    assert!(
        page.contains("class=\"flow-switch\" type=\"submit\">Turn on<"),
        "{page}"
    );
    assert!(page.contains(">Draft</span>"), "{page}");

    for who in ["viewer", "member"] {
        let person = t.person(who);
        for id in [live, off] {
            let page = t.get(&format!("/workflows/{id}"), Some(&person)).await.2;
            assert!(!page.contains("flow-switch"), "{who}: {page}");
        }
        for path in [
            format!("/workflows/{live}/off"),
            format!("/workflows/{off}/on"),
        ] {
            let answer = post(&t, &person, &path, &[]).await;
            assert_eq!(answer.0, StatusCode::FORBIDDEN, "{who} {path}");
        }
    }
    let on = t
        .sql_i64("SELECT count(*) FROM workflows WHERE state = 'on'")
        .await;
    assert_eq!(on, 2);
}
