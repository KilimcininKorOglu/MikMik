use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::markdown::{self, Theme};

pub(super) fn clean_suggestion(text: &str) -> Option<String> {
    let text = super::prompt_invisible::strip(text).0;
    (!text.trim().is_empty()).then_some(text)
}

impl super::App {
    pub(super) fn service_mod_suggestions(&mut self) {
        crate::mods::prompt_box::service_suggestions(|text| {
            if !self.input.text.is_empty() || self.streaming || self.agent.is_some() {
                return false;
            }
            let Some(text) = clean_suggestion(text) else { return false };
            self.suggestion_offered = None;
            self.prompt_suggestion = Some(text);
            super::frame_clock::changed();
            true
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tag {
    Button,
    Input,
    Select,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Focusable {
    pub tag: Tag,
    pub plugin: String,
    pub key: String,
    pub hotkey: Option<char>,
    pub dismisses: bool,
    pub auto_focus: bool,
    pub value: Option<String>,
    pub options: Vec<(String, Option<String>)>,
    pub rows: usize,
}

impl Focusable {
    #[cfg(test)]
    pub(super) fn button(plugin: &str, key: &str, hotkey: Option<char>) -> Focusable {
        Focusable { tag: Tag::Button, plugin: plugin.into(), key: key.into(), hotkey, dismisses: false, auto_focus: false, value: None, options: Vec::new(), rows: 1 }
    }

    fn at(&self) -> (String, String) {
        (self.plugin.clone(), self.key.clone())
    }

    pub(super) fn context(&self, site: &'static str) -> &'static str {
        match self.tag {
            Tag::Input => "AbovePromptInput",
            Tag::Select => "AbovePromptSelect",
            Tag::Button => site,
        }
    }
}

const SELECT_ROWS: usize = 8;
const INPUT_COLUMNS: usize = 12;

fn option_window(count: usize, highlight: usize) -> (usize, usize, usize) {
    let first = (highlight + 1).saturating_sub(SELECT_ROWS);
    let size = SELECT_ROWS.min(count.saturating_sub(first));
    (first, size, count - first - size)
}

#[derive(Clone, Debug, Default, PartialEq)]
struct SelectState {
    at: (String, String),
    open: bool,
    highlight: usize,
}

#[derive(Debug, Default)]
pub(super) struct Fields {
    typed: HashMap<(String, String), String>,
    picked: HashMap<(String, String), String>,
    cursor: Option<((String, String), usize)>,
    select: Option<SelectState>,
    drawn: HashMap<(String, String), Option<String>>,
    submitting: HashSet<(String, String)>,
    scroll_box: std::sync::OnceLock<super::option_list::Scroll>,
}

#[derive(Debug, PartialEq)]
pub(super) enum FieldKey {
    Pass,
    Taken,
    Changed(String),
    Step(isize),
    Leave,
}

impl Fields {
    pub(super) fn text(&self, field: &Focusable) -> String {
        self.typed.get(&field.at()).cloned().or_else(|| field.value.clone()).unwrap_or_default()
    }

    fn picked(&self, field: &Focusable) -> Option<String> {
        self.picked.get(&field.at()).cloned().or_else(|| field.value.clone())
    }

    fn cursor(&self, field: &Focusable) -> usize {
        let end = self.text(field).chars().count();
        self.cursor.as_ref().filter(|(at, _)| *at == field.at()).map_or(end, |(_, cursor)| (*cursor).min(end))
    }

    fn open_highlight(&self, field: &Focusable) -> Option<usize> {
        self.select.as_ref().filter(|state| state.open && state.at == field.at()).map(|state| state.highlight.min(field.options.len().saturating_sub(1)))
    }

    pub(super) fn open_rows(&self, focused: Option<&Focusable>) -> usize {
        focused.and_then(|field| self.open_highlight(field).map(|highlight| {
            let (_, size, hidden) = option_window(field.options.len(), highlight);
            size + usize::from(hidden > 0)
        })).unwrap_or(0)
    }

    pub(super) fn breaks_line(&self, field: &Focusable, key: &KeyEvent) -> bool {
        field.tag == Tag::Input && field.rows > 1 && key.code == KeyCode::Enter && (key.modifiers.contains(KeyModifiers::SHIFT) || {
            let cursor = self.cursor(field);
            cursor > 0 && self.text(field).chars().nth(cursor - 1) == Some('\\')
        })
    }

    pub(super) fn focus(&mut self, focused: Option<&Focusable>) {
        match focused {
            Some(field) if field.tag == Tag::Select => {
                if self.select.as_ref().map(|state| &state.at) != Some(&field.at()) {
                    let picked = self.picked(field);
                    let highlight = field.options.iter().position(|(value, _)| Some(value) == picked.as_ref()).unwrap_or(0);
                    self.select = Some(SelectState { at: field.at(), open: true, highlight });
                }
            }
            _ => self.select = None,
        }
        match focused {
            Some(field) if field.tag == Tag::Input => {
                if self.cursor.as_ref().map(|(at, _)| at) != Some(&field.at()) {
                    self.cursor = Some((field.at(), self.text(field).chars().count()));
                }
            }
            _ => self.cursor = None,
        }
    }

    pub(super) fn drawn(&mut self, focusables: &[Focusable]) -> bool {
        let mut dropped = false;
        for field in focusables.iter().filter(|field| field.tag != Tag::Button) {
            let at = field.at();
            if self.drawn.get(&at).is_some_and(|before| *before != field.value) {
                let held = if field.tag == Tag::Input { &mut self.typed } else { &mut self.picked };
                dropped |= held.remove(&at).is_some();
            }
            self.drawn.insert(at, field.value.clone());
        }
        dropped
    }

    fn edit(&mut self, field: &Focusable, text: String, cursor: usize) -> FieldKey {
        self.cursor = Some((field.at(), cursor));
        self.typed.insert(field.at(), text.clone());
        FieldKey::Changed(text)
    }

    pub(super) fn paste(&mut self, field: &Focusable, text: &str) -> FieldKey {
        let text = if field.rows > 1 { text.replace("\r\n", "\n").replace('\r', "\n") } else { text.to_string() };
        if text.is_empty() {
            return FieldKey::Taken;
        }
        let mut chars: Vec<char> = self.text(field).chars().collect();
        let cursor = self.cursor(field);
        let added = text.chars().count();
        chars.splice(cursor..cursor, text.chars());
        self.edit(field, chars.into_iter().collect(), cursor + added)
    }

    pub(super) fn input_key(&mut self, field: &Focusable, key: &KeyEvent) -> FieldKey {
        let text = self.text(field);
        let mut chars: Vec<char> = text.chars().collect();
        let cursor = self.cursor(field);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
        let word_start = |chars: &[char], from: usize| {
            let mut at = from;
            while at > 0 && chars[at - 1].is_whitespace() {
                at -= 1;
            }
            while at > 0 && !chars[at - 1].is_whitespace() {
                at -= 1;
            }
            at
        };
        let word_end = |chars: &[char], from: usize| {
            let mut at = from;
            while at < chars.len() && chars[at].is_whitespace() {
                at += 1;
            }
            while at < chars.len() && !chars[at].is_whitespace() {
                at += 1;
            }
            at
        };
        let line_start = chars[..cursor].iter().rposition(|c| *c == '\n').map_or(0, |at| at + 1);
        let line_end = chars[cursor..].iter().position(|c| *c == '\n').map_or(chars.len(), |at| cursor + at);
        let moved = |fields: &mut Fields, to: usize| {
            fields.cursor = Some((field.at(), to));
            FieldKey::Taken
        };
        match key.code {
            KeyCode::Backspace | KeyCode::Char('h') if key.code == KeyCode::Backspace || ctrl => {
                if cursor == 0 {
                    return FieldKey::Taken;
                }
                chars.remove(cursor - 1);
                self.edit(field, chars.into_iter().collect(), cursor - 1)
            }
            KeyCode::Delete | KeyCode::Char('d') if key.code == KeyCode::Delete || ctrl => {
                if cursor >= chars.len() {
                    return FieldKey::Taken;
                }
                chars.remove(cursor);
                self.edit(field, chars.into_iter().collect(), cursor)
            }
            KeyCode::Char('w') if ctrl => {
                let from = word_start(&chars, cursor);
                chars.drain(from..cursor);
                self.edit(field, chars.into_iter().collect(), from)
            }
            KeyCode::Char('u') if ctrl => {
                chars.drain(line_start..cursor);
                self.edit(field, chars.into_iter().collect(), line_start)
            }
            KeyCode::Char('k') if ctrl => {
                chars.drain(cursor..line_end);
                self.edit(field, chars.into_iter().collect(), cursor)
            }
            KeyCode::Left | KeyCode::Char('b') if key.code == KeyCode::Left || ctrl || alt => {
                let to = if alt || (ctrl && key.code == KeyCode::Left) { word_start(&chars, cursor) } else { cursor.saturating_sub(1) };
                moved(self, to)
            }
            KeyCode::Right | KeyCode::Char('f') if key.code == KeyCode::Right || ctrl || alt => {
                let to = if alt || (ctrl && key.code == KeyCode::Right) { word_end(&chars, cursor) } else { (cursor + 1).min(chars.len()) };
                moved(self, to)
            }
            KeyCode::Home => moved(self, line_start),
            KeyCode::Char('a') if ctrl => moved(self, line_start),
            KeyCode::End => moved(self, line_end),
            KeyCode::Char('e') if ctrl => moved(self, line_end),
            KeyCode::Up | KeyCode::Down => {
                let up = key.code == KeyCode::Up;
                // A multi-row Input moves between its lines first.
                let column = cursor - line_start;
                if field.rows > 1 && up && line_start > 0 {
                    let above = chars[..line_start - 1].iter().rposition(|c| *c == '\n').map_or(0, |at| at + 1);
                    return moved(self, (above + column).min(line_start - 1));
                }
                if field.rows > 1 && !up && line_end < chars.len() {
                    let below_end = chars[line_end + 1..].iter().position(|c| *c == '\n').map_or(chars.len(), |at| line_end + 1 + at);
                    return moved(self, (line_end + 1 + column).min(below_end));
                }
                FieldKey::Step(if up { -1 } else { 1 })
            }
            KeyCode::Enter if field.rows > 1 && (key.modifiers.contains(KeyModifiers::SHIFT) || (cursor > 0 && chars[cursor - 1] == '\\')) => {
                // A multi-row Input breaks the line on shift+Enter or after
                // a backslash (which the break replaces).
                let at = if key.modifiers.contains(KeyModifiers::SHIFT) { cursor } else { cursor - 1 };
                chars.drain(at..cursor);
                chars.insert(at, '\n');
                self.edit(field, chars.into_iter().collect(), at + 1)
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                chars.insert(cursor, c);
                self.edit(field, chars.into_iter().collect(), cursor + 1)
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Char(_) if ctrl || alt || matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) => FieldKey::Taken,
            _ => FieldKey::Pass,
        }
    }

    pub(super) fn submit(&mut self, field: &Focusable) -> Option<String> {
        if !self.submitting.insert(field.at()) {
            return None;
        }
        Some(self.text(field))
    }

    pub(super) fn submitted(&mut self, field: &Focusable, sent: &str, answered: bool) {
        self.submitting.remove(&field.at());
        if answered && self.text(field) == sent {
            self.typed.insert(field.at(), String::new());
            if self.cursor.as_ref().is_some_and(|(at, _)| *at == field.at()) {
                self.cursor = Some((field.at(), 0));
            }
        }
    }

    fn select_state(&mut self, field: &Focusable) -> &mut SelectState {
        if self.select.as_ref().map(|state| &state.at) != Some(&field.at()) {
            self.select = None;
            self.focus(Some(field));
        }
        self.select.as_mut().expect("a Select's state")
    }

    pub(super) fn select_move(&mut self, field: &Focusable, by: isize) {
        let count = field.options.len().max(1) as isize;
        let state = self.select_state(field);
        if state.open {
            let at = state.highlight.min(count as usize - 1) as isize;
            state.highlight = (at + by).rem_euclid(count) as usize;
        } else {
            state.open = true;
        }
    }

    pub(super) fn select_press(&mut self, field: &Focusable) -> Option<String> {
        let state = self.select_state(field);
        let option = field.options.get(state.highlight.min(field.options.len().saturating_sub(1)));
        let (true, Some((value, _))) = (state.open, option) else {
            state.open = true;
            return None;
        };
        state.open = false;
        let value = value.clone();
        self.picked.insert(field.at(), value.clone());
        Some(value)
    }

    pub(super) fn selected(&mut self, field: &Focusable, sent: &str, answer: Option<String>) {
        if let Some(value) = answer.filter(|_| self.picked.get(&field.at()).map(String::as_str) == Some(sent)) {
            self.picked.insert(field.at(), value);
        }
    }

    pub(super) fn select_key(&mut self, field: &Focusable, key: &KeyEvent, working: bool) -> FieldKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            if working {
                return FieldKey::Pass;
            }
            let state = self.select_state(field);
            if state.open {
                state.open = false;
                return FieldKey::Taken;
            }
            return FieldKey::Leave;
        }
        let KeyCode::Char(typed) = key.code else { return FieldKey::Pass };
        if ctrl || key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META) || typed.is_control() || typed.is_whitespace() {
            return FieldKey::Pass;
        }
        let wanted: String = typed.to_lowercase().collect();
        let count = field.options.len();
        let state = self.select_state(field);
        let from = if state.open { state.highlight.min(count.saturating_sub(1)) as isize } else { -1 };
        let next = (0..count).map(|step| ((from + 1 + step as isize).rem_euclid(count as isize)) as usize).find(|&at| {
            let (value, label) = &field.options[at];
            label.as_deref().unwrap_or(value).to_lowercase().starts_with(&wanted)
        });
        if let Some(at) = next {
            state.highlight = at;
            state.open = true;
        }
        FieldKey::Taken
    }
}

pub(super) struct Context<'a> {
    pub theme: &'a Theme,
    pub engine: &'a dyn Fn(usize) -> Vec<Line<'static>>,
    pub focused: Option<&'a str>,
    pub frame: usize,
    pub scroll: Option<(usize, usize)>,
    pub fields: Option<&'a Fields>,
}

pub(super) struct Drawing {
    pub lines: Vec<Line<'static>>,
    pub focusables: Vec<Focusable>,
    pub scroll_rows: Option<usize>,
    pub focus_span: Option<(usize, usize)>,
}

pub(super) const SPINNER: [&str; 10] = ["\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}", "\u{2807}", "\u{280f}"];

pub(super) fn draw(tree: &Value, width: usize, context: &Context<'_>) -> Drawing {
    draw_at(tree, width, context, None)
}

pub(super) fn draw_at(tree: &Value, width: usize, context: &Context<'_>, site: Option<(&str, &str)>) -> Drawing {
    let mut drawer = Drawer { context, site, focusables: Vec::new(), scroll_rows: None, scroll_mark: None, sideways: false, beside: None };
    let block = drawer.node(tree, width.max(1), Style::default());
    let focus_span = drawer.scroll_mark.or(block.mark);
    Drawing { lines: block.rows.into_iter().map(Line::from).collect(), focusables: drawer.focusables, scroll_rows: drawer.scroll_rows, focus_span }
}

#[derive(Default)]
pub(super) struct ProtectedLines {
    pub ranges: Vec<std::ops::Range<usize>>,
    pub sites: Vec<(std::ops::Range<usize>, usize)>,
}

impl ProtectedLines {
    pub(super) fn selection_rows(&self, heights: &[usize], scroll: usize, area: Rect, rows: &mut Vec<(Rect, usize)>) {
        rows.clear();
        let (mut line, mut row) = (0, 0);
        for (range, item) in &self.sites {
            if range.start >= heights.len() { break; }
            row += heights[line..range.start].iter().sum::<usize>();
            let start = row.saturating_sub(scroll);
            if start >= area.height as usize { break; }
            line = range.end.min(heights.len());
            row += heights[range.start..line].iter().sum::<usize>();
            let end = row.saturating_sub(scroll).min(area.height as usize);
            if end > start {
                rows.push((Rect { y: area.y + start as u16, height: (end - start) as u16, ..area }, *item));
            }
        }
    }

    pub(super) fn visible(self, heights: &[usize], scroll: usize, area: Rect, protected: &mut Vec<Rect>) {
        let mut line = 0;
        let mut row = 0;
        for range in self.ranges {
            if range.start >= heights.len() { break; }
            row += heights[line..range.start].iter().sum::<usize>();
            let start = row.saturating_sub(scroll);
            if start >= area.height as usize { break; }
            line = range.end.min(heights.len());
            row += heights[range.start..line].iter().sum::<usize>();
            let end = row.saturating_sub(scroll).min(area.height as usize);
            if end > start {
                protected.push(Rect { y: area.y + start as u16, height: (end - start) as u16, ..area });
            }
        }
    }
}

// A floating BesidePrompt box can cross the prompt rules, but not the rows
// occupied by warnings, queued messages or cards, even their blank columns.
pub(super) struct PromptFloatClip<'a> {
    pub transcript: Rect,
    pub prompt: Rect,
    pub own_cell: Rect,
    pub protected_rows: &'a [Rect],
    pub other_cells: &'a [Rect],
}

impl PromptFloatClip<'_> {
    fn permits(&self, x: u16, y: u16) -> bool {
        if self.protected_rows.iter().any(|row| (row.top()..row.bottom()).contains(&y)) {
            return false;
        }
        let point = ratatui::layout::Position { x, y };
        if self.other_cells.iter().any(|cell| cell.contains(point)) {
            return false;
        }
        self.own_cell.contains(point) || self.transcript.contains(point)
            || (self.prompt.contains(point) && (y == self.prompt.top() || y + 1 == self.prompt.bottom()))
    }

