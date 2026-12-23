//! Custom fields on contacts: what an admin defines in Settings, and each contact's values.

use crate::db;
use crate::web::{clean, clean_note};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// Fields in all, archived ones too.
pub const MAX: usize = 100;
pub const NAME_MAX: usize = 60;
pub const OPTIONS_MAX: usize = 100;
const KEY_MAX: usize = 40;
pub const SHORT: usize = 200;
pub const LONG: usize = 5_000;
/// What a form input, a stored answer and a merge field put before the key.
pub const PREFIX: &str = "field.";
/// What comes before a saved business value's name in a template.
pub const BUSINESS: &str = "business.";

pub const KINDS: [(&str, &str); 6] = [
    ("text", "Short text"),
    ("long", "Long text"),
    ("number", "Number"),
    ("date", "Date"),
    ("choice", "Choice"),
    ("yesno", "Yes or no"),
];

pub const UNSAFE_NOTE: &str = "What came from a form, a webhook, an import or an agent goes into a message as one line of up to 60 characters, and not at all if it holds a link.";

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub kind: String,
    pub options: Vec<String>,
    pub archived: bool,
}

pub fn kind_name(kind: &str) -> &'static str {
    KINDS.iter().find(|(k, _)| *k == kind).map_or("", |k| k.1)
}

impl Field {
    /// The name of its input, and of its answer in a form.
    pub fn input(&self) -> String {
        format!("{PREFIX}{}", self.key)
    }

    /// What a list offers: each value and how it reads.
    pub fn choices(&self) -> Vec<(&str, &str)> {
        if self.kind == "yesno" {
            return vec![("yes", "Yes"), ("no", "No")];
        }
        self.options
            .iter()
            .map(|o| (o.as_str(), o.as_str()))
            .collect()
    }

    /// A saved value as a person reads it.
    pub fn shown(&self, value: &str) -> String {
        let choice = self
            .choices()
            .iter()
            .find(|(v, _)| *v == value)
            .map(|c| c.1.to_owned());
        choice
            .or_else(|| {
                let date = crate::time::date_from_input(value).ok()?;
                (self.kind == "date").then(|| date.strftime("%-d %b %Y").to_string())
            })
            .unwrap_or_else(|| value.to_owned())
    }

    /// A value as the field keeps it, or why it can't hold it. Empty stays empty.
    pub fn read(&self, raw: &str) -> Result<String, &'static str> {
        if self.kind == "long" {
            let v = clean_note(raw);
            return if v.chars().count() > LONG {
                Err("Keep it to 5,000 characters or fewer.")
            } else {
                Ok(v)
            };
        }
        let v = clean(raw);
        if v.is_empty() {
            return Ok(v);
        }
        if v.chars().count() > SHORT {
            return Err("Keep it to 200 characters or fewer.");
        }
        match self.kind.as_str() {
            "number" => number(&v).ok_or("Use a number, like 1200 or 9.5."),
            "date" => crate::time::date_from_input(&v)
                .map(|_| v)
                .map_err(|_| "Use a date like 2026-12-31."),
            "choice" => {
                let lower = v.to_lowercase();
                self.options
                    .iter()
                    .find(|o| o.to_lowercase() == lower)
                    .cloned()
                    .ok_or("Pick one of the field's choices.")
            }
            "yesno" => match v.to_lowercase().as_str() {
                "yes" | "y" | "true" | "1" => Ok("yes".into()),
                "no" | "n" | "false" | "0" => Ok("no".into()),
                _ => Err("Use yes or no."),
            },
            _ => Ok(v),
        }
    }
}

/// Lower-case "true" and "false" as the yes and no they are kept as; anything else as it is.
pub(crate) fn yes_or_no(v: &str) -> &str {
    match v {
        "true" => "yes",
        "false" => "no",
        v => v,
    }
}

