//! Stumbles from a second walk through the app: lines with no way to add a step on a phone, typed
//! words lost or told off too early, saves that said nothing, notices with no way to act on them
//! and panels the keyboard fell out of. What only a browser can show was walked in one.

use super::once::filled;
use super::*;

const NEW: &str = "/settings/forms";

async fn started(t: &T, workflow: i64) -> i64 {
    let contact = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    let (status, body) = t
        .api_post(
            &format!("/api/workflows/{workflow}/start"),
            &t.person("admin"),
            json!({ "contactId": contact }),
        )
        .await;
    assert!(status.is_success(), "{body}");
    t.drain(highwest::now_ms()).await;
    t.sql_i64("SELECT max(id) FROM runs").await
}

async fn seen(t: &T, role: &str, path: &str) -> String {
    let (status, _, page) = t.get(path, Some(&t.person(role))).await;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    page
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_form_is_numbered() {
    let t = setup().await;
    for _ in 0..3 {
        let body = filled(&t.page_of_admin(NEW).await, NEW, &[]);
        let (status, _, page) = t.submit("admin", NEW, &body).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    }
    assert_eq!(
        t.sql_text("SELECT group_concat(name, '|') FROM (SELECT name FROM forms ORDER BY id)")
            .await,
        "Website form|Website form 2|Website form 3"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_offers_a_step_on_every_line() {
    let t = setup().await;
    let id = t
        .live_workflow(json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": {
                "a": { "type": "if", "when": { "all": [{ "field": "email", "op": "set" }] }, "yes": "b", "no": null },
                "b": { "type": "add_note", "body": "Hello", "next": null } } }))
        .await;
    let list = |page: &str| {
        let at = page.find("<ol class=\"flow-list\"").unwrap();
        page[at..at + page[at..].find("</ol>").unwrap()].to_owned()
    };
    let rows = list(&seen(&t, "member", &format!("/workflows/{id}")).await);
    for line in [
        "before step 1",
        "after step 1, Yes",
        "after step 1, No",
        "after step 2",
    ] {
        assert!(
            rows.contains(&format!("aria-label=\"Add a step {line}\"")),
            "{line}: {rows}"
        );
    }
    // Those four, and the one that adds a trigger.
    assert_eq!(rows.matches("class=\"add-here\"").count(), 5, "{rows}");
    let viewer = list(&seen(&t, "viewer", &format!("/workflows/{id}")).await);
    assert!(!viewer.contains("add-here"), "{viewer}");
}

