//! The workflow canvas: a pure layout, and the SVG that draws it.
//! Nothing here reads or writes a workflow. CSP is `style-src 'self'`, so every position is an
//! SVG attribute.

use maud::{Markup, html};
use std::collections::{HashMap, HashSet};

pub const W: i32 = 176;
pub const H: i32 = 72;
// Wider than 64: "Time ran out" and two 44 px targets have to fit between boxes.
const GX: i32 = 96;
const GY: i32 = 32;
const TOP: i32 = 24;
const SIDE: i32 = 16;
/// The straight start of a line that joins or runs long: its + sits there, on its own.
const STUB: i32 = 40;
/// Only a hand-written draft holds more steps than this; its joins are named, not drawn.
const JOINS_DRAWN: usize = 100;

fn x_of(col: i32) -> i32 {
    SIDE + col * (W + GX)
}

fn y_of(row: i32) -> i32 {
    TOP + row * (H + GY)
}

/// One step as the layout sees it: its id and, in drawing order, its outputs.
pub struct Step<'a> {
    pub id: &'a str,
    pub outs: Vec<(&'static str, Option<&'a str>)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum End {
    /// Nothing follows: a short stub.
    Open,
    /// The line to this step (an index into the steps).
    Step(usize),
    /// A loop, or a broken draft: the target is named, not drawn to.
    Elsewhere(usize),
    /// Only broken drafts: the target no longer exists.
    Missing,
}

