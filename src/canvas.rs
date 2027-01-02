//! The workflow canvas: a pure layout, and the SVG that draws it.
//! Nothing here reads or writes a workflow. CSP is `style-src 'self'`, so every position is an
//! SVG attribute.

use maud::{Markup, html};
use std::collections::{HashMap, HashSet};

pub const W: i32 = 272;
pub const H: i32 = 76;
/// Between two lanes, and between two ranks.
const GX: i32 = 32;
const GY: i32 = 48;
/// Under a step that branches, and over one that lines join: room for the bar, the labels,
/// the + and the run into the joined step.
const FAN: i32 = 104;
/// Between the triggers and the first step.
const UNDER_TRIGGERS: i32 = 72;
const TOP: i32 = 16;
const SIDE: i32 = 16;
const LANE: i32 = W + GX;
/// Only a hand-written draft holds more steps than this; its joins are named, not drawn.
const JOINS_DRAWN: usize = 100;

/// One step as the layout sees it: its id and, in drawing order, its outputs.
pub struct Step<'a> {
    pub id: &'a str,
    pub outs: Vec<(&'static str, Option<&'a str>)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum End {
    /// Nothing follows: "End".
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
    /// The middle of the branch's name.
    pub label: Option<(i32, i32)>,
    /// The top middle of "End".
    pub stop: Option<(i32, i32)>,
}

pub struct Layout {
    /// Top left of each step, in the order given.
    pub cells: Vec<(i32, i32)>,
    /// Top left of each card in the row of triggers.
    pub tops: Vec<(i32, i32)>,
    pub lines: Vec<Line>,
    pub width: i32,
    pub height: i32,
}

