use std::io::Write;
use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};
use ratatui::Terminal;

use super::{memory_panel, prompt_editor, App};
use crate::keybindings as kb;

const CONTEXT_ROWS: usize = 3;
const STATUS_HOLD: Duration = Duration::from_millis(4000);
const PANEL_PAD: usize = 2;
const PANEL_GAP: usize = 4;
const SEARCH_GLYPH: &str = "\u{2315}";
const PLACEHOLDER: &str = "Search transcript\u{2026}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    Bottom,
    Row(usize),
}

#[derive(Debug, Default)]
struct Bar {
    query: String,
    cursor: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hit {
    row: usize,
    col: u16,
    len: u16,
    group: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Matched {
    group: usize,
    count: usize,
}

#[derive(Default)]
pub(super) struct View {
    help: bool,
    bar: Option<Bar>,
    committed: String,
    hits: Vec<Hit>,
    hits_key: Option<(String, u16, usize, usize)>,
    current: usize,
    matched: Vec<Matched>,
    prefix: Vec<usize>,
    group_tops: Vec<usize>,
    ptr: usize,
    badge_at: usize,
    armed: bool,
    seek: bool,
    anchor: Option<Anchor>,
    jumped: Option<usize>,
    pub(super) prompts: Vec<usize>,
    pub(super) drawn: Option<(Rect, usize)>,
    status: Option<(String, Option<Instant>)>,
    edit: bool,
    dump: bool,
    dump_requested: bool,
    dump_footer: Option<(String, usize)>,
    width: u16,
}

impl View {
    fn query(&self) -> &str {
        self.bar.as_ref().map_or(self.committed.as_str(), |bar| bar.query.as_str())
    }

    pub(super) fn badge(&self) -> Option<(usize, usize)> {
        let total = self.total();
        (!self.committed.is_empty() && total > 0).then(|| (self.badge_at.max(1), total))
    }

    fn total(&self) -> usize {
        self.prefix.last().copied().unwrap_or(0)
    }

    pub(super) fn dumping(&self) -> bool {
        self.dump
    }

    pub(super) fn status(&self) -> Option<&str> {
        match &self.status {
            Some((text, None)) => Some(text),
            Some((text, Some(at))) if at.elapsed() < STATUS_HOLD => Some(text),
            _ => None,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
        self.jumped = None;
    }

    fn reset_search(&mut self) {
        self.bar = None;
        self.committed.clear();
        self.hits.clear();
        self.hits_key = None;
        self.current = 0;
        self.matched.clear();
        self.prefix.clear();
        self.group_tops.clear();
        self.ptr = 0;
        self.badge_at = 0;
        self.seek = false;
        self.disarm();
    }
}

fn top(app: &App) -> usize {
    if app.auto_scroll { app.max_scroll } else { app.scroll.min(app.max_scroll) }
}

fn scroll_to(app: &mut App, row: usize) {
    if row >= app.max_scroll {
        app.auto_scroll = true;
        app.scroll = app.max_scroll;
        app.unseen = None;
    } else {
        app.auto_scroll = false;
        app.scroll = row;
    }
}

fn scroll_by(app: &mut App, delta: isize) {
    let target = top(app) as isize + delta;
    if target <= 0 {
        app.auto_scroll = false;
        app.scroll = 0;
    } else {
        scroll_to(app, target as usize);
    }
}

pub(super) async fn key(app: &mut App, key: KeyEvent) {
    if app.transcript_view.bar.is_some() {
        bar_key(app, key);
        return;
    }
    let fullscreen = app.fullscreen;
    let dump = app.transcript_view.dump;
    let contexts: &[&str] = if fullscreen && !dump { &["Transcript", "Scroll"] } else { &["Transcript"] };
    match kb::action(&key, contexts).as_deref() {
        Some("transcript:exit") => {
            app.prompt_action("app:toggleTranscript", false, false).await;
            return;
        }
        Some("transcript:toggleShowAll") if !fullscreen => {
            app.transcript_show_all = !app.transcript_show_all;
            return;
        }
        Some(action @ ("app:toggleTranscript" | "app:toggleTodos" | "app:toggleBrief")) => {
            app.prompt_action(action, false, false).await;
            return;
        }
        Some(action) if fullscreen && !dump && action.starts_with("scroll:") => {
            scroll_action(app, action);
            return;
        }
        _ => {}
    }
    if !fullscreen || key.modifiers.contains(KeyModifiers::CONTROL) {
        return;
    }
    let anchor = if app.auto_scroll { Anchor::Bottom } else { Anchor::Row(top(app)) };
    let view = &mut app.transcript_view;
    match key.code {
        KeyCode::Char('?') if !dump => view.help = !view.help,
        KeyCode::Char('/') if !dump => {
            view.anchor = Some(anchor);
            view.bar = Some(Bar::default());
            view.help = false;
            view.seek = true;
        }
        KeyCode::Char(c @ ('n' | 'N')) if !dump && view.total() > 0 => step(app, if c == 'n' { 1 } else { -1 }),
        KeyCode::Char(c @ ('{' | '}')) if !dump => jump_prompt(app, c == '}'),
        KeyCode::Char('[') if !dump => {
            view.dump_requested = true;
            view.help = false;
        }
        KeyCode::Char('v') => {
            view.help = false;
            if !view.edit {
                let messages = app.items.iter().filter(|item| !matches!(item, super::UiItem::Banner)).count();
                view.status = Some((format!("rendering {messages} messages\u{2026}"), None));
                view.edit = true;
            }
        }
        _ => {}
    }
}

fn scroll_action(app: &mut App, action: &str) {
    let view = app.chat_view.max(1) as isize;
    let half = app.scroll_page.max(1) as isize;
    match action {
        "scroll:lineUp" => scroll_by(app, -1),
        "scroll:lineDown" => scroll_by(app, 1),
        "scroll:halfPageUp" | "scroll:pageUp" => scroll_by(app, -half),
        "scroll:halfPageDown" | "scroll:pageDown" => scroll_by(app, half),
        "scroll:fullPageUp" => scroll_by(app, -view),
        "scroll:fullPageDown" => scroll_by(app, view),
        "scroll:top" => {
            app.auto_scroll = false;
            app.scroll = 0;
        }
        "scroll:bottom" => scroll_to(app, usize::MAX),
        _ => return,
    }
    app.transcript_view.disarm();
}

fn jump_prompt(app: &mut App, forward: bool) {
    let y = top(app);
    let rows = app.chat_view.max(1);
    let view = &app.transcript_view;
    let from = view.jumped.filter(|row| (y..y + rows).contains(row)).unwrap_or(y);
    let target = if forward {
        view.prompts.iter().copied().find(|row| *row > from)
    } else {
        view.prompts.iter().rev().copied().find(|row| *row < from)
    };
    if let Some(row) = target {
        scroll_to(app, row);
        app.transcript_view.jumped = Some(row);
    }
}

fn reveal(app: &mut App, index: usize, top: usize) {
    let row = app.transcript_view.hits[index].row;
    let rows = app.chat_view.max(1);
    if row < top || row >= top + rows {
        scroll_to(app, row.saturating_sub(CONTEXT_ROWS));
    }
}

fn seek(app: &mut App, ptr: usize, last: bool) {
    let view = &app.transcript_view;
    let Some(Matched { group, .. }) = view.matched.get(ptr).copied() else { return };
    let target = view.group_tops.get(group).copied().unwrap_or(0).saturating_sub(CONTEXT_ROWS);
    let first = view.hits.iter().position(|hit| hit.group == group);
    let index = if last { view.hits.iter().rposition(|hit| hit.group == group) } else { first };
    let start = view.prefix[ptr];
    let badge_at = match (first, index) {
        (Some(first), Some(index)) => start + index - first + 1,
        _ if last => view.prefix[ptr + 1],
        _ => start + 1,
    };
    let view = &mut app.transcript_view;
    view.ptr = ptr;
    view.badge_at = badge_at;
    view.armed = true;
    if let Some(index) = index {
        view.current = index;
    }
    scroll_to(app, target);
    if let Some(index) = index {
        reveal(app, index, target.min(app.max_scroll));
    }
}

fn step(app: &mut App, dir: isize) {
    let view = &app.transcript_view;
    let Some(Matched { group, .. }) = view.matched.get(view.ptr).copied() else { return };
    if view.armed && view.hits.get(view.current).is_some_and(|hit| hit.group == group) {
        let next = view.current as isize + dir;
        if next >= 0 && (next as usize) < view.hits.len() && view.hits[next as usize].group == group {
            let view = &mut app.transcript_view;
            view.current = next as usize;
            view.badge_at = (view.badge_at as isize + dir).max(1) as usize;
            reveal(app, next as usize, top(app));
            return;
        }
    }
    let ptr = (view.ptr as isize + dir).rem_euclid(view.matched.len() as isize) as usize;
    seek(app, ptr, dir < 0);
}

fn bar_key(app: &mut App, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
    let Some(bar) = app.transcript_view.bar.as_mut() else { return };
    let mut chars: Vec<char> = bar.query.chars().collect();
    let at = bar.cursor.min(chars.len());
    let word_start = |chars: &[char], at: usize, words: bool| {
        let mut start = at;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() && (!words || chars[start - 1].is_alphanumeric()) {
            start -= 1;
        }
        start
    };
    let word_end = |chars: &[char], at: usize| {
        let mut end = at;
        while end < chars.len() && !chars[end].is_alphanumeric() {
            end += 1;
        }
        while end < chars.len() && chars[end].is_alphanumeric() {
            end += 1;
        }
        end
    };
    let before = bar.query.clone();
    let mut cursor = at;
    enum Then {
        Stay,
        Accept,
        Cancel,
    }
    let mut then = Then::Stay;
    match key.code {
        KeyCode::Enter | KeyCode::Down => then = Then::Accept,
        KeyCode::Esc => then = Then::Cancel,
        KeyCode::Char('c' | 'g') if ctrl => then = Then::Cancel,
        KeyCode::Backspace if ctrl || alt => {
            let start = word_start(&chars, at, true);
            chars.drain(start..at);
            cursor = start;
        }
        KeyCode::Backspace | KeyCode::Char('h') if chars.is_empty() && (key.code == KeyCode::Backspace || ctrl) => then = Then::Cancel,
        KeyCode::Backspace => {
            if at > 0 {
                chars.remove(at - 1);
                cursor = at - 1;
            }
        }
        KeyCode::Char('h') if ctrl => {
            if at > 0 {
                chars.remove(at - 1);
                cursor = at - 1;
            }
        }
        KeyCode::Char('d') if ctrl && chars.is_empty() => then = Then::Cancel,
        KeyCode::Delete | KeyCode::Char('d') if key.code == KeyCode::Delete || ctrl => {
            if at < chars.len() {
                chars.remove(at);
            }
        }
        KeyCode::Left if ctrl || alt => cursor = word_start(&chars, at, true),
        KeyCode::Right if ctrl || alt => cursor = word_end(&chars, at),
        KeyCode::Left => cursor = at.saturating_sub(1),
        KeyCode::Right => cursor = (at + 1).min(chars.len()),
        KeyCode::Home => cursor = 0,
        KeyCode::End => cursor = chars.len(),
        KeyCode::Char('a') if ctrl => cursor = 0,
        KeyCode::Char('e') if ctrl => cursor = chars.len(),
        KeyCode::Char('b') if ctrl => cursor = at.saturating_sub(1),
        KeyCode::Char('f') if ctrl => cursor = (at + 1).min(chars.len()),
        KeyCode::Char('k') if ctrl => chars.truncate(at),
        KeyCode::Char('u') if ctrl => {
            chars.drain(..at);
            cursor = 0;
        }
        KeyCode::Char('w') if ctrl => {
            let start = word_start(&chars, at, false);
            chars.drain(start..at);
            cursor = start;
        }
        KeyCode::Char('b') if alt => cursor = word_start(&chars, at, true),
        KeyCode::Char('f') if alt => cursor = word_end(&chars, at),
        KeyCode::Char('d') if alt => {
            let end = word_end(&chars, at);
            chars.drain(at..end);
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            chars.insert(at, c);
            cursor = at + 1;
        }
        _ => {}
    }
    match then {
        Then::Stay => {
            bar.query = chars.into_iter().collect();
            bar.cursor = cursor;
            if bar.query != before {
                app.transcript_view.seek = true;
            }
        }
        Then::Accept => {
            let view = &mut app.transcript_view;
            let query = view.bar.take().map(|bar| bar.query).unwrap_or_default();
            view.committed = if view.total() == 0 { String::new() } else { query };
            if view.committed.is_empty() {
                view.current = 0;
                view.badge_at = 0;
            }
        }
        Then::Cancel => {
            let view = &mut app.transcript_view;
            view.bar = None;
            view.seek = true;
        }
    }
}

pub(super) fn paste(app: &mut App, text: &str) -> bool {
    let Some(bar) = app.transcript_view.bar.as_mut() else { return false };
    let mut chars: Vec<char> = bar.query.chars().collect();
    let at = bar.cursor.min(chars.len());
    let pasted: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
    bar.cursor = at + pasted.len();
    chars.splice(at..at, pasted);
    bar.query = chars.into_iter().collect();
    app.transcript_view.seek = true;
    true
}

fn row_cells(buffer: &Buffer, y: u16, from: u16, to: u16) -> Vec<(u16, &str)> {
    let mut cells = Vec::new();
    let mut x = from;
    while x < to {
        let symbol = buffer[(x, y)].symbol();
        cells.push((x, symbol));
        x = x.saturating_add(symbol.width().max(1) as u16);
    }
    cells
}

fn row_matches(cells: &[(u16, &str)], needle: &[char]) -> Vec<(u16, u16)> {
    let folded: Vec<(char, u16)> = cells.iter().flat_map(|(x, symbol)| symbol.to_lowercase().chars().map(|c| (c, *x)).collect::<Vec<_>>()).collect();
    let mut out = Vec::new();
    if needle.is_empty() || folded.len() < needle.len() {
        return out;
    }
    let mut at = 0;
    while at + needle.len() <= folded.len() {
        if folded[at..at + needle.len()].iter().map(|(c, _)| c).eq(needle.iter()) {
            let first = folded[at].1;
            let last = folded[at + needle.len() - 1].1;
            out.push((first, last + 1 - first));
            at += needle.len();
        } else {
            at += 1;
        }
    }
    out
}

fn draw_line(line: &Line<'static>, width: u16) -> Buffer {
    let paragraph = Paragraph::new(line.clone()).wrap(Wrap { trim: false });
    let rows = paragraph.line_count(width.max(1)).max(1);
    let area = Rect::new(0, 0, width.max(1), rows.min(u16::MAX as usize) as u16);
    let mut buffer = Buffer::empty(area);
    paragraph.render(area, &mut buffer);
    buffer
}

fn plain(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

fn scan(app: &App, query: &str, width: u16) -> (Vec<Hit>, Vec<usize>) {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    let joined: String = needle.iter().collect();
    let mut starts = Vec::new();
    let lines = app.chat_lines_with_prompts(width, None, Some(&mut starts));
    let mut hits = Vec::new();
    let mut row = 0;
    let mut group_tops = Vec::with_capacity(starts.len() + 1);
    group_tops.push(0);
    let mut next_start = 0;
    for (index, line) in lines.iter().enumerate() {
        while next_start < starts.len() && starts[next_start] == index {
            group_tops.push(row);
            next_start += 1;
        }
        let group = group_tops.len() - 1;
        let rows = Paragraph::new(line.clone()).wrap(Wrap { trim: false }).line_count(width.max(1));
        if plain(line).to_lowercase().contains(&joined) {
            let buffer = draw_line(line, width);
            for y in 0..buffer.area.height {
                let cells = row_cells(&buffer, y, 0, buffer.area.width);
                for (col, len) in row_matches(&cells, &needle) {
                    hits.push(Hit { row: row + y as usize, col, len, group });
                }
            }
        }
        row += rows;
    }
    (hits, group_tops)
}

fn count_matches(app: &App, query: &str, groups: usize, hits: &[Hit]) -> Vec<Matched> {
    let needle = query.to_lowercase();
    let items: Vec<&super::UiItem> = app.items.iter().filter(|item| !matches!(item, super::UiItem::Banner)).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    if items.len() + 1 == groups {
        return items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let count = search_text(item).matches(needle.as_str()).count();
                (count > 0).then_some(Matched { group: index + 1, count })
            })
            .collect();
    }
    let mut matched: Vec<Matched> = Vec::new();
    for hit in hits {
        match matched.last_mut() {
            Some(last) if last.group == hit.group => last.count += 1,
            _ => matched.push(Matched { group: hit.group, count: 1 }),
        }
    }
    matched
}

fn search_text(item: &super::UiItem) -> String {
    use super::UiItem;
    let text = match item {
        UiItem::User(prompt) => prompt.text.clone(),
        UiItem::TeamMail(text) | UiItem::CompactSummary(text) => text.clone(),
        UiItem::Assistant { text, thinking, .. } => format!("{thinking}\n{text}"),
        UiItem::Tool { name, input, result, result_json, .. } => {
            let result = result_json.as_ref().map_or_else(
                || result.clone().unwrap_or_default(),
                |json| super::tool_search_text::extract(name, json).unwrap_or_else(|| tool_result_text(json)),
            );
            format!("{}\n{result}", tool_input_text(input))
        }
        UiItem::Shell(shell) => shell.search_text(),
        _ => String::new(),
    };
    text.to_lowercase()
}

fn tool_input_text(input: &serde_json::Value) -> String {
    let mut parts: Vec<String> = ["command", "pattern", "file_path", "path", "prompt", "description", "query", "url", "skill"]
        .iter()
        .filter_map(|key| input.get(*key).and_then(serde_json::Value::as_str).map(str::to_string))
        .collect();
    for key in ["args", "files"] {
        if let Some(list) = input.get(key).and_then(serde_json::Value::as_array) {
            let words: Option<Vec<&str>> = list.iter().map(serde_json::Value::as_str).collect();
            if let Some(words) = words {
                parts.push(words.join(" "));
            }
        }
    }
    parts.join("\n")
}

fn tool_result_text(result: &serde_json::Value) -> String {
    use serde_json::Value;
    let Some(object) = result.as_object() else {
        return result.as_str().unwrap_or_default().to_string();
    };
    if let Some(stdout) = object.get("stdout").and_then(Value::as_str) {
        let stderr = object.get("stderr").and_then(Value::as_str).unwrap_or_default();
        return if stderr.is_empty() { stdout.to_string() } else { format!("{stdout}\n{stderr}") };
    }
    if let Some(content) = object.get("file").and_then(|file| file.get("content")).and_then(Value::as_str) {
        return content.to_string();
    }
    let mut parts: Vec<String> = ["content", "output", "result", "text", "message"]
        .iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_str).map(str::to_string))
        .collect();
    for key in ["filenames", "lines", "results"] {
        if let Some(list) = object.get(key).and_then(Value::as_array) {
            let words: Option<Vec<&str>> = list.iter().map(Value::as_str).collect();
            if let Some(words) = words {
                parts.push(words.join("\n"));
            }
        }
    }
    parts.join("\n")
}