pub enum From {
    Trigger,
    Out(usize, &'static str),
}

pub struct Line {
    pub from: From,
    pub end: End,
    pub path: String,
    /// Where the + (or the "to 4" pill) sits. Trigger lines share one, on the first of them.
    pub at: Option<(i32, i32)>,
    pub label: Option<(i32, i32)>,
}

pub struct Layout {
    /// (column, row) of each step, in the order given. Triggers fill column 0 from row 0.
    pub cells: Vec<(i32, i32)>,
    pub lines: Vec<Line>,
    pub width: i32,
    pub height: i32,
}

/// A step's column is the longest path to it from the first one. The first output keeps the
/// row and each further one takes the next row below the branch before it, so a step two lines
/// join sits on the row of the first that reaches it. Steps nothing leads to go in bottom rows.
/// A line that would close a loop is not followed, and nothing recurses, so a hand-written
/// loop cannot hang it.
pub fn layout(steps: &[Step<'_>], start: Option<&str>, triggers: usize) -> Layout {
    let index: HashMap<&str, usize> = steps.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
    let start = start.and_then(|id| index.get(id).copied());
    let target = |i: usize, k: usize| steps[i].outs[k].1.and_then(|to| index.get(to).copied());
    let mut led_to = vec![false; steps.len()];
    for s in steps {
        for (_, to) in &s.outs {
            if let Some(j) = to.and_then(|to| index.get(to)) {
                led_to[*j] = true;
            }
        }
    }
    let mut cells: Vec<(i32, i32)> = vec![(0, 0); steps.len()];
    // 0 not reached, 1 on the path being walked, 2 done; and the walk that reached it.
    let mut state = vec![0u8; steps.len()];
    let mut walk = vec![0usize; steps.len()];
    // The lines drawn to their step, by step and output.
    let mut drawn: HashSet<(usize, usize)> = HashSet::new();
    let mut last_row = 0;
    let roots = start
        .into_iter()
        .chain((0..steps.len()).filter(|i| !led_to[*i]))
        .chain(0..steps.len());
    for (n, root) in roots.enumerate() {
        if state[root] != 0 {
            continue;
        }
        if !(n == 0 && start.is_some()) {
            last_row = last_row.max(triggers as i32 - 1) + 1;
            cells[root].1 = last_row;
        }
        (state[root], walk[root], cells[root].0) = (1, n, 1);
        let mut path = vec![(root, 0)];
        let mut finished = Vec::new();
        while let Some((i, k)) = path.pop() {
            if k == steps[i].outs.len() {
                state[i] = 2;
                finished.push(i);
                continue;
            }
            path.push((i, k + 1));
            let Some(j) = target(i, k) else {
                continue;
            };
            if state[j] == 0 {
                let row = if k == 0 { cells[i].1 } else { last_row + 1 };
                last_row = last_row.max(row);
                (state[j], walk[j], cells[j].1) = (1, n, row);
                drawn.insert((i, k));
                path.push((j, 0));
            } else if state[j] == 2 && walk[j] == n && steps.len() <= JOINS_DRAWN {
                drawn.insert((i, k));
            }
        }
        // Finished last is first: every line into a step is counted before its own lines.
        for &i in finished.iter().rev() {
            for k in 0..steps[i].outs.len() {
                if let Some(j) = target(i, k).filter(|_| drawn.contains(&(i, k))) {
                    cells[j].0 = cells[j].0.max(cells[i].0 + 1);
                }
            }
        }
    }
    let mut into = vec![0usize; steps.len()];
    for &(i, k) in &drawn {
        if let Some(j) = target(i, k) {
            into[j] += 1;
        }
    }
    let boxes: HashSet<(i32, i32)> = cells.iter().copied().collect();
    // Rows a long line runs along: (row, first column, last column, the step it goes to).
    let mut along: Vec<(i32, i32, i32, usize)> = Vec::new();

    let mut lines = Vec::new();
    let port = |col: i32, row: i32, dy: i32| (x_of(col) + W, y_of(row) + dy);
    match start {
        Some(s) => {
            let to = (x_of(cells[s].0), y_of(cells[s].1) + H / 2);
            for t in 0..triggers.max(1) {
                let from = port(0, t as i32, H / 2);
                lines.push(Line {
                    from: From::Trigger,
                    end: End::Step(s),
                    path: if triggers == 0 {
                        String::new()
                    } else {
                        curve(from, to)
                    },
                    at: (t == 0).then_some((to.0 - 28, to.1)),
                    label: None,
                });
            }
        }
        None => {
            let from = port(0, 0, H / 2);
            lines.push(Line {
                from: From::Trigger,
                end: End::Open,
                path: format!("M{} {}h22", from.0, from.1),
                at: Some((from.0 + 22, from.1)),
                label: None,
            });
        }
    }
    for (i, step) in steps.iter().enumerate() {
        let (col, row) = cells[i];
        let two = step.outs.len() > 1;
        for (k, (key, to)) in step.outs.iter().enumerate() {
            let dy = match (two, k) {
                (false, _) => H / 2,
                (true, 0) => 14,
                (true, _) => 58,
            };
            let from = port(col, row, dy);
            let end = match to {
                None => End::Open,
                Some(to) => match index.get(to) {
                    None => End::Missing,
                    Some(j) if drawn.contains(&(i, k)) => End::Step(*j),
                    Some(j) => End::Elsewhere(*j),
                },
            };
            let stub = (from.0 + 22, from.1);
            // A step only one line reaches is in the next column, level or below.
            let mut alone = false;
            let (path, at) = match end {
                End::Step(j) => {
                    let to = (x_of(cells[j].0), y_of(cells[j].1) + H / 2);
                    alone = into[j] == 1;
                    if alone {
                        // Three quarters along the curve, clear of the other output's stub.
                        let x = from.0 + (to.0 - from.0) * 45 / 64;
                        let y = from.1 + (to.1 - from.1) * 27 / 32;
                        (curve(from, to), (x, y))
                    } else {
                        let out = (from.0 + STUB, from.1);
                        let mut path = format!("M{} {}h{STUB}", from.0, from.1);
                        let (first, last) = (col + 1, cells[j].0 - 1);
                        if first > last {
                            path += &bend(out, to);
                        } else {
                            let free = |at: &i32| {
                                (first..=last).all(|c| !boxes.contains(&(c, *at)))
                                    && along.iter().all(|&(r, a, b, other)| {
                                        r != *at || other == j || b < first || a > last
                                    })
                            };
                            // Its own row, the row it goes to, then the first free one below.
                            let at = [row, cells[j].1]
                                .into_iter()
                                .chain(row.max(cells[j].1) + 1..)
                                .find(free)
                                .unwrap_or(row);
                            along.push((at, first, last, j));
                            let y = y_of(at) + H / 2;
                            let leave = x_of(last) + W;
                            path += &bend(out, (x_of(first), y));
                            path += &format!("H{leave}");
                            path += &bend((leave, y), to);
                        }
                        (path, stub)
                    }
                }
                _ => (format!("M{} {}h22", from.0, from.1), stub),
            };
            let label = two.then(|| {
                let dy = match (k, alone) {
                    (0, true) => 8,
                    (0, false) => 0,
                    (_, true) => 54,
                    (_, false) => 82,
                };
                (from.0 + 4, y_of(row) + dy)
            });
            lines.push(Line {
                from: From::Out(i, key),
                end,
                path,
                at: Some(at),
                label,
            });
        }
    }
    let cols = cells.iter().map(|c| c.0).max().unwrap_or(0);
    let rows = cells
        .iter()
        .map(|c| c.1)
        .chain(along.iter().map(|a| a.0))
        .max()
        .unwrap_or(0)
        .max(triggers as i32 - 1);
    Layout {
        cells,
        lines,
        width: x_of(cols) + W + GX + SIDE,
        height: y_of(rows) + H + TOP,
    }
}

fn curve(from: (i32, i32), to: (i32, i32)) -> String {
    format!("M{} {}{}", from.0, from.1, bend(from, to))
}

/// An S from where the path stands to `to`, level at both ends.
fn bend(from: (i32, i32), to: (i32, i32)) -> String {
    let middle = (from.0 + to.0) / 2;
    format!("C{middle} {} {middle} {} {} {}", from.1, to.1, to.0, to.1)
}

/// A link on the canvas: a box or a +.
#[derive(Default)]
pub struct Link {
    pub href: String,
    /// What a screen reader says; the whole of it, since the drawn text is clipped.
    pub label: String,
    pub selected: bool,
}

/// What sits on a line for someone who may edit.
pub enum Mark {
    /// The + that opens the picker.
    Add(Link),
    /// While a step is being moved: a button of the form around the drawing.
    Put { value: String, label: String },
}

pub const PUT_W: i32 = 80;

/// Where the "Put it here" button of a + at `at` starts: inside the gap between two columns,
/// as near the + as fits.
fn put_x(at: i32) -> i32 {
    let from = x_of((at - SIDE - W) / (W + GX)) + W;
    (at - PUT_W / 2).clamp(from + 4, from + GX - 4 - PUT_W)
}

#[derive(Default)]
pub struct Card {
    pub link: Link,
    pub icon: &'static str,
    pub name: String,
    pub line: String,
    pub problems: usize,
    /// While a workflow is tried with a contact: the box's colour class, and the output the
    /// run left it by ("start" for the trigger it was tried as).
    pub mark: &'static str,
    pub took: Option<&'static str>,
    /// On a past run: "done" draws a tick on the box, "waiting" a clock.
    pub badge: Option<&'static str>,
    /// On a past run: how long the step took, under its line.
    pub foot: String,
}

pub struct Drawing<'a> {
    pub layout: &'a Layout,
    pub triggers: &'a [Card],
    pub steps: &'a [Card],
    /// For each line of the layout: its + or "Put it here" (writers only) and its label.
    pub wires: &'a [(Option<Mark>, &'static str)],
    /// Percent, or None to shrink to the width there is.
    pub zoom: Option<i32>,
}