/// Plain digits, a sign and a point; commas only where they group thousands.
fn number(v: &str) -> Option<String> {
    let (sign, rest) = match v.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", v),
    };
    let (whole, part) = match rest.split_once('.') {
        Some((whole, part)) => (whole, Some(part)),
        None => (rest, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut groups = whole.split(',');
    let first = groups.next()?;
    let grouped = whole.contains(',');
    let ok = digits(first)
        && (!grouped || first.len() <= 3)
        && groups.all(|g| g.len() == 3 && digits(g))
        && part.is_none_or(digits);
    ok.then(|| {
        let whole = whole.replace(',', "");
        match part {
            Some(part) => format!("{sign}{whole}.{part}"),
            None => format!("{sign}{whole}"),
        }
    })
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Field> {
    let options: String = r.get(4)?;
    Ok(Field {
        id: r.get(0)?,
        key: r.get(1)?,
        name: r.get(2)?,
        kind: r.get(3)?,
        options: serde_json::from_str(&options).unwrap_or_default(),
        archived: r.get(5)?,
    })
}

/// Every field, oldest first, archived ones too.
pub fn all(c: &Connection) -> rusqlite::Result<Vec<Field>> {
    c.prepare_cached(
        "SELECT id, key, name, kind, options, archived_at IS NOT NULL FROM custom_fields ORDER BY id",
    )?
    .query_map([], row)?
    .collect()
}

pub fn active(c: &Connection) -> rusqlite::Result<Vec<Field>> {
    let mut fields = all(c)?;
    fields.retain(|f| !f.archived);
    Ok(fields)
}

/// The field in use with this key.
pub fn by_key(c: &Connection, key: &str) -> rusqlite::Result<Option<Field>> {
    Ok(active(c)?.into_iter().find(|f| f.key == key))
}

/// The field a file's column names, by its name or its key.
pub fn named<'a>(fields: &'a [Field], header: &str) -> Option<&'a Field> {
    let header = clean(header).to_lowercase();
    fields
        .iter()
        .find(|f| f.name.to_lowercase() == header)
        .or_else(|| fields.iter().find(|f| f.key == header))
}

fn slug(name: &str) -> String {
    let words: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    let key = words.split_whitespace().collect::<Vec<_>>().join("_");
    let key = key[..key.len().min(KEY_MAX - 4)].trim_end_matches('_');
    if key.is_empty() { "field" } else { key }.to_owned()
}

fn name_problem(fields: &[Field], id: Option<i64>, name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    let taken = fields
        .iter()
        .find(|f| Some(f.id) != id && f.name.to_lowercase() == lower);
    if name.is_empty() {
        Some("Give the field a name.")
    } else if name.chars().count() > NAME_MAX {
        Some("Name the field in 60 characters or fewer.")
    } else if crate::import_export::own_column(name) {
        Some("Contacts already have a field like that. Pick another name.")
    } else if taken.is_some_and(|f| f.archived) {
        Some("An archived field has that name. Bring it back, or pick another name.")
    } else if taken.is_some() {
        Some("Another field has that name.")
    } else {
        None
    }
}

/// The choices typed one a line.
fn options_of(kind: &str, typed: &str) -> Result<Vec<String>, &'static str> {
    if kind != "choice" {
        return Ok(Vec::new());
    }
    let mut out: Vec<String> = Vec::new();
    for option in typed.lines().map(clean).filter(|o| !o.is_empty()) {
        if option.chars().count() > SHORT {
            return Err("Keep each choice to 200 characters or fewer.");
        }
        if !out
            .iter()
            .any(|o| o.to_lowercase() == option.to_lowercase())
        {
            out.push(option);
        }
    }
    if out.is_empty() {
        Err("Write the choices, one on each line.")
    } else if out.len() > OPTIONS_MAX {
        Err("Keep it to 100 choices or fewer.")
    } else {
        Ok(out)
    }
}

/// Adds a field, or says why not.
pub fn create(
    c: &Connection,
    name: &str,
    kind: &str,
    options: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<Field, &'static str>> {
    let name = clean(name);
    let fields = all(c)?;
    if fields.len() >= MAX {
        return Ok(Err(
            "There is room for 100 fields, archived ones too. Rename one you no longer use.",
        ));
    }
    if !KINDS.iter().any(|(k, _)| *k == kind) {
        return Ok(Err("Pick what the field holds."));
    }
    if let Some(problem) = name_problem(&fields, None, &name) {
        return Ok(Err(problem));
    }
    let options = match options_of(kind, options) {
        Ok(options) => options,
        Err(problem) => return Ok(Err(problem)),
    };
    let base = slug(&name);
    let key = std::iter::once(base.clone())
        .chain((2..).map(|n: u32| format!("{base}_{n}")))
        .find(|key| fields.iter().all(|f| f.key != *key))
        .unwrap_or_default();
    let tx = db::unit(c)?;
    c.execute(
        "INSERT INTO custom_fields (key, name, kind, options, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![key, name, kind, Value::from(options.clone()).to_string(), now],
    )?;
    let id = c.last_insert_rowid();
    db::activity(c, actor, "added a field", "settings", &name, now)?;
    tx.commit()?;
    Ok(Ok(Field {
        id,
        key,
        name,
        kind: kind.to_owned(),
        options,
        archived: false,
    }))
}