pub(super) fn prepare(app: &mut App, width: u16) {
    let view = &mut app.transcript_view;
    if view.width != width {
        if view.width != 0 {
            view.reset_search();
        }
        view.width = width;
    }
    let query = view.query().to_string();
    if query.is_empty() {
        view.hits.clear();
        view.matched.clear();
        view.prefix.clear();
        view.hits_key = None;
    } else {
        let key = (query.clone(), width, app.chat_total, app.items.len());
        if app.transcript_view.hits_key.as_ref() != Some(&key) {
            let (hits, group_tops) = scan(app, &query, width);
            let matched = count_matches(app, &query, group_tops.len(), &hits);
            let view = &mut app.transcript_view;
            view.prefix = std::iter::once(0).chain(matched.iter().scan(0, |sum, item| {
                *sum += item.count;
                Some(*sum)
            })).collect();
            view.hits = hits;
            view.matched = matched;
            view.group_tops = group_tops;
            view.hits_key = Some(key);
            if view.current >= view.hits.len() {
                view.current = view.hits.len().saturating_sub(1);
            }
            if view.ptr >= view.matched.len() {
                view.ptr = view.matched.len().saturating_sub(1);
            }
        }
    }
    if !std::mem::take(&mut app.transcript_view.seek) {
        return;
    }
    let anchor = app.transcript_view.anchor;
    if app.transcript_view.matched.is_empty() {
        app.transcript_view.armed = false;
        app.transcript_view.current = 0;
        app.transcript_view.badge_at = 0;
        match anchor {
            Some(Anchor::Bottom) => scroll_to(app, usize::MAX),
            Some(Anchor::Row(row)) => scroll_to(app, row),
            None => {}
        }
        return;
    }
    let from = match anchor {
        Some(Anchor::Bottom) | None => app.max_scroll,
        Some(Anchor::Row(row)) => row,
    };
    let view = &app.transcript_view;
    let mut best = 0;
    let mut distance = usize::MAX;
    for (ptr, matched) in view.matched.iter().enumerate() {
        let gap = view.group_tops.get(matched.group).copied().unwrap_or(0).abs_diff(from);
        if gap <= distance {
            distance = gap;
            best = ptr;
        }
    }
    app.transcript_view.jumped = None;
    seek(app, best, true);
}