/// Top to bottom. A step's rank is the longest path to it from the first one. Sideways, each
/// path's end takes the next lane, left to right in output order, and a step sits halfway
/// between its first and last way out: so what is under one way never meets what is under
/// another, and a line that joins comes down a lane of its own. Steps nothing leads to go in
/// lanes to the right. `tops` cards share the top row, centred over the first step.
/// A line that would close a loop is not followed, and nothing recurses, so a hand-written
/// loop cannot hang it.
pub fn layout(steps: &[Step<'_>], start: Option<&str>, tops: usize) -> Layout {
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
    let mut rank = vec![1i32; steps.len()];
    // The middle of each step, and of the lane each way out of it runs down.
    let mut mid = vec![0i32; steps.len()];
    let mut outs: Vec<Vec<i32>> = steps.iter().map(|s| vec![0; s.outs.len()]).collect();
    // Without a first step the triggers lead to an "End" of their own, in the first lane.
    let mut lanes = i32::from(start.is_none());
    let mut lane = || {
        lanes += 1;
        (lanes - 1) * LANE + W / 2
    };
    // 0 not reached, 1 on the path being walked, 2 done; and the walk that reached it.
    let mut state = vec![0u8; steps.len()];
    let mut walk = vec![0usize; steps.len()];
    // The lines drawn to their step, by step and output.
    let mut drawn: HashSet<(usize, usize)> = HashSet::new();
    let roots = start
        .into_iter()
        .chain((0..steps.len()).filter(|i| !led_to[*i]))
        .chain(0..steps.len());
    for (n, root) in roots.enumerate() {
        if state[root] != 0 {
            continue;
        }
        (state[root], walk[root]) = (1, n);
        // The step, the next output to look at, and whether the last one led to a new step.
        let mut path = vec![(root, 0, None::<usize>)];
        let mut finished = Vec::new();
        while let Some((i, k, below)) = path.pop() {
            if let Some(j) = below {
                outs[i][k - 1] = mid[j];
            }
            if k == steps[i].outs.len() {
                state[i] = 2;
                finished.push(i);
                mid[i] = match (outs[i].first(), outs[i].last()) {
                    (Some(a), Some(b)) => (a + b) / 2,
                    _ => lane(),
                };
                continue;
            }
            match target(i, k) {
                Some(j) if state[j] == 0 => {
                    (state[j], walk[j]) = (1, n);
                    drawn.insert((i, k));
                    path.push((i, k + 1, Some(j)));
                    path.push((j, 0, None));
                }
                to => {
                    if to.is_some_and(|j| {
                        state[j] == 2 && walk[j] == n && steps.len() <= JOINS_DRAWN
                    }) {
                        drawn.insert((i, k));
                    }
                    outs[i][k] = lane();
                    path.push((i, k + 1, None));
                }
            }
        }
        // Finished last is first: every line into a step is counted before its own lines.
        for &i in finished.iter().rev() {
            for k in 0..steps[i].outs.len() {
                if let Some(j) = target(i, k).filter(|_| drawn.contains(&(i, k))) {
                    rank[j] = rank[j].max(rank[i] + 1);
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

    // The top of each rank; 0 is the triggers'. One past the last holds its "End"s.
    let last = rank.iter().copied().max().unwrap_or(0).max(1) as usize;
    let mut branches = vec![false; last + 2];
    let mut joined = vec![0i32; last + 2];
    // Which of its rank's joined steps each is: their runs are kept apart.
    let mut run = vec![0i32; steps.len()];
    for (i, step) in steps.iter().enumerate() {
        let r = rank[i] as usize;
        branches[r] |= step.outs.len() > 1;
        if into[i] > 1 {
            run[i] = joined[r];
            joined[r] += 1;
        }
    }
    let mut top = vec![TOP, TOP + H + UNDER_TRIGGERS];
    for r in 1..=last {
        let gap = match (branches[r], joined[r + 1]) {
            (false, 0) => GY,
            (_, n) => FAN + 8 * (n - 1).max(0),
        };
        top.push(top[r] + H + gap);
    }

    // The triggers stand centred over the first step; everything moves right if they stick out.
    let first = start.map_or(W / 2, |s| mid[s]);
    let row = tops.max(1) as i32;
    let left = first - ((row - 1) * LANE + W) / 2;
    let shift = SIDE - left.min(0);
    let tops: Vec<(i32, i32)> = (0..tops as i32)
        .map(|t| (left + t * LANE + shift, TOP))
        .collect();
    let first = first + shift;
    let cells: Vec<(i32, i32)> = (0..steps.len())
        .map(|i| (mid[i] - W / 2 + shift, top[rank[i] as usize]))
        .collect();

    let mut lines = Vec::new();
    let under = TOP + H;
    let stop = start.is_none().then_some((first, top[1] + 4));
    let (end, y) = match start {
        Some(s) => (End::Step(s), top[rank[s] as usize]),
        None => (End::Open, top[1] + 4),
    };
    for t in 0..tops.len().max(1) {
        let path = tops.get(t).map_or(String::new(), |&(x, _)| {
            let x = x + W / 2;
            route(&[(x, under), (x, under + 20), (first, under + 20), (first, y)])
        });
        lines.push(Line {
            from: From::Trigger,
            end,
            path,
            at: (t == 0).then_some((first, under + 44)),
            label: None,
            stop: stop.filter(|_| t == 0),
        });
    }
    for (i, step) in steps.iter().enumerate() {
        let (x, y) = (cells[i].0 + W / 2, cells[i].1 + H);
        let next = top[rank[i] as usize + 1];
        let two = step.outs.len() > 1;
        for (k, (key, to)) in step.outs.iter().enumerate() {
            let lane = outs[i][k] + shift;
            let end = match to {
                None => End::Open,
                Some(to) => match index.get(to) {
                    None => End::Missing,
                    Some(j) if drawn.contains(&(i, k)) => End::Step(*j),
                    Some(j) => End::Elsewhere(*j),
                },
            };
            let at = (lane, y + if two { 58 } else { 24 });
            let mut points = vec![(x, y)];
            if lane != x {
                points.extend([(x, y + 16), (lane, y + 16)]);
            }
            let mut stop = None;
            match end {
                End::Step(j) => {
                    let (tx, ty) = (cells[j].0 + W / 2, cells[j].1);
                    if tx != lane {
                        let across = ty - 14 - 8 * run[j];
                        points.extend([(lane, across), (tx, across)]);
                    }
                    points.push((tx, ty));
                }
                End::Open => {
                    stop = Some((lane, next + 4));
                    points.push((lane, next + 4));
                }
                End::Elsewhere(_) | End::Missing => points.push((lane, at.1 - 10)),
            }
            lines.push(Line {
                from: From::Out(i, key),
                end,
                path: route(&points),
                at: Some(at),
                label: two.then_some((lane, y + 34)),
                stop,
            });
        }
    }
    // A lane can end in a join or a "to 4" with no box under it.
    let width = cells
        .iter()
        .chain(&tops)
        .map(|c| c.0 + W)
        .chain(lines.iter().filter_map(|l| l.at).map(|a| a.0 + W / 2))
        .max()
        .unwrap_or(W + SIDE);
    let height = cells
        .iter()
        .chain(&tops)
        .map(|c| c.1 + H)
        .chain(lines.iter().filter_map(|l| l.stop).map(|e| e.1 + 20))
        .chain(lines.iter().filter_map(|l| l.at).map(|a| a.1 + 22))
        .max()
        .unwrap_or(H + TOP);
    Layout {
        cells,
        tops,
        lines,
        width: width + SIDE,
        height: height + TOP,
    }
}

/// A line through these points, each leg upright or level, its corners rounded.
fn route(points: &[(i32, i32)]) -> String {
    let mut path = format!("M{} {}", points[0].0, points[0].1);
    for w in points.windows(3) {
        let (a, b, c) = (w[0], w[1], w[2]);
        // `b` moved `by` towards `to`; legs are upright or level, so one of the two is zero.
        let towards = |to: (i32, i32), by: i32| {
            (
                b.0 + (to.0 - b.0).signum() * by,
                b.1 + (to.1 - b.1).signum() * by,
            )
        };
        let length = |to: (i32, i32)| (to.0 - b.0).abs() + (to.1 - b.1).abs();
        let r = 10.min(length(a) / 2).min(length(c) / 2);
        let (in_, out) = (towards(a, r), towards(c, r));
        path += &format!("L{} {}Q{} {} {} {}", in_.0, in_.1, b.0, b.1, out.0, out.1);
    }
    let end = points[points.len() - 1];
    path + &format!("L{} {}", end.0, end.1)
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
    /// The "Add new trigger" card, last in the row of triggers.
    pub add: Option<Link>,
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

fn card(c: &Card, (x, y): (i32, i32), trigger: bool, key: &str, up: &str) -> Markup {
    // "3  Send email": the number sits in the corner, where "to 3" and the panel can find it.
    let (number, said) = c.name.split_once("  ").unwrap_or(("", &c.name));
    // The second line does not say the title again: "Send email: Welcome" reads "Welcome".
    let bare = |s: &str| s.replacen(" a ", " ", 1).replacen(" an ", " ", 1);
    let line = match bare(&c.line).strip_prefix(&bare(said)) {
        Some("") => String::new(),
        Some(rest) => rest.strip_prefix(": ").unwrap_or(&c.line).to_owned(),
        None => c.line.clone(),
    };
    html! {
        a.node.sel[c.link.selected].(c.mark)[!c.mark.is_empty()] href=(c.link.href) aria-label=(c.link.label) aria-current=[c.link.selected.then_some("true")] data-k=(key) data-up=(up) {
            title { (c.line) }
            svg x=(x) y=(y) width=(W) height=(H) {
                rect.card x="0.5" y="0.5" width=(W - 1) height=(H - 1) rx="10" {}
                rect.plate.warm[trigger] x="14" y="20" width="36" height="36" rx="8" {}
                use.ico href=(format!("#i-{}", c.icon)) x="23" y="29" width="18" height="18" {}
                svg width=(W - 10) height=(H) {
                    text.node-name x="62" y="33" { (short(said, 24)) }
                    @if c.foot.is_empty() {
                        text x="62" y="55" { (short(&line, 29)) }
                    } @else {
                        text x="62" y="51" { (short(&line, 29)) }
                        text x="62" y="68" { (short(&c.foot, 30)) }
                    }
                }
                @if !number.is_empty() {
                    text.node-no x=(W - 10) y="18" text-anchor="end" aria-hidden="true" { (number) }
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

fn new_trigger(link: &Link, (x, y): (i32, i32)) -> Markup {
    html! {
        a.new-trigger.sel[link.selected] href=(link.href) aria-label=(link.label) aria-current=[link.selected.then_some("true")] data-k="add" data-up="" {
            svg x=(x) y=(y) width=(W) height=(H) {
                rect.card x="0.5" y="0.5" width=(W - 1) height=(H - 1) rx="10" {}
                rect.plate x="14" y="20" width="36" height="36" rx="8" {}
                path.ico d="M26 38h12M32 32v12" {}
                text.node-name x="62" y="33" { "Add new trigger" }
                text x="62" y="55" { "Start this another way" }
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
                @let wide = label.chars().count() as i32 * 7 + 18;
                rect.pill x=(x - wide / 2) y=(y - 10) width=(wide) height="20" rx="6" {}
                text.wire-label x=(x) y=(y + 4) text-anchor="middle" aria-hidden="true" { (label) }
            }
            @if let Some((x, y)) = line.stop {
                rect.pill x=(x - 22) y=(y) width="44" height="20" rx="6" {}
                text.wire-label x=(x) y=(y + 14) text-anchor="middle" aria-hidden="true" { "End" }
            }
            @if let Some((x, y)) = line.at {
                @if let End::Elsewhere(j) = line.end {
                    text.wire-label x=(x) y=(y + 4) text-anchor="middle" aria-hidden="true" { "to " (j + 1) }
                } @else if let Some(Mark::Add(plus)) = mark {
                    a.plus.sel[plus.selected] href=(plus.href) aria-label=(plus.label) aria-current=[plus.selected.then_some("true")] data-k=(key) data-up=(source) {
                        g transform=(format!("translate({x} {y})")) {
                            rect.hit x="-22" y="-22" width="44" height="44" {}
                            circle r="10" {}
                            path d="M-5 0h10M0-5v10" {}
                        }
                    }
                } @else if let Some(Mark::Put { value, label }) = mark {
                    foreignObject x=(x - PUT_W / 2) y=(y - 22) width=(PUT_W) height="44" {
                        button.put type="submit" name="to" value=(value) aria-label=(label) { span { "Put it here" } }
                    }
                }
            }
        }
    };
    // The trigger lines come first, one a card in the top row.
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
                        @let (x, y) = (l.cells[j].0 + W / 2, l.cells[j].1);
                        path.wire.taken[taken] d=(format!("M{} {}l4 6 4-6", x - 4, y - 7)) {}
                    }
                }
            }
            @for (i, (t, at)) in d.triggers.iter().zip(&l.tops).enumerate() {
                (card(t, *at, true, &format!("t{i}"), ""))
            }
            @if let (Some(add), Some(at)) = (&d.add, l.tops.get(d.triggers.len())) {
                (new_trigger(add, *at))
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

    /// Boxes, + circles, labels and "End"s never cover each other, and everything is inside
    /// the drawing. `tops` is the cards in the top row.
    fn check(steps: &[Step<'_>], start: Option<&str>, tops: usize) {
        let l = layout(steps, start, tops);
        assert_eq!(l.cells.len(), steps.len());
        assert_eq!(l.tops.len(), tops);
        let boxed = |(x, y): (i32, i32)| (x, y, x + W, y + H);
        let boxes: Vec<Area> = l.cells.iter().chain(&l.tops).copied().map(boxed).collect();
        let mut marks: Vec<Area> = Vec::new();
        for line in &l.lines {
            if let Some((x, y)) = line.at {
                marks.push((x - 10, y - 10, x + 10, y + 10));
            }
            if let Some((x, y)) = line.label {
                // "Handed to you", the longest, as drawn.
                marks.push((x - 55, y - 10, x + 55, y + 10));
            }
            if let Some((x, y)) = line.stop {
                marks.push((x - 22, y, x + 22, y + 20));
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
            .map(|(x, y)| (x - PUT_W / 2, y - 12, x + PUT_W / 2, y + 12))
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
        // Every line runs downwards from its box to the one it leads to, through no box.
        for line in &l.lines {
            if let (From::Out(i, _), End::Step(j)) = (&line.from, line.end) {
                assert!(l.cells[j].1 > l.cells[*i].1);
            }
            let walked = walked(&line.path);
            if let (End::Step(j), Some(end)) = (line.end, walked.last()) {
                assert_eq!(*end, (l.cells[j].0 + W / 2, l.cells[j].1));
            }
            assert!(walked.windows(2).all(|w| w[1].1 >= w[0].1), "{}", line.path);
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

    /// Points along a path of M, L and Q, in order.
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
            let (control, to) = match command {
                'M' => {
                    at = (n[0], n[1]);
                    points.push(at);
                    continue;
                }
                'L' => (((at.0 + n[0]) / 2, (at.1 + n[1]) / 2), (n[0], n[1])),
                'Q' => ((n[0], n[1]), (n[2], n[3])),
                _ => panic!("{path}"),
            };
            for step in 1..=200 {
                let t = f64::from(step) / 200.0;
                let u = 1.0 - t;
                let mix = |a: i32, b: i32, c: i32| {
                    (u * u * f64::from(a) + 2.0 * u * t * f64::from(b) + t * t * f64::from(c))
                        .round() as i32
                };
                points.push((mix(at.0, control.0, to.0), mix(at.1, control.1, to.1)));
            }
            at = to;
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
                .map(|_| match next(&mut seed, 6) {
                    0 | 1 => vec![("yes", None), ("no", None)],
                    2 => vec![("replied", None), ("failed", None), ("next", None)],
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
                .map(|_| match next(&mut seed, 5) {
                    4 => vec![("replied", None), ("failed", None), ("next", None)],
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
    fn a_workflow_reads_top_to_bottom_with_triggers_in_a_row_and_branches_side_by_side() {
        let steps = [
            Step {
                id: "a",
                outs: vec![("next", Some("b"))],
            },
            Step {
                id: "b",
                outs: vec![("yes", Some("c")), ("no", Some("d"))],
            },
            Step {
                id: "c",
                outs: vec![("next", None)],
            },
            Step {
                id: "d",
                outs: vec![("next", None)],
            },
        ];
        let l = layout(&steps, Some("a"), 2);
        let [a, b, c, d] = l.cells[..] else {
            panic!("four steps")
        };
        assert!(a.1 < b.1 && b.1 < c.1 && c.1 == d.1, "{:?}", l.cells);
        assert!(a.0 == b.0 && c.0 < b.0 && b.0 < d.0, "{:?}", l.cells);
        assert_eq!(b.0 * 2, c.0 + d.0);
        // Both triggers above, centred on the first step.
        assert_eq!(l.tops[0].1, l.tops[1].1);
        assert!(l.tops[0].1 < a.1);
        assert_eq!(l.tops[0].0 + l.tops[1].0, 2 * a.0);
        // Each path ends in its own "End".
        assert_eq!(l.lines.iter().filter(|line| line.stop.is_some()).count(), 2);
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
            add: None,
            steps: &cards,
            wires: &wires,
            zoom: None,
        })
        .into_string();
        // One into each of the two steps; the open end of the last has none.
        assert_eq!(svg.matches("l4 6 4-6").count(), 2, "{svg}");
        for (x, y) in &l.cells {
            let tip = format!("M{} {}l4 6 4-6", x + W / 2 - 4, y - 7);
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
        let down = TOP + H + UNDER_TRIGGERS + 4999 * (H + GY);
        assert_eq!(l.cells[4999], (SIDE, down));
        assert!(matches!(l.lines.last().unwrap().end, End::Elsewhere(0)));
    }
}