/// Renames a field and, for a choice, sets what it offers. Values already saved stay as they are.
pub fn save(
    c: &Connection,
    id: i64,
    name: &str,
    options: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<Result<(), &'static str>> {
    let name = clean(name);
    let fields = all(c)?;
    let Some(field) = fields.iter().find(|f| f.id == id) else {
        return Ok(Err("This field doesn't exist."));
    };
    if let Some(problem) = name_problem(&fields, Some(id), &name) {
        return Ok(Err(problem));
    }
    let options = match options_of(&field.kind, options) {
        Ok(options) => options,
        Err(problem) => return Ok(Err(problem)),
    };
    let tx = db::unit(c)?;
    c.execute(
        "UPDATE custom_fields SET name = ?1, options = ?2 WHERE id = ?3",
        params![name, Value::from(options).to_string(), id],
    )?;
    db::activity(c, actor, "edited a field", "settings", &name, now)?;
    tx.commit()?;
    Ok(Ok(()))
}

pub fn archive(c: &Connection, id: i64, away: bool, actor: &str, now: i64) -> rusqlite::Result<()> {
    let tx = db::unit(c)?;
    let name: Option<String> = c
        .query_row(
            "UPDATE custom_fields SET archived_at = CASE WHEN ?1 THEN ?2 END
             WHERE id = ?3 AND (archived_at IS NULL) = ?1 RETURNING name",
            params![away, now, id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(name) = name {
        let action = if away {
            "archived a field"
        } else {
            "restored a field"
        };
        db::activity(c, actor, action, "settings", &name, now)?;
    }
    tx.commit()
}

// ---- Values ---------------------------------------------------------------------------------

/// A contact's values by field.
pub fn values(c: &Connection, contact: i64) -> rusqlite::Result<HashMap<i64, String>> {
    c.prepare_cached("SELECT field_id, value FROM contact_fields WHERE contact_id = ?1")?
        .query_map([contact], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

/// The fields in use and what the contact has in each, empty where nothing.
pub fn on_contact(c: &Connection, contact: i64) -> rusqlite::Result<Vec<(Field, String)>> {
    let mut values = values(c, contact)?;
    Ok(active(c)?
        .into_iter()
        .map(|f| {
            let v = values.remove(&f.id).unwrap_or_default();
            (f, v)
        })
        .collect())
}

/// Whether what this actor writes may keep links and line breaks in a message: a signed-in
/// person, or a key an admin made by hand. Anyone else may be passing on a stranger's words: a
/// form, a webhook, an import, and an agent, whether relayed or connected with a key of its own.
pub fn trusted(c: &Connection, actor: &str) -> rusqlite::Result<bool> {
    if actor.starts_with("person:") {
        return Ok(true);
    }
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM api_keys WHERE 'agent:' || id || ':' = ?1
           AND for_agent IS NULL AND oauth_client IS NULL)",
        [actor],
        |r| r.get(0),
    )
}

fn write(
    c: &Connection,
    contact: i64,
    field: i64,
    value: &str,
    trusted: bool,
) -> rusqlite::Result<()> {
    if value.is_empty() {
        c.execute(
            "DELETE FROM contact_fields WHERE contact_id = ?1 AND field_id = ?2",
            params![contact, field],
        )?;
    } else {
        c.execute(
            "INSERT INTO contact_fields (contact_id, field_id, value, trusted) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (contact_id, field_id) DO UPDATE SET value = excluded.value, trusted = excluded.trusted",
            params![contact, field, value, trusted],
        )?;
    }
    Ok(())
}

/// Sets values already read by `Field::read`, with a line on the timeline. What a person did not
/// change by hand keeps the value it replaced, for a person to put back. False when nothing changed.
pub fn set(
    c: &Connection,
    contact: i64,
    new: &[(Field, String)],
    actor: &str,
    trusted: bool,
    now: i64,
) -> rusqlite::Result<bool> {
    let tx = db::unit(c)?;
    let old = values(c, contact)?;
    let object = format!("contact:{contact}");
    let mut names: Vec<&str> = Vec::new();
    let mut changed = false;
    for (field, value) in new {
        let was = old.get(&field.id).map_or("", String::as_str);
        if was == value {
            continue;
        }
        write(c, contact, field.id, value, trusted)?;
        changed = true;
        if actor.starts_with("person:") || (was.is_empty() && !actor.starts_with("agent:")) {
            names.push(&field.name);
            continue;
        }
        let from = if was.is_empty() { "(empty)" } else { was };
        let line = format!("{}: {from} → {value}", field.name);
        db::activity(c, actor, "edited contact", &object, &line, now)?;
        // The line holds 1,024 characters: a longer old value would be lost with it.
        if field.name.chars().count() + was.chars().count() + 2 > 1024 {
            let note = format!("{} before it changed:\n{was}", field.name);
            db::add_note_in(c, contact, &note, actor, now)?;
        }
    }
    if !names.is_empty() {
        db::activity(c, actor, "edited contact", &object, &names.join(", "), now)?;
    }
    if changed {
        c.execute(
            "UPDATE contacts SET updated_at = ?1 WHERE id = ?2",
            params![now, contact],
        )?;
    }
    tx.commit()?;
    Ok(changed)
}

/// Saves a stranger's answers where the contact has nothing yet; the names of the fields filled.
/// Never overwrites. The caller says so on the timeline.
pub fn fill(
    c: &Connection,
    contact: i64,
    answers: &[(Field, String)],
) -> rusqlite::Result<Vec<String>> {
    let old = values(c, contact)?;
    let mut filled = Vec::new();
    for (field, value) in answers {
        if !value.is_empty() && !old.contains_key(&field.id) {
            write(c, contact, field.id, value, false)?;
            filled.push(field.name.clone());
        }
    }
    Ok(filled)
}

/// The day a date field keeps of a full timestamp, as it was written; anything else unchanged.
pub fn day_of<'a>(field: &Field, value: &'a str) -> &'a str {
    let v = value.trim();
    let stamp = field.kind == "date"
        && (v.parse::<jiff::Timestamp>().is_ok() || v.parse::<jiff::civil::DateTime>().is_ok());
    if stamp {
        v.get(..10).unwrap_or(v)
    } else {
        value
    }
}