    pub(super) fn paint(&self, target: &mut Buffer, layer: &Buffer, opaque: bool) {
        let area = target.area.intersection(layer.area);
        for y in area.top()..area.bottom() {
            let mut x = area.left();
            let mut previous = Color::Reset;
            while x < area.right() {
                let cell = &layer[(x, y)];
                if cell.underline_color != previous {
                    super::hit::float_origin(cell.underline_color, x);
                    previous = cell.underline_color;
                }
                let width = cell.symbol().width().max(1) as u16;
                let end = x.saturating_add(width);
                if end <= area.right() && (x..end).all(|at| self.permits(at, y)) {
                    if opaque || cell.symbol() != " " || cell.bg != Color::Reset {
                        for at in x..end {
                            target[(at, y)].clone_from(&layer[(at, y)]);
                            target[(at, y)].underline_color = cell.underline_color;
                        }
                    }
                }
                x = end;
            }
        }
    }
}

pub(super) fn nearest_offset(offset: usize, rows: usize, top: usize, bottom: usize) -> usize {
    if top < offset {
        return top;
    }
    if bottom > offset + rows { top.min(bottom.saturating_sub(rows)) } else { offset }
}

#[derive(Default)]
struct Block {
    rows: Vec<Vec<Span<'static>>>,
    width: usize,
    mark: Option<(usize, usize)>,
    floats: Vec<PromptFloat>,
}

struct PromptFloat {
    x: i32,
    y: i32,
    anchored: bool,
    opaque: bool,
    block: Block,
}

impl PromptFloat {
    fn translate(&mut self, x: usize, y: usize) {
        self.x += x as i32;
        if !self.anchored {
            self.y += y as i32;
        }
    }

    fn paint(self, target: &mut Buffer, clip: &PromptFloatClip<'_>, left: i32, top: i32, above: i32) {
        use ratatui::widgets::{Paragraph, Widget};
        let x = left + self.x;
        let y = if self.anchored { above } else { top } + self.y;
        let right = (x + self.block.width as i32).min(i32::from(target.area.right()));
        let bottom = (y + self.block.rows.len() as i32).min(i32::from(target.area.bottom()));
        let x0 = x.max(i32::from(target.area.left()));
        let y0 = y.max(i32::from(target.area.top()));
        if x0 < right && y0 < bottom {
            let visible = Rect::new(x0 as u16, y0 as u16, (right - x0) as u16, (bottom - y0) as u16);
            let mut layer = Buffer::empty(visible);
            let lines: Vec<_> = self.block.rows.into_iter().skip((y0 - y) as usize).take(visible.height as usize).map(Line::from).collect();
            Paragraph::new(lines).scroll((0, (x0 - x) as u16)).render(visible, &mut layer);
            clip.paint(target, &layer, self.opaque);
        }
        for child in self.block.floats {
            child.paint(target, clip, x, y, above);
        }
    }
}

pub(super) fn prompt_limits(area: Rect) -> (u16, u16, u16) {
    (area.width.saturating_sub(61).min(area.width / 3), (area.height / 3).min(8), area.width.min(40))
}

#[derive(Default)]
pub(super) struct PromptCells {
    pub columns: u16,
    cells: Vec<(u16, Block)>,
}

impl PromptCells {
    pub(super) fn measure(tree: &Value, viewport: Rect, max_columns: u16, context: &Context<'_>) -> Self {
        let mut drawer = Drawer { context, site: None, focusables: Vec::new(), scroll_rows: None, scroll_mark: None, sideways: false, beside: Some(viewport) };
        let mut result = Self::default();
        let mut full = false;
        for node in tree.get("children").and_then(Value::as_array).into_iter().flatten() {
            let cell = if absolute(node) {
                let mut block = Block::default();
                drawer.float(&mut block, node, 0, 0);
                block
            } else {
                drawer.node(node, viewport.width as usize, Style::default())
            };
            // A zero-width cell always originates at the first cell, even after a cut.
            if cell.width == 0 {
                if !cell.floats.is_empty() {
                    result.cells.push((0, cell));
                }
                continue;
            }
            let offset = result.columns.saturating_add(u16::from(result.columns > 0));
            if full || cell.width > max_columns.saturating_sub(offset) as usize {
                full = true;
                continue;
            }
            result.columns = offset + cell.width as u16;
            result.cells.push((offset, cell));
        }
        result
    }

    pub(super) fn floats(&self) -> bool {
        self.cells.iter().any(|(_, cell)| !cell.floats.is_empty())
    }

    pub(super) fn paint(self, target: &mut Buffer, prompt: Rect, footer: Rect, transcript: Rect, protected: &[Rect]) {
        if self.cells.is_empty() || prompt.height < 3 {
            return;
        }
        let foot = footer.bottom();
        let mut rects = Vec::with_capacity(self.cells.len());
        for (offset, cell) in &self.cells {
            let rect = Rect::new(transcript.right() - self.columns + offset, prompt.y, cell.width as u16, foot.saturating_sub(prompt.y));
            rects.push(rect);
            let skip = cell.rows.len().saturating_sub(rect.height as usize);
            let start = foot - (cell.rows.len() - skip) as u16;
            for (index, row) in cell.rows[skip..].iter().enumerate() {
                let y = start + index as u16;
                if protected.iter().any(|row| (row.top()..row.bottom()).contains(&y)) {
                    continue;
                }
                let mut x = rect.x;
                for span in row {
                    if x >= rect.right() { break; }
                    x = target.set_stringn(x, y, span.content.as_ref(), (rect.right() - x) as usize, span.style).0;
                }
            }
        }
        for (index, (_, cell)) in self.cells.into_iter().enumerate() {
            if cell.floats.is_empty() { continue; }
            let own_cell = std::mem::take(&mut rects[index]);
            let clip = PromptFloatClip { transcript, prompt, own_cell, protected_rows: protected, other_cells: &rects };
            let top = i32::from(foot) - cell.rows.len() as i32;
            let above = top.min(i32::from(transcript.bottom()));
            for float in cell.floats {
                float.paint(target, &clip, i32::from(own_cell.x), top, above);
            }
            rects[index] = own_cell;
        }
    }
}

fn absolute(node: &Value) -> bool {
    node.get("type").and_then(Value::as_str) == Some("Box") && node.pointer("/props/position").and_then(Value::as_str) == Some("absolute")
}

