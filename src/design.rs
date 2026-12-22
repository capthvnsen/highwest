//! Designed emails: a small markup an admin writes in a Send email step, the business's one look
//! from Settings, and the HTML and plain copy made from both.
//!
//! The markup is read from the admin's template first and values are filled into what it became,
//! so a contact's name, a field, a saved value or a reply can only ever be words. An address is
//! the admin's own, or a value an admin saved in Settings, or the booking's private link.

use crate::booking_mail::MANAGE;
use crate::db;
use crate::send;
use maud::{DOCTYPE, Markup, PreEscaped, html};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most bytes of HTML one email may have. Gmail hides what comes after 102 KB.
const HTML_MAX: usize = 100_000;
const ADDRESS_MAX: usize = 2_000;
pub const PREVIEW_MAX: usize = 200;
pub const FOOTER_MAX: usize = 200;
/// The accent of a business that chose none.
pub const COLOUR: &str = "#334155";
pub const TOO_BIG: &str = "This email is too big for an inbox to show whole. Make it shorter.";
const BAD_ADDRESS: &str =
    "Give each link, button and image a whole address that starts with https://.";
const BAD_VALUE: &str = "A link or button can only go to {review_link}, a saved business value, or {booking_link} by itself.";
const IMAGE_VALUE: &str = "Give each image its own https:// address, without a value in braces.";

/// The step's email is laid out, not plain.
pub fn is(n: &Value) -> bool {
    n["layout"] == "designed"
}

/// Words that look one way. `to` makes them a link.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Run {
    text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    bold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    italic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Block {
    Heading(Vec<Run>),
    Words(Vec<Run>),
    List(Vec<Vec<Run>>),
    Button { words: String, to: String },
    Image { words: String, src: String },
}

/// How every designed email of the business looks.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub business: String,
    pub logo: String,
    pub colour: String,
    pub footer: String,
}

/// A designed email with its values filled in, as a message keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Email {
    preview: String,
    look: Look,
    blocks: Vec<Block>,
}

pub fn look(c: &Connection) -> rusqlite::Result<Look> {
    let of = |key: &str| Ok::<_, rusqlite::Error>(db::setting(c, key)?.unwrap_or_default());
    Ok(Look {
        business: of("business_name")?,
        logo: of("email_logo")?,
        colour: of("email_colour")?,
        footer: of("email_footer")?,
    })
}

/// A web address a link, a button or an image may have.
pub fn address_ok(v: &str) -> bool {
    v.len() <= ADDRESS_MAX
        && send::web_address(v)
        && !v.contains(['"', '<', '>', '\\'])
        && !v.chars().any(crate::web::invisible)
}

pub fn colour_ok(v: &str) -> bool {
    v.len() == 7 && v.starts_with('#') && v[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

// ---- Reading the markup ---------------------------------------------------------------------

/// `[words](address)` at the start of `s`: the words, the address and how long it all is. None
/// where the address isn't meant as one, which then shows as typed.
fn link(s: &str) -> Option<(&str, String, usize)> {
    let (words, after) = s.strip_prefix('[')?.split_once("](")?;
    if words.contains(['[', ']', '\n']) {
        return None;
    }
    // An address may hold brackets of its own, in pairs.
    let mut depth = 0;
    let end = after.find(|c| {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        depth < 0
    })?;
    let to = after[..end].trim();
    let low = to.to_ascii_lowercase();
    if to.contains(char::is_whitespace)
        || !["https://", "http://", "www.", "{"]
            .iter()
            .any(|p| low.starts_with(p))
    {
        return None;
    }
    // A phone's keyboard writes `Https://`.
    let to = match low.strip_prefix("https://") {
        Some(_) => format!("https://{}", &to["https://".len()..]),
        None => to.to_owned(),
    };
    Some((words, to, 1 + words.len() + 2 + end + 1))
}

/// What is between `mark` at the start of `s` and the next one, as `**this**` or `*this*`.
fn wrapped<'a>(s: &'a str, mark: &str) -> Option<&'a str> {
    let inner = s.strip_prefix(mark)?;
    if inner.starts_with(char::is_whitespace) {
        return None;
    }
    let star = |i: usize| inner.as_bytes().get(i) == Some(&b'*');
    inner.match_indices(mark).map(|(i, _)| i).find_map(|i| {
        let fits = i > 0
            && !inner[..i].ends_with(char::is_whitespace)
            && !star(i + mark.len())
            && (mark == "**" || !star(i - 1));
        // `**a *b***` ends with the last two.
        let i = if mark == "**" && star(i + 2) && i > 0 {
            i + 1
        } else if fits {
            i
        } else {
            return None;
        };
        Some(&inner[..i])
    })
}