#[test]
fn typing_in_a_second_box_never_drops_the_first() {
    let js = include_str!("../../assets/canvas.js");
    assert!(js.contains("if (changed !== form) flush();"));
    // One being sent counts as unsent until it gets through.
    assert!(js.contains("changed = null;\n    unsent.add(form);"));
    // A redraw leaves alone whatever has not reached the server.
    assert!(js.contains("[document.activeElement, changed, ...unsent]"));
    assert!(js.contains("if (reload && !changed && !unsent.size) {"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_just_added_is_not_told_off_yet() {
    let t = setup().await;
    let member = t.person("member");
    let empty = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": null,
        "nodes": {} });
    let id =
        t.db.call(move |c| Ok(engine::create(c, "Test", &empty, ADMIN, T0)?.0))
            .await
            .unwrap();
    let add = format!("/workflows/{id}/add");
    let panel = seen(&t, "member", &format!("/workflows/{id}?after=&key=start")).await;
    let body = filled(&panel, &add, &[("type", "add_task")]);
    let (status, to, page) = t.submit("member", &add, &body).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert!(to.ends_with("&saved=1&added=1"), "{to}");
    let fresh = seen(&t, "member", &to).await;
    assert!(
        fresh.contains("class=\"flow-body has-panel just-added\""),
        "{fresh}"
    );

    // Saved with the box still empty, by hand: now it is said.
    let node = to.split("step=").nth(1).unwrap().split('&').next().unwrap();
    let (status, headers, page) = canvas::save_step(&t, &member, id, node, &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let saved = headers[header::LOCATION].to_str().unwrap().to_owned();
    assert!(!saved.contains("added"), "{saved}");
    assert!(!seen(&t, "member", &saved).await.contains("just-added"));
    // And once something is in it, the page stops treating it as new.
    canvas::save_step(&t, &member, id, node, &[("title", "Call back")]).await;
    assert!(!seen(&t, "member", &to).await.contains("just-added"));

    assert!(include_str!("../../assets/canvas.css").contains(".just-added :is("));
    assert!(include_str!("../../assets/canvas.js").contains("\"focusout\""));
}

async fn drafted(t: &T, def: Value) -> i64 {
    t.db.call(move |c| Ok(engine::create(c, "Test", &def, ADMIN, T0)?.0))
        .await
        .unwrap()
}

/// Presses "Add condition" in a panel's form and answers with where it goes.
async fn another_condition(t: &T, id: i64, trigger: bool) -> String {
    let pressed = [("cond", "add")];
    let (status, headers, page) = match trigger {
        true => canvas::save_trigger(t, &t.person("admin"), id, 0, &pressed).await,
        false => canvas::save_step(t, &t.person("admin"), id, "a", &pressed).await,
    };
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    headers[header::LOCATION].to_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_condition_just_picked_or_added_is_not_told_off_yet() {
    let t = setup().await;
    let id = drafted(
        &t,
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "if", "when": { "all": [{ "field": "tag", "op": "has", "value": "warm" }] },
                "yes": null, "no": null } } }),
    )
    .await;
    // The days of a reply are still empty when the field is switched to it: saved, not refused.
    let admin = t.person("admin");
    let picked = [("cond.0.field", "reply"), ("cond.0.valueText", "")];
    let (status, _, page) = canvas::save_step(&t, &admin, id, "a", &picked).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let step = format!("/workflows/{id}?step=a");
    let later = seen(&t, "admin", &step).await;
    assert!(later.contains("Finish the condition."), "{later}");
    assert!(!later.contains("0 days"), "{later}");
    assert!(later.contains("data-condition-field-select=\"\" data-reload=\"blank\""));

    let to = another_condition(&t, id, false).await;
    assert!(to.ends_with("&saved=1&added=cond.1"), "{to}");
    let added = seen(&t, "admin", &to).await;
    assert!(added.contains("just-added"), "{added}");
    // Only the new row is scrolled to.
    assert_eq!(added.matches("scroll-here").count(), 1, "{added}");
    let row = &added[added.find("scroll-here").unwrap()..];
    assert!(row.find("cond.1.field") < row.find("</select>"), "{row}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhooks_new_condition_and_next_field_are_scrolled_to() {
    let t = setup().await;
    let id = drafted(
        &t,
        json!({ "v": 2, "triggers": [{ "type": "webhook", "email": "/email",
                "save": [{ "name": "city", "path": "/city" }] }],
            "start": "a", "nodes": { "a": { "type": "stop" } } }),
    )
    .await;
    let example = vec![(
        "example".to_owned(),
        json!({ "city": "Oslo", "email": "a@example.com", "plan": "Pro" }).to_string(),
    )];
    let to = format!("/workflows/{id}/example");
    let (status, _, page) = canvas::post(&t, &t.person("admin"), &to, &example).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");

    let open = |page: &str| {
        let at = page.find("Fields in the post, 1 of 20").expect("the list");
        page[..at].ends_with("<details class=\"web-answer\" open><summary>")
    };
    let trigger = format!("/workflows/{id}?trigger=0");
    assert!(!open(&seen(&t, "admin", &trigger).await));
    // canvas.js reloads with added=2 after a tick: the list is still there for the next one.
    let ticked = seen(&t, "admin", &format!("{trigger}&added=2")).await;
    assert!(open(&ticked), "{ticked}");
    assert!(
        ticked.contains("<div class=\"web-pick scroll-here\">"),
        "{ticked}"
    );

    let added = another_condition(&t, id, true).await;
    let page = seen(&t, "admin", &added).await;
    assert!(
        page.contains(
            "<div class=\"condition-row scroll-here\"><select class=\"select\" name=\"cond.0.name\""
        ),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_switched_to_a_reply_starts_at_a_day() {
    let t = setup().await;
    let admin = t.person("admin");
    for (was, kind, now) in [
        (
            json!({ "minutes": 5 }),
            "reply",
            ("reply", json!({ "days": 1 })),
        ),
        (
            json!({ "minutes": 5 }),
            "event",
            ("limit", json!({ "days": 1 })),
        ),
        // One that a person set is kept.
        (
            json!({ "hours": 5 }),
            "reply",
            ("reply", json!({ "hours": 5 })),
        ),
    ] {
        let id = drafted(
            &t,
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
                "nodes": { "a": { "type": "wait", "for": was, "next": null } } }),
        )
        .await;
        canvas::save_step(&t, &admin, id, "a", &[("waitKind", kind)]).await;
        let (_, view) = t.api_get(&format!("/api/workflows/{id}"), &admin).await;
        assert_eq!(view["draft"]["nodes"]["a"][now.0], now.1, "{view}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_says_what_settings_is_missing_before_it_goes_wrong() {
    let t = setup().await;
    let id = drafted(
        &t,
        json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
            "a": { "type": "send_email", "subject": "Thanks from {business_name}",
                "body": "Tell us how we did: {review_link}", "next": null } } }),
    )
    .await;
    let name = "{business_name} is empty until your business name is in Settings.";
    let link = "This message is skipped until your review link is in Settings.";
    let step = format!("/workflows/{id}?step=a");
    let publish = format!("/workflows/{id}/publish");
    for path in [&step, &publish] {
        let page = seen(&t, "admin", path).await;
        for words in [name, link] {
            assert!(
                page.contains(&format!("<a href=\"/settings\">{words}</a>")),
                "{path}: {page}"
            );
        }
    }
    t.db.call(|c| {
        c.execute_batch(
            "INSERT OR REPLACE INTO settings (key, value) VALUES
             ('business_name', 'Corner Shop'), ('review_link', 'https://r.example/me')",
        )
    })
    .await
    .unwrap();
    for path in [&step, &publish] {
        let page = seen(&t, "admin", path).await;
        assert!(
            !page.contains(name) && !page.contains(link),
            "{path}: {page}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publishing_says_who_it_stops_for_and_that_it_is_still_off() {
    let t = setup().await;
    let admin = t.person("admin");
    let wait = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
        "nodes": { "a": { "type": "wait", "for": { "days": 2 }, "next": null } } });
    let id = t.live_workflow(wait.clone()).await;
    started(&t, id).await;
    let mut changed = wait;
    changed["nodes"]["a"] =
        json!({ "type": "wait", "reply": { "days": 2 }, "replied": null, "next": null });
    canvas::store_draft(&t, id, &changed).await;
    let publish = format!("/workflows/{id}/publish");
    let page = seen(&t, "admin", &publish).await;
    assert!(
        page.contains(
            "It stops for anyone who replies, except a reply that a step is waiting for. "
        ),
        "{page}"
    );
    assert!(
        page.contains("1 person is partway through and finishes on the version they started."),
        "{page}"
    );

    let done = format!("/workflows/{id}?published=1");
    let on = seen(&t, "admin", &done).await;
    assert!(on.contains("role=\"status\">Published.</p>"), "{on}");
    let form = vec![("confirm".to_owned(), "yes".to_owned())];
    canvas::post(&t, &admin, &format!("/workflows/{id}/off"), &form).await;
    let off = seen(&t, "admin", &done).await;
    assert!(off.contains("Published, but still off."), "{off}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runs_list_says_a_message_was_not_sent() {
    let t = setup().await;
    let def = json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a", "nodes": {
        "a": { "type": "add_tag", "tag": "warm", "next": "b" },
        "b": { "type": "add_tag", "tag": "warm", "next": "c" },
        "c": { "type": "send_text", "body": "Hello", "next": null } } });
    // Published while texts were connected, and since then they have no phone.
    let id = t
        .db
        .call(move |c| {
            let (id, _) = engine::create(c, "Test", &def, ADMIN, T0)?;
            c.execute(
                "INSERT INTO workflow_versions (workflow_id, number, definition, published_by, published_at)
                 VALUES (?1, 1, ?2, ?3, ?4)",
                rusqlite::params![id, def.to_string(), ADMIN, T0],
            )?;
            c.execute(
                "UPDATE workflows SET live_version_id = last_insert_rowid(), state = 'on' WHERE id = ?1",
                [id],
            )?;
            Ok(id)
        })
        .await
        .unwrap();
    started(&t, id).await;
    let page = seen(&t, "member", &format!("/workflows/{id}/runs")).await;
    // The second tag was skipped too, but nobody was waiting for that.
    assert!(page.contains(">1 message not sent</span>"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_reaches_a_stop_step_just_finished() {
    let t = setup().await;
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    let run = started(&t, id).await;
    assert_eq!(
        t.sql_text("SELECT end_reason FROM runs").await,
        "stopped by a step"
    );
    for path in [format!("/workflows/{id}/runs"), format!("/runs/{run}")] {
        let page = seen(&t, "member", &path).await;
        assert!(page.contains("Finished"), "{page}");
        assert!(!page.contains("Stopped by a step"), "{page}");
        assert!(!page.contains("run-reason"), "{page}");
        assert!(!page.contains("not sent"), "{page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_task_with_no_due_date_is_due_today() {
    let t = setup().await;
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "add_task", "title": "Ring them back", "next": null } } }),
        )
        .await;
    started(&t, id).await;
    assert_eq!(
        t.sql_i64("SELECT count(*) FROM tasks WHERE due_date = date('now')")
            .await,
        1
    );
    let today = seen(&t, "member", "/today").await;
    assert!(today.contains("Ring them back"), "{today}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publish_address_refuses_with_a_page() {
    let t = setup().await;
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": { "a": { "type": "stop" } } }),
        )
        .await;
    let path = format!("/workflows/{id}/publish");
    for role in ["member", "viewer"] {
        let tok = t.person(role);
        let got = t.get(&path, Some(&tok)).await;
        let posted = t
            .post_form(&path, &tok, Some(ISS), Some("same-origin"), "seen=x")
            .await;
        for (status, headers, page) in [got, posted] {
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(
                headers[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            assert!(page.contains("Only an admin can publish"), "{page}");
            assert!(page.contains("Back to Automation"), "{page}");
            assert!(!page.contains("not_allowed"), "{page}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_trigger_shows_what_it_was_and_is() {
    let t = setup().await;
    let stop = json!({ "a": { "type": "stop" } });
    let id = t
        .live_workflow(
            json!({ "v": 1, "triggers": [{ "type": "started_by_hand" }], "start": "a",
            "nodes": stop }),
        )
        .await;
    let draft = json!({ "v": 1, "triggers": [{ "type": "tag_added", "tag": "vip" }], "start": "a",
        "nodes": stop });
    t.db.call(move |c| engine::save_draft(c, id, None, &draft, ADMIN, T0))
        .await
        .unwrap();
    let page = seen(&t, "admin", &format!("/workflows/{id}/publish")).await;
    assert!(
        page.contains("Starts on Tag added (Tag vip), was Started by hand (One contact at a time)"),
        "{page}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_way_that_only_needs_connecting_says_so_and_leads_there() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.texts_row().await;
    let admin = t.thread("admin", ada).await;
    assert!(admin.contains("Email isn't connected."), "{admin}");
    assert!(admin.contains("href=\"/settings/email\">Connect email</a>"));
    assert!(!admin.contains("This contact has no phone number."));
    let member = t.thread("member", ada).await;
    assert!(
        member.contains("Email isn't connected. An admin can connect it in Settings."),
        "{member}"
    );
    assert!(!member.contains("href=\"/settings/email\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_consent_leads_to_the_box_that_records_it() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.sql(&format!(
        "UPDATE contacts SET email = NULL, phone = '+14155550123' WHERE id = {ada}"
    ))
    .await;
    t.texts_row().await;
    let link =
        format!("href=\"/contacts/{ada}?compose=consent&amp;back=thread\">Change consent</a>");
    let thread = t.thread("member", ada).await;
    assert!(thread.contains(&link), "{thread}");
    // The contact page has no Text card to link from: the Texts card there changes it.
    let contact = seen(&t, "member", &format!("/contacts/{ada}")).await;
    assert!(!contact.contains("<summary>Text</summary>"), "{contact}");
    assert!(
        contact.contains("<details class=\"reveal\"><summary class=\"btn btn-sm\">Change consent")
    );
    let open = seen(&t, "member", &format!("/contacts/{ada}?compose=consent")).await;
    assert!(open.contains("<details class=\"reveal\" open>"), "{open}");
    assert!(open.contains("id=\"consent\" name=\"consent\" autofocus"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_a_form_says_saved() {
    let t = setup().await;
    let body = filled(&t.page_of_admin(NEW).await, NEW, &[]);
    let (_, to, _) = t.submit("admin", NEW, &body).await;
    assert!(!t.page_of_admin(&to).await.contains("Saved."));
    let (status, next, page) = t
        .submit("admin", &to, "name=Quote&field_email=required&enabled=yes")
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(next, format!("{}?saved=1", to.trim_end_matches("?new")));
    assert!(
        t.page_of_admin(&next)
            .await
            .contains("<p class=\"notice\" role=\"status\">Saved.</p>")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connecting_email_or_texts_says_saved() {
    let said = "<p class=\"notice\" role=\"status\">Saved.</p>";
    let (t, _fake) = setup_email().await;
    let (status, h, page) = t.email_post("/settings/email", "admin", MAILGUN_FORM).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(h[header::LOCATION], "/settings/email?saved=1");
    assert!(
        t.page_of_admin("/settings/email?saved=1")
            .await
            .contains(said)
    );
    assert!(!t.page_of_admin("/settings/email").await.contains(said));

    let (t, _fake) = texts::text_parts(Some(TEST_SECRET)).await;
    let (status, h, page) = t
        .email_post("/settings/texts", "admin", texts::TWILIO_FORM)
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(h[header::LOCATION], "/settings/texts?saved=1");
    assert!(
        t.page_of_admin("/settings/texts?saved=1")
            .await
            .contains(said)
    );
    assert!(!t.page_of_admin("/settings/texts").await.contains(said));
}

#[test]
fn back_does_not_bring_a_refusal_back() {
    let js = include_str!("../../assets/hw.js");
    assert!(js.contains("if (window.hwWritten) location.replace(to);"));
    assert!(js.contains("window.hwWritten = true;"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_delete_box_does_not_look_filled_in() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    let page = seen(&t, "admin", &format!("/contacts/{ada}/delete")).await;
    assert!(
        page.contains("Type the contact's name: <strong>Ada</strong>"),
        "{page}"
    );
    assert!(!page.contains("placeholder=\"Ada\""), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_panel_can_hold_the_keyboard() {
    let t = setup().await;
    let ada = t
        .contact_at("ada@example.com", ADMIN, highwest::now_ms())
        .await;
    t.sql(&format!(
        "INSERT INTO deals (contact_id, title, value_cents, currency, stage_id, position, created_at, updated_at)
         VALUES ({ada}, 'Cake', 100, 'USD', (SELECT min(id) FROM stages), 1, 1, 1)"
    ))
    .await;
    let deal = seen(&t, "member", "/pipeline/deals/1").await;
    let block = seen(&t, "member", "/calendar/block").await;
    for page in [deal, block] {
        let at = page.find("<aside class=\"deal-sheet").unwrap();
        let sheet = &page[at..];
        let open = &sheet[..sheet.find('>').unwrap()];
        assert!(open.contains("tabindex=\"-1\" autofocus"), "{open}");
        assert!(
            sheet.contains("aria-label=\"Close\" data-close=\"\""),
            "{sheet}"
        );
    }
    let js = include_str!("../../assets/hw.js");
    for needed in [
        "\".deal-sheet, .panel\"",
        "if (sheet && !sheet.querySelector(\":focus\")) (sheet.querySelector(\".condition-row.scroll-here select\") ?? sheet).focus();",
        // Escape never closes over any changed box in the panel or a composition; autosaving forms still close.
        "if (event.key === \"Escape\" && !event.isComposing && ![...(sheet?.querySelectorAll(\"input, select, textarea\") || [event.target])].some(lost)) close?.click();",
        "!box.form?.matches(\"[data-autosave]\")",
        "box.selectedIndex !== Math.max(0, [...box.options].findIndex((o) => o.defaultSelected))",
        "\"defaultValue\" in box && (/ck|di/.test(box.type) ? box.checked !== box.defaultChecked : box.value !== box.defaultValue)",
        "if (event.key !== \"Tab\" || !sheet || getComputedStyle(sheet).position !== \"fixed\") return;",
        // Reload and Back must not say "Saved." again.
        "if (location.search.includes(\"saved=\")) history.replaceState(null, \"\", place(location.href) + location.hash);",
        "hwStore.set(\"hw-back\", place(location.href))",
        "if (link && !sheet?.contains(link)) hwStore.set(\"hw-open\", place(link.getAttribute(\"href\")));",
        // A panel that has moved within itself, like a test with a contact picked, falls back to
        // the link that opened it.
        "(link(from) || link(hwStore.get(\"hw-open\")))?.focus();",
    ] {
        assert!(js.contains(needed), "{needed}");
    }
    // One handler for every panel: the editor's own is gone.
    assert!(!include_str!("../../assets/canvas.js").contains("Escape"));
}