pub(super) fn paint(app: &App, buffer: &mut Buffer) {
    let view = &app.transcript_view;
    let needle: Vec<char> = view.query().to_lowercase().chars().collect();
    let Some((area, top)) = view.drawn else { return };
    if needle.is_empty() || area.width == 0 {
        return;
    }
    for y in area.y..area.bottom() {
        let found = row_matches(&row_cells(buffer, y, area.x, area.right()), &needle);
        for (col, len) in found {
            for x in col..(col + len).min(area.right()) {
                let cell = &mut buffer[(x, y)];
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
    }
    if !view.armed {
        return;
    }
    // The shown item's match: one whose item has no match on screen marks
    // nothing.
    let shown = view.matched.get(view.ptr).map(|matched| matched.group);
    let Some(hit) = view.hits.get(view.current).filter(|hit| Some(hit.group) == shown) else { return };
    if hit.row < top || hit.row >= top + area.height as usize {
        return;
    }
    let y = area.y + (hit.row - top) as u16;
    for x in area.x + hit.col..(area.x + hit.col + hit.len).min(area.right()) {
        let cell = &mut buffer[(x, y)];
        cell.set_fg(Color::Yellow);
        cell.set_bg(Color::Reset);
        cell.modifier.insert(Modifier::REVERSED | Modifier::BOLD | Modifier::UNDERLINED);
    }
}

pub(super) fn editor_label() -> Option<String> {
    memory_panel::editor()
        .map(|(command, _)| prompt_editor::program_name(&command))
        .filter(|name| name.chars().count() <= 8)
}

pub(super) fn bottom_lines(app: &App, width: usize) -> Option<Vec<Line<'static>>> {
    let view = &app.transcript_view;
    if let Some(bar) = &view.bar {
        return Some(vec![bar_line(bar, view.total(), view.badge_at.saturating_sub(1), width, &app.theme)]);
    }
    view.help.then(|| help_lines(width, &app.theme))
}

fn help_hints() -> Vec<String> {
    let exit = kb::shortcut("transcript:exit", "Transcript", "q");
    let toggle = kb::shortcut("app:toggleTranscript", "Global", "ctrl+o");
    let open = format!("open in {}", editor_label().unwrap_or_else(|| "editor".into()));
    [
        (vec![exit.as_str(), toggle.as_str()], "exit"),
        (vec!["?"], "close"),
        (vec!["up", "down", "j", "k"], "scroll"),
        (vec!["ctrl+u", "ctrl+d"], "move half a page"),
        (vec!["space", "b"], "move a page"),
        (vec!["g", "shift+g"], "go to top/bottom"),
        (vec!["{", "}"], "jump between prompts"),
        (vec!["/"], "search"),
        (vec!["n", "shift+n"], "cycle matches"),
        (vec!["["], "print to scrollback"),
        (vec!["v"], open.as_str()),
    ]
    .iter()
    .map(|(keys, action)| kb::shift_case_hint(keys, action))
    .filter(|hint| !hint.is_empty())
    .collect()
}

fn help_lines(width: usize, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
    let hints = help_hints();
    let mut per_column = 3;
    let columns = loop {
        let columns: Vec<&[String]> = hints.chunks(per_column).collect();
        let used = 2 * PANEL_PAD
            + PANEL_GAP * columns.len().saturating_sub(1)
            + columns.iter().map(|column| column.iter().map(|hint| hint.width()).max().unwrap_or(0)).sum::<usize>();
        if used <= width || columns.len() <= 1 {
            break columns;
        }
        per_column += 1;
    };
    let widths: Vec<usize> = columns.iter().map(|column| column.iter().map(|hint| hint.width()).max().unwrap_or(0)).collect();
    let rows = columns.iter().map(|column| column.len()).max().unwrap_or(0);
    (0..rows)
        .map(|row| {
            let mut spans = vec![Span::raw(" ".repeat(PANEL_PAD))];
            let mut pending = 0;
            for (index, column) in columns.iter().enumerate() {
                if index > 0 {
                    pending += PANEL_GAP;
                }
                match column.get(row) {
                    Some(hint) => {
                        if pending > 0 {
                            spans.push(Span::raw(" ".repeat(pending)));
                        }
                        spans.push(Span::styled(hint.clone(), theme.dim_style()));
                        pending = widths[index] - hint.width();
                    }
                    None => pending += widths[index],
                }
            }
            Line::from(spans)
        })
        .collect()
}

fn bar_line(bar: &Bar, count: usize, current: usize, width: usize, theme: &super::markdown::Theme) -> Line<'static> {
    let dim = theme.dim_style();
    let reversed = Style::default().add_modifier(Modifier::REVERSED);
    let mut pieces: Vec<String> = Vec::new();
    if count == 0 && !bar.query.is_empty() {
        pieces.push("no matches".into());
    } else if count > 0 {
        pieces.push(format!("{} of {count}", current.min(count - 1) + 1));
    }
    if width >= 70 && count > 0 {
        pieces.push(kb::key_hint("enter", "keep"));
    }
    if width >= 50 {
        pieces.push(kb::key_hint("escape", "cancel"));
    }
    let right = pieces.join(" \u{b7} ");
    let right_width = right.width() + 4;
    let field = width.saturating_sub(2 + right_width);
    let mut spans = vec![Span::raw("  "), Span::raw(format!("{SEARCH_GLYPH} "))];
    let mut used = 2;
    let chars: Vec<char> = bar.query.chars().collect();
    if chars.is_empty() {
        let mut rest = PLACEHOLDER.chars();
        let first = rest.next().map(String::from).unwrap_or_default();
        let rest: String = rest.collect();
        used += first.width() + rest.width();
        spans.push(Span::styled(first, reversed));
        spans.push(Span::styled(rest, dim));
    } else {
        let at = bar.cursor.min(chars.len());
        // The field keeps the cursor in view: text that does not fit goes
        // from the front.
        let room = field.saturating_sub(3);
        let mut start = 0;
        while start < at && chars[start..=at.min(chars.len() - 1)].iter().collect::<String>().width() > room {
            start += 1;
        }
        let head: String = chars[start..at].iter().collect();
        let under = chars.get(at).map_or(" ".to_string(), char::to_string);
        let tail: String = chars.get(at + 1..).map(|rest| rest.iter().collect()).unwrap_or_default();
        used += head.width() + under.width() + tail.width();
        spans.push(Span::raw(head));
        spans.push(Span::styled(under, reversed));
        spans.push(Span::raw(tail));
    }
    spans.push(Span::raw(" ".repeat(field.saturating_sub(used) + 2)));
    spans.push(Span::styled(right, dim));
    spans.push(Span::raw("  "));
    Line::from(spans)
}