fn runs(s: &str, style: &Run, out: &mut Vec<Run>) {
    let (mut from, mut i) = (0, 0);
    let plain = |s: &str, out: &mut Vec<Run>| {
        if !s.is_empty() {
            out.push(Run {
                text: s.to_owned(),
                ..style.clone()
            });
        }
    };
    while let Some(at) = s[i..].find(['*', '[']) {
        i += at;
        let (rest, before) = (&s[i..], s[..i].chars().next_back());
        let mut new = style.clone();
        let found = if rest.starts_with("**") && !style.bold {
            new.bold = true;
            wrapped(rest, "**").map(|inner| (inner, inner.len() + 4))
        } else if rest.starts_with('*')
            && !rest.starts_with("**")
            && !style.italic
            // 2*3*4 is a sum.
            && !before.is_some_and(char::is_alphanumeric)
        {
            new.italic = true;
            wrapped(rest, "*").map(|inner| (inner, inner.len() + 2))
        } else if rest.starts_with('[') && style.to.is_none() && before != Some('!') {
            link(rest).map(|(words, to, len)| {
                new.to = Some(to);
                (words, len)
            })
        } else {
            None
        };
        match found {
            Some((inner, len)) => {
                plain(&s[from..i], out);
                if inner.is_empty() {
                    out.push(new);
                } else {
                    runs(inner, &new, out);
                }
                i += len;
                from = i;
            }
            // Past a pair whole, so its second star is not tried by itself.
            None => i += if rest.starts_with("**") { 2 } else { 1 },
        }
    }
    plain(&s[from..], out);
}

fn runs_of(s: &str) -> Vec<Run> {
    let mut out = Vec::new();
    runs(s, &Run::default(), &mut out);
    out
}

/// A button or an image, each alone on its line.
fn alone(line: &str) -> Option<Block> {
    fn whole(s: &str) -> Option<(&str, String, usize)> {
        link(s).filter(|(.., len)| *len == s.len())
    }
    if let Some(image) = line.strip_prefix('!') {
        let (words, src, _) = whole(image)?;
        return Some(Block::Image {
            words: words.to_owned(),
            src,
        });
    }
    let (words, to, _) = whole(line)?;
    let (kind, words) = words.split_once(':')?;
    kind.trim()
        .eq_ignore_ascii_case("button")
        .then(|| Block::Button {
            words: words.trim().to_owned(),
            to,
        })
}

fn parse(body: &str) -> Vec<Block> {
    fn flush(lines: &mut Vec<&str>, out: &mut Vec<Block>) {
        if !lines.is_empty() {
            out.push(Block::Words(runs_of(&lines.join("\n"))));
            lines.clear();
        }
    }
    let (mut out, mut lines) = (Vec::new(), Vec::new());
    for line in body.lines().map(str::trim) {
        let item = line.strip_prefix("- ");
        let block = alone(line).or_else(|| {
            line.strip_prefix("# ")
                .map(|h| Block::Heading(runs_of(h.trim())))
        });
        if line.is_empty() || item.is_some() || block.is_some() {
            flush(&mut lines, &mut out);
        } else {
            lines.push(line);
        }
        match (item, out.last_mut()) {
            (Some(item), Some(Block::List(items))) => items.push(runs_of(item.trim())),
            (Some(item), _) => out.push(Block::List(vec![runs_of(item.trim())])),
            _ => out.extend(block),
        }
    }
    flush(&mut lines, &mut out);
    out
}

/// What is wrong with the address of a link or button as an admin wrote it.
fn address_problem(to: &str) -> Option<&'static str> {
    if to == "{booking_link}" {
        return None;
    }
    let mut sample = to.to_owned();
    while let Some(i) = sample.find('{') {
        let Some(j) = sample[i..].find('}').map(|j| i + j) else {
            return Some(BAD_ADDRESS);
        };
        if !may_address(&sample[i + 1..j]) {
            return Some(BAD_VALUE);
        }
        sample.replace_range(i..=j, if i == 0 { "https://example.com" } else { "x" });
    }
    (!address_ok(&sample)).then_some(BAD_ADDRESS)
}