/// Every field as a merge value, by its name in a template, and the saved business values.
/// Archived fields are here too, so a message written with one never shows its braces to a
/// customer.
pub fn merged(c: &Connection, contact: i64) -> rusqlite::Result<Vec<(String, String)>> {
    let business = crate::send::business_values(c)?;
    let mut out: Vec<(String, String)> = c
        .prepare_cached(
            "SELECT f.key, coalesce(v.value, ''), coalesce(v.trusted, 0) FROM custom_fields f
         LEFT JOIN contact_fields v ON v.field_id = f.id AND v.contact_id = ?1",
        )?
        .query_map([contact], |r| {
            let (key, value): (String, String) = (r.get(0)?, r.get(1)?);
            let value = if r.get(2)? {
                value
            } else {
                crate::send::merge_value(&value)
            };
            Ok((format!("{PREFIX}{key}"), value))
        })?
        .collect::<rusqlite::Result<_>>()?;
    out.extend(
        business
            .into_iter()
            .map(|(name, value)| (format!("{BUSINESS}{name}"), value)),
    );
    Ok(out)
}

/// Whether a template names a custom field or a saved business value.
pub fn names_any(text: &str) -> bool {
    text.contains("{field.") || text.contains("{business.")
}

/// The names a template may use for the fields in use and the saved business values, read only
/// when a text names any.
pub fn usable(c: &Connection, texts: &[&str]) -> rusqlite::Result<Vec<String>> {
    if !texts.iter().any(|t| names_any(t)) {
        return Ok(Vec::new());
    }
    let business = crate::send::business_values(c)?;
    Ok(active(c)?
        .iter()
        .map(Field::input)
        .chain(business.iter().map(|(name, _)| format!("{BUSINESS}{name}")))
        .collect())
}

/// Whether a template names a custom field that isn't there or is archived, or a business value
/// that isn't in Settings.
pub fn unknown(c: &Connection, texts: &[&str]) -> rusqlite::Result<bool> {
    let usable = usable(c, texts)?;
    Ok(texts.iter().any(|t| {
        names_any(&crate::webstep::filled(
            t,
            usable.iter().map(String::as_str),
        ))
    }))
}