impl Block {
    fn from_rows(rows: Vec<Vec<Span<'static>>>) -> Block {
        let width = rows.iter().map(|row| row_width(row)).max().unwrap_or(0);
        Block { rows, width, mark: None, floats: Vec::new() }
    }
}

fn row_width(row: &[Span<'_>]) -> usize {
    row.iter().map(|span| span.content.width()).sum()
}

fn padded(mut row: Vec<Span<'static>>, width: usize, style: Style) -> Vec<Span<'static>> {
    let used = row_width(&row);
    if used < width {
        row.push(Span::styled(" ".repeat(width - used), style));
    }
    row
}

fn cells(value: Option<&Value>, down: bool) -> usize {
    match value {
        Some(Value::Number(number)) => number.as_f64().map_or(0, |n| n.max(0.0).round() as usize),
        Some(Value::String(word)) => match (word.as_str(), down) {
            ("xs" | "sm", false) => 1,
            ("xs" | "sm", true) => 0,
            ("md", false) => 2,
            ("md", true) => 1,
            ("lg", false) => 3,
            ("lg", true) => 1,
            ("xl", false) => 4,
            ("xl", true) => 2,
            _ => 0,
        },
        _ => 0,
    }
}

fn side(props: &Value, whole: &str, axis: &str, own: &str, down: bool) -> usize {
    let value = props.get(own).or_else(|| props.get(axis)).or_else(|| props.get(whole));
    cells(value, down)
}

fn length(value: Option<&Value>, room: usize) -> Option<usize> {
    match value? {
        Value::Number(number) => number.as_f64().map(|n| n.max(0.0).round() as usize),
        Value::String(text) => text.strip_suffix('%').and_then(|n| n.parse::<usize>().ok()).map(|percent| room * percent.min(100) / 100),
        _ => None,
    }
}

pub(super) fn color(name: &str, theme: &Theme) -> Option<Color> {
    let named = match name {
        "text" => Some(theme.text),
        "inactive" | "secondaryText" => Some(theme.dim),
        "subtle" => Some(theme.subtle),
        "suggestion" | "permission" => Some(theme.suggestion),
        "claude" => Some(theme.accent),
        "success" => Some(theme.success),
        "error" => Some(theme.error),
        "warning" => Some(theme.warning),
        "planMode" => Some(theme.mode_plan),
        "autoAccept" => Some(theme.mode_accept),
        "promptBorder" | "bashBorder" | "secondaryBorder" => Some(theme.border),
        "userMessageBackground" => Some(theme.user_bg),
        "background" => Some(theme.bg),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    if let Some(hex) = name.strip_prefix('#') {
        let hex = if hex.len() == 3 { hex.chars().flat_map(|c| [c, c]).collect::<String>() } else { hex.to_string() };
        let channel = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
        return Some(markdown::color(channel(0)?, channel(2)?, channel(4)?));
    }
    if let Some(inner) = name.strip_prefix("rgb(").and_then(|rest| rest.strip_suffix(')')) {
        let parts: Vec<u8> = inner.split(',').filter_map(|part| part.trim().parse().ok()).collect();
        return (parts.len() == 3).then(|| markdown::color(parts[0], parts[1], parts[2]));
    }
    if let Some(index) = name.strip_prefix("ansi256(").and_then(|rest| rest.strip_suffix(')')) {
        return index.trim().parse().ok().map(Color::Indexed);
    }
    match markdown::ansi_color(name) {
        Color::Reset => None,
        found => Some(found),
    }
}

fn dimmed(style: Style, theme: &Theme) -> Style {
    style.patch(theme.dim_style())
}

fn text_style(props: &Value, base: Style, theme: &Theme) -> Style {
    let mut style = base;
    let flag = |key: &str| props.get(key) == Some(&Value::Bool(true));
    if let Some(fg) = props.get("color").and_then(Value::as_str).and_then(|name| color(name, theme)) {
        style = style.fg(fg);
    }
    if flag("dimColor") {
        style = dimmed(style, theme);
    }
    if let Some(bg) = props.get("backgroundColor").and_then(Value::as_str).and_then(|name| color(name, theme)) {
        style = style.bg(bg);
    }
    let bold = match props.get("weight").and_then(Value::as_str) {
        Some(weight) => matches!(weight, "bold" | "semibold"),
        None => flag("bold"),
    };
    for (key, modifier) in [("italic", Modifier::ITALIC), ("underline", Modifier::UNDERLINED), ("strikethrough", Modifier::CROSSED_OUT), ("inverse", Modifier::REVERSED)] {
        if flag(key) {
            style = style.add_modifier(modifier);
        }
    }
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

fn progress_share(props: &Value) -> Option<f64> {
    let value = props.get("value").and_then(Value::as_f64)?;
    let max = props.get("max").and_then(Value::as_f64).unwrap_or(1.0);
    (value.is_finite() && max.is_finite() && max > 0.0).then(|| (value / max).clamp(0.0, 1.0))
}

fn percent(share: f64) -> f64 {
    if share > 0.0 && share < 1.0 { (share * 100.0).round().clamp(1.0, 99.0) } else { share * 100.0 }
}

fn border(style: &str) -> [&'static str; 6] {
    match style {
        "double" => ["\u{2554}", "\u{2557}", "\u{255a}", "\u{255d}", "\u{2550}", "\u{2551}"],
        "round" => ["\u{256d}", "\u{256e}", "\u{2570}", "\u{256f}", "\u{2500}", "\u{2502}"],
        "bold" => ["\u{250f}", "\u{2513}", "\u{2517}", "\u{251b}", "\u{2501}", "\u{2503}"],
        "classic" => ["+", "+", "+", "+", "-", "|"],
        _ => ["\u{250c}", "\u{2510}", "\u{2514}", "\u{2518}", "\u{2500}", "\u{2502}"],
    }
}

fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

struct Drawer<'a, 'b> {
    context: &'a Context<'b>,
    site: Option<(&'a str, &'a str)>,
    focusables: Vec<Focusable>,
    scroll_rows: Option<usize>,
    scroll_mark: Option<(usize, usize)>,
    sideways: bool,
    beside: Option<Rect>,
}

impl Drawer<'_, '_> {
    fn node(&mut self, node: &Value, width: usize, base: Style) -> Block {
        if let Some(text) = node.as_str() {
            return self.inline(&[(text.to_string(), base)], width, if self.sideways { "truncate-end" } else { "wrap" });
        }
        let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
        let props = node.get("props").cloned().unwrap_or(Value::Null);
        match kind {
            "engine" => Block::from_rows((self.context.engine)(width).into_iter().map(|line| line.spans).collect()),
            "Text" | "Link" => {
                let mut runs = Vec::new();
                self.runs(node, base, &mut runs);
                let wrap = match props.get("wrap").and_then(Value::as_str).unwrap_or("wrap") {
                    "wrap" if self.sideways => "truncate-end",
                    wrap => wrap,
                };
                let block = self.inline(&runs, width, wrap);
                let lines_kept = props.get("maxLines").and_then(Value::as_u64).filter(|_| !self.sideways && matches!(wrap, "wrap" | "end" | "truncate" | "truncate-end"));
                match lines_kept {
                    Some(most) => at_most_lines(block, most as usize, width),
                    None => block,
                }
            }
            "Box" => self.boxed(node, &props, width, base),
            "Client" => self.client(node, &props, width, base),
            "Progress" => self.progress(&props, width, base),
            "Code" => {
                let source = props.get("source").and_then(Value::as_str).unwrap_or_default();
                let runs: Vec<(String, Style)> = vec![(source.to_string(), base)];
                self.inline(&runs, width, props.get("wrap").and_then(Value::as_str).unwrap_or("wrap"))
            }
            "Markdown" => {
                let text = props.get("text").and_then(Value::as_str).unwrap_or_default();
                let dim = props.get("dimColor") == Some(&Value::Bool(true));
                let rows = markdown::render(text, self.context.theme, true)
                    .into_iter()
                    .flat_map(|(line, _)| {
                        let runs: Vec<(String, Style)> = line.spans.into_iter().map(|span| {
                            let style = if dim { span.style.add_modifier(Modifier::DIM) } else { span.style };
                            (span.content.into_owned(), style)
                        }).collect();
                        self.inline(&runs, width, "wrap").rows
                    })
                    .collect();
                Block::from_rows(rows)
            }
            "Image" => self.image(node, &props, width, base),
            "Svg" => self.inline(&[(props.get("alt").and_then(Value::as_str).unwrap_or_default().to_string(), dimmed(base, self.context.theme))], width, "truncate-end"),
            "Input" | "Select" | "Button" => {
                let mut block = match kind {
                    "Input" => self.input(node, &props, width, base),
                    "Select" => self.select(node, &props, width, base),
                    _ => self.button(node, &props, width, base),
                };
                if kind == "Button" && super::hit::tracking() {
                    if let (Some((component, request)), Some(plugin), Some(key)) =
                        (self.site, node.pointer("/press/plugin").and_then(Value::as_str), props["key"].as_str())
                    {
                        // Carry the action on the painted cells. Clipping, scrolling
                        // and terminal insets all happen after this layout pass.
                        let action = super::hit::Action::ModPress {
                            component: component.into(), request: request.into(), plugin: plugin.into(), key: key.into(),
                        };
                        let look = super::hit::Look::Tab { hover: Modifier::empty() };
                        let mark = super::hit::mark(super::hit::Target { action, look, list: None });
                        for span in block.rows.iter_mut().flatten() {
                            span.style = span.style.patch(mark);
                        }
                    }
                }
                if self.context.focused.is_some() && self.context.focused == props.get("key").and_then(Value::as_str) {
                    block.mark = Some((0, block.rows.len()));
                }
                block
            }
            _ => Block::default(),
        }
    }

    fn client(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        use crate::mods::client;
        let Some(id) = node["instance"].as_u64() else { return Block::default() };
        let Some(snapshot) = client::snapshot(id) else { return Block::default() };
        let columns = length(props.get("width"), width).map(|w| w.min(width));
        let room = self.beside.map_or_else(|| self.context.scroll.map_or(usize::from(u16::MAX), |s| s.1), |r| usize::from(r.height));
        let mut block = self.node(&snapshot.tree, columns.unwrap_or(width).max(1), base);
        let columns = columns.unwrap_or(block.width.min(width));
        let rows = length(props.get("height"), room).unwrap_or(block.rows.len()).min(room);
        client::resize(id, columns, rows);
        block.width = columns;
        block.rows.resize_with(rows, Vec::new);
        let interactive = (snapshot.pointer || snapshot.key) && super::hit::tracking();
        for (y, row) in block.rows.iter_mut().enumerate() {
            *row = padded(std::mem::take(row), columns, base);
            if interactive {
                let action = super::hit::Action::Client { id, row: y as u16, keys: snapshot.key };
                let look = super::hit::Look::Tab { hover: Modifier::empty() };
                let mark = super::hit::mark(super::hit::Target { action, look, list: None });
                for span in row { span.style = span.style.patch(mark); }
            }
        }
        block
    }

    fn runs(&mut self, node: &Value, base: Style, out: &mut Vec<(String, Style)>) {
        let theme = self.context.theme;
        let props = node.get("props").cloned().unwrap_or(Value::Null);
        let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
        let style = if kind == "Text" { text_style(&props, base, theme) } else { base };
        let children = node.get("children").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        if kind == "Link" {
            // The link's text, then its address dim where a label stands in
            // for it (the fallback of a terminal without hyperlinks).
            let href = props.get("href").and_then(Value::as_str).unwrap_or_default();
            let label = props.get("label").and_then(Value::as_str);
            if children.is_empty() {
                out.push((label.unwrap_or(href).to_string(), style.add_modifier(Modifier::UNDERLINED)));
            } else {
                for child in children {
                    self.child_run(child, style.add_modifier(Modifier::UNDERLINED), out);
                }
            }
            if !children.is_empty() || label.is_some() {
                out.push((format!(" {href}"), dimmed(style, theme)));
            }
            return;
        }
        for child in children {
            self.child_run(child, style, out);
        }
    }

    fn child_run(&mut self, child: &Value, style: Style, out: &mut Vec<(String, Style)>) {
        match child {
            Value::String(text) => out.push((text.clone(), style)),
            _ => self.runs(child, style, out),
        }
    }

    fn inline(&mut self, runs: &[(String, Style)], width: usize, wrap: &str) -> Block {
        let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
        let truncates = wrap.starts_with("truncate") || wrap == "clip" || wrap == "end" || wrap == "middle";
        // A cut row ends at its ellipsis: nothing after it shows.
        let mut closed = false;
        for (text, style) in runs {
            for (index, piece) in text.split('\n').enumerate() {
                if index > 0 {
                    rows.push(Vec::new());
                    closed = false;
                }
                for word in piece.split_inclusive(' ') {
                    let row = rows.last_mut().expect("a row");
                    let used = row_width(row);
                    if used + word.trim_end().width() > width && used > 0 && !truncates {
                        rows.push(Vec::new());
                    }
                    let row = rows.last_mut().expect("a row");
                    let room = width.saturating_sub(row_width(row));
                    if closed {
                        continue;
                    }
                    let cuts = word.width() > room && (truncates || row_width(row) == 0);
                    closed = cuts && truncates;
                    let word = if cuts && truncates && room == 0 {
                        while row_width(row) >= width && !row.is_empty() {
                            let Some(tail) = row.last_mut() else { break };
                            let mut text = tail.content.to_string();
                            text.pop();
                            if text.is_empty() {
                                row.pop();
                            } else {
                                tail.content = text.into();
                            }
                        }
                        while let Some(tail) = row.last_mut() {
                            let trimmed = tail.content.trim_end().to_string();
                            if trimmed.is_empty() {
                                row.pop();
                            } else {
                                tail.content = trimmed.into();
                                break;
                            }
                        }
                        "\u{2026}".to_string()
                    } else if cuts {
                        let cut_word = cut(word, room.max(1));
                        if truncates && cut_word == "\u{2026}" {
                            while let Some(tail) = row.last_mut() {
                                let trimmed = tail.content.trim_end().to_string();
                                if trimmed.is_empty() {
                                    row.pop();
                                } else {
                                    tail.content = trimmed.into();
                                    break;
                                }
                            }
                        }
                        cut_word
                    } else {
                        word.to_string()
                    };
                    if !word.is_empty() {
                        row.push(Span::styled(word, *style));
                    }
                }
            }
        }
        if truncates {
            rows.truncate(1);
        }
        Block::from_rows(rows)
    }

    fn float(&mut self, parent: &mut Block, node: &Value, inset_x: usize, inset_y: usize) {
        let viewport = self.beside.expect("prompt cell");
        let props = &node["props"];
        if props["display"] == "none" { return; }
        let offset = |name: &str| props[name].as_f64().map(|n| (n + 0.5).floor() as i32);
        let (left, right, top, bottom) = (offset("left"), offset("right"), offset("top"), offset("bottom"));
        let available = |size: usize, start: Option<i32>, end: Option<i32>| {
            start.zip(end).map(|(start, end)| (size as i32 - start - end).max(0) as usize)
        };
        let mut sized = props.clone();
        if props.get("width").is_none() {
            if let Some(width) = available(parent.width, left, right) {
                sized["width"] = Value::from(width.min(viewport.width as usize));
            }
        }
        if props.get("height").is_none() {
            if let Some(height) = available(parent.rows.len(), top, bottom) {
                sized["height"] = Value::from(height.min(viewport.height as usize));
            }
        }
        let block = self.boxed(node, &sized, viewport.width as usize, Style::default());
        let anchored = props["anchor"] == "above";
        let x = left.unwrap_or_else(|| right.map_or(0, |r| parent.width as i32 - block.width as i32 - r));
        let y = if anchored {
            -bottom.unwrap_or(0) - block.rows.len() as i32
        } else {
            top.unwrap_or_else(|| bottom.map_or(0, |b| parent.rows.len() as i32 - block.rows.len() as i32 - b))
        };
        let opaque = props.get("borderStyle").is_some() || props.get("backgroundColor").is_some();
        let mut float = PromptFloat { x, y, anchored, opaque, block };
        float.translate(inset_x, inset_y);
        parent.floats.push(float);
    }

    fn boxed(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        if props.get("display").and_then(Value::as_str) == Some("none") {
            return Block::default();
        }
        let theme = self.context.theme;
        let fill = props.get("backgroundColor").and_then(Value::as_str).and_then(|name| color(name, theme)).map_or(base, |bg| base.bg(bg));
        let margin = [side(props, "margin", "marginY", "marginTop", true), side(props, "margin", "marginY", "marginBottom", true), side(props, "margin", "marginX", "marginLeft", false), side(props, "margin", "marginX", "marginRight", false)];
        let padding = [side(props, "padding", "paddingY", "paddingTop", true), side(props, "padding", "paddingY", "paddingBottom", true), side(props, "padding", "paddingX", "paddingLeft", false), side(props, "padding", "paddingX", "paddingRight", false)];
        let bordered = props.get("borderStyle").and_then(Value::as_str);
        let edge = usize::from(bordered.is_some());
        let room = width.saturating_sub(margin[2] + margin[3]);
        let outer = length(props.get("width"), room).map_or(room, |fixed| fixed.min(room));
        let inner = outer.saturating_sub(2 * edge + padding[2] + padding[3]).max(1);
        let is_row = matches!(props.get("flexDirection").and_then(Value::as_str), Some("row" | "row-reverse"));
        let all = node.get("children").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let mut children: Vec<_> = all.iter().filter(|child| self.beside.is_none() || !absolute(child)).collect();
        if matches!(props.get("flexDirection").and_then(Value::as_str), Some("row-reverse" | "column-reverse")) {
            children.reverse();
        }
        let gap_across = cells(props.get("columnGap").or_else(|| props.get("gap")), false);
        let gap_down = cells(props.get("rowGap").or_else(|| props.get("gap")), true);
        let sideways = props.get("overflowX").and_then(Value::as_str) == Some("scroll") || self.sideways && props.get("width").is_none();
        let was = std::mem::replace(&mut self.sideways, sideways);
        let mut body = if props["flexWrap"] == "wrap" && (is_row || props.get("flexDirection").is_none()) {
            self.wrapped_row(&children, inner, gap_across, gap_down, fill)
        } else if is_row {
            self.row(&children, inner, gap_across, fill)
        } else {
            self.column(&children, inner, gap_down, fill)
        };
        self.sideways = was;
        let mut bar = None;
        if props.get("overflowY").and_then(Value::as_str) == Some("scroll") {
            self.scroll_rows = Some(body.rows.len());
            if body.mark.is_some() {
                self.scroll_mark = body.mark.take();
            }
            if let Some((offset, shown)) = self.context.scroll {
                let total = body.rows.len();
                let offset = offset.min(total.saturating_sub(shown));
                if !matches!(self.site, Some(("Pane", _))) && padding[3] > 0 && total > shown && shown > 0 && super::hit::tracking() {
                    if let Some(fields) = self.context.fields {
                        let scroll = fields.scroll_box.get_or_init(Default::default);
                        let (top, size) = super::option_list::thumb(offset, shown, total, shown);
                        bar = Some((scroll, top..top + size));
                    }
                }
                body.rows = body.rows.into_iter().skip(offset).take(shown).collect();
            }
        }
        let available_rows = self.beside.map_or_else(|| self.context.scroll.map_or(body.rows.len(), |(_, rows)| rows), |area| area.height as usize);
        if let Some(height) = length(props.get("height"), available_rows).map(|height| height.saturating_sub(2 * edge + padding[0] + padding[1])) {
            body.rows.resize_with(height, Vec::new);
        }
        let content = if length(props.get("width"), room).is_some() { inner } else { body.width.min(inner) };
        let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
        let pad_row = |row: Vec<Span<'static>>| {
            let mut out = vec![Span::styled(" ".repeat(padding[2]), fill)];
            out.extend(padded(row, content, fill));
            out.push(Span::styled(" ".repeat(padding[3]), fill));
            out
        };
        for _ in 0..padding[0] {
            rows.push(pad_row(Vec::new()));
        }
        for (index, row) in body.rows.into_iter().enumerate() {
            let mut row = pad_row(row);
            if let Some((scroll, thumb)) = &bar {
                use super::hit::{mark, Part, Target};
                let area = mark(Target::area(scroll));
                for span in &mut row {
                    if span.style.underline_color.is_none() {
                        span.style = span.style.patch(area);
                    }
                }
                // The hit pass hides this column until the pointer enters the box.
                row.last_mut().unwrap().content.to_mut().pop();
                let (part, glyph, style) = if thumb.contains(&index) {
                    (Part::Thumb, "\u{2503}", fill)
                } else {
                    (Part::Track, "\u{2502}", fill.patch(theme.dim_style()))
                };
                row.push(Span::styled(glyph, style.patch(mark(Target::bar(part, scroll)))));
            }
            rows.push(row);
        }
        for _ in 0..padding[1] {
            rows.push(pad_row(Vec::new()));
        }
        if let Some(style) = bordered {
            let glyphs = border(style);
            let mut line_style = props.get("borderColor").and_then(Value::as_str).and_then(|name| color(name, theme)).map_or(base, |fg| base.fg(fg));
            if props.get("borderDimColor") == Some(&Value::Bool(true)) {
                line_style = line_style.add_modifier(Modifier::DIM);
            }
            let across = content + padding[2] + padding[3];
            let mut framed = vec![vec![Span::styled(format!("{}{}{}", glyphs[0], glyphs[4].repeat(across), glyphs[1]), line_style)]];
            for row in rows {
                let mut out = vec![Span::styled(glyphs[5], line_style)];
                out.extend(row);
                out.push(Span::styled(glyphs[5], line_style));
                framed.push(out);
            }
            framed.push(vec![Span::styled(format!("{}{}{}", glyphs[2], glyphs[4].repeat(across), glyphs[3]), line_style)]);
            rows = framed;
        }
        let mut out = Vec::new();
        out.extend(std::iter::repeat_with(Vec::new).take(margin[0]));
        for row in rows {
            let mut spaced = vec![Span::raw(" ".repeat(margin[2]))];
            spaced.extend(row);
            out.push(spaced);
        }
        out.extend(std::iter::repeat_with(Vec::new).take(margin[1]));
        let above = margin[0] + edge + padding[0];
        let mut block = Block::from_rows(out);
        block.mark = body.mark.map(|(top, bottom)| (above + top, above + bottom));
        if self.beside.is_some() {
            block.width = length(props.get("width"), room).unwrap_or(block.width.saturating_sub(margin[2])).max(length(props.get("minWidth"), room).unwrap_or(0));
            block.floats = body.floats;
            for float in &mut block.floats {
                float.translate(margin[2] + edge + padding[2], above);
            }
            for child in all.iter().filter(|child| absolute(child)) {
                self.float(&mut block, child, margin[2], margin[0]);
            }
            block.width += margin[2] + margin[3];
        }
        block
    }

    fn column(&mut self, children: &[&Value], width: usize, gap: usize, fill: Style) -> Block {
        let mut rows = Vec::new();
        let mut mark = None;
        let mut floats = Vec::new();
        let mut widest = 0;
        for (index, child) in children.iter().enumerate() {
            if index > 0 {
                rows.extend(std::iter::repeat_with(Vec::new).take(gap));
            }
            let block = self.node(child, width, fill);
            widest = widest.max(block.width);
            for mut float in block.floats {
                float.translate(0, rows.len());
                floats.push(float);
            }
            if let (None, Some((top, bottom))) = (mark, block.mark) {
                mark = Some((rows.len() + top, rows.len() + bottom));
            }
            rows.extend(block.rows);
        }
        let mut block = Block::from_rows(rows);
        block.mark = mark;
        block.floats = floats;
        if self.beside.is_some() { block.width = widest; }
        block
    }

    fn wrapped_row(&mut self, children: &[&Value], width: usize, across: usize, down: usize, fill: Style) -> Block {
        let mut body = Block::default();
        let (mut x, mut y) = (0, 0);
        for child in children {
            let block = self.node(child, width, fill);
            if block.rows.is_empty() && block.width == 0 {
                continue;
            }
            let margin = if self.beside.is_none() && child["type"] == "Box" {
                side(&child["props"], "margin", "marginX", "marginRight", false)
            } else {
                0
            };
            let occupied = block.width + margin;
            if x > 0 && x + occupied > width {
                x = 0;
                y = body.rows.len() + down;
            }
            if let (None, Some((top, bottom))) = (body.mark, block.mark) {
                body.mark = Some((y + top, y + bottom));
            }
            for mut float in block.floats {
                float.translate(x, y);
                body.floats.push(float);
            }
            for (i, spans) in block.rows.into_iter().enumerate() {
                if body.rows.len() <= y + i {
                    body.rows.resize_with(y + i + 1, Vec::new);
                }
                let row = &mut body.rows[y + i];
                let pad = x.saturating_sub(row_width(row));
                if pad != 0 {
                    row.push(Span::styled(" ".repeat(pad), fill));
                }
                row.extend(spans);
            }
            body.width = body.width.max(x + block.width);
            x += occupied + across;
        }
        body
    }

    fn row(&mut self, children: &[&Value], width: usize, gap: usize, fill: Style) -> Block {
        let room = width.saturating_sub(gap * children.len().saturating_sub(1));
        let natural: Vec<usize> = children.iter().map(|child| {
            let mut probe = Drawer { context: self.context, site: None, focusables: Vec::new(), scroll_rows: None, scroll_mark: None, sideways: self.sideways, beside: self.beside };
            probe.node(child, room.max(1), fill).width
        }).collect();
        let total: usize = natural.iter().sum();
        let widths: Vec<usize> = if total <= room || total == 0 {
            natural
        } else {
            natural.iter().map(|each| (each * room / total).max(1)).collect()
        };
        let blocks: Vec<Block> = children.iter().zip(&widths).map(|(child, each)| self.node(child, *each, fill)).collect();
        let height = blocks.iter().map(|block| block.rows.len()).max().unwrap_or(0);
        let mut rows = Vec::new();
        for at in 0..height {
            let mut row = Vec::new();
            for (index, (block, each)) in blocks.iter().zip(&widths).enumerate() {
                if index > 0 && gap > 0 {
                    row.push(Span::styled(" ".repeat(gap), fill));
                }
                let cells = block.rows.get(at).cloned().unwrap_or_default();
                row.extend(if index + 1 < blocks.len() { padded(cells, *each, fill) } else { cells });
            }
            rows.push(row);
        }
        let mut block = Block::from_rows(rows);
        block.mark = blocks.iter().find_map(|block| block.mark);
        if self.beside.is_some() {
            let mut x = 0;
            for (child, each) in blocks.into_iter().zip(widths) {
                for mut float in child.floats {
                    float.translate(x, 0);
                    block.floats.push(float);
                }
                x += each + gap;
            }
        }
        block
    }

    fn button(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        let theme = self.context.theme;
        let mut field = self.focusable(node, props, Tag::Button);
        field.hotkey = props.get("hotkey").and_then(Value::as_str).and_then(|key| key.chars().next());
        field.dismisses = props.get("role").and_then(Value::as_str) == Some("dismiss");
        let (key, hotkey) = (field.key.clone(), field.hotkey);
        *self.focusables.last_mut().expect("the Button just held") = field;
        let focused = self.context.focused == Some(key.as_str());
        let dim = props.get("dimColor") == Some(&Value::Bool(true)) && !focused;
        let mut style = base;
        if focused {
            style = style.add_modifier(Modifier::REVERSED);
        }
        if dim {
            style = dimmed(style, theme);
        }
        let label = props.get("label").and_then(Value::as_str).unwrap_or_default();
        let held = node.get("children").and_then(Value::as_array).filter(|held| !held.is_empty());
        let is_card = held.is_some_and(|held| held.iter().any(|child| child.is_object() && child.get("type").and_then(Value::as_str) != Some("Text")));
        if let (Some(held), true) = (held, is_card) {
            // A picture card: what it holds, a bar beside it under the focus.
            let mut block = self.column(&held.iter().collect::<Vec<_>>(), width.saturating_sub(2), 0, base);
            for row in &mut block.rows {
                row.insert(0, Span::styled(if focused { "\u{2503} " } else { "  " }, style));
            }
            return Block::from_rows(block.rows);
        }
        let mut runs: Vec<(String, Style)> = Vec::new();
        if props.get("plain") == Some(&Value::Bool(true)) {
            if let Some(hotkey) = hotkey {
                runs.push((hotkey.to_string(), style.fg(theme.suggestion)));
                runs.push((": ".to_string(), style));
            }
            match held {
                Some(held) => held.iter().for_each(|child| self.child_run(child, style, &mut runs)),
                None => runs.push((label.to_string(), style)),
            }
        } else {
            let mut strong = style.add_modifier(Modifier::BOLD);
            if props.get("variant").and_then(Value::as_str) == Some("primary") && !dim {
                strong = strong.fg(theme.suggestion);
            }
            match held {
                Some(held) => {
                    runs.push(("[ ".to_string(), strong));
                    held.iter().for_each(|child| self.child_run(child, strong, &mut runs));
                    runs.push((" ]".to_string(), strong));
                }
                None => runs.push((format!("[ {label} ]"), strong)),
            }
        }
        self.inline(&runs, width, "truncate-end")
    }

    fn focusable(&mut self, node: &Value, props: &Value, tag: Tag) -> Focusable {
        let text = |name: &str| props.get(name).and_then(Value::as_str).map(str::to_string);
        let field = Focusable {
            tag,
            plugin: node.get("press").and_then(|press| press.get("plugin")).and_then(Value::as_str).unwrap_or_default().to_string(),
            key: text("key").unwrap_or_default(),
            hotkey: None,
            dismisses: false,
            auto_focus: props.get("autoFocus") == Some(&Value::Bool(true)),
            value: text("value"),
            options: props.get("options").and_then(Value::as_array).map(|options| options.iter().filter_map(|option| {
                Some((option.get("value")?.as_str()?.to_string(), option.get("label").and_then(Value::as_str).map(str::to_string)))
            }).collect()).unwrap_or_default(),
            rows: props.get("rows").and_then(Value::as_u64).map_or(1, |rows| rows.max(1) as usize),
        };
        self.focusables.push(field.clone());
        field
    }

    fn input(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        let field = self.focusable(node, props, Tag::Input);
        let fields = self.context.fields;
        let focused = fields.is_some() && self.context.focused == Some(field.key.as_str());
        let text = fields.map_or_else(|| field.value.clone().unwrap_or_default(), |fields| fields.text(&field));
        let placeholder = props.get("placeholder").and_then(Value::as_str).unwrap_or_default();
        let multi = field.rows > 1;
        let label = props.get("label").and_then(Value::as_str).map(|label| format!("{label}: ")).unwrap_or_default();
        let label_span = Span::styled(label.clone(), if focused { base.add_modifier(Modifier::BOLD) } else { base });
        let room = width.saturating_sub(label.width()).max(1);
        let (body, hint) = match (focused, fields) {
            (true, Some(fields)) => {
                let submit = format!(" \u{23ce} {}", props.get("submitLabel").and_then(Value::as_str).unwrap_or("submit"));
                let full = if multi {
                    format!("{submit} \u{b7} {} new line", if super::shortcuts::shift_enter_native() { "shift+\u{23ce}" } else { "\\\u{23ce}" })
                } else {
                    submit.clone()
                };
                let hint = if room.saturating_sub(full.width()) >= width / 2 { full } else { submit };
                let columns = INPUT_COLUMNS.max(room.saturating_sub(hint.width()));
                let mut rows = cursor_rows(&text, placeholder, fields.cursor(&field), columns, base);
                if multi && rows.len() > field.rows {
                    let at = cursor_row(&text, fields.cursor(&field), columns);
                    let first = (at + 1).saturating_sub(field.rows).min(rows.len() - field.rows);
                    rows = rows.into_iter().skip(first).take(field.rows).collect();
                }
                (rows, Some(hint))
            }
            _ => {
                let empty = text.is_empty();
                let (shown, style) = if empty { (placeholder.to_string(), base.add_modifier(Modifier::DIM)) } else { (text, base) };
                let mut block = self.inline(&[(shown, style)], room, if multi { "wrap" } else { "truncate-end" });
                if multi {
                    block.rows.resize_with(field.rows, Vec::new);
                }
                (block.rows, None)
            }
        };
        let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
        for (index, row) in body.into_iter().enumerate() {
            let mut out = vec![if index == 0 { label_span.clone() } else { Span::raw(" ".repeat(label.width())) }];
            out.extend(row);
            if let (0, Some(hint)) = (index, &hint) {
                out.push(Span::styled(hint.clone(), base.add_modifier(Modifier::DIM)));
            }
            rows.push(out);
        }
        Block::from_rows(rows)
    }

    fn select(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        let field = self.focusable(node, props, Tag::Select);
        let focused = self.context.focused == Some(field.key.as_str());
        let fields = self.context.fields;
        let picked = fields.map_or_else(|| field.value.clone(), |fields| fields.picked(&field));
        let open = fields.and_then(|fields| fields.open_highlight(&field));
        let label = props.get("label").and_then(Value::as_str).map(|label| format!("{label}: ")).unwrap_or_default();
        let dim = dimmed(base, self.context.theme);
        let mut runs = vec![(label, if focused { base.add_modifier(Modifier::BOLD) } else { base })];
        match field.options.iter().find(|(value, _)| Some(value) == picked.as_ref()) {
            Some((value, shown)) => runs.push((shown.clone().unwrap_or_else(|| value.clone()), if focused && open.is_none() { base.add_modifier(Modifier::REVERSED) } else { base })),
            None => runs.push(("none".to_string(), dim)),
        }
        runs.push((if open.is_some() { " \u{25b4}" } else { " \u{25be}" }.to_string(), dim));
        let mut rows = self.inline(&runs, width, "truncate-end").rows;
        if let Some(highlight) = open {
            let (first, size, hidden) = option_window(field.options.len(), highlight);
            for (at, (value, shown)) in field.options.iter().enumerate().skip(first).take(size) {
                let style = if at == highlight { base.add_modifier(Modifier::REVERSED) } else { base };
                rows.extend(self.inline(&[(format!("  {}", shown.as_deref().unwrap_or(value)), style)], width, "truncate-end").rows);
            }
            if hidden > 0 {
                rows.extend(self.inline(&[(format!("  \u{2026} {hidden} more"), dim)], width, "truncate-end").rows);
            }
        }
        Block::from_rows(rows)
    }

    fn image(&mut self, node: &Value, props: &Value, width: usize, base: Style) -> Block {
        let cells = |key: &str| props.get(key).and_then(Value::as_u64).filter(|cells| *cells >= 1).map(|cells| cells as usize);
        let plugin = node.get("image").and_then(|image| image.get("plugin")).and_then(Value::as_str).unwrap_or_default();
        let key = props.get("key").and_then(Value::as_str);
        let drawn = match (props.get("source").filter(|source| source.is_object()), cells("columns"), cells("rows")) {
            (Some(source), Some(columns), Some(rows)) => super::term_images::image(plugin, key, source, columns, rows).map(|(id, protocol)| (id, protocol, columns, rows)),
            _ => None,
        };
        match drawn {
            Some((id, protocol, columns, rows)) => Block::from_rows(super::term_images::placeholder_rows(id, protocol, columns, rows, width)),
            None => {
                let alt = props.get("alt").and_then(Value::as_str).unwrap_or_default().to_string();
                self.inline(&[(alt, dimmed(base, self.context.theme))], width, "wrap")
            }
        }
    }

    fn progress(&mut self, props: &Value, width: usize, base: Style) -> Block {
        let theme = self.context.theme;
        let label = props.get("label").and_then(Value::as_str).unwrap_or_default();
        let tint = props.get("color").and_then(Value::as_str).and_then(|name| color(name, theme));
        let Some(share) = progress_share(props) else {
            let style = tint.map_or(base, |fg| base.fg(fg));
            let mut runs = vec![(format!("{} ", SPINNER[self.context.frame % SPINNER.len()]), style), (label.to_string(), style)];
            if let Some(text) = props.get("valueText").and_then(Value::as_str) {
                runs.push((format!(" {text}"), dimmed(style, theme)));
            }
            return self.inline(&runs, width, "wrap");
        };
        let shown = props.get("valueText").and_then(Value::as_str).map_or_else(|| format!("{}%", percent(share)), str::to_string);
        let mut block = self.inline(&[(format!("{label} "), base), (shown, dimmed(base, theme))], width, "wrap");
        let filled = (width as f64 * percent(share) / 100.0).round() as usize;
        let bar = tint.unwrap_or(theme.suggestion);
        block.rows.push(vec![
            Span::styled(" ".repeat(filled.min(width)), base.bg(bar)),
            Span::styled(" ".repeat(width.saturating_sub(filled)), base.bg(theme.user_bg)),
        ]);
        block.width = width;
        block
    }
}

fn at_most_lines(block: Block, most: usize, width: usize) -> Block {
    if block.rows.len() <= most {
        return block;
    }
    let rest_blank = block.rows[most..].iter().all(|row| row.iter().all(|span| span.content.trim().is_empty()));
    let mut rows: Vec<Vec<Span<'static>>> = block.rows.into_iter().take(most).collect();
    if rest_blank {
        return Block::from_rows(rows);
    }
    if let Some(last) = rows.last_mut() {
        let style = last.last().map(|span| span.style).unwrap_or_default();
        let mut kept: Vec<Span<'static>> = Vec::new();
        let mut room = width.saturating_sub(1);
        for span in last.drain(..) {
            let piece = if span.content.width() > room { cut_plain(&span.content, room) } else { span.content.to_string() };
            room -= piece.width();
            kept.push(Span::styled(piece, span.style));
            if room == 0 {
                break;
            }
        }
        while let Some(tail) = kept.last_mut() {
            let trimmed = tail.content.trim_end().to_string();
            if trimmed.is_empty() {
                kept.pop();
            } else {
                tail.content = trimmed.into();
                break;
            }
        }
        if width >= 1 {
            kept.push(Span::styled("\u{2026}", style));
        }
        *last = kept;
    }
    Block::from_rows(rows)
}

fn cut_plain(text: &str, room: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) > room {
            break;
        }
        out.push(c);
    }
    out
}

fn input_cells(text: &str, columns: usize) -> Vec<Vec<(usize, char)>> {
    let mut rows = vec![Vec::new()];
    let mut used = 0;
    for (at, c) in text.chars().chain(std::iter::once(' ')).enumerate() {
        let cells = if c == '\n' { 1 } else { c.width().unwrap_or(0) };
        if used + cells > columns && used > 0 {
            rows.push(Vec::new());
            used = 0;
        }
        rows.last_mut().expect("a row").push((at, c));
        used += cells;
        if c == '\n' {
            rows.push(Vec::new());
            used = 0;
        }
    }
    rows
}

fn cursor_row(text: &str, cursor: usize, columns: usize) -> usize {
    input_cells(text, columns).iter().position(|row| row.iter().any(|(at, _)| *at == cursor)).unwrap_or(0)
}

fn cursor_rows(text: &str, placeholder: &str, cursor: usize, columns: usize, base: Style) -> Vec<Vec<Span<'static>>> {
    let inverse = base.add_modifier(Modifier::REVERSED);
    if text.is_empty() {
        let mut chars = placeholder.chars();
        let first = chars.next().unwrap_or(' ');
        let rest = cut_plain(chars.as_str(), columns.saturating_sub(first.width().unwrap_or(1)));
        return vec![vec![Span::styled(first.to_string(), inverse.add_modifier(Modifier::DIM)), Span::styled(rest, base.add_modifier(Modifier::DIM))]];
    }
    let end = text.chars().count();
    input_cells(text, columns)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .filter(|(at, _)| *at < end || cursor == end)
                .map(|(at, c)| Span::styled(if c == '\n' { " ".to_string() } else { c.to_string() }, if at == cursor { inverse } else { base }))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text_of(drawing: &Drawing) -> Vec<String> {
        drawing.lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn context<'a>(theme: &'a Theme, engine: &'a dyn Fn(usize) -> Vec<Line<'static>>) -> Context<'a> {
        Context { theme, engine, focused: None, frame: 0, scroll: None, fields: None }
    }

    #[test]
    fn prompt_suggestions_strip_hidden_text_before_checking_for_blank() {
        assert_eq!(clean_suggestion(" \u{200b}\u{2060} "), None);
        assert_eq!(clean_suggestion("a\u{200b}b \u{2764}\u{fe0f}").as_deref(), Some("ab \u{2764}\u{fe0f}"));
    }

    #[test]
    fn a_column_of_text_a_button_and_the_engines_node() {
        let theme = Theme::default();
        let engine = |_: usize| vec![Line::from("ENGINE")];
        let tree = json!({ "type": "Box", "props": { "flexDirection": "column" }, "children": [
            { "type": "Text", "children": ["why"] },
            { "type": "Button", "props": { "key": "go", "label": "Go", "hotkey": "/" }, "press": { "plugin": "p", "handle": 1 } },
            { "type": "engine", "ref": "engine" },
        ] });
        let drawing = draw(&tree, 20, &context(&theme, &engine));
        assert_eq!(text_of(&drawing), ["why", "[ Go ]", "ENGINE"]);
        assert_eq!(drawing.focusables, vec![Focusable::button("p", "go", Some('/'))]);
    }

    #[test]
    fn an_image_the_terminal_cannot_draw_is_its_alt_dim_and_wrapped() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let tree = json!({ "type": "Image", "props": { "source": { "png": "QUJD" }, "columns": 4, "rows": 2, "alt": "a red square logo" }, "image": { "plugin": "p" } });
        let drawing = draw(&tree, 10, &context(&theme, &engine));
        assert_eq!(text_of(&drawing), ["a red", "square", "logo"]);
        assert_eq!(drawing.lines[0].spans[0].style, dimmed(Style::default(), &theme));
    }

    #[test]
    fn dim_text_takes_the_inactive_colour_and_stays_faint_where_that_alone_reads_as_plain() {
        let engine = |_: usize| Vec::new();
        let tree = json!({ "type": "Box", "children": [
            { "type": "Text", "props": { "dimColor": true, "color": "error" }, "children": ["dim"] },
            { "type": "Text", "children": ["plain"] },
        ] });
        let styles = |theme: &Theme| {
            let drawing = draw(&tree, 20, &context(theme, &engine));
            let of = |text: &str| drawing.lines.iter().flat_map(|line| &line.spans).find(|span| span.content.contains(text)).map(|span| span.style).expect("drawn");
            (of("dim"), of("plain"))
        };
        for (name, level, faint) in [("dark", 3, false), ("dark-ansi", 3, true), ("dark", 1, true), ("light", 1, true)] {
            let theme = Theme::for_name_with_color_level(name, level);
            let (dim, plain) = styles(&theme);
            assert_eq!(dim.fg, Some(theme.dim), "{name} at level {level}: inactive over the Text's own colour");
            assert_eq!(dim.add_modifier.contains(Modifier::DIM), faint, "{name} at level {level}");
            assert_ne!(dim, plain, "{name} at level {level}: dim text never looks plain");
            assert!(!plain.add_modifier.contains(Modifier::DIM));
        }
    }

    #[test]
    fn max_lines_keeps_that_many_rows_and_marks_the_cut_with_an_ellipsis() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let text = |props: Value| json!({ "type": "Text", "props": props, "children": ["one two three four five six"] });
        let drawn = |props: Value| text_of(&draw(&text(props), 10, &context(&theme, &engine)));
        assert_eq!(drawn(json!({})), ["one two", "three four", "five six"]);
        assert_eq!(drawn(json!({ "maxLines": 2 })), ["one two", "three fou\u{2026}"]);
        assert_eq!(drawn(json!({ "maxLines": 2, "wrap": "wrap" })), ["one two", "three fou\u{2026}"]);
        assert_eq!(drawn(json!({ "maxLines": 3 })), ["one two", "three four", "five six"]);
        assert_eq!(drawn(json!({ "maxLines": 1, "wrap": "clip" })).len(), 1);
    }

    #[test]
    fn a_box_that_scrolls_sideways_cuts_each_text_at_its_edge_and_drops_max_lines() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let text = |props: Value| json!({ "type": "Text", "props": props, "children": ["one two three four"] });
        let boxed = |props: Value, children: Vec<Value>| json!({ "type": "Box", "props": props, "children": children });
        let drawn = |tree: Value| text_of(&draw(&tree, 10, &context(&theme, &engine)));
        let sideways = json!({ "overflowX": "scroll" });
        assert_eq!(drawn(boxed(sideways.clone(), vec![text(json!({}))])), ["one two t\u{2026}"]);
        assert_eq!(drawn(boxed(sideways.clone(), vec![text(json!({ "maxLines": 2 }))])), ["one two t\u{2026}"]);
        assert_eq!(drawn(boxed(sideways.clone(), vec![json!("one two three four")])), ["one two t\u{2026}"]);
        assert_eq!(drawn(boxed(sideways.clone(), vec![boxed(json!({}), vec![text(json!({}))])])), ["one two t\u{2026}"]);
        assert_eq!(drawn(boxed(sideways, vec![boxed(json!({ "width": 10 }), vec![text(json!({}))])])), ["one two", "three four"]);
        assert_eq!(drawn(boxed(json!({}), vec![text(json!({}))])), ["one two", "three four"]);
    }

    fn mod_drawing(name: &str, body: &str) -> (Option<Value>, Option<String>) {
        let source = format!("export const register = (on) => {{\n  on('ui.render', {{ component: 'Pane' }}, ($, e) => {{\n    const {{ Box, Text, Button }} = $.ui.resolve(e)\n    return {body}\n  }})\n}}\n");
        let input = crate::mods::ui::render_input("Pane", "deck", Some(name), json!({ "title": "deck", "bodyColumns": 40 }), None);
        crate::mods::drawn_for_test(name, &source, input)
    }

    #[test]
    fn a_mods_layout_props_reach_the_terminal_as_the_reference_draws_them() {
        let (tree, cut) = mod_drawing("layout", "Box({ flexDirection: 'column', children: [\n\
              Box({ overflowX: 'scroll', children: [Text({ maxLines: 2, children: 'one two three four' })] }),\n\
              Text({ maxLines: 2, children: 'one two three four five six' }),\n\
              Text({ weight: 'semibold', children: 'loud' }),\n\
              Text({ weight: 'regular', bold: true, children: 'calm' }),\n\
              Text({ bold: true, children: 'plain bold' }),\n\
              Box({ paddingX: 'md', paddingY: 'xl', children: [Text({ size: 'caption', mono: true, tabular: true, children: 'pad' })] }),\n\
              Button({ key: 'row', onPress: () => {}, children: ['row ', Text({ dimColor: true, children: 'chip' })] }),\n\
            ] })");
        let tree = tree.expect("the mod drew its pane");
        assert_eq!(cut, None);
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let drawn = |at: usize, width: usize| draw(&tree["children"][at], width, &context(&theme, &engine));
        assert_eq!(text_of(&drawn(0, 10)), ["one two t\u{2026}"], "a sideways Box cuts its text at its edge, maxLines or not");
        assert_eq!(text_of(&drawn(1, 10)), ["one two", "three fou\u{2026}"]);
        let bold = |at: usize| drawn(at, 20).lines[0].spans.iter().any(|span| span.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!([bold(2), bold(3), bold(4)], [true, false, true], "a weight says whether it is bold; bold alone stands without one");
        assert_eq!(text_of(&drawn(5, 20)), ["", "", "  pad", "", ""], "md is two cells across, xl two rows down");
        let button = drawn(6, 20);
        assert_eq!(text_of(&button), ["[ row chip ]"]);
        assert!(button.lines[0].spans.iter().any(|span| span.content == "chip" && span.style.fg == Some(theme.dim)), "a dim chip takes the theme's inactive colour");
        assert_eq!(button.focusables.first().map(|field| field.key.as_str()), Some("row"));
    }

    #[test]
    fn text_past_the_budget_is_cut_marked_and_said_once() {
        let (tree, cut) = mod_drawing("longtext", "Box({ flexDirection: 'column', children: [Text({ children: 'ab'.repeat(50000) }), Text({ children: 'tail' }), Button({ key: 'k', label: 'go', onPress: () => {} })] })");
        let tree = tree.expect("the mod drew its pane");
        let first = tree["children"][0]["children"][0].as_str().unwrap();
        assert_eq!(first.len(), crate::mods::ui::TEXT_BUDGET);
        assert_eq!(tree["children"][1]["children"][0], json!("\n\u{2026} 4 more characters, not drawn"), "the first cut is marked, in place of what it cut");
        assert_eq!(tree["children"][2], json!({ "type": "Text", "children": [] }), "past the budget a Button is not drawn and its mark is not said twice");
        assert_eq!(cut.as_deref(), Some("longtext: ui.render (Pane): 100006 characters of text are drawn up to the first 100000"));
    }

    #[test]
    fn props_rewritten_past_the_budget_are_cut_or_drawn_as_handed_down_and_said() {
        let source = "export const register = (on) => {\n\
              on('ui.render', { component: 'Pane' }, ($, e, next) => next({ ...e, props: { ...e.props, rows: ['kept'] } }))\n\
              on('ui.render', { component: 'Pane' }, ($, e, next) => {\n\
                let deep = 'end'\n\
                for (let i = 0; i < 40; i++) deep = [deep]\n\
                return next({ ...e, props: { ...e.props, note: 'x'.repeat(150000), rows: deep } })\n\
              })\n\
            }\n";
        let input = crate::mods::ui::render_input("Pane", "deck", Some("rewrite"), json!({ "title": "deck", "bodyColumns": 40 }), None);
        let (drawn, told) = crate::mods::drawing_for_test("rewrite", source, input);
        let props = drawn.props.expect("core drew the pane with the props handed down");
        assert_eq!(props["rows"], json!(["kept"]), "nested past 32 deep, the rows are drawn as the outer hook handed them down");
        let note = props["note"].as_str().unwrap();
        assert_eq!(note, format!("{} \u{2026} 50000 more characters, not drawn", "x".repeat(crate::mods::ui::TEXT_BUDGET)));
        assert_eq!(props["title"], json!("deck"));
        assert_eq!(told, [
            "rewrite: ui.render (Pane): 150000 characters of text are drawn up to the first 100000",
            "rewrite: ui.render (Pane): props.rows rewritten with more than 100000 characters of keys and short strings, or nested past 32 deep; it is drawn as it was handed down",
        ]);
    }

    #[test]
    fn a_running_progress_spins_and_one_with_a_value_shows_its_percent_and_bar() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let running = draw(&json!({ "type": "Progress", "props": { "label": "Indexing" } }), 30, &context(&theme, &engine));
        assert_eq!(text_of(&running), [format!("{} Indexing", SPINNER[0])]);
        let half = draw(&json!({ "type": "Progress", "props": { "label": "Copy", "value": 1, "max": 2 } }), 10, &context(&theme, &engine));
        assert_eq!(text_of(&half)[0], "Copy 50%");
        assert_eq!(half.lines.len(), 2);
    }

    #[test]
    fn beside_prompt_limits_match_the_fullscreen_surface_props() {
        assert_eq!(prompt_limits(Rect::new(0, 0, 100, 30)), (33, 8, 40));
        assert_eq!(prompt_limits(Rect::new(0, 0, 80, 18)), (19, 6, 40));
    }

    #[test]
    fn beside_prompt_measures_gaps_cuts_from_the_end_and_keeps_zero_width_floats() {
        let theme = Theme::default();
        let area = Rect::new(0, 0, 16, 10);
        let tree = json!({"children": [
            {"type":"Text", "children":["ab"]},
            {"type":"Text", "children":["界"]},
            {"type":"Text", "children":["oversize"]},
            {"type":"Text", "children":["z"]},
            {"type":"Box", "props":{"width":0}, "children":[
                {"type":"Box", "props":{"position":"absolute","anchor":"above","right":0}, "children":["UP"]}
            ]}
        ]});
        for (budget, width) in [(0, 0), (4, 2), (5, 5), (7, 5)] {
            let mut target = Buffer::empty(area);
            let cells = PromptCells::measure(&tree, area, budget, &context(&theme, &|_| Vec::new()));
            assert_eq!(cells.columns, width);
            let x = area.width - width;
            cells.paint(&mut target, Rect::new(0, 6, x, 3), Rect::new(0, 9, x, 1), Rect::new(0, 0, 16, 4), &[]);
            assert_eq!(target[(x - 2, 3)].symbol(), "U");
            assert_eq!(target[(x - 1, 3)].symbol(), "P");
            if width > 0 {
                assert_eq!(target[(x, 9)].symbol(), "a");
                assert_eq!(target[(x + 1, 9)].symbol(), "b");
            }
            if width == 5 {
                assert_eq!(target[(x + 2, 9)].symbol(), " ");
                assert_eq!(target[(x + 3, 9)].symbol(), "界");
            }
        }
    }

    #[test]
    fn beside_prompt_paints_a_live_mod_tree_without_covering_cards_input_or_neighbors() {
        let source = r#"
            export const register = (on) => {
                on('ui.render', {component: 'BesidePrompt'}, ($, e) => {
                    const {Box, Text} = $.ui.resolve(e)
                    return Box({children: [
                        Text({children: 'p'}),
                        Box({position:'absolute', left:-2.5, bottom:0, children:['ABCDE\nABCDE\nABCDE\nABCDE\nABCDE\nABCDE\nABCDE']})
                    ]})
                })
            }
        "#;
        let area = Rect::new(0, 0, 12, 9);
        let input = crate::mods::ui::render_input("BesidePrompt", "site:beside-prompt", None, json!({}), Some((12, 9, true)));
        let mut tree = crate::mods::drawn_for_test("float", source, input).0.unwrap();
        tree["children"].as_array_mut().unwrap().push(json!({"type":"Text","children":["q"]}));
        let mut target = Buffer::empty(area);
        for y in 0..area.height {
            target.set_string(0, y, "............", Style::default());
        }
        let cells = PromptCells::measure(&tree, area, 7, &context(&Theme::default(), &|_| Vec::new()));
        assert_eq!(cells.columns, 3);
        cells.paint(&mut target, Rect::new(0, 5, 9, 3), Rect::new(0, 8, 9, 1), Rect::new(0, 0, 12, 4), &[Rect::new(0, 3, 12, 1)]);
        let row = |y| (0..12).map(|x| target[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(2), ".......ABCDE");
        assert_eq!(row(3), "............");
        assert_eq!(row(4), "............");
        assert_eq!(row(5), ".......ABC..");
        assert_eq!(row(6), ".........C..");
        assert_eq!(row(7), ".......ABC..");
        assert_eq!(row(8), ".........C.q");
    }

    #[test]
    fn beside_prompt_protects_wrapped_warnings_and_queued_lines_after_scrolling() {
        let lines = ProtectedLines { ranges: vec![1..2, 3..5], ..Default::default() };
        let mut protected = Vec::new();
        lines.visible(&[2, 3, 1, 2, 1], 3, Rect::new(1, 2, 40, 5), &mut protected);
        assert_eq!(protected, [Rect::new(1, 2, 40, 2), Rect::new(1, 5, 40, 2)]);
    }

    #[test]
    fn selection_rows_follow_wrapping_and_ignore_a_removed_trailing_queue_spacer() {
        let lines = ProtectedLines { sites: vec![(1..3, 9)], ranges: vec![3..5] };
        let area = Rect::new(2, 1, 20, 5);
        let mut rows = Vec::new();
        lines.selection_rows(&[1, 3, 1, 1], 2, area, &mut rows);
        assert_eq!(rows, [(Rect::new(2, 1, 20, 3), 9)]);
        let mut protected = Vec::new();
        lines.visible(&[1, 3, 1, 1], 2, area, &mut protected);
        assert_eq!(protected, [Rect::new(2, 4, 20, 1)]);
    }

    #[test]
    fn prompt_float_clips_whole_warning_queue_and_card_rows_and_other_cells() {
        let area = Rect::new(0, 0, 6, 9);
        let mut target = Buffer::empty(area);
        let mut layer = Buffer::empty(area);
        for y in 0..9 {
            target.set_string(0, y, "......", Style::default());
            layer.set_string(0, y, "abc de", Style::default());
        }
        let clip = PromptFloatClip {
            transcript: Rect::new(0, 0, 6, 6),
            prompt: Rect::new(0, 6, 6, 3),
            own_cell: Rect::new(4, 7, 2, 1),
            protected_rows: &[Rect::new(0, 1, 2, 1), Rect::new(0, 2, 1, 1), Rect::new(1, 3, 3, 2)],
            other_cells: &[Rect::new(5, 5, 1, 4)],
        };
        clip.paint(&mut target, &layer, false);
        let row = |y| (0..6).map(|x| target[(x, y)].symbol()).collect::<String>();
        assert_eq!(row(0), "abc.de");
        for y in 1..5 {
            assert_eq!(row(y), "......");
        }
        assert_eq!(row(5), "abc.d.");
        assert_eq!(row(6), "abc.d.");
        assert_eq!(row(7), "....d.");
        assert_eq!(row(8), "abc.d.");
        clip.paint(&mut target, &layer, true);
        assert_eq!(target[(3, 0)].symbol(), " ");
        assert_eq!(target[(3, 1)].symbol(), ".");
    }

    #[test]
    fn scrolling_box_reveals_its_bar_only_in_spare_right_padding_on_hover() {
        use super::super::hit;
        use ratatui::widgets::{Paragraph, Widget};

        let theme = Theme::default();
        let fields = Fields::default();
        let engine = |_: usize| Vec::new();
        let frame = |padding, offset, shown| {
            hit::begin(true);
            let tree = json!({ "type": "Box", "props": { "overflowY": "scroll", "paddingRight": padding },
                "children": ["a", "b", "c", "d"] });
            let context = Context { fields: Some(&fields), scroll: Some((offset, shown)), ..context(&theme, &engine) };
            let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 4));
            Paragraph::new(draw(&tree, 4, &context).lines).render(buffer.area, &mut buffer);
            hit::finish(&mut buffer, &theme, false);
            buffer
        };
        hit::hover(3, 3);
        assert_eq!(frame(2, 0, 2)[(2, 0)].symbol(), " ");
        hit::hover(0, 0);
        let top = frame(2, 0, 2);
        assert_eq!(top[(0, 0)].symbol(), "a");
        assert_eq!(top[(1, 0)].symbol(), " ");
        assert_eq!(top[(2, 0)].symbol(), "\u{2503}");
        assert_eq!(top[(2, 1)].symbol(), "\u{2502}");
        assert_eq!(frame(2, 2, 2)[(2, 1)].symbol(), "\u{2503}");
        assert_eq!(frame(0, 0, 2)[(1, 0)].symbol(), " ");
        assert_eq!(frame(2, 0, 4)[(2, 0)].symbol(), " ");
        hit::begin(false);
    }

    #[test]
    fn wrapped_prompt_choices_keep_buttons_whole_and_in_focus_order() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let button = |key: &str| json!({"type":"Box","props":{"marginRight":3},"children":[
            {"type":"Button","props":{"key":key,"hotkey":key,"label":"Pick","plain":true}}
        ]});
        let tree = json!({"type":"Box","props":{"flexWrap":"wrap"},"children":[button("1"), button("2"), button("0")]});
        let drawing = draw(&tree, 20, &context(&theme, &engine));
        assert_eq!(text_of(&drawing), ["1: Pick   2: Pick", "0: Pick"]);
        assert_eq!(drawing.focusables.iter().filter_map(|f| f.hotkey).collect::<String>(), "120");
    }

    #[test]
    fn a_scrolling_box_shows_its_window_and_a_bordered_row_frames_it() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let log: Vec<Value> = (0..5).map(|n| json!({ "type": "Text", "children": [format!("line {n}")] })).collect();
        let tree = json!({ "type": "Box", "props": { "overflowY": "scroll" }, "children": log });
        let drawing = draw(&tree, 20, &Context { scroll: Some((3, 2)), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawing), ["line 3", "line 4"]);
        assert_eq!(drawing.scroll_rows, Some(5));
        let framed = draw(&json!({ "type": "Box", "props": { "borderStyle": "round", "flexDirection": "row", "gap": 1 }, "children": [
            { "type": "Text", "children": ["a"] }, { "type": "Text", "children": ["b"] },
        ] }), 20, &context(&theme, &engine));
        assert_eq!(text_of(&framed), ["\u{256d}\u{2500}\u{2500}\u{2500}\u{256e}", "\u{2502}a b\u{2502}", "\u{2570}\u{2500}\u{2500}\u{2500}\u{256f}"]);
    }

    #[test]
    fn an_input_types_at_its_cursor_and_submits_then_empties_where_answered() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let tree = json!({ "type": "Box", "props": { "flexDirection": "column" }, "children": [
            { "type": "Input", "props": { "key": "name", "label": "Name", "placeholder": "your name" }, "press": { "plugin": "p", "handle": 1 } },
            { "type": "Button", "props": { "key": "go", "label": "Go" }, "press": { "plugin": "p", "handle": 2 } },
        ] });
        let mut fields = Fields::default();
        let drawn = draw(&tree, 40, &Context { fields: Some(&fields), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn)[0], "Name: your name");
        assert_eq!(drawn.focusables.iter().map(|field| field.tag).collect::<Vec<_>>(), [Tag::Input, Tag::Button]);
        let input = drawn.focusables[0].clone();
        fields.focus(Some(&input));
        let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(fields.input_key(&input, &key(KeyCode::Char('a'))), FieldKey::Changed("a".into()));
        assert_eq!(fields.input_key(&input, &key(KeyCode::Char('c'))), FieldKey::Changed("ac".into()));
        assert_eq!(fields.input_key(&input, &key(KeyCode::Left)), FieldKey::Taken);
        assert_eq!(fields.input_key(&input, &key(KeyCode::Char('b'))), FieldKey::Changed("abc".into()));
        assert_eq!(fields.input_key(&input, &key(KeyCode::Backspace)), FieldKey::Changed("ac".into()));
        assert_eq!(fields.input_key(&input, &key(KeyCode::Up)), FieldKey::Step(-1));
        let drawn = draw(&tree, 40, &Context { fields: Some(&fields), focused: Some("name"), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn)[0], "Name: ac \u{23ce} submit");
        let row = &drawn.lines[0].spans;
        assert!(row.iter().any(|span| span.content == "Name: " && span.style.add_modifier.contains(Modifier::BOLD)), "{row:?}");
        assert!(row.iter().any(|span| span.content == "c" && span.style.add_modifier.contains(Modifier::REVERSED)), "{row:?}");
        assert_eq!(fields.submit(&input).as_deref(), Some("ac"));
        assert_eq!(fields.submit(&input), None);
        fields.submitted(&input, "ac", true);
        assert_eq!(fields.text(&input), "");
        fields.input_key(&input, &key(KeyCode::Char('x')));
        assert_eq!(fields.submit(&input).as_deref(), Some("x"));
        fields.input_key(&input, &key(KeyCode::Char('y')));
        fields.submitted(&input, "x", true);
        assert_eq!(fields.text(&input), "xy");
        assert!(!fields.drawn(&drawn.focusables));
        let mut moved = input.clone();
        moved.value = Some("Ada".into());
        assert!(fields.drawn(&[moved.clone()]));
        assert_eq!(fields.text(&moved), "Ada");
    }

    #[test]
    fn a_focused_select_opens_on_its_pick_walks_round_and_picks_the_highlight() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let options: Vec<Value> = (1..=10).map(|n| json!({ "value": format!("v{n}"), "label": format!("Option {n}") })).collect();
        let tree = json!({ "type": "Select", "props": { "key": "pick", "label": "Size", "options": options, "value": "v2" }, "press": { "plugin": "p", "handle": 1 } });
        let mut fields = Fields::default();
        let drawn = draw(&tree, 30, &Context { fields: Some(&fields), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn), ["Size: Option 2 \u{25be}"]);
        let select = drawn.focusables[0].clone();
        fields.focus(Some(&select));
        assert_eq!(fields.open_rows(Some(&select)), 9);
        let drawn = draw(&tree, 30, &Context { fields: Some(&fields), focused: Some("pick"), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn)[0], "Size: Option 2 \u{25b4}");
        assert_eq!(text_of(&drawn)[1..], ["  Option 1", "  Option 2", "  Option 3", "  Option 4", "  Option 5", "  Option 6", "  Option 7", "  Option 8", "  \u{2026} 2 more"]);
        assert!(drawn.lines[2].spans.iter().all(|span| span.style.add_modifier.contains(Modifier::REVERSED)));
        fields.select_move(&select, -1);
        fields.select_move(&select, -1);
        let drawn = draw(&tree, 30, &Context { fields: Some(&fields), focused: Some("pick"), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn)[1], "  Option 3");
        assert_eq!(text_of(&drawn).last().map(String::as_str), Some("  Option 10"));
        let typed = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE);
        assert_eq!(fields.select_key(&select, &typed, false), FieldKey::Taken);
        assert_eq!(fields.select_press(&select).as_deref(), Some("v1"));
        assert_eq!(fields.open_rows(Some(&select)), 0);
        let drawn = draw(&tree, 30, &Context { fields: Some(&fields), focused: Some("pick"), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn), ["Size: Option 1 \u{25be}"]);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(fields.select_key(&select, &ctrl_c, false), FieldKey::Leave);
        fields.select_press(&select);
        assert_eq!(fields.select_key(&select, &ctrl_c, false), FieldKey::Taken);
        assert_eq!(fields.select_key(&select, &ctrl_c, true), FieldKey::Pass);
        fields.selected(&select, "v1", Some("v3".into()));
        let drawn = draw(&tree, 30, &Context { fields: Some(&fields), ..context(&theme, &engine) });
        assert_eq!(text_of(&drawn), ["Size: Option 3 \u{25be}"]);
    }

    #[test]
    fn the_held_select_spans_its_open_list_and_the_window_scrolls_the_least_to_show_it() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let options: Vec<Value> = (1..=10).map(|n| json!({ "value": format!("v{n}") })).collect();
        let select = json!({ "type": "Select", "props": { "key": "pick", "options": options }, "press": { "plugin": "p", "handle": 1 } });
        let lines: Vec<Value> = (1..=3).map(|n| json!({ "type": "Text", "children": [format!("line {n}")] })).collect();
        let mut children = lines.clone();
        children.push(select.clone());
        let mut fields = Fields::default();
        let scrolled = json!({ "type": "Box", "props": { "overflowY": "scroll" }, "children": children });
        let at_rest = draw(&scrolled, 30, &Context { fields: Some(&fields), ..context(&theme, &engine) });
        assert_eq!(at_rest.focus_span, None);
        fields.focus(Some(&at_rest.focusables[0]));
        let held = Context { fields: Some(&fields), focused: Some("pick"), scroll: Some((0, 5)), ..context(&theme, &engine) };
        assert_eq!(draw(&scrolled, 30, &held).focus_span, Some((3, 13)));
        let mut framed_children = lines;
        framed_children.push(select);
        let framed = json!({ "type": "Box", "props": { "borderStyle": "round", "paddingTop": 1 }, "children": framed_children });
        assert_eq!(draw(&framed, 30, &held).focus_span, Some((5, 15)));
        assert_eq!(nearest_offset(0, 5, 3, 13), 3);
        assert_eq!(nearest_offset(0, 12, 3, 13), 1);
        assert_eq!(nearest_offset(5, 4, 2, 3), 2);
        assert_eq!(nearest_offset(1, 5, 2, 4), 1);
    }

    #[test]
    fn a_paste_goes_in_at_the_cursor_and_a_multi_row_input_breaks_its_lines() {
        let input = |rows: usize| Focusable { tag: Tag::Input, rows, value: Some("ac".into()), ..Focusable::button("p", "name", None) };
        let mut fields = Fields::default();
        let single = input(1);
        fields.focus(Some(&single));
        fields.cursor = Some((single.at(), 1));
        assert_eq!(fields.paste(&single, "x\ry"), FieldKey::Changed("ax\ryc".into()));
        assert_eq!(fields.cursor(&single), 4);
        assert_eq!(fields.paste(&single, ""), FieldKey::Taken);
        let multi = Focusable { key: "notes".into(), ..input(3) };
        fields.focus(Some(&multi));
        assert_eq!(fields.paste(&multi, "1\r\n2\r3"), FieldKey::Changed("ac1\n2\n3".into()));
    }

    #[test]
    fn a_multi_row_input_breaks_lines_on_shift_enter_or_a_backslash_and_enter_submits() {
        let theme = Theme::default();
        let engine = |_: usize| Vec::new();
        let tree = json!({ "type": "Input", "props": { "key": "notes", "label": "Notes", "rows": 3, "placeholder": "what happened" }, "press": { "plugin": "p", "handle": 1 } });
        let mut fields = Fields::default();
        let drawn = draw(&tree, 80, &Context { fields: Some(&fields), ..context(&theme, &engine) });
        assert_eq!(drawn.lines.len(), 3, "{:?}", text_of(&drawn));
        assert_eq!(text_of(&drawn)[0], "Notes: what happened");
        let input = drawn.focusables[0].clone();
        assert_eq!(input.rows, 3);
        fields.focus(Some(&input));
        let key = |code: KeyCode, modifiers: KeyModifiers| KeyEvent::new(code, modifiers);
        let plain_enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let shift_enter = key(KeyCode::Enter, KeyModifiers::SHIFT);
        for c in ['a', 'b'] {
            fields.input_key(&input, &key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        assert!(!fields.breaks_line(&input, &plain_enter));
        assert_eq!(fields.input_key(&input, &plain_enter), FieldKey::Pass);
        assert!(fields.breaks_line(&input, &shift_enter));
        assert_eq!(fields.input_key(&input, &shift_enter), FieldKey::Changed("ab\n".into()));
        fields.input_key(&input, &key(KeyCode::Char('c'), KeyModifiers::NONE));
        fields.input_key(&input, &key(KeyCode::Char('\\'), KeyModifiers::NONE));
        assert!(fields.breaks_line(&input, &plain_enter));
        assert_eq!(fields.input_key(&input, &plain_enter), FieldKey::Changed("ab\nc\n".into()));
        assert_eq!(fields.cursor(&input), 5);
        assert_eq!(fields.input_key(&input, &key(KeyCode::Up, KeyModifiers::NONE)), FieldKey::Taken);
        assert_eq!(fields.cursor(&input), 3);
        let focused = draw(&tree, 80, &Context { fields: Some(&fields), focused: Some("notes"), ..context(&theme, &engine) });
        let rows = text_of(&focused);
        assert!(rows[0].starts_with("Notes: ab") && rows[0].contains("\u{23ce} submit \u{b7} ") && rows[0].ends_with(" new line"), "{rows:?}");
        assert_eq!(rows[1].trim_end(), "       c");
        let single = Focusable { key: "one".into(), rows: 1, ..input.clone() };
        fields.focus(Some(&single));
        fields.input_key(&single, &key(KeyCode::Char('\\'), KeyModifiers::NONE));
        assert!(!fields.breaks_line(&single, &plain_enter));
        assert!(!fields.breaks_line(&single, &shift_enter));
        assert_eq!(fields.input_key(&single, &shift_enter), FieldKey::Pass);
    }
}