/// What is wrong with a designed email's markup, if anything.
pub fn problem(body: &str) -> Option<&'static str> {
    let blocks = parse(body);
    let in_runs = |runs: &[Run]| {
        runs.iter()
            .filter_map(|r| r.to.as_deref())
            .find_map(address_problem)
    };
    let bad = blocks.iter().find_map(|b| match b {
        Block::Heading(runs) | Block::Words(runs) => in_runs(runs),
        Block::List(items) => items.iter().find_map(|runs| in_runs(runs)),
        Block::Button { to, .. } => address_problem(to),
        Block::Image { src, .. } if src.contains('{') => Some(IMAGE_VALUE),
        Block::Image { src, .. } => (!address_ok(src)).then_some(BAD_ADDRESS),
    });
    let email = Email {
        preview: String::new(),
        look: Look::default(),
        blocks,
    };
    bad.or_else(|| email.too_big("").then_some(TOO_BIG))
}

// ---- Filling in -----------------------------------------------------------------------------

/// The values an address may hold: an admin wrote each in Settings.
fn may_address(name: &str) -> bool {
    name == "review_link" || name.starts_with(crate::fields::BUSINESS)
}

/// Values that show as a link when they are exactly an address. A custom field a stranger may
/// have written never is one: `merge_value` empties whatever looks like a link.
fn may_be_link(name: &str) -> bool {
    may_address(name) || name == "booking_place" || name.starts_with(crate::fields::PREFIX)
}

fn tidy(s: &str) -> String {
    s.replace("\r\n", "\n")
        .chars()
        .filter(|c| (*c == '\n' || !c.is_control()) && !crate::web::invisible(*c))
        .collect()
}

type Values<'a> = [(&'a str, String)];

/// Where a link goes: None when this contact's booking has no link of its own.
fn address(to: &str, values: &Values) -> Result<Option<String>, &'static str> {
    if to == "{booking_link}" {
        let theirs = values
            .iter()
            .any(|v| v.0 == "booking_link" && v.1 == MANAGE);
        return Ok(theirs.then(|| MANAGE.to_owned()));
    }
    let own: Vec<(&str, String)> = values
        .iter()
        .filter(|v| may_address(v.0))
        .cloned()
        .collect();
    let whole = send::render(to, &own);
    if address_ok(&whole) {
        Ok(Some(whole))
    } else {
        Err("A link's address doesn't start with https://")
    }
}

/// Words that were to be a link to a booking that has none: what to do instead goes after them.
fn unlinked(words: &str, values: &Values) -> String {
    match values.iter().find(|v| v.0 == "booking_link") {
        Some((_, instead)) if !instead.is_empty() => format!("{words}: {instead}"),
        _ => words.to_owned(),
    }
}

fn words_of(template: &str, values: &Values) -> String {
    tidy(&send::render(template, values)).trim().to_owned()
}

fn fill(runs: Vec<Run>, values: &Values) -> Result<Vec<Run>, &'static str> {
    let mut out = Vec::new();
    for run in runs {
        if let Some(to) = &run.to {
            let words = tidy(&send::render(&run.text, values));
            let to = address(to, values)?;
            out.push(Run {
                text: match &to {
                    Some(to) if words.trim().is_empty() => to.clone(),
                    Some(_) => words,
                    None => unlinked(&words, values),
                },
                to,
                ..run
            });
            continue;
        }
        send::pieces(&run.text, values, |name, text| {
            let to = match name {
                Some("booking_link") if text == MANAGE => Some(MANAGE.to_owned()),
                Some(name) if may_be_link(name) && address_ok(text) => Some(text.to_owned()),
                _ => None,
            };
            out.push(Run {
                text: tidy(text),
                to,
                ..run.clone()
            });
        });
    }
    out.retain(|r| !r.text.is_empty());
    if out.iter().all(|r| r.text.trim().is_empty()) {
        out.clear();
    }
    Ok(out)
}