pub(super) async fn run_pending_edit(app: &mut App, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) {
    if !std::mem::take(&mut app.transcript_view.edit) {
        return;
    }
    let columns = crossterm::terminal::size().map(|(columns, _)| columns as usize).unwrap_or(80).saturating_sub(6).max(80) as u16;
    let text = export_text(app, columns);
    let status = match write_transcript(&text) {
        Err(error) => format!("couldn't render: {error}"),
        Ok(path) => {
            let opened = match memory_panel::editor() {
                Some((command, _)) => memory_panel::launch(&command, &path, terminal).await,
                None => false,
            };
            if opened {
                format!("opening {}", path.display())
            } else {
                format!("wrote {} \u{b7} no $VISUAL/$EDITOR set", path.display())
            }
        }
    };
    app.transcript_view.status = Some((status, Some(Instant::now())));
}

pub(super) fn run_pending_dump(app: &mut App, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) {
    use std::sync::atomic::Ordering;
    let mut out = std::io::stdout();
    if app.transcript_view.dump && !app.expand {
        app.transcript_view.dump = false;
        app.transcript_view.dump_footer = None;
        let _ = crossterm::execute!(
            out,
            crossterm::terminal::EnterAlternateScreen,
            crossterm::style::Print(super::mouse_mode::on(super::mouse_mode::mode()))
        );
        super::TERMINAL_FULLSCREEN.store(true, Ordering::SeqCst);
        let _ = terminal.clear();
        return;
    }
    let entering = std::mem::take(&mut app.transcript_view.dump_requested) && app.expand && !app.transcript_view.dump;
    if !entering && !app.transcript_view.dump {
        return;
    }
    // Entering, or back from the editor `v` opened, which restores
    // fullscreen as it returns.
    if super::TERMINAL_FULLSCREEN.swap(false, Ordering::SeqCst) {
        let _ = crossterm::execute!(out, crossterm::event::DisableMouseCapture, crossterm::terminal::LeaveAlternateScreen);
        super::hit::end_capture();
    }
    let width = crossterm::terminal::size().map_or(80, |(columns, _)| columns).max(1);
    if entering {
        app.transcript_view.dump = true;
        app.transcript_view.dump_footer = None;
        let _ = out.write_all(ansi_rows(&app.chat_lines(width), width).as_bytes());
    }
    let mut footer = vec![Line::from(Span::styled("\u{2500}".repeat(width as usize), Style::reset().add_modifier(Modifier::DIM)))];
    footer.extend(app.transcript_footer(width as usize, false));
    let text = ansi_rows(&footer, width);
    if app.transcript_view.dump_footer.as_ref().is_some_and(|(printed, _)| *printed == text) {
        return;
    }
    // The footer is the live part: a changed one is written over the last.
    if let Some((_, rows)) = app.transcript_view.dump_footer.take() {
        let _ = write!(out, "\x1b[{rows}A\r\x1b[J");
    }
    let rows = text.matches('\n').count();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
    app.transcript_view.dump_footer = Some((text, rows));
}