const ICONS: &[(&str, &str)] = &[
    ("trigger", "M13 3 5 14h6l-1 7 8-11h-6l1-7Z"),
    ("send_email", "M3 6h18v12H3zM3 7l9 7 9-7"),
    ("send_text", "M4 5h16v11H9l-5 4V5Z"),
    ("alert_team", "M6 16V11a6 6 0 0 1 12 0v5l2 2H4l2-2ZM10 21h4"),
    ("add_tag", "M3 3h8l10 10-8 8L3 11V3ZM7.5 7.5h.01"),
    ("remove_tag", "M3 3h8l10 10-8 8L3 11V3ZM7 8h4"),
    ("add_task", "M4 4h16v16H4zM8 12l3 3 5-6"),
    ("add_note", "M6 3h9l4 4v14H6zM9 12h7M9 16h7"),
    ("move_deal", "M4 5h5v14H4zM13 12h8M18 9l3 3-3 3"),
    (
        "assign_owner",
        "M12 4a4 4 0 1 0 0 8 4 4 0 0 0 0-8ZM4 20a8 8 0 0 1 16 0",
    ),
    ("update_field", "M4 20h4L19 9l-4-4L4 16v4ZM13 7l4 4"),
    ("create_deal", "M4 7h16v13H4zM9 7V4h6v3M12 10v7M8.5 13.5h7"),
    ("opt_out", "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM6 6l12 12"),
    ("stop_workflow", "M4 8h12v12H4zM8 8V4h12v12h-4"),
    (
        "start_workflow",
        "M4 8h12v12H4zM8 8V4h12v12h-4M8 11l5 3-5 3z",
    ),
    ("wait", "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM12 7v5l3 2"),
    ("if", "M4 12h6l5-6h5M10 12l5 6h5"),
    ("stop", "M6 6h12v12H6z"),
    (
        "web_request",
        "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18",
    ),
    (
        "ai_reply",
        "M4 5h16v11H10l-6 4V5ZM12 7.5l1 2.5 2.5 1-2.5 1-1 2.5-1-2.5-2.5-1 2.5-1 1-2.5Z",
    ),
    (
        "other",
        "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM12 8v5M12 16h.01",
    ),
];

