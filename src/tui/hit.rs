use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use super::markdown::Theme;
use super::option_list::{Cmd, Scroll};

pub(super) const PRESS_FLASH: Duration = Duration::from_millis(150);
const STRAY_AFTER_PRESS: Duration = Duration::from_millis(350);
const COLLAPSE_WAIT: Duration = Duration::from_millis(250);
const REPEAT_AFTER: Duration = Duration::from_millis(400);
const REPEAT_EVERY: Duration = Duration::from_millis(60);
const CLICK_SLOP: u16 = 1;
const TAG: u8 = 0xC1;
const MAX_TARGETS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Changelog,
    Keys(Vec<KeyEvent>),
    Item(usize),
    List(Scroll, Cmd, Vec<KeyEvent>),
    Tree(usize),
    Pane(String),
    ClosePane(String),
    ModPress { component: String, request: String, plugin: String, key: String },
    Client { id: u64, row: u16, keys: bool },
}

impl Action {
    pub(super) fn keys(self) -> Vec<KeyEvent> {
        match self {
            Action::Keys(keys) => keys,
            Action::Item(_) | Action::Tree(_) | Action::Pane(_) | Action::ClosePane(_) | Action::ModPress { .. } | Action::Client { .. } | Action::Changelog => Vec::new(),
            Action::List(scroll, cmd, then) => {
                let mut keys = scroll.apply(cmd);
                keys.extend(then);
                keys
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Gap,
    Up,
    Track,
    Thumb,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    Button,
    Option(&'static str),
    Item { expanded: bool },
    Bar(Part),
    Tab { hover: Modifier },
    Area,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub look: Look,
    pub action: Action,
    pub list: Option<Scroll>,
}

impl Target {
    pub(super) fn button(keys: Vec<KeyEvent>) -> Target {
        Target { look: Look::Button, action: Action::Keys(keys), list: None }
    }

    pub(super) fn option(menu: &'static str, keys: Vec<KeyEvent>) -> Target {
        Target { look: Look::Option(menu), action: Action::Keys(keys), list: None }
    }

    pub(super) fn item(index: usize, expanded: bool) -> Target {
        Target { look: Look::Item { expanded }, action: Action::Item(index), list: None }
    }

    pub(super) fn list_button(scroll: &Scroll, cmd: Cmd) -> Target {
        Target { look: Look::Button, action: Action::List(scroll.clone(), cmd, Vec::new()), list: Some(scroll.clone()) }
    }

    pub(super) fn list_option(menu: &'static str, scroll: &Scroll, index: usize, then: Vec<KeyEvent>) -> Target {
        Target { look: Look::Option(menu), action: Action::List(scroll.clone(), Cmd::Select(index), then), list: Some(scroll.clone()) }
    }

    pub(super) fn bar(part: Part, scroll: &Scroll) -> Target {
        Target { look: Look::Bar(part), action: Action::Keys(Vec::new()), list: Some(scroll.clone()) }
    }

    pub(super) fn area(scroll: &Scroll) -> Target {
        Target { look: Look::Area, action: Action::Keys(Vec::new()), list: Some(scroll.clone()) }
    }

    pub(super) fn tab(keys: Vec<KeyEvent>, underline: bool) -> Target {
        let hover = if underline { Modifier::UNDERLINED } else { Modifier::empty() };
        Target { look: Look::Tab { hover }, action: Action::Keys(keys), list: None }
    }

    pub(super) fn pane(id: String, shown: bool) -> Target {
        let hover = if shown { Modifier::empty() } else { Modifier::REVERSED | Modifier::DIM };
        Target { look: Look::Tab { hover }, action: Action::Pane(id), list: None }
    }

    pub(super) fn tree(index: usize) -> Target {
        Target { look: Look::Option("tree"), action: Action::Tree(index), list: None }
    }
}

pub(super) fn presses(code: KeyCode, count: usize) -> Vec<KeyEvent> {
    vec![KeyEvent::new(code, KeyModifiers::NONE); count]
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Run {
    id: usize,
    y: u16,
    x0: u16,
    x1: u16,
    blank: Vec<bool>,
}

#[derive(Clone, Debug)]
struct Pending {
    action: Action,
    at: Instant,
    wait: Wait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    Press(usize, u16),
    Collapse,
    Queued,
    Repeat,
}

#[derive(Clone, Debug)]
enum Capture {
    Track { scroll: Scroll, track_row: u16, visible: usize, total: usize, height: usize, grab: i64, asked: usize, jump: Option<(u16, u16)> },
    Arrow { scroll: Scroll, down: bool, at: (u16, u16), acted: bool },
}

#[derive(Debug, Default)]
pub(super) struct Areas {
    fullscreen: bool,
    marking: bool,
    targets: Vec<Target>,
    runs: Vec<Run>,
    marks: Vec<(u16, u16, u16, usize)>,
    pointer: Option<(u16, u16)>,
    client: Option<(u64, u16, u16)>,
    float_origins: std::collections::HashMap<usize, u16>,
    key_client: Option<u64>,
    pending: Vec<Pending>,
    last_press: Option<(u16, Instant)>,
    capture: Option<Capture>,
}

struct ListArea {
    scroll: Scroll,
    left: u16,
    bar: Option<u16>,
    top: u16,
    bottom: u16,
    track: Option<(u16, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Click {
    Missed,
    Taken,
    Act(Action),
}

impl Areas {
    pub(super) fn begin(&mut self, fullscreen: bool) {
        if !fullscreen {
            self.end_capture();
        }
        self.fullscreen = fullscreen;
        self.marking = fullscreen;
        self.float_origins.clear();
    }

    fn end_capture(&mut self) {
        if self.capture.take().is_some() {
            self.pending.retain(|pending| pending.wait != Wait::Repeat);
        }
    }

    pub(super) fn mark(&mut self, target: Target) -> Style {
        if !self.marking {
            return Style::default();
        }
        let id = match self.targets.iter().position(|known| *known == target) {
            Some(id) => id,
            None => {
                if self.targets.len() >= MAX_TARGETS {
                    self.targets.clear();
                }
                self.targets.push(target);
                self.targets.len() - 1
            }
        };
        Style::default().underline_color(Color::Rgb(TAG, (id >> 8) as u8, id as u8))
    }

    pub(super) fn finish(&mut self, buffer: &mut Buffer, theme: &Theme, plain: bool, now: Instant) {
        self.runs.clear();
        self.marks.clear();
        let area = buffer.area;
        let mut dotted: Option<bool> = None;
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let cell = &mut buffer[(x, y)];
                if let Color::Rgb(super::file_view::MARK_TAG, high, low) = cell.underline_color {
                    let dots = *dotted.get_or_insert_with(super::file_view::dotted_marks);
                    cell.underline_color = if dots { Color::Indexed(crate::ansi::DOTTED_UNDERLINE) } else { Color::Reset };
                    let id = (usize::from(high) << 8) | usize::from(low);
                    match self.marks.last_mut() {
                        Some((row, _, last, mark)) if *mark == id && *row == y && *last + 1 == x => *last = x,
                        _ => self.marks.push((y, x, x, id)),
                    }
                    continue;
                }
                let Color::Rgb(TAG, high, low) = cell.underline_color else { continue };
                cell.underline_color = Color::Reset;
                let id = (usize::from(high) << 8) | usize::from(low);
                let blank = cell.symbol().trim().is_empty();
                match self.runs.last_mut() {
                    Some(run) if run.id == id && run.y == y && run.x1 + 1 == x => {
                        run.x1 = x;
                        run.blank.push(blank);
                    }
                    _ => self.runs.push(Run { id, y, x0: x, x1: x, blank: vec![blank] }),
                }
            }
        }
        self.marking = false;
        if self.last_press.is_some_and(|(_, at)| now.saturating_duration_since(at) >= STRAY_AFTER_PRESS) {
            self.last_press = None;
        }
        if !self.fullscreen {
            return;
        }
        let pressed: Vec<(usize, u16)> = self
            .pending
            .iter()
            .filter_map(|pending| match pending.wait {
                Wait::Press(id, row) => Some((id, row)),
                _ => None,
            })
            .collect();
        let hovered = self.pointer.and_then(|(x, y)| self.run_at(x, y)).map(|run| run.id);
        for run in &self.runs {
            let Some(target) = self.targets.get(run.id) else { continue };
            let is_pressed = pressed.contains(&(run.id, run.y));
            let is_hovered = hovered == Some(run.id);
            match target.look {
                Look::Button if is_pressed => {
                    for x in run.x0..=run.x1.saturating_add(1).min(area.right().saturating_sub(1)) {
                        let cell = &mut buffer[(x, run.y)];
                        cell.bg = theme.text;
                        cell.fg = super::ask_dialog::inverse_text(theme);
                        cell.modifier.remove(Modifier::DIM | theme.dim_mod);
                    }
                }
                Look::Button if is_hovered && plain => {
                    let first = (run.x0..=run.x1).find(|x| !run.blank[usize::from(x - run.x0)]).unwrap_or(run.x0);
                    buffer[(first, run.y)].modifier.insert(Modifier::REVERSED);
                }
                Look::Button if is_hovered => {
                    for x in run.x0..=run.x1.saturating_add(1).min(area.right().saturating_sub(1)) {
                        buffer[(x, run.y)].bg = theme.user_bg;
                    }
                }
                Look::Option(_) if is_hovered && plain => {
                    buffer[(run.x0, run.y)].modifier.insert(Modifier::REVERSED);
                }
                Look::Option(_) if is_hovered => {
                    for x in run.x0..=run.x1 {
                        buffer[(x, run.y)].bg = theme.user_bg;
                    }
                }
                Look::Item { expanded: false } if is_hovered => {
                    for x in run.x0..=run.x1 {
                        let cell = &mut buffer[(x, run.y)];
                        if cell.fg == theme.dim {
                            cell.fg = Color::Reset;
                            cell.modifier.remove(theme.dim_mod);
                        }
                    }
                }
                Look::Tab { hover } if is_hovered => {
                    for x in run.x0..=run.x1 {
                        buffer[(x, run.y)].modifier.insert(hover);
                    }
                }
                _ => {}
            }
        }
        self.paint_bars(buffer, theme, plain);
    }

    fn lists(&self) -> Vec<ListArea> {
        let mut lists: Vec<ListArea> = Vec::new();
        for run in &self.runs {
            let Some(target) = self.targets.get(run.id) else { continue };
            let Some(scroll) = &target.list else { continue };
            let index = match lists.iter().position(|list| list.scroll == *scroll) {
                Some(index) => index,
                None => {
                    lists.push(ListArea { scroll: scroll.clone(), left: run.x0, bar: None, top: run.y, bottom: run.y, track: None });
                    lists.len() - 1
                }
            };
            let list = &mut lists[index];
            list.left = list.left.min(run.x0);
            list.top = list.top.min(run.y);
            list.bottom = list.bottom.max(run.y);
            if let Look::Bar(part) = target.look {
                if part != Part::Gap {
                    list.bar = Some(run.x0);
                }
                if matches!(part, Part::Track | Part::Thumb) {
                    list.track = Some(list.track.map_or((run.y, run.y), |(top, bottom)| (top.min(run.y), bottom.max(run.y))));
                }
            }
        }
        lists
    }

    fn paint_bars(&self, buffer: &mut Buffer, theme: &Theme, plain: bool) {
        let lists = self.lists();
        for list in &lists {
            let Some(bar_x) = list.bar else { continue };
            let dragging = matches!(&self.capture, Some(Capture::Track { scroll, .. }) if *scroll == list.scroll);
            let over = |(x, y): (u16, u16)| (list.left..=bar_x).contains(&x) && (list.top..=list.bottom).contains(&y);
            let shown = dragging || self.pointer.is_some_and(over);
            let on_track = self.pointer.is_some_and(|(x, y)| x == bar_x && list.track.is_some_and(|(top, bottom)| (top..=bottom).contains(&y)));
            let bar = list.scroll.bar();
            for run in &self.runs {
                let Some(target) = self.targets.get(run.id) else { continue };
                let Look::Bar(part) = target.look else { continue };
                if target.list.as_ref() != Some(&list.scroll) {
                    continue;
                }
                if !shown {
                    for x in run.x0..=run.x1 {
                        let cell = &mut buffer[(x, run.y)];
                        cell.set_symbol(" ");
                        cell.fg = Color::Reset;
                        if !list.scroll.is_pane() {
                            cell.bg = Color::Reset;
                        }
                        cell.modifier = Modifier::empty();
                    }
                    continue;
                }
                match part {
                    Part::Thumb if dragging || on_track => buffer[(run.x0, run.y)].fg = theme.suggestion,
                    Part::Up | Part::Down => {
                        let down = part == Part::Down;
                        let held = matches!(&self.capture, Some(Capture::Arrow { scroll, down: way, .. }) if *scroll == list.scroll && *way == down);
                        let cell = &mut buffer[(run.x0, run.y)];
                        if held {
                            cell.bg = theme.text;
                            cell.fg = super::ask_dialog::inverse_text(theme);
                            cell.modifier.remove(Modifier::DIM | theme.dim_mod);
                        } else if self.pointer == Some((run.x0, run.y)) && bar.is_some_and(|bar| arrow_enabled(&bar, down)) {
                            if plain {
                                cell.modifier.insert(Modifier::REVERSED);
                            } else {
                                cell.bg = theme.user_bg;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn run_at(&self, x: u16, y: u16) -> Option<&Run> {
        self.runs.iter().find(|run| {
            let reach = match self.targets.get(run.id).map(|target| target.look) {
                Some(Look::Button) => run.x1.saturating_add(1),
                _ => run.x1,
            };
            run.y == y && (run.x0..=reach).contains(&x)
        })
    }

    fn mark_at(&self, x: u16, y: u16) -> Option<usize> {
        self.marks.iter().find(|(row, first, last, _)| *row == y && (*first..=*last).contains(&x)).map(|(_, _, _, id)| *id)
    }

    fn pointer_target(&self) -> Option<(ratatui::layout::Position, bool)> {
        let (x, y) = self.pointer?;
        let clickable = self.run_at(x, y)
            .and_then(|run| self.targets.get(run.id))
            .is_some_and(|target| !matches!(target.look, Look::Area | Look::Bar(Part::Gap)));
        Some((ratatui::layout::Position { x, y }, clickable))
    }

    fn client_at(&self, x: u16, y: u16) -> Option<(u64, u16, u16, bool)> {
        let run = self.run_at(x, y)?;
        let Action::Client { id, row, keys } = self.targets.get(run.id)?.action else { return None };
        let origin = self.float_origins.get(&run.id).copied().unwrap_or(run.x0);
        Some((id, x.saturating_sub(origin), row, keys))
    }

    fn client_pointer(&mut self, mouse: crossterm::event::MouseEvent, mut send: impl FnMut(u64, serde_json::Value)) {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind as Kind};
        use serde_json::json;
        let (kind, button) = match mouse.kind {
            Kind::Moved => ("move", None),
            Kind::Drag(button) => ("move", Some(button)),
            Kind::Down(button) => ("down", Some(button)),
            Kind::Up(button) => ("up", Some(button)),
            _ => return,
        };
        let target = self.client_at(mouse.column, mouse.row);
        if kind == "down" {
            self.key_client = target.filter(|t| t.3).map(|t| t.0);
        }
        if let Some((last, x, y)) = self.client {
            if target.is_none_or(|t| t.0 != last) {
                send(last, json!({"type":"leave","x":x,"y":y}));
                self.client = None;
            }
        }
        let Some((id, x, y, _)) = target else { return };
        if self.client.is_none() {
            send(id, json!({"type":"enter","x":0,"y":0}));
        }
        self.client = Some((id, x, y));
        let mut event = json!({"type":kind,"x":x,"y":y});
        if let Some(button) = button {
            event["button"] = json!(match button {
                MouseButton::Left => "left", MouseButton::Right => "right", MouseButton::Middle => "middle",
            });
        }
        for (key, modifier) in [("shift", KeyModifiers::SHIFT), ("alt", KeyModifiers::ALT), ("ctrl", KeyModifiers::CONTROL)] {
            if mouse.modifiers.contains(modifier) { event[key] = json!(true); }
        }
        send(id, event);
    }

    pub(super) fn hover(&mut self, x: u16, y: u16) -> bool {
        self.pointer = Some((x, y));
        self.end_capture();
        self.run_at(x, y).is_some()
    }

    pub(super) fn wheel(&self, x: u16, y: u16, down: bool) -> Option<Action> {
        if !self.fullscreen {
            return None;
        }
        let run = self.run_at(x, y)?;
        let scroll = self.targets.get(run.id)?.list.clone()?;
        scroll.bar()?;
        Some(Action::List(scroll, Cmd::By(if down { 1 } else { -1 }), Vec::new()))
    }

    pub(super) fn press(&mut self, x: u16, y: u16, now: Instant) -> bool {
        if !self.fullscreen {
            return false;
        }
        self.end_capture();
        let Some(run) = self.run_at(x, y) else { return false };
        let Some(target) = self.targets.get(run.id) else { return false };
        let (Look::Bar(part), Some(scroll)) = (target.look, target.list.clone()) else { return false };
        let Some(bar) = scroll.bar() else { return false };
        match part {
            Part::Gap => false,
            Part::Up | Part::Down => {
                let down = part == Part::Down;
                if !arrow_enabled(&bar, down) {
                    return false;
                }
                self.capture = Some(Capture::Arrow { scroll: scroll.clone(), down, at: (x, y), acted: false });
                self.pending.push(Pending { action: step(&scroll, down), at: now + REPEAT_AFTER, wait: Wait::Repeat });
                true
            }
            Part::Track | Part::Thumb => {
                let track_row = self.lists().into_iter().find(|list| list.scroll == scroll).and_then(|list| list.track).map_or(y, |(top, _)| top);
                let height = if bar.arrows && bar.height >= 5 { bar.height - 2 } else { bar.height };
                let (top, size) = super::option_list::thumb(bar.offset, bar.visible, bar.total, height);
                let local = i64::from(y) - i64::from(track_row);
                let on_thumb = local >= top as i64 && local < (top + size) as i64;
                let mut capture = Capture::Track {
                    scroll,
                    track_row,
                    visible: bar.visible,
                    total: bar.total,
                    height,
                    grab: if on_thumb { local - top as i64 } else { (size / 2) as i64 },
                    asked: bar.offset,
                    jump: (!on_thumb).then_some((x, y)),
                };
                if on_thumb {
                    self.seek(&mut capture, y, true);
                }
                self.capture = Some(capture);
                true
            }
        }
    }

    fn seek(&mut self, capture: &mut Capture, row: u16, silent: bool) {
        let Capture::Track { scroll, track_row, visible, total, height, grab, asked, .. } = capture else { return };
        let top = i64::from(row) - i64::from(*track_row) - *grab;
        let offset = super::option_list::bar_offset(top, *visible, *total, *height);
        let offset = if offset >= total.saturating_sub(*visible) { total.saturating_sub(*visible) } else { offset };
        if offset == *asked {
            return;
        }
        *asked = offset;
        if !silent {
            self.pending.push(Pending { action: Action::List(scroll.clone(), Cmd::Bar(offset), Vec::new()), at: Instant::now(), wait: Wait::Queued });
        }
    }

    pub(super) fn drag(&mut self, y: u16) -> bool {
        let Some(mut capture) = self.capture.take() else { return false };
        // A jump becomes a drag once the pointer leaves its row's
        // neighbours.
        let moved = match &mut capture {
            Capture::Track { jump, .. } => {
                if jump.is_some_and(|(_, row)| row.abs_diff(y) <= CLICK_SLOP) {
                    false
                } else {
                    *jump = None;
                    true
                }
            }
            Capture::Arrow { .. } => false,
        };
        if moved {
            self.seek(&mut capture, y, false);
        }
        self.capture = Some(capture);
        true
    }

    pub(super) fn release(&mut self, x: u16, y: u16) -> bool {
        match self.capture.take() {
            Some(Capture::Track { scroll, track_row, visible, total, height, grab, jump, .. }) => {
                if let Some((col, row)) = jump {
                    if col.abs_diff(x) <= CLICK_SLOP && row.abs_diff(y) <= CLICK_SLOP {
                        let asked = scroll.bar().map_or(0, |bar| bar.offset);
                        let mut capture = Capture::Track { scroll, track_row, visible, total, height, grab, asked, jump: None };
                        self.seek(&mut capture, y, false);
                    }
                }
                true
            }
            Some(Capture::Arrow { scroll, down, at, acted }) => {
                self.pending.retain(|pending| pending.wait != Wait::Repeat);
                if !acted && at.0.abs_diff(x) <= CLICK_SLOP && at.1.abs_diff(y) <= CLICK_SLOP {
                    self.pending.push(Pending { action: step(&scroll, down), at: Instant::now(), wait: Wait::Queued });
                }
                true
            }
            None => false,
        }
    }

    pub(super) fn click(&mut self, x: u16, y: u16, activation: bool, now: Instant) -> Click {
        if !self.fullscreen {
            return Click::Missed;
        }
        let Some(run) = self.run_at(x, y).cloned() else { return Click::Missed };
        let Some(target) = self.targets.get(run.id).cloned() else { return Click::Missed };
        match target.look {
            Look::Button => {
                if self.pending.iter().any(|pending| matches!(pending.wait, Wait::Press(id, _) if id == run.id)) {
                    return Click::Taken;
                }
                self.last_press = Some((y, now));
                self.pending.push(Pending { action: target.action, at: now + PRESS_FLASH, wait: Wait::Press(run.id, y) });
                Click::Taken
            }
            Look::Option(_) => {
                let stray_second = self.last_press.is_some_and(|(row, at)| row == y && now.saturating_duration_since(at) < STRAY_AFTER_PRESS);
                if activation || stray_second {
                    return Click::Taken;
                }
                Click::Act(target.action)
            }
            Look::Item { expanded } => {
                let at = usize::from(x.saturating_sub(run.x0));
                let blank = run.blank.get(at).copied().unwrap_or(true)
                    && !(run.blank[..at.min(run.blank.len())].iter().any(|blank| !blank)
                        && run.blank.get(at + 1..).is_some_and(|rest| rest.iter().any(|blank| !blank)));
                if blank {
                    return Click::Taken;
                }
                if let Some(index) = self.pending.iter().position(|pending| pending.wait == Wait::Collapse && pending.action == target.action) {
                    self.pending.remove(index);
                    return Click::Act(target.action);
                }
                if !expanded {
                    return Click::Act(target.action);
                }
                self.pending.push(Pending { action: target.action, at: now + COLLAPSE_WAIT, wait: Wait::Collapse });
                Click::Taken
            }
            Look::Tab { .. } => Click::Act(target.action),
            Look::Bar(_) | Look::Area => Click::Missed,
        }
    }

    pub(super) fn selection_started(&mut self) {
        self.pending.retain(|pending| pending.wait != Wait::Collapse);
    }

    pub(super) fn queue(&mut self, action: Action, now: Instant) {
        self.pending.push(Pending { action, at: now, wait: Wait::Queued });
    }

    pub(super) fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn due(&mut self, now: Instant) -> Vec<Action> {
        let (ready, waiting): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut self.pending).into_iter().partition(|pending| pending.at <= now);
        self.pending = waiting;
        let mut out = Vec::new();
        for pending in ready {
            if pending.wait != Wait::Repeat {
                out.push(pending.action);
                continue;
            }
            let Some(Capture::Arrow { scroll, down, acted, .. }) = self.capture.as_mut() else { continue };
            *acted = true;
            if scroll.bar().is_some_and(|bar| arrow_enabled(&bar, *down)) {
                self.pending.push(Pending { action: pending.action.clone(), at: now + REPEAT_EVERY, wait: Wait::Repeat });
                out.push(pending.action);
            }
        }
        out
    }
}

fn step(scroll: &Scroll, down: bool) -> Action {
    Action::List(scroll.clone(), Cmd::By(if down { 1 } else { -1 }), Vec::new())
}

fn arrow_enabled(bar: &super::option_list::Bar, down: bool) -> bool {
    if down { bar.offset + bar.visible < bar.total } else { bar.offset > 0 }
}

#[cfg(not(test))]
static AREAS: parking_lot::Mutex<Option<Areas>> = parking_lot::Mutex::new(None);

#[cfg(test)]
thread_local! {
    static AREAS: std::cell::RefCell<Areas> = std::cell::RefCell::new(Areas::default());
}

#[cfg(not(test))]
fn with<T>(f: impl FnOnce(&mut Areas) -> T) -> T {
    f(AREAS.lock().get_or_insert_with(Areas::default))
}

#[cfg(test)]
fn with<T>(f: impl FnOnce(&mut Areas) -> T) -> T {
    AREAS.with(|areas| f(&mut areas.borrow_mut()))
}

thread_local! {
    static FULLSCREEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn begin(fullscreen: bool) {
    FULLSCREEN.set(fullscreen);
    with(|areas| areas.begin(fullscreen));
}

pub(super) fn fullscreen() -> bool {
    FULLSCREEN.get()
}

pub(super) fn float_origin(tag: Color, x: u16) {
    if let Color::Rgb(TAG, high, low) = tag {
        with(|areas| {
            let id = (usize::from(high) << 8) | usize::from(low);
            areas.float_origins.entry(id).or_insert(x);
        });
    }
}

pub(super) fn mark(target: Target) -> Style {
    with(|areas| areas.mark(target))
}

pub(super) fn tag_rows(lines: &mut [ratatui::text::Line<'static>], target: &Target, left: usize, right: usize) {
    let mark = mark(target.clone());
    if mark.underline_color.is_none() {
        return;
    }
    for line in lines {
        let mut column = 0;
        for span in &mut line.spans {
            let start = column;
            column += span.width();
            if start >= left && span.style.underline_color.is_none() {
                span.style = span.style.patch(mark);
            }
        }
        if right > column {
            line.spans.push(ratatui::text::Span::styled(" ".repeat(right - column), mark));
        }
    }
}

pub(super) fn tag_line(line: &mut ratatui::text::Line<'static>, target: &Target) {
    let mark = mark(target.clone());
    if mark.underline_color.is_none() {
        return;
    }
    for span in &mut line.spans {
        if span.style.underline_color.is_none() {
            span.style = span.style.patch(mark);
        }
    }
}

pub(super) fn tab(title: &str, current: bool, focused: bool, color: Color, theme: &Theme, keys: Option<Vec<KeyEvent>>) -> ratatui::text::Span<'static> {
    let pill = current && focused;
    let mut style = if pill {
        Style::default().fg(super::ask_dialog::inverse_text(theme)).bg(color).add_modifier(Modifier::BOLD)
    } else if current {
        Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        Style::default()
    };
    if let Some(keys) = keys {
        style = style.patch(mark(Target::tab(keys, !pill)));
    }
    if current && style.underline_color.is_none() {
        style = style.patch(crate::terminal_io::screen_reader::selected(title));
    }
    ratatui::text::Span::styled(format!(" {title} "), style)
}

pub(super) fn tab_steps(next: KeyCode, from: usize, to: usize, count: usize) -> Vec<KeyEvent> {
    let count = count.max(1);
    presses(next, (to % count + count - from % count) % count)
}

pub(super) fn finish(buffer: &mut Buffer, theme: &Theme, plain: bool) {
    with(|areas| areas.finish(buffer, theme, plain, Instant::now()));
}

pub(super) fn mark_at(x: u16, y: u16) -> Option<usize> {
    with(|areas| areas.mark_at(x, y))
}

pub(super) fn client_pointer(mouse: crossterm::event::MouseEvent) {
    with(|areas| areas.client_pointer(mouse, |id, event| crate::mods::client::send(id, "pointer", event)));
}

pub(super) fn client_key(key: KeyEvent) -> bool {
    use crossterm::event::KeyModifiers;
    with(|areas| {
        let Some(id) = areas.key_client else { return false };
        if key.code == KeyCode::Esc || !areas.runs.iter().any(|run| {
            matches!(areas.targets.get(run.id).map(|t| &t.action), Some(Action::Client { id: target, keys: true, .. }) if *target == id)
        }) {
            areas.key_client = None;
            return false;
        }
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) { return false; }
        let text = match key.code {
            KeyCode::Char(' ') => "space".into(),
            KeyCode::Char(ch) => ch.to_string(),
            KeyCode::Enter => "return".into(),
            KeyCode::Delete => "delete".into(),
            KeyCode::PageUp => "pageup".into(), KeyCode::PageDown => "pagedown".into(),
            KeyCode::Home => "home".into(), KeyCode::End => "end".into(),
            KeyCode::Backspace => "backspace".into(),
            KeyCode::Up => "up".into(), KeyCode::Down => "down".into(),
            KeyCode::Left => "left".into(), KeyCode::Right => "right".into(),
            _ => return false,
        };
        let mut event = serde_json::json!({"key":text});
        if key.modifiers.contains(KeyModifiers::SHIFT) { event["shift"] = true.into(); }
        crate::mods::client::send(id, "key", event);
        true
    })
}

pub(super) fn hover(x: u16, y: u16) -> bool {
    with(|areas| areas.hover(x, y))
}

pub(super) fn pointer_target() -> Option<(ratatui::layout::Position, bool)> {
    with(|areas| areas.pointer_target())
}

pub(super) fn tracking() -> bool {
    with(|areas| areas.marking)
}

pub(super) fn wheel(x: u16, y: u16, down: bool) -> bool {
    with(|areas| match areas.wheel(x, y, down) {
        Some(action) => {
            areas.queue(action, Instant::now());
            true
        }
        None => false,
    })
}

pub(super) fn press(x: u16, y: u16) -> bool {
    with(|areas| areas.press(x, y, Instant::now()))
}

pub(super) fn end_capture() {
    with(Areas::end_capture);
}

pub(super) fn drag(y: u16) -> bool {
    with(|areas| areas.drag(y))
}

pub(super) fn release(x: u16, y: u16) -> bool {
    with(|areas| areas.release(x, y))
}

pub(super) fn click(x: u16, y: u16, activation: bool) -> Click {
    match with(|areas| areas.click(x, y, activation, Instant::now())) {
        Click::Act(Action::ModPress { component, request, plugin, key }) => {
            if plugin == crate::mods::you_should_know::ID && component == "AbovePrompt" {
                return Click::Act(Action::ModPress { component, request, plugin, key });
            }
            crate::mods::ui::press(&plugin, &key, &component, &request, None);
            Click::Taken
        }
        Click::Act(Action::ClosePane(id)) => {
            crate::mods::ui::close_by_person(&id);
            Click::Taken
        }
        Click::Act(Action::Pane(id)) => {
            crate::mods::ui::show_pane(&id);
            Click::Taken
        }
        click => click,
    }
}

pub(super) fn selection_started() {
    with(Areas::selection_started);
}

pub(super) fn queue(action: Action) {
    with(|areas| areas.queue(action, Instant::now()));
}

pub(super) fn waiting() -> bool {
    with(|areas| areas.waiting())
}

pub(super) fn due() -> Vec<Action> {
    with(|areas| areas.due(Instant::now()))
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Paragraph, Widget};

    use super::*;

    fn frame(areas: &mut Areas, lines: Vec<Line<'static>>, theme: &Theme, now: Instant) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, lines.len().max(1) as u16));
        Paragraph::new(lines).render(buffer.area, &mut buffer);
        areas.finish(&mut buffer, theme, false, now);
        buffer
    }

    #[test]
    fn floating_client_replays_local_pointer_positions_and_leaves_at_the_last_position() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind as Kind};
        use serde_json::json;
        let mut areas = Areas::default();
        areas.begin(true);
        let mark = areas.mark(Target {
            action: Action::Client { id: 11, row: 2, keys: false },
            look: Look::Tab { hover: Modifier::empty() }, list: None,
        });
        let row = Line::from(vec![Span::raw("    "), Span::styled("board", mark)]);
        frame(&mut areas, vec![row], &Theme::default(), Instant::now());
        let mut replay = Vec::new();
        for (kind, column) in [(Kind::Moved, 5), (Kind::Down(MouseButton::Left), 6), (Kind::Up(MouseButton::Left), 6), (Kind::Moved, 9)] {
            let mouse = MouseEvent { kind, column, row: 0, modifiers: crossterm::event::KeyModifiers::empty() };
            areas.client_pointer(mouse, |id, event| { assert_eq!(id, 11); replay.push(event); });
        }
        assert_eq!(json!(replay), json!([
            {"type":"enter","x":0,"y":0},
            {"type":"move","x":1,"y":2},
            {"type":"down","button":"left","x":2,"y":2},
            {"type":"up","button":"left","x":2,"y":2},
            {"type":"leave","x":2,"y":2}
        ]));
    }

    #[test]
    fn clipped_client_preserves_the_source_column_and_ignores_transparent_padding() {
        let area = Rect::new(0, 0, 100, 30);
        let mut target = Buffer::empty(area);
        let mut layer = Buffer::empty(Rect::new(52, 22, 48, 2));
        begin(true);
        let style = mark(Target {
            action: Action::Client { id: 11, row: 0, keys: false },
            look: Look::Tab { hover: Modifier::empty() }, list: None,
        });
        layer.set_string(52, 22, format!("{:<48}", "STATE:48x2"), style);
        super::super::mod_render::PromptFloatClip {
            transcript: Rect::new(60, 17, 40, 8), prompt: Rect::new(0, 26, 96, 3),
            own_cell: Rect::new(97, 26, 3, 4), protected_rows: &[], other_cells: &[],
        }.paint(&mut target, &layer, false);
        finish(&mut target, &Theme::default(), false);
        let row: String = (0..100).map(|x| target[(x, 22)].symbol()).collect();
        assert_eq!(row.trim_end(), format!("{}x2", " ".repeat(60)));
        with(|areas| {
            assert_eq!(areas.client_at(60, 22), Some((11, 8, 0, false)));
            assert_eq!(areas.client_at(64, 22), None);
        });
        begin(false);
    }

    fn more_row(areas: &mut Areas) -> Line<'static> {
        let style = areas.mark(Target::button(presses(KeyCode::Up, 3)));
        Line::from(vec![Span::raw(" "), Span::styled(" \u{2191} 3 more", style)])
    }

    fn list_rows(areas: &mut Areas, scroll: &Scroll) -> Vec<Line<'static>> {
        use super::super::option_list::{bar_parts, Lines};
        scroll.frame(Lines::rows(30, 10, 1), (0..30).collect(), 0, Some(12), true);
        let bar = scroll.bar().unwrap();
        bar_parts(&bar)
            .into_iter()
            .map(|part| {
                let glyph = match part {
                    Part::Up => "\u{2191}",
                    Part::Down => "\u{2193}",
                    Part::Thumb => "\u{2503}",
                    _ => "\u{2502}",
                };
                Line::from(vec![
                    Span::styled(format!("{:<18}", "row"), areas.mark(Target::area(scroll))),
                    Span::styled(" ", areas.mark(Target::bar(Part::Gap, scroll))),
                    Span::styled(glyph, areas.mark(Target::bar(part, scroll))),
                ])
            })
            .collect()
    }

    #[test]
    fn mod_buttons_hit_the_painted_row_after_clipping_and_scrolling() {
        use super::super::mod_render::{draw_at, Context};
        let theme = Theme::default();
        let tree = serde_json::json!({"type":"Box","props":{"overflowY":"scroll"},"children":[
            "offscreen",
            {"type":"Button","props":{"key":"one","label":"One"},"press":{"plugin":"test"}},
            {"type":"Button","props":{"key":"two","label":"Two"},"press":{"plugin":"test"}}
        ]});
        let context = Context { theme: &theme, engine: &|_| vec![], focused: None, frame: 0, scroll: Some((1, 2)), fields: None };
        begin(true);
        let lines = draw_at(&tree, 16, &context, Some(("Pane", "right"))).lines;
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 12));
        Paragraph::new(lines).render(Rect::new(4, 7, 16, 2), &mut buffer);
        let now = Instant::now();
        with(|areas| {
            areas.finish(&mut buffer, &theme, false, now);
            assert_eq!(areas.click(5, 6, false, now), Click::Missed);
            for (row, key) in [(7, "one"), (8, "two")] {
                areas.hover(5, row);
                assert!(areas.pointer_target().unwrap().1);
                assert_eq!(areas.click(5, row, false, now), Click::Act(Action::ModPress {
                    component: "Pane".into(), request: "right".into(), plugin: "test".into(), key: key.into(),
                }));
            }
        });
        begin(false);
    }

    #[test]
    fn pointer_shape_tracks_buttons_but_not_empty_scroll_regions() {
        let mut areas = Areas::default();
        areas.begin(true);
        let mut lines = list_rows(&mut areas, &Scroll::default());
        lines.insert(0, more_row(&mut areas));
        frame(&mut areas, lines, &Theme::default(), Instant::now());
        assert_eq!(areas.pointer_target(), None);
        areas.hover(3, 0);
        assert!(areas.pointer_target().unwrap().1);
        areas.hover(3, 1);
        assert!(!areas.pointer_target().unwrap().1);
        areas.hover(18, 1);
        assert!(!areas.pointer_target().unwrap().1);
    }

    #[test]
    fn a_list_scrollbar_shows_under_the_pointer_and_drags_jumps_and_steps() {
        let theme = Theme::default();
        let start = Instant::now();
        let scroll = Scroll::default();
        let mut areas = Areas::default();
        let draw = |areas: &mut Areas| {
            areas.begin(true);
            let lines = list_rows(areas, &scroll);
            frame(areas, lines, &theme, start)
        };
        let buffer = draw(&mut areas);
        assert_eq!(buffer[(19, 1)].symbol(), " ");
        areas.hover(3, 5);
        let buffer = draw(&mut areas);
        assert_eq!(buffer[(19, 0)].symbol(), "\u{2191}");
        assert_eq!(buffer[(19, 1)].symbol(), "\u{2503}");
        assert_ne!(buffer[(19, 1)].fg, theme.suggestion);
        areas.hover(19, 6);
        let buffer = draw(&mut areas);
        assert_eq!(buffer[(19, 1)].fg, theme.suggestion);
        assert!(areas.press(19, 8, start));
        assert!(areas.release(19, 8));
        assert_eq!(areas.due(Instant::now()), vec![Action::List(scroll.clone(), Cmd::Bar(16), Vec::new())]);
        assert!(areas.press(19, 2, start));
        assert!(areas.due(Instant::now()).is_empty());
        assert!(areas.drag(4));
        assert!(areas.release(19, 4));
        assert_eq!(areas.due(Instant::now()), vec![Action::List(scroll.clone(), Cmd::Bar(6), Vec::new())]);
        assert!(areas.press(19, 11, start));
        assert!(areas.due(start + Duration::from_millis(399)).is_empty());
        assert_eq!(areas.due(start + REPEAT_AFTER), vec![step(&scroll, true)]);
        assert!(areas.release(19, 11));
        assert!(areas.due(Instant::now() + REPEAT_EVERY).is_empty());
        assert!(areas.press(19, 11, start));
        assert!(areas.release(19, 11));
        assert_eq!(areas.due(Instant::now()), vec![step(&scroll, true)]);
        assert!(!areas.press(19, 0, start));
        assert_eq!(areas.wheel(3, 5, true), Some(step(&scroll, true)));
        assert!(!areas.release(3, 5));
    }

    #[test]
    fn a_release_the_terminal_never_reported_cancels_the_scrollbar_click() {
        let theme = Theme::default();
        let start = Instant::now();
        let scroll = Scroll::default();
        let mut areas = Areas::default();
        areas.hover(19, 6);
        areas.begin(true);
        let lines = list_rows(&mut areas, &scroll);
        frame(&mut areas, lines, &theme, start);
        assert!(areas.press(19, 8, start));
        areas.hover(19, 8);
        assert!(!areas.release(19, 8));
        assert!(areas.due(Instant::now()).is_empty());
        assert!(areas.press(19, 11, start));
        areas.hover(19, 11);
        assert!(areas.due(start + REPEAT_AFTER + REPEAT_EVERY).is_empty());
        assert!(!areas.release(19, 11));
        assert!(areas.press(19, 11, start));
        assert!(areas.press(19, 8, start));
        assert!(areas.due(start + REPEAT_AFTER + REPEAT_EVERY).is_empty());
        assert!(areas.release(19, 8));
        assert!(!areas.release(19, 8));
        areas.due(start + REPEAT_AFTER + REPEAT_EVERY);
        assert!(areas.press(19, 11, start));
        areas.begin(false);
        assert!(areas.due(start + REPEAT_AFTER + REPEAT_EVERY).is_empty());
        assert!(!areas.release(19, 11));
    }

    #[test]
    fn a_more_row_shows_pressed_then_replays_its_keys_and_drops_a_stray_second_click() {
        let theme = Theme::default();
        let start = Instant::now();
        let mut areas = Areas::default();
        areas.begin(true);
        let line = more_row(&mut areas);
        let buffer = frame(&mut areas, vec![line.clone(), Line::from("  one")], &theme, start);
        assert!(buffer.content.iter().all(|cell| !matches!(cell.underline_color, Color::Rgb(TAG, _, _))));
        assert!(areas.hover(3, 0));
        let buffer = frame(&mut areas, vec![line.clone(), Line::from("  one")], &theme, start);
        assert_eq!(buffer[(1, 0)].bg, theme.user_bg);
        assert_eq!(buffer[(10, 0)].bg, theme.user_bg);
        assert_ne!(buffer[(0, 0)].bg, theme.user_bg);
        assert_eq!(areas.click(3, 0, false, start), Click::Taken);
        let buffer = frame(&mut areas, vec![line, Line::from("  one")], &theme, start);
        assert_eq!(buffer[(3, 0)].bg, theme.text);
        assert!(areas.due(start + Duration::from_millis(100)).is_empty());
        assert_eq!(areas.due(start + PRESS_FLASH), vec![Action::Keys(presses(KeyCode::Up, 3))]);
        areas.begin(true);
        let option = areas.mark(Target::option("menu", presses(KeyCode::Enter, 1)));
        let row = Line::from(Span::styled("  pick me", option));
        frame(&mut areas, vec![row], &theme, start);
        assert_eq!(areas.click(3, 0, false, start + Duration::from_millis(200)), Click::Taken);
        assert_eq!(areas.click(3, 0, false, start + STRAY_AFTER_PRESS), Click::Act(Action::Keys(presses(KeyCode::Enter, 1))));
    }

    #[test]
    fn a_menu_accepts_immediate_clicks_but_not_window_activation() {
        let theme = Theme::default();
        let start = Instant::now();
        let mut areas = Areas::default();
        areas.begin(true);
        let style = areas.mark(Target::option("menu", presses(KeyCode::Down, 2)));
        let row = Line::from(Span::styled("  2. No", style));
        frame(&mut areas, vec![row.clone()], &theme, start);
        assert_eq!(areas.click(4, 0, true, start), Click::Taken);
        assert_eq!(areas.click(4, 0, false, start), Click::Act(Action::Keys(presses(KeyCode::Down, 2))));
        let later = start + Duration::from_secs(1);
        frame(&mut areas, vec![Line::from("prompt")], &theme, later);
        frame(&mut areas, vec![row], &theme, later);
        assert_eq!(areas.click(4, 0, false, later), Click::Act(Action::Keys(presses(KeyCode::Down, 2))));
        assert_eq!(areas.click(4, 1, false, later), Click::Missed);
        let mut classic = Areas::default();
        classic.begin(false);
        assert_eq!(classic.mark(Target::option("menu", Vec::new())), Style::default());
    }

    #[test]
    fn an_item_expands_at_once_and_collapses_after_the_wait_unless_a_selection_starts() {
        let theme = Theme::default();
        let start = Instant::now();
        let mut areas = Areas::default();
        areas.begin(true);
        let collapsed = areas.mark(Target::item(4, false));
        let line = Line::from(vec![Span::styled("  \u{203a} Message  ", theme.dim_style().patch(collapsed))]);
        frame(&mut areas, vec![line.clone()], &theme, start);
        areas.hover(4, 0);
        let buffer = frame(&mut areas, vec![line], &theme, start);
        assert_eq!(buffer[(4, 0)].fg, Color::Reset);
        assert_eq!(areas.click(1, 0, false, start), Click::Taken);
        assert_eq!(areas.click(12, 0, false, start), Click::Taken);
        assert_eq!(areas.click(3, 0, false, start), Click::Act(Action::Item(4)));
        assert_eq!(areas.click(5, 0, false, start), Click::Act(Action::Item(4)));
        areas.begin(true);
        let expanded = areas.mark(Target::item(4, true));
        frame(&mut areas, vec![Line::from(Span::styled("body text", expanded))], &theme, start);
        assert_eq!(areas.click(2, 0, false, start), Click::Taken);
        areas.selection_started();
        assert!(areas.due(start + COLLAPSE_WAIT).is_empty());
        assert_eq!(areas.click(2, 0, false, start), Click::Taken);
        assert!(areas.due(start + Duration::from_millis(249)).is_empty());
        assert_eq!(areas.due(start + COLLAPSE_WAIT), vec![Action::Item(4)]);
        assert_eq!(areas.click(2, 0, false, start), Click::Taken);
        assert_eq!(areas.click(2, 0, false, start), Click::Act(Action::Item(4)));
        assert!(!areas.waiting());
    }

    #[test]
    fn a_tab_underlines_under_the_pointer_and_acts_at_once() {
        let theme = Theme::for_name("dark");
        let mut areas = Areas::default();
        let now = Instant::now();
        let draw = |areas: &mut Areas| {
            areas.begin(true);
            let plain = areas.mark(Target::tab(presses(KeyCode::Tab, 2), true));
            let pill = areas.mark(Target::tab(Vec::new(), false));
            frame(areas, vec![Line::from(vec![Span::styled(" Usage ", plain), Span::raw(" "), Span::styled(" Config ", pill)])], &theme, now)
        };
        draw(&mut areas);
        assert!(areas.hover(2, 0));
        let buffer = draw(&mut areas);
        assert!(buffer[(2, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(!buffer[(10, 0)].modifier.contains(Modifier::UNDERLINED));
        assert_eq!(areas.click(2, 0, false, now), Click::Act(Action::Keys(presses(KeyCode::Tab, 2))));
        assert!(areas.hover(10, 0));
        let buffer = draw(&mut areas);
        assert!(!buffer[(10, 0)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn a_focused_tab_pill_takes_the_themes_inverse_text() {
        for name in ["light", "light-daltonized", "light-ansi", "dark", "dark-ansi"] {
            let theme = Theme::for_name(name);
            let span = tab("Status", true, true, theme.suggestion, &theme, None);
            assert_eq!(span.content, " Status ");
            assert_eq!(span.style.fg, Some(super::super::ask_dialog::inverse_text(&theme)), "{name}");
            assert_eq!(span.style.bg, Some(theme.suggestion));
            let black = matches!(span.style.fg, Some(Color::Black | Color::Indexed(16) | Color::Rgb(0, 0, 0)));
            assert_eq!(black, !name.starts_with("light"), "{name}");
        }
        let theme = Theme::for_name("dark");
        let shown = tab("Status", true, false, theme.suggestion, &theme, None);
        assert_eq!(shown.style, Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED));
        assert_eq!(tab("Config", false, true, theme.suggestion, &theme, None).style, Style::default());
        assert_eq!(tab_steps(KeyCode::Tab, 3, 1, 4), presses(KeyCode::Tab, 2));
    }
}