/// The email for one contact, or why it can't be made. `values` are safe as words; which of them
/// may be an address is decided here, by name.
pub fn write(
    body: &str,
    preview: &str,
    values: &Values,
    look: Look,
) -> Result<Email, &'static str> {
    let mut blocks = Vec::new();
    for block in parse(body) {
        blocks.push(match block {
            Block::Heading(runs) => Block::Heading(fill(runs, values)?),
            Block::Words(runs) => Block::Words(fill(runs, values)?),
            Block::List(items) => {
                let mut kept = Vec::new();
                for item in items {
                    kept.push(fill(item, values)?);
                }
                kept.retain(|item| !item.is_empty());
                Block::List(kept)
            }
            Block::Button { words, to } => {
                let words = words_of(&words, values);
                match address(&to, values)? {
                    Some(to) => Block::Button {
                        words: if words.is_empty() { to.clone() } else { words },
                        to,
                    },
                    None => Block::Words(vec![Run {
                        text: unlinked(&words, values),
                        ..Run::default()
                    }]),
                }
            }
            Block::Image { words, src } => Block::Image {
                words: words_of(&words, values),
                src: address_ok(&src).then_some(src).ok_or(BAD_ADDRESS)?,
            },
        });
    }
    // What came out with nothing to say leaves no gap.
    blocks.retain(|b| match b {
        Block::Heading(runs) | Block::Words(runs) => !runs.is_empty(),
        Block::List(items) => !items.is_empty(),
        _ => true,
    });
    Ok(Email {
        preview: send::one_line(&send::render(preview, values), PREVIEW_MAX),
        look,
        blocks,
    })
}

// ---- Showing --------------------------------------------------------------------------------