/// Whether a condition on a contact's field holds: `is`, `not`, `one_of`, `contains`, `set` or
/// `unset`, as plain text.
pub fn holds(c: &Connection, contact: i64, cond: &Value) -> rusqlite::Result<bool> {
    let have: Option<(String, String)> = c
        .query_row(
            "SELECT v.value, f.kind FROM contact_fields v JOIN custom_fields f ON f.id = v.field_id
             WHERE v.contact_id = ?1 AND f.key = ?2",
            params![contact, cond["name"].as_str().unwrap_or("")],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let op = cond["op"].as_str().unwrap_or("");
    let Some((have, kind)) = have else {
        return Ok(matches!(op, "unset" | "not"));
    };
    let have = have.to_lowercase();
    let want = cond["value"].as_str().unwrap_or("").trim().to_lowercase();
    let same_number = |want: &str| {
        let (a, b) = (number(&have)?, number(want)?);
        Some(a.parse::<f64>().ok()? == b.parse::<f64>().ok()?)
    };
    let same = |want: &str| match kind.as_str() {
        "number" => have == want || same_number(want) == Some(true),
        "yesno" => have == yes_or_no(want),
        _ => have == want,
    };
    Ok(match op {
        "set" => true,
        "is" => same(&want),
        "not" => !same(&want),
        // shortcut: a choice with a comma in its own name can't be one of a list; quote it when asked.
        "one_of" => crate::engine::listed(&want).any(same),
        "contains" => !want.is_empty() && have.contains(&want),
        _ => false,
    })
}

// ---- Forms ----------------------------------------------------------------------------------

/// The custom fields a form shows, and whether each is required, from its `custom` column.
pub fn shown(c: &Connection, custom: &Map<String, Value>) -> rusqlite::Result<Vec<(Field, bool)>> {
    if custom.is_empty() {
        return Ok(Vec::new());
    }
    Ok(active(c)?
        .into_iter()
        .filter_map(|f| {
            let required = custom.get(&f.key)?.as_str()? == "required";
            Some((f, required))
        })
        .collect())
}

/// Values their fields hold, and by field name those they can't.
pub type Read = (Vec<(Field, String)>, Vec<(String, String)>);

/// The custom answers in a stored submission: those a contact can hold, and those it can't, each
/// under its field's name.
pub fn answered(c: &Connection, stored: &Map<String, Value>) -> rusqlite::Result<Read> {
    let (mut good, mut odd) = (Vec::new(), Vec::new());
    if !stored.keys().any(|k| k.starts_with(PREFIX)) {
        return Ok((good, odd));
    }
    for field in all(c)? {
        let Some(typed) = stored.get(&field.input()).and_then(Value::as_str) else {
            continue;
        };
        match field.read(typed) {
            Ok(value) => good.push((field, value)),
            Err(_) => odd.push((field.name, typed.to_owned())),
        }
    }
    Ok((good, odd))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(kind: &str) -> Field {
        Field {
            id: 1,
            key: "k".into(),
            name: "K".into(),
            kind: kind.into(),
            options: vec!["Small".into(), "Big one".into()],
            archived: false,
        }
    }

    #[test]
    fn each_kind_keeps_what_it_can_hold_and_refuses_the_rest() {
        for (kind, raw, kept) in [
            ("text", " a\nb ", Some("ab")),
            ("long", "a\r\nb\u{202e}", Some("a\nb")),
            ("number", "1,200.50", Some("1200.50")),
            ("number", "-3", Some("-3")),
            ("number", "1,2", None),
            ("number", "1.2.3", None),
            ("number", "1e5", None),
            ("number", "NaN", None),
            ("date", "2026-02-28", Some("2026-02-28")),
            ("date", "2026-02-30", None),
            ("date", "02/28/2026", None),
            ("choice", "BIG ONE", Some("Big one")),
            ("choice", "Medium", None),
            ("yesno", "TRUE", Some("yes")),
            ("yesno", "maybe", None),
            ("number", "  ", Some("")),
        ] {
            assert_eq!(
                field(kind).read(raw).ok().as_deref(),
                kept,
                "{kind} {raw:?}"
            );
        }
        assert!(field("text").read(&"x".repeat(SHORT + 1)).is_err());
        assert!(field("long").read(&"x".repeat(LONG)).is_ok());
        assert!(field("long").read(&"x".repeat(LONG + 1)).is_err());
    }

    #[test]
    fn a_key_is_made_from_the_name() {
        assert_eq!(slug("Alert subject"), "alert_subject");
        assert_eq!(slug("  T-shirt  size (US) "), "t_shirt_size_us");
        assert_eq!(slug("日本"), "field");
        assert!(slug(&"long name ".repeat(6)).len() <= KEY_MAX - 4);
    }
}