fn push_ansi(out: &mut String, command: impl crossterm::Command) {
    let _ = command.write_ansi(out);
}

fn ansi_rows(lines: &[Line<'static>], width: u16) -> String {
    use crossterm::style::{Attribute, Color as Ansi, SetAttribute, SetBackgroundColor, SetForegroundColor};
    let mut out = String::new();
    for line in lines {
        let buffer = draw_line(line, width);
        for y in 0..buffer.area.height {
            let last = (0..buffer.area.width).rev().find(|&x| {
                let cell = &buffer[(x, y)];
                cell.symbol() != " " || cell.bg != Color::Reset || cell.modifier.intersects(Modifier::REVERSED | Modifier::UNDERLINED)
            });
            let mut pen: Option<(Color, Color, Modifier)> = None;
            if let Some(last) = last {
                for x in 0..=last {
                    let cell = &buffer[(x, y)];
                    if cell.skip {
                        continue;
                    }
                    let now = (cell.fg, cell.bg, cell.modifier);
                    if pen != Some(now) {
                        push_ansi(&mut out, SetAttribute(Attribute::Reset));
                        if cell.fg != Color::Reset {
                            push_ansi(&mut out, SetForegroundColor(Ansi::from(cell.fg)));
                        }
                        if cell.bg != Color::Reset {
                            push_ansi(&mut out, SetBackgroundColor(Ansi::from(cell.bg)));
                        }
                        for (modifier, attribute) in [
                            (Modifier::BOLD, Attribute::Bold),
                            (Modifier::DIM, Attribute::Dim),
                            (Modifier::ITALIC, Attribute::Italic),
                            (Modifier::UNDERLINED, Attribute::Underlined),
                            (Modifier::REVERSED, Attribute::Reverse),
                            (Modifier::CROSSED_OUT, Attribute::CrossedOut),
                        ] {
                            if cell.modifier.contains(modifier) {
                                push_ansi(&mut out, SetAttribute(attribute));
                            }
                        }
                        pen = Some(now);
                    }
                    out.push_str(cell.symbol());
                }
            }
            if pen.is_some() {
                push_ansi(&mut out, SetAttribute(Attribute::Reset));
            }
            out.push_str("\r\n");
        }
    }
    out
}

fn export_text(app: &App, columns: u16) -> String {
    let lines = app.item_lines(&app.items, false, false, columns, None, None);
    let mut rows = Vec::new();
    for line in &lines {
        let buffer = draw_line(line, columns);
        for y in 0..buffer.area.height {
            let row: String = row_cells(&buffer, y, 0, buffer.area.width).into_iter().map(|(_, symbol)| symbol).collect();
            rows.push(row.trim_end_matches([' ', '\t']).to_string());
        }
    }
    let mut text = rows.join("\n");
    text.push('\n');
    text
}

fn write_transcript(text: &str) -> Result<std::path::PathBuf, String> {
    use crate::platform::OpenOptionsExt;
    let root = crate::temp_root::ensure()?;
    let name = if crate::flags::on("tengu_mossy_knuth") {
        format!("cc-transcript-{}.txt", &uuid::Uuid::new_v4().simple().to_string()[..16])
    } else {
        format!("cc-transcript-{}.txt", crate::transcript::now_millis())
    };
    let path = root.join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(crate::platform::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| error.to_string())?;
    file.write_all(text.as_bytes()).map_err(|error| error.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(text: &str) -> Vec<(u16, String)> {
        let mut x = 0;
        text.chars()
            .map(|c| {
                let at = x;
                x += c.to_string().width().max(1) as u16;
                (at, c.to_string())
            })
            .collect()
    }

    #[test]
    fn a_row_match_is_case_folded_and_never_overlaps() {
        let row = cells("Foo foofoo FOO");
        let borrowed: Vec<(u16, &str)> = row.iter().map(|(x, s)| (*x, s.as_str())).collect();
        let needle: Vec<char> = "foo".chars().collect();
        assert_eq!(row_matches(&borrowed, &needle), vec![(0, 3), (4, 3), (7, 3), (11, 3)]);
        let needle: Vec<char> = "oo".chars().collect();
        assert_eq!(row_matches(&borrowed, &needle).len(), 4);
    }

    #[test]
    fn a_wide_glyph_match_spans_its_cells_once() {
        let row = cells("a漢字b");
        let borrowed: Vec<(u16, &str)> = row.iter().map(|(x, s)| (*x, s.as_str())).collect();
        let needle: Vec<char> = "漢字".chars().collect();
        assert_eq!(row_matches(&borrowed, &needle), vec![(1, 3)]);
    }

    #[test]
    fn the_shortcut_panel_folds_into_more_rows_when_narrow() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let wide = help_lines(200, &theme);
        assert_eq!(wide.len(), 3);
        let text: Vec<String> = wide.iter().map(|line| plain(line)).collect();
        assert!(text[0].starts_with("  q/ctrl+o to exit     ctrl+u/d to move half a page"), "{:?}", text[0]);
        assert!(text[0].contains("ctrl+u/d to move half a page"));
        assert!(text[2].contains("g/G to go to top/bottom"));
        assert!(text.iter().any(|row| row.contains("n/N to cycle matches")));
        assert!(text[0].contains("[ to print to scrollback"));
        let narrow = help_lines(60, &theme);
        assert_eq!(narrow.len(), 7);
        assert!(narrow.iter().all(|line| line.width() <= 60));
    }

    #[test]
    fn the_bar_names_its_count_and_keys_by_width() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let bar = Bar { query: "ab".into(), cursor: 2 };
        let row = |count: usize, width: usize| plain(&bar_line(&bar, count, 0, width, &theme));
        let wide = row(3, 80);
        assert!(wide.starts_with("  \u{2315} ab "), "{wide:?}");
        assert!(wide.ends_with("1 of 3 \u{b7} enter to keep \u{b7} esc to cancel  "), "{wide:?}");
        assert_eq!(wide.width(), 80);
        assert!(row(0, 80).ends_with("no matches \u{b7} esc to cancel  "));
        assert!(row(3, 60).ends_with("1 of 3 \u{b7} esc to cancel  "));
        let empty = Bar::default();
        let placeholder = plain(&bar_line(&empty, 0, 0, 40, &theme));
        assert!(placeholder.starts_with("  \u{2315} Search transcript\u{2026}"), "{placeholder:?}");
        assert!(placeholder.trim_end().ends_with("\u{2026}"), "narrow bars name no keys: {placeholder:?}");
    }

    #[test]
    fn the_scrollback_dump_writes_styled_rows_without_trailing_blanks() {
        let line = Line::from(vec![
            Span::styled("ab", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
            Span::raw(" c"),
        ]);
        let text = ansi_rows(&[line, Line::from("")], 10);
        assert_eq!(text, "\x1b[0m\x1b[38;5;1m\x1b[1mab\x1b[0m c\x1b[0m\r\n\r\n");
        assert_eq!(ansi_rows(&[Line::from("abcdef")], 4).matches("\r\n").count(), 2);
    }

    #[test]
    fn transcript_search_counts_each_items_search_text_without_overlaps() {
        use super::super::UiItem;
        let reply = UiItem::Assistant { text: "Foo bar FOO".into(), thinking: "foofoo".into(), streaming: false, header: String::new(), restored: false };
        assert_eq!(search_text(&reply).matches("foo").count(), 4);
        assert_eq!("aaa".matches("aa").count(), 1);
        let tool = UiItem::Tool {
            id: "t".into(),
            name: "Bash".into(),
            input: serde_json::json!({"command": "grep Foo", "timeout": 5, "args": ["-n", "x"]}),
            result: Some("drawn".into()),
            result_json: Some(serde_json::json!({"stdout": "foo\n", "stderr": "no foo"})),
            is_error: false,
            rejected: false,
            summary: None,
            subagent: String::new(),
            done: true,
            expanded: false,
            blink_at: Instant::now(),
            running_at: None,
            post_hooks: 0,
            ran: None,
            denial: None,
        };
        assert_eq!(search_text(&tool), "grep foo\n-n x\nfoo\n no foo");
        assert_eq!(search_text(&UiItem::Error("foo".into())), "");
        assert_eq!(tool_result_text(&serde_json::json!({"filenames": ["a.rs", "b.rs"], "content": "x"})), "x\na.rs\nb.rs");
        assert_eq!(tool_result_text(&serde_json::json!({"file": {"content": "body"}, "content": "x"})), "body");
    }
}