/// The accent as red, green and blue shares of its light, for telling what reads on it.
fn light(colour: &str) -> f64 {
    let part = |i: usize| {
        let v = f64::from(u8::from_str_radix(&colour[i..i + 2], 16).unwrap_or(0)) / 255.0;
        if v <= 0.040_45 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * part(1) + 0.7152 * part(3) + 0.0722 * part(5)
}

fn lines(text: &str) -> Markup {
    html! { @for (i, line) in text.split('\n').enumerate() { @if i > 0 { br; } (line) } }
}

const FONT: &str =
    "font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;";
/// Dark mode and phones, where the mail app reads styles; what matters is inline as well.
const STYLE: &str = ":root{color-scheme:light dark;supported-color-schemes:light dark}\
@media (max-width:620px){.card{padding:28px 20px!important}.page{padding:12px 8px!important}}\
@media (prefers-color-scheme:dark){.page{background:#18181b!important}.card{background:#27272a!important}\
.ink{color:#f4f4f5!important}.soft{color:#a1a1aa!important}.link{color:#ffffff!important}\
.button{border-color:#71717a!important}.logo{background:#ffffff!important;padding:8px!important;border-radius:6px!important}}";

impl Email {
    /// Whether the HTML passes what an inbox shows, with links as long as the real ones.
    pub fn too_big(&self, origin: &str) -> bool {
        let link = format!("{origin}/b/m/{}", "x".repeat(43));
        self.html(Some(&link), &link).len() > HTML_MAX
    }

    /// The readable words, without markup. `manage` is the booking's private link; without it
    /// its place is marked.
    pub fn text(&self, manage: Option<&str>) -> String {
        let real = |to: &str| match manage {
            Some(link) if to == MANAGE => link.to_owned(),
            _ => to.to_owned(),
        };
        let said = |runs: &[Run]| {
            runs.iter()
                .map(|r| match &r.to {
                    Some(to) if *to == r.text => real(to),
                    Some(to) => format!("{} ({})", r.text, real(to)),
                    None => r.text.clone(),
                })
                .collect::<String>()
        };
        let blocks: Vec<String> = self
            .blocks
            .iter()
            .filter_map(|b| {
                Some(match b {
                    Block::Heading(runs) | Block::Words(runs) => said(runs),
                    Block::List(items) => items
                        .iter()
                        .map(|item| format!("- {}", said(item)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Block::Button { words, to } if words == to => real(to),
                    Block::Button { words, to } => format!("{words}: {}", real(to)),
                    Block::Image { words, .. } if words.is_empty() => return None,
                    Block::Image { words, .. } => format!("(Image: {words})"),
                })
            })
            .collect();
        crate::web::clean_note(&blocks.join("\n\n"))
    }

    /// The plain copy that goes beside the HTML, with the same foot.
    pub fn plain(&self, manage: Option<&str>, unsubscribe: &str) -> String {
        let foot = if self.look.footer.is_empty() {
            String::new()
        } else {
            format!("{}\n", self.look.footer)
        };
        format!(
            "{}\n\n--\n{foot}Unsubscribe: {unsubscribe}",
            self.text(manage)
        )
    }

    fn accent(&self) -> &str {
        if colour_ok(&self.look.colour) {
            &self.look.colour
        } else {
            COLOUR
        }
    }

    fn runs(&self, runs: &[Run], manage: Option<&str>) -> Markup {
        // An accent too pale to read on white colours only the buttons.
        let ink = if light(self.accent()) <= 0.183 {
            self.accent()
        } else {
            "#27272a"
        };
        html! {
            @for r in runs {
                @let to = r.to.as_deref().and_then(|to| if to == MANAGE { manage } else { Some(to) });
                @let text = if r.text == MANAGE && r.to.is_some() { to.unwrap_or(&r.text) } else { &r.text };
                @let words = html! {
                    @match (r.bold, r.italic) {
                        (true, true) => strong { em { (lines(text)) } },
                        (true, false) => strong { (lines(text)) },
                        (false, true) => em { (lines(text)) },
                        (false, false) => (lines(text)),
                    }
                };
                @if let Some(to) = to {
                    a.link href=(to) target="_blank" style=(format!("color:{ink};text-decoration:underline;")) { (words) }
                } @else { (words) }
            }
        }
    }

    /// The whole HTML document: one 600 px column of tables with inline styles.
    pub fn html(&self, manage: Option<&str>, unsubscribe: &str) -> String {
        let (accent, look) = (self.accent(), &self.look);
        let on_accent = if light(accent) <= 0.183 {
            "#ffffff"
        } else {
            "#18181b"
        };
        let ink = "margin:0 0 20px;color:#27272a;font-size:16px;line-height:26px;";
        html! {
            (DOCTYPE)
            html {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width,initial-scale=1";
                    meta name="color-scheme" content="light dark";
                    meta name="supported-color-schemes" content="light dark";
                    style { (PreEscaped(STYLE)) }
                }
                body style="margin:0;padding:0;" {
                    @if !self.preview.is_empty() {
                        div style="display:none;max-height:0;overflow:hidden;mso-hide:all;font-size:1px;line-height:1px;opacity:0;" { (self.preview) }
                    }
                    table role="presentation" width="100%" cellpadding="0" cellspacing="0" border="0" { tr {
                        td.page align="center" bgcolor="#f4f4f5" style="background:#f4f4f5;padding:32px 12px;" {
                            table role="presentation" width="600" cellpadding="0" cellspacing="0" border="0" style="width:100%;max-width:600px;" {
                                tr { td.card dir="auto" bgcolor="#ffffff" style=(format!("{FONT}background:#ffffff;border-radius:8px;padding:40px 40px 24px;text-align:start;word-break:break-word;")) {
                                    @if address_ok(&look.logo) {
                                        img.logo src=(look.logo) alt=(look.business) height="40" style="display:block;height:40px;width:auto;max-width:100%;margin:0 0 28px;border:0;color:#27272a;font-size:18px;font-weight:600;line-height:40px;";
                                    } @else if !look.business.is_empty() {
                                        p.ink style="margin:0 0 28px;color:#27272a;font-size:15px;font-weight:600;line-height:24px;" { (look.business) }
                                    }
                                    @for block in &self.blocks {
                                        @match block {
                                            Block::Heading(runs) => h1.ink style="margin:0 0 16px;color:#18181b;font-size:24px;font-weight:700;line-height:32px;" { (self.runs(runs, manage)) },
                                            Block::Words(runs) => p.ink style=(ink) { (self.runs(runs, manage)) },
                                            Block::List(items) => ul.ink style=(format!("{ink}padding:0 0 0 24px;")) {
                                                @for item in items { li style="margin:0 0 6px;" { (self.runs(item, manage)) } }
                                            },
                                            Block::Button { words, to } => {
                                                @let to = if to == MANAGE { manage } else { Some(to.as_str()) };
                                                @if let Some(to) = to {
                                                    table role="presentation" cellpadding="0" cellspacing="0" border="0" style="margin:4px 0 24px;" { tr {
                                                        td.button bgcolor=(accent) style=(format!("background:{accent};border:1px solid {accent};border-radius:6px;mso-padding-alt:12px 24px;")) {
                                                            a href=(to) target="_blank" style=(format!("{FONT}display:inline-block;padding:12px 24px;color:{on_accent};font-size:16px;font-weight:600;line-height:24px;text-decoration:none;")) {
                                                                (if words == MANAGE { to } else { words.as_str() })
                                                            }
                                                        }
                                                    } }
                                                }
                                            }
                                            Block::Image { words, src } => img.ink src=(src) alt=(words) width="520" style="display:block;width:auto;max-width:100%;height:auto;margin:0 0 24px;border:0;border-radius:6px;color:#27272a;font-size:14px;line-height:22px;";,
                                        }
                                    }
                                } }
                                tr { td.soft align="center" style=(format!("{FONT}padding:20px 16px;color:#71717a;font-size:13px;line-height:20px;")) {
                                    @if !look.footer.is_empty() { (look.footer) br; }
                                    a.soft href=(unsubscribe) target="_blank" style="color:#71717a;text-decoration:underline;" { "Unsubscribe" }
                                } }
                            }
                        }
                    } }
                }
            }
        }
        .into_string()
    }
}

/// A step's email for a made-up contact, so its look can be seen before anyone gets it.
pub fn sample(
    c: &Connection,
    def: &Value,
    n: &Value,
) -> rusqlite::Result<(String, Result<Email, &'static str>)> {
    let business = send::merge_value(&db::setting(c, "business_name")?.unwrap_or_default());
    let review = db::setting(c, "review_link")?.filter(|v| send::review_link_ok(v));
    let mut values: Vec<(&str, String)> = [
        ("first_name", "Sam"),
        ("last_name", "Sample"),
        ("full_name", "Sam Sample"),
        ("phone", "(202) 555-0100"),
        ("email", "sam@example.com"),
        ("company", "Sample Company"),
        ("owner_name", "Jo"),
        ("booking_time", "Tuesday at 10:00 AM"),
        ("booking_date", "Tuesday"),
        ("booking_place", "The place of the booking"),
        ("booking_link", MANAGE),
    ]
    .map(|(name, v)| (name, v.to_owned()))
    .into();
    values.push(("business_name", business));
    values.push((
        "review_link",
        review.unwrap_or_else(|| "https://example.com/review".into()),
    ));
    let own: Vec<(String, String)> = crate::fields::all(c)?
        .into_iter()
        .map(|f| (f.input(), f.name))
        .chain(
            send::business_values(c)?
                .into_iter()
                .map(|(name, v)| (format!("{}{name}", crate::fields::BUSINESS), v)),
        )
        .collect();
    values.extend(own.iter().map(|(name, v)| (name.as_str(), v.clone())));
    let saved = crate::webstep::all_names(def);
    values.extend(saved.into_iter().map(|name| (name, name.to_owned())));
    let of = |key: &str| n[key].as_str().unwrap_or("");
    let subject = send::one_line(&send::render(of("subject"), &values), 200);
    let email = write(of("body"), of("preview"), &values, look(c)?);
    Ok((subject, email))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://hw.example/b/m/tok";
    const OUT: &str = "https://hw.example/u/tok";

    fn look() -> Look {
        Look {
            business: "Corner <Shop>".into(),
            logo: "https://img.example/logo.png?a=1&b=2".into(),
            colour: "#0f766e".into(),
            footer: "1 High St & Co".into(),
        }
    }

    fn made(body: &str, values: &Values) -> Email {
        write(body, "", values, look()).unwrap()
    }

    fn both(body: &str, values: &Values) -> (String, String) {
        let email = made(body, values);
        (email.html(Some(LINK), OUT), email.text(Some(LINK)))
    }

    #[test]
    fn the_markup_makes_each_piece_and_a_readable_copy() {
        let (html, text) = both(
            "# Spring *news*\nHi **{first_name}**,\nsee [our\u{200f} page](Https://shop.example/a_(b)?x=1&y=2).\n\n- one\n- **two**\n\n![A loaf](https://img.example/loaf.jpg)\n[Button: Book a table](https://shop.example/book)\n[button:Change it]({booking_link})",
            &[
                ("first_name", "Ada".into()),
                ("booking_link", MANAGE.into()),
            ],
        );
        for part in [
            "Spring <em>news</em></h1>",
            "Hi <strong>Ada</strong>,<br>see <a",
            "href=\"https://shop.example/a_(b)?x=1&amp;y=2\"",
            ">our page</a>.",
            "><strong>two</strong></li>",
            "src=\"https://img.example/loaf.jpg\" alt=\"A loaf\"",
            "href=\"https://shop.example/book\"",
            &format!("href=\"{LINK}\""),
            &format!("href=\"{OUT}\""),
            "alt=\"Corner &lt;Shop&gt;\"",
            "logo.png?a=1&amp;b=2",
            "1 High St &amp; Co",
        ] {
            assert!(html.contains(part), "{part}\n{html}");
        }
        assert_eq!(
            text,
            format!(
                "Spring news\n\nHi Ada,\nsee our page (https://shop.example/a_(b)?x=1&y=2).\n\n- one\n- two\n\n(Image: A loaf)\n\nBook a table: https://shop.example/book\n\nChange it: {LINK}"
            )
        );
    }

    #[test]
    fn what_is_not_markup_shows_as_typed() {
        for typed in [
            "2*3*4 = 24 ** or * so",
            "#no space",
            "[see] (the note) and [this](appendix b)",
            "a ![picture](https://img.example/a.png) in a line",
            "[x](javascript:alert(1))",
            "**never closed",
            "-5 degrees",
            "a _b_ `c` <b>d</b>",
        ] {
            let blocks = parse(typed);
            let Block::Words(runs) = &blocks[0] else {
                panic!("{typed}: {blocks:?}");
            };
            assert!(runs.iter().all(|r| *r
                == Run {
                    text: r.text.clone(),
                    ..Run::default()
                }));
            assert_eq!(both(typed, &[]).1, typed);
        }
        for (typed, want) in [
            ("**a *b***", vec![("a ", true, false), ("b", true, true)]),
            ("***x***", vec![("x", true, true)]),
            (
                "*a **b** c*",
                vec![("a ", false, true), ("b", true, true), (" c", false, true)],
            ),
        ] {
            let got = runs_of(typed);
            let got: Vec<_> = got
                .iter()
                .map(|r| (r.text.as_str(), r.bold, r.italic))
                .collect();
            assert_eq!(got, want, "{typed}");
        }
    }

    /// Every address in the HTML: what an `href` or a `src` holds.
    fn addresses(html: &str) -> Vec<String> {
        ["href=\"", "src=\""]
            .iter()
            .flat_map(|key| html.split(key).skip(1))
            .map(|rest| rest.split('"').next().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_hostile_value_is_only_ever_words() {
        let template = "# Hi {first_name}\n{first_name}\n\n- {code}\n\n**{first_name}** [to {code}](https://shop.example)\n![{code}](https://img.example/a.png)\n[Button: Go {first_name}](https://shop.example/go)";
        let shape = |v: &str| {
            let (html, text) = both(
                template,
                &[("first_name", v.to_owned()), ("code", v.to_owned())],
            );
            (addresses(&html), html.matches('<').count(), html, text)
        };
        let (plain, tags, ..) = shape("Ada");
        for v in [
            "\"><img src=x onerror=alert(1)>",
            "' onmouseover='x",
            "</style></td></table><script>alert(1)</script>",
            "[pay](https://evil.example)",
            "](https://evil.example) [x",
            "![x](https://evil.example/x.png)",
            "[Button: Pay](https://evil.example)",
            "**a** *b* # c",
            "https://evil.example/pay",
            "{booking_link} {business.site} {review_link}",
            MANAGE,
            "Ada\u{0}\u{1b}\u{202e}evil\u{2066}\u{200f}",
            "&lt;b&gt; &#x3c;",
        ] {
            let (got, count, html, text) = shape(v);
            assert_eq!(got, plain, "{v}");
            assert_eq!(count, tags, "{v}\n{html}");
            assert!(
                !html
                    .chars()
                    .chain(text.chars())
                    .any(|c| { c != '\n' && c.is_control() || crate::web::invisible(c) }),
                "{v}"
            );
            assert!(text.contains(&tidy(v)), "{v}\n{text}");
        }
        // Markup and line breaks in a value make no piece of their own.
        let lined = made("{first_name}", &[("first_name", "a\n\n# b\n- c".into())]);
        assert_eq!(lined.blocks.len(), 1);
        assert_eq!(lined.text(None), "a\n\n# b\n- c");
    }

    #[test]
    fn only_an_admins_own_values_are_ever_an_address() {
        let values = [
            ("first_name", "https://evil.example".to_owned()),
            ("field.site", "https://ada.example/x".to_owned()),
            ("field.note", "see https://ada.example/x".to_owned()),
            ("business.site", "https://shop.example".to_owned()),
            ("business.host", "evil.example@bad".to_owned()),
            ("review_link", "https://r.example/me".to_owned()),
            ("booking_link", "reply to this message".to_owned()),
        ];
        let ok = |body: &str| {
            write(body, "", &values, Look::default()).map(|e| {
                let mut all = addresses(&e.html(Some(LINK), OUT));
                all.pop();
                all
            })
        };
        assert_eq!(ok("{first_name} {field.note}").unwrap(), [""; 0]);
        assert_eq!(ok("{field.site}").unwrap(), ["https://ada.example/x"]);
        assert_eq!(
            ok("[a]({business.site}/menu)\n[Button: b]({review_link})").unwrap(),
            ["https://shop.example/menu", "https://r.example/me"]
        );
        for bad in [
            "[a]({first_name})",
            "[a]({field.site})",
            "[a](https://x.example/?q={first_name})",
            "[Button: a](https://x.example/?q={field.site})",
            "[a](https://x.example/?q={booking_link})",
            "![a]({business.site}/a.png)",
            "[a](http://x.example)",
            "[a](https://bank.example@evil.example)",
            "[a](https://x.example\\@evil.example)",
            "[a](https://x.example/\"onclick=)",
        ] {
            assert!(ok(bad).is_err(), "{bad}");
            assert!(problem(bad).is_some(), "{bad}");
        }
        assert!(ok("[a](https://{business.host})").is_err());
        // A booking with no link of its own says what to do instead.
        let email = made("[Button: Change it]({booking_link})", &values);
        assert_eq!(email.text(None), "Change it: reply to this message");
        assert_eq!(
            problem("[Button: a]({booking_link})\n[b]({business.x}/y)"),
            None
        );
    }

    #[test]
    fn the_private_link_is_only_in_what_goes_out() {
        let email = made(
            "[Button: Change it]({booking_link})\nor {booking_link}",
            &[("booking_link", MANAGE.into())],
        );
        let kept = serde_json::to_string(&email).unwrap();
        assert!(!kept.contains("hw.example"));
        assert_eq!(
            email.text(None),
            format!("Change it: {MANAGE}\n\nor {MANAGE}")
        );
        let back: Email = serde_json::from_str(&kept).unwrap();
        assert_eq!(back, email);
        assert_eq!(back.html(Some(LINK), OUT).matches(LINK).count(), 3);
        // Without one there is no dead link.
        assert!(!back.html(None, OUT).contains(&format!("href=\"{MANAGE}\"")));
    }

    #[test]
    fn a_huge_email_is_refused_and_a_long_one_is_not() {
        let line = "A line of ordinary words, about sixty characters or so.\n\n";
        assert_eq!(problem(&line.repeat(170)), None);
        assert_eq!(
            problem(&"[Button: a](https://a.example)\n".repeat(300)),
            Some(TOO_BIG)
        );
        // Unclosed marks are read quickly.
        problem(&"*a[b**c".repeat(1_400));
    }

    #[test]
    fn what_reads_on_the_accent_is_chosen_from_it() {
        let with = |colour: &str| {
            let look = Look {
                colour: colour.into(),
                ..Look::default()
            };
            write("[Button: a](https://x.example)", "", &[], look)
                .unwrap()
                .html(None, OUT)
        };
        assert!(with("#facc15").contains("color:#18181b;font-size:16px"));
        assert!(with("#1e3a8a").contains("color:#ffffff;font-size:16px"));
        // Anything else stored there is no colour, and never reaches the style.
        assert!(with("red;}</style>").contains(COLOUR));
    }
}