pub fn icon_for(kind: &str) -> &'static str {
    ICONS
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or("other", |(name, _)| name)
}

/// SVG does not wrap or ellipsize, so long text is cut here and clipped by the nested box.
fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max - 1).chain(['…']).collect()
}

fn card(c: &Card, at: (i32, i32), trigger: bool, key: &str, up: &str) -> Markup {
    let (x, y) = (x_of(at.0), y_of(at.1));
    let left = if trigger { 22 } else { 12 };
    // The second line does not say the title again: "Send email: Welcome" reads "Welcome".
    let said = c.name.split_once("  ").map_or(&*c.name, |(_, kind)| kind);
    let bare = |s: &str| s.replacen(" a ", " ", 1);
    let line = match bare(&c.line).strip_prefix(&bare(said)) {
        Some("") => String::new(),
        Some(rest) => rest.strip_prefix(": ").unwrap_or(&c.line).to_owned(),
        None => c.line.clone(),
    };
    html! {
        a.node.sel[c.link.selected].(c.mark)[!c.mark.is_empty()] href=(c.link.href) aria-label=(c.link.label) aria-current=[c.link.selected.then_some("true")] data-k=(key) data-up=(up) {
            title { (c.line) }
            svg x=(x) y=(y) width=(W) height=(H) {
                @if trigger {
                    path.card d="M36 .5H167.5a8 8 0 0 1 8 8v55a8 8 0 0 1-8 8H36a35.5 35.5 0 0 1 0-71Z" {}
                } @else {
                    rect.card x="0.5" y="0.5" width="175" height="71" rx="8" {}
                }
                use.ico href=(format!("#i-{}", c.icon)) x=(left) y="12" width="18" height="18" {}
                svg width="172" height=(H) {
                    text.node-name x=(left + 24) y="26" { (short(&c.name, 19)) }
                    @if c.foot.is_empty() {
                        text x=(left) y="52" { (short(&line, 25)) }
                    } @else {
                        text x=(left) y="45" { (short(&line, 25)) }
                        text x=(left) y="62" { (short(&c.foot, 26)) }
                    }
                }
            }
            @if let Some(badge) = c.badge {
                g.state transform=(format!("translate({} {})", x + 2, y + 2)) {
                    circle r="10" {}
                    path d=(if badge == "done" { "M-5 0l3 4 7-7" } else { "M0-5v5l4 2" }) {}
                }
            }
            @if c.problems > 0 {
                g.badge transform=(format!("translate({} {})", x + 2, y + 2)) {
                    circle r="10" {}
                    text y="4" text-anchor="middle" { "!" (c.problems) }
                }
            }
        }
    }
}

pub fn draw(d: &Drawing<'_>) -> Markup {
    let l = d.layout;
    let size = d.zoom.unwrap_or(100);
    // The outputs of each step, so its + links follow its box in tab order.
    let mut outs: Vec<Vec<usize>> = vec![Vec::new(); d.steps.len()];
    let mut up = vec![String::new(); d.steps.len()];
    for (n, line) in l.lines.iter().enumerate() {
        let (source, plus) = match line.from {
            From::Trigger => ("t0".to_owned(), "p:start".to_owned()),
            From::Out(i, key) => {
                outs[i].push(n);
                (format!("s{i}"), format!("p:{i}:{key}"))
            }
        };
        if let End::Step(j) = line.end
            && up[j].is_empty()
        {
            up[j] = if matches!(d.wires[n].0, Some(Mark::Add(_))) {
                plus
            } else {
                source
            };
        }
    }
    let wire = |n: usize| {
        let line = &l.lines[n];
        let (mark, label) = &d.wires[n];
        let (key, source) = match line.from {
            From::Trigger => ("p:start".to_owned(), "t0".to_owned()),
            From::Out(i, key) => (format!("p:{i}:{key}"), format!("s{i}")),
        };
        html! {
            @if let Some((x, y)) = line.label {
                text.wire-label x=(x) y=(y) aria-hidden="true" { (label) }
            }
            @if let Some((x, y)) = line.at {
                @if let End::Elsewhere(j) = line.end {
                    text.wire-label x=(x) y=(y + 4) aria-hidden="true" { "to " (j + 1) }
                } @else if let Some(Mark::Add(plus)) = mark {
                    a.plus.sel[plus.selected] href=(plus.href) aria-label=(plus.label) aria-current=[plus.selected.then_some("true")] data-k=(key) data-up=(source) {
                        g transform=(format!("translate({x} {y})")) {
                            rect.hit x="-22" y="-22" width="44" height="44" {}
                            circle r="10" {}
                            path d="M-5 0h10M0-5v10" {}
                        }
                    }
                } @else if let Some(Mark::Put { value, label }) = mark {
                    foreignObject x=(put_x(x)) y=(y - 22) width=(PUT_W) height="44" {
                        button.put type="submit" name="to" value=(value) aria-label=(label) { span { "Put it here" } }
                    }
                }
            }
        }
    };
    // The trigger lines come first, one a trigger.
    let taken = |n: usize, line: &Line| match line.from {
        From::Trigger => d.triggers.get(n).is_some_and(|t| t.took.is_some()),
        From::Out(i, key) => d.steps[i].took == Some(key),
    };
    let mut painted: Vec<(usize, &Line)> = l.lines.iter().enumerate().collect();
    painted.sort_by_key(|(n, line)| taken(*n, line));
    html! {
        svg.flow-svg.fit[d.zoom.is_none()] width=(l.width * size / 100) height=(l.height * size / 100) viewBox=(format!("0 0 {} {}", l.width, l.height)) role="group" aria-label="Workflow canvas" {
            defs {
                @for (name, path) in ICONS {
                    @if *name == "trigger" || d.steps.iter().any(|s| s.icon == *name) {
                        symbol id=(format!("i-{name}")) viewBox="0 0 24 24" { path d=(path) {} }
                    }
                }
            }
            // The path taken is drawn last: joining lines run over each other.
            @for (n, line) in painted {
                @if !line.path.is_empty() {
                    @let taken = taken(n, line);
                    path.wire.gone[line.end == End::Missing].taken[taken] d=(line.path) {}
                    // An arrowhead into the box it leads to, so the order reads at a glance.
                    @if let End::Step(j) = line.end {
                        @let (x, y) = (x_of(l.cells[j].0), y_of(l.cells[j].1) + H / 2);
                        path.wire.taken[taken] d=(format!("M{} {}l6 4-6 4", x - 7, y - 4)) {}
                    }
                }
            }
            @for (i, t) in d.triggers.iter().enumerate() {
                (card(t, (0, i as i32), true, &format!("t{i}"), ""))
            }
            @for (n, line) in l.lines.iter().enumerate() {
                @if matches!(line.from, From::Trigger) { (wire(n)) }
            }
            @for (i, step) in d.steps.iter().enumerate() {
                (card(step, l.cells[i], false, &format!("s{i}"), &up[i]))
                @for n in &outs[i] { (wire(*n)) }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(seed: &mut u64, below: usize) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed % below as u64) as usize
    }

    /// (left, top, right, bottom)
    type Area = (i32, i32, i32, i32);

    fn meet(a: Area, b: Area) -> bool {
        a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
    }

    /// Boxes, + circles and labels never cover each other, and everything is inside the drawing.
    fn check(steps: &[Step<'_>], start: Option<&str>, triggers: usize) {
        let l = layout(steps, start, triggers);
        assert_eq!(l.cells.len(), steps.len());
        let boxed = |(col, row): (i32, i32)| (x_of(col), y_of(row), x_of(col) + W, y_of(row) + H);
        let boxes: Vec<Area> = l
            .cells
            .iter()
            .copied()
            .chain((0..triggers as i32).map(|row| (0, row)))
            .map(boxed)
            .collect();
        let mut marks: Vec<Area> = Vec::new();
        for line in &l.lines {
            if let Some((x, y)) = line.at {
                marks.push((x - 10, y - 10, x + 10, y + 10));
            }
            if let Some((x, y)) = line.label {
                // "Time ran out" at 11 px.
                marks.push((x, y - 9, x + 70, y + 2));
            }
        }
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                assert!(!meet(*a, *b), "boxes {a:?} {b:?}");
            }
            for m in &marks {
                assert!(!meet(*a, *m), "box {a:?} under {m:?}");
            }
        }
        for (i, a) in marks.iter().enumerate() {
            for b in &marks[i + 1..] {
                assert!(!meet(*a, *b), "marks {a:?} {b:?}");
            }
        }
        // The 24 px "Put it here" buttons shown while a step is moved.
        let puts: Vec<Area> = l
            .lines
            .iter()
            .filter(|line| !matches!(line.end, End::Elsewhere(_)))
            .filter_map(|line| line.at)
            .map(|(x, y)| (put_x(x), y - 12, put_x(x) + PUT_W, y + 12))
            .collect();
        for (i, a) in puts.iter().enumerate() {
            for b in boxes.iter().chain(&puts[i + 1..]) {
                assert!(!meet(*a, *b), "put {a:?} over {b:?}");
            }
        }
        for a in boxes.iter().chain(&marks).chain(&puts) {
            assert!(
                a.0 >= 0 && a.1 >= 0 && a.2 <= l.width && a.3 <= l.height,
                "outside {a:?} of {} x {}",
                l.width,
                l.height
            );
        }
        // Every line runs rightwards from its box to the one it leads to, through no box.
        for line in &l.lines {
            if let (From::Out(i, _), End::Step(j)) = (&line.from, line.end) {
                assert!(l.cells[j].0 > l.cells[*i].0);
            }
            let walked = walked(&line.path);
            if let (End::Step(j), Some(end)) = (line.end, walked.last()) {
                assert_eq!(*end, (x_of(l.cells[j].0), y_of(l.cells[j].1) + H / 2));
            }
            for (x, y) in walked {
                for b in &boxes {
                    assert!(
                        !(x > b.0 && x < b.2 && y > b.1 && y < b.3),
                        "line through {b:?} at {x} {y}: {}",
                        line.path
                    );
                }
                assert!(x >= 0 && y >= 0 && x <= l.width && y <= l.height);
            }
        }
    }

    /// Points along a path of M, h, H and C, in order.
    fn walked(path: &str) -> Vec<(i32, i32)> {
        let mut points = Vec::new();
        let mut at = (0, 0);
        let mut rest = path;
        while let Some(command) = rest.chars().next() {
            let len = rest[1..]
                .find(|c: char| c.is_ascii_alphabetic())
                .unwrap_or(rest.len() - 1);
            let n: Vec<i32> = rest[1..=len]
                .split_whitespace()
                .map(|v| v.parse().unwrap())
                .collect();
            rest = &rest[len + 1..];
            let (a, b, c, d) = match command {
                'M' => {
                    at = (n[0], n[1]);
                    points.push(at);
                    continue;
                }
                'h' => (at, at, (at.0 + n[0], at.1), (at.0 + n[0], at.1)),
                'H' => (at, at, (n[0], at.1), (n[0], at.1)),
                'C' => (at, (n[0], n[1]), (n[2], n[3]), (n[4], n[5])),
                _ => panic!("{path}"),
            };
            for step in 1..=200 {
                let t = f64::from(step) / 200.0;
                let u = 1.0 - t;
                let mix = |a: i32, b: i32, c: i32, d: i32| {
                    (u * u * u * f64::from(a)
                        + 3.0 * u * u * t * f64::from(b)
                        + 3.0 * u * t * t * f64::from(c)
                        + t * t * t * f64::from(d))
                    .round() as i32
                };
                points.push((mix(a.0, b.0, c.0, d.0), mix(a.1, b.1, c.1, d.1)));
            }
            at = d;
        }
        points
    }

    /// Version 2: any step may be led to by several earlier ones. Every line is drawn, into
    /// a step to the right of the one it leaves, and nothing covers anything.
    #[test]
    fn layout_draws_every_join_of_random_version_2_workflows_without_crossing_a_box() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let ids: Vec<String> = (0..50).map(|i| format!("n{i}")).collect();
        let mut joins = 0;
        for _ in 0..3000 {
            let count = 2 + next(&mut seed, 30);
            let mut outs: Vec<Vec<(&'static str, Option<&str>)>> = (0..count)
                .map(|_| match next(&mut seed, 3) {
                    0 => vec![("yes", None), ("no", None)],
                    _ => vec![("next", None)],
                })
                .collect();
            let mut reached = 1;
            // A tree from the first step, then lines from open ends to any later step.
            for (child, id) in ids.iter().enumerate().take(count).skip(1) {
                let free: Vec<(usize, usize)> = (0..child)
                    .flat_map(|p| (0..outs[p].len()).map(move |k| (p, k)))
                    .filter(|(p, k)| outs[*p][*k].1.is_none())
                    .collect();
                if !free.is_empty() {
                    let (p, k) = free[next(&mut seed, free.len())];
                    outs[p][k].1 = Some(id);
                    reached += 1;
                }
            }
            for _ in 0..next(&mut seed, 14) {
                let p = next(&mut seed, reached);
                let k = next(&mut seed, outs[p].len());
                if outs[p][k].1.is_none() && p + 1 < reached {
                    outs[p][k].1 = Some(&ids[p + 1 + next(&mut seed, reached - p - 1)]);
                    joins += 1;
                }
            }
            let steps: Vec<Step<'_>> = outs[..reached]
                .iter()
                .enumerate()
                .map(|(i, outs)| Step {
                    id: &ids[i],
                    outs: outs.clone(),
                })
                .collect();
            let triggers = 1 + next(&mut seed, 4);
            check(&steps, Some("n0"), triggers);
            let l = layout(&steps, Some("n0"), triggers);
            assert!(
                !l.lines
                    .iter()
                    .any(|line| matches!(line.end, End::Elsewhere(_) | End::Missing))
            );
        }
        assert!(joins > 3000, "{joins}");
    }

    #[test]
    fn layout_never_overlaps_for_random_trees_and_broken_drafts() {
        let mut seed = 0x2545_f491_4f6c_dd1d;
        let ids: Vec<String> = (0..50).map(|i| format!("n{i}")).collect();
        for round in 0..4000 {
            let count = 1 + next(&mut seed, 50);
            let mut outs: Vec<Vec<(&'static str, Option<&str>)>> = (0..count)
                .map(|_| match next(&mut seed, 4) {
                    0 => vec![("yes", None), ("no", None)],
                    1 if round % 7 == 0 => vec![],
                    _ => vec![("next", None)],
                })
                .collect();
            // A tree: each later step hangs off a free output of an earlier one.
            for (child, id) in ids.iter().enumerate().take(count).skip(1) {
                let free: Vec<(usize, usize)> = (0..child)
                    .flat_map(|p| (0..outs[p].len()).map(move |k| (p, k)))
                    .filter(|(p, k)| outs[*p][*k].1.is_none())
                    .collect();
                if !free.is_empty() {
                    let (p, k) = free[next(&mut seed, free.len())];
                    outs[p][k].1 = Some(id);
                }
            }
            if round % 2 == 1 {
                // Hand-written trouble: loops, self lines, rejoins, lines to nothing.
                for _ in 0..next(&mut seed, 12) {
                    let p = next(&mut seed, count);
                    if !outs[p].is_empty() {
                        let k = next(&mut seed, outs[p].len());
                        let to = next(&mut seed, count + 1);
                        outs[p][k].1 = Some(if to == count { "gone" } else { &ids[to] });
                    }
                }
            }
            let steps: Vec<Step<'_>> = outs
                .into_iter()
                .enumerate()
                .map(|(i, outs)| Step { id: &ids[i], outs })
                .collect();
            let start = (round % 5 != 4).then_some(ids[0].as_str());
            check(&steps, start, next(&mut seed, 6));
        }
        check(&[], None, 1);
    }

    #[test]
    fn each_line_into_a_step_ends_in_an_arrowhead() {
        let steps = [
            Step {
                id: "a",
                outs: vec![("next", Some("b"))],
            },
            Step {
                id: "b",
                outs: vec![("next", None)],
            },
        ];
        let l = layout(&steps, Some("a"), 1);
        let cards = [Card::default(), Card::default()];
        let wires: Vec<(Option<Mark>, &str)> = l.lines.iter().map(|_| (None, "")).collect();
        let svg = draw(&Drawing {
            layout: &l,
            triggers: &cards[..1],
            steps: &cards,
            wires: &wires,
            zoom: None,
        })
        .into_string();
        // One into each of the two steps; the open end of the last has none.
        assert_eq!(svg.matches("l6 4-6 4").count(), 2, "{svg}");
        for (col, row) in &l.cells {
            let tip = format!("M{} {}l6 4-6 4", x_of(*col) - 7, y_of(*row) + H / 2 - 4);
            assert!(svg.contains(&tip), "{tip} in {svg}");
        }
    }

    #[test]
    fn a_loop_and_a_very_long_chain_are_placed_once_each() {
        let ids: Vec<String> = (0..5000).map(|i| format!("n{i}")).collect();
        let steps: Vec<Step<'_>> = (0..5000)
            .map(|i| Step {
                id: &ids[i],
                outs: vec![("next", Some(ids[(i + 1) % 5000].as_str()))],
            })
            .collect();
        let l = layout(&steps, Some("n0"), 1);
        assert_eq!(l.cells[4999], (5000, 0));
        assert!(matches!(l.lines.last().unwrap().end, End::Elsewhere(0)));
    }
}
