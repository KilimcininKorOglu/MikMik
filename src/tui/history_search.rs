use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use bun_width::{CharWidth, StringWidth};

use super::markdown::Theme;
use super::{App, InputState};

const LIST_ROWS: usize = 8;
const MIN_LIST_ROWS: usize = 2;
const FRAME_ROWS: usize = 7;
const TIME_WIDTH: usize = 8;
const PREVIEW_ROWS: usize = 6;
const MIN_PREVIEW_ROWS: usize = 2;
const PREVIEW_BORDER: usize = 2;
const SCAN_TEXT_LIMIT: usize = 16 * 1024 * 1024;
const SCAN_ENTRY_OVERHEAD: usize = 256;
const SCOPES: [Scope; 3] = [Scope::Session, Scope::Project, Scope::Everywhere];

static NO_COLOR: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    use std::io::IsTerminal;
    crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) == 0
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Session,
    Project,
    Everywhere,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Scope::Session => "session",
            Scope::Project => "project",
            Scope::Everywhere => "everywhere",
        }
    }

    fn index(self) -> usize {
        SCOPES.iter().position(|scope| *scope == self).unwrap_or(0)
    }
}

struct Entry {
    display: String,
    pasted: Value,
    timestamp: i64,
    project: String,
    session: String,
}

impl Entry {
    fn key(&self) -> String {
        let mut contents: Vec<(u64, String)> = self
            .pasted
            .as_object()
            .map(|map| {
                map.iter()
                    .map(|(id, paste)| {
                        let content = paste.get("content").and_then(Value::as_str).unwrap_or("");
                        (id.parse().unwrap_or(0), content.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        contents.sort();
        let mut key = self.display.clone();
        for (_, content) in contents {
            key.push('\0');
            key.push_str(&content);
        }
        key
    }

    fn text_length(&self) -> usize {
        let pasted: usize = self
            .pasted
            .as_object()
            .map(|map| {
                map.values()
                    .map(|paste| paste.get("content").and_then(Value::as_str).map_or(0, str::len))
                    .sum()
            })
            .unwrap_or(0);
        self.display.len() + pasted
    }

    fn matches(&self, query: &str) -> bool {
        self.display.to_lowercase().contains(query)
            || expanded_pastes(&self.display, &self.pasted).is_some_and(|text| text.to_lowercase().contains(query))
    }

    fn match_offset(&self, query: &str) -> Option<usize> {
        App::match_offset(&self.display, query).or_else(|| {
            let lower = query.to_lowercase();
            PASTE_REF
                .captures_iter(&self.display)
                .filter(|found| {
                    text_paste(&self.pasted, &found[2], true).is_some_and(|content| content.to_lowercase().contains(&lower))
                })
                .last()
                .map(|found| self.display[..found.get(0).unwrap().start()].chars().count())
        })
    }
}

pub(super) static PASTE_REF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"\[(Pasted text|Image|\.\.\.Truncated text|\x{2726} Team setup guide) #(\d+)(?: \+\d+ lines)?(\.)*\]").unwrap()
});
const SEARCHED_PASTE_CHARS: usize = 32_768;

fn text_paste<'a>(pasted: &'a Value, id: &str, for_cursor: bool) -> Option<&'a str> {
    let paste = pasted.get(id)?;
    if paste.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let flag = |key: &str| paste.get(key).and_then(Value::as_bool) == Some(true);
    if if for_cursor { flag("unavailable") } else { flag("inline") } {
        return None;
    }
    paste.get("content").and_then(Value::as_str)
}

fn expanded_pastes(display: &str, pasted: &Value) -> Option<String> {
    if !pasted.as_object().is_some_and(|map| !map.is_empty()) {
        return None;
    }
    let mut out = String::with_capacity(display.len());
    let mut last = 0;
    let mut replaced = false;
    for found in PASTE_REF.captures_iter(display) {
        let Some(content) = text_paste(pasted, &found[2], false) else { continue };
        let whole = found.get(0).unwrap();
        out.push_str(&display[last..whole.start()]);
        match content.char_indices().nth(SEARCHED_PASTE_CHARS) {
            Some((cut, _)) => out.push_str(&content[..cut]),
            None => out.push_str(content),
        }
        last = whole.end();
        replaced = true;
    }
    if !replaced {
        return None;
    }
    out.push_str(&display[last..]);
    Some(out)
}

fn read_entries() -> Result<Vec<Entry>, ()> {
    let text = match std::fs::read_to_string(crate::config::history_path()) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut entries: Vec<Entry> = text
        .lines()
        .filter_map(|line| {
            let row: Value = serde_json::from_str(line).ok()?;
            let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            Some(Entry {
                display: row.get("display")?.as_str()?.to_string(),
                pasted: row.get("pastedContents").map_or_else(|| Value::Object(Default::default()), |pasted| crate::paste_store::resolve(&crate::config::config_dir(), pasted)),
                timestamp: row.get("timestamp").and_then(Value::as_i64).unwrap_or(0),
                project: text("project"),
                session: text("sessionId"),
            })
        })
        .collect();
    entries.reverse();
    Ok(entries)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanStatus {
    Complete,
    Truncated,
    Failed,
}

struct Item {
    entry: usize,
    lower: String,
    first_line: String,
}

struct Scan {
    items: Vec<Item>,
    status: ScanStatus,
}

/// Text taken by a kill, with the pasted texts whose pills it held,
/// positioned relative to the text.
#[derive(Clone, Default)]
pub(super) struct Killed {
    pub(super) text: String,
    pub(super) pastes: Vec<super::FoldedPaste>,
}

impl Killed {
    fn plain(text: String) -> Self {
        Killed { text, pastes: Vec::new() }
    }

    /// Joins a further kill onto this entry, before or after it.
    fn join(&mut self, killed: Killed, prepend: bool) {
        let (shift_kept, shift_new) = if prepend {
            (killed.text.chars().count(), 0)
        } else {
            (0, self.text.chars().count())
        };
        for paste in &mut self.pastes {
            paste.start += shift_kept;
            paste.end += shift_kept;
        }
        if prepend {
            self.text.insert_str(0, &killed.text);
        } else {
            self.text.push_str(&killed.text);
        }
        for mut paste in killed.pastes {
            paste.start += shift_new;
            paste.end += shift_new;
            self.pastes.push(paste);
        }
        self.pastes.sort_by_key(|paste| paste.start);
    }
}

#[derive(Default)]
pub(super) struct KillRing {
    ring: Vec<Killed>,
    mode: RingMode,
}

#[derive(Default, Clone, Copy)]
enum RingMode {
    #[default]
    Idle,
    Killing,
    Yanked { start: usize, length: usize, index: usize },
}

const KILL_RING_SIZE: usize = 10;

impl KillRing {
    pub(super) fn kill(&mut self, killed: Killed, prepend: bool) {
        if killed.text.is_empty() {
            self.mode = RingMode::Idle;
            return;
        }
        match (self.mode, self.ring.first_mut()) {
            (RingMode::Killing, Some(newest)) => newest.join(killed, prepend),
            _ => {
                self.ring.insert(0, killed);
                self.ring.truncate(KILL_RING_SIZE);
            }
        }
        self.mode = RingMode::Killing;
    }

    pub(super) fn latest(&self) -> Option<&str> {
        self.ring.first().map(|newest| newest.text.as_str())
    }

    pub(super) fn yank(&mut self, start: usize) -> Option<Killed> {
        let newest = self.ring.first().filter(|newest| !newest.text.is_empty()).cloned()?;
        self.mode = RingMode::Yanked { start, length: newest.text.chars().count(), index: 0 };
        Some(newest)
    }

    pub(super) fn yank_pop(&mut self) -> Option<(usize, usize, Killed)> {
        let RingMode::Yanked { start, length, index } = self.mode else { return None };
        if self.ring.len() < 2 {
            return None;
        }
        let next = (index + 1) % self.ring.len();
        let replacement = self.ring[next].clone();
        self.mode = RingMode::Yanked { start, length: replacement.text.chars().count(), index: next };
        Some((start, length, replacement))
    }

    pub(super) fn interrupt(&mut self) {
        self.mode = RingMode::Idle;
    }
}

#[derive(Default)]
struct Query {
    text: Vec<char>,
    cursor: usize,
}

enum QueryKey {
    Edited,
    Moved,
    Cancel,
    Ignored,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Query {
    fn new(initial: &str) -> Self {
        let text: Vec<char> = initial.chars().collect();
        Query { cursor: text.len(), text }
    }

    fn string(&self) -> String {
        self.text.iter().collect()
    }

    fn word_start_before(&self) -> usize {
        let mut i = self.cursor;
        while i > 0 && !is_word(self.text[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word(self.text[i - 1]) {
            i -= 1;
        }
        i
    }

    fn word_end_after(&self) -> usize {
        let mut i = self.cursor;
        while i < self.text.len() && !is_word(self.text[i]) {
            i += 1;
        }
        while i < self.text.len() && is_word(self.text[i]) {
            i += 1;
        }
        i
    }

    fn kill(&mut self, start: usize, end: usize, prepend: bool, ring: &mut KillRing) -> QueryKey {
        let killed: String = self.text.drain(start..end).collect();
        self.cursor = start;
        let changed = !killed.is_empty();
        ring.kill(Killed::plain(killed), prepend);
        if changed { QueryKey::Edited } else { QueryKey::Moved }
    }

    fn insert(&mut self, text: &str) -> QueryKey {
        let count = text.chars().count();
        self.text.splice(self.cursor..self.cursor, text.chars());
        self.cursor += count;
        QueryKey::Edited
    }

    fn paste(&mut self, text: &str) -> bool {
        let line = text.split(['\r', '\n']).next().unwrap_or("");
        if line.is_empty() {
            return false;
        }
        self.insert(line);
        true
    }

    fn key(&mut self, key: KeyEvent, ring: &mut KillRing) -> QueryKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let meta = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
        let len = self.text.len();
        // Anything but a kill or a yank ends a run of kills and the chance
        // to cycle a yank.
        let kill_or_yank = match key.code {
            KeyCode::Backspace => ctrl || meta,
            KeyCode::Char(c) => {
                let c = c.to_ascii_lowercase();
                (ctrl && matches!(c, 'k' | 'u' | 'w')) || (meta && !ctrl && c == 'd') || ((ctrl || meta) && c == 'y')
            }
            _ => false,
        };
        if !kill_or_yank {
            ring.interrupt();
        }
        match key.code {
            KeyCode::Esc => QueryKey::Cancel,
            KeyCode::Backspace if ctrl || meta => {
                let start = self.word_start_before();
                self.kill(start, self.cursor, true, ring)
            }
            KeyCode::Backspace if self.cursor == 0 => QueryKey::Ignored,
            KeyCode::Backspace => {
                let start = bun_width::graphemes::boundary_before(&self.string(), self.cursor);
                self.text.drain(start..self.cursor);
                self.cursor = start;
                QueryKey::Edited
            }
            KeyCode::Delete if self.cursor < len => {
                let end = bun_width::graphemes::boundary_after(&self.string(), self.cursor);
                self.text.drain(self.cursor..end);
                QueryKey::Edited
            }
            KeyCode::Left if ctrl || meta => {
                self.cursor = self.word_start_before();
                QueryKey::Moved
            }
            KeyCode::Right if ctrl || meta => {
                self.cursor = self.word_end_after();
                QueryKey::Moved
            }
            KeyCode::Left => {
                self.cursor = bun_width::graphemes::boundary_before(&self.string(), self.cursor);
                QueryKey::Moved
            }
            KeyCode::Right => {
                self.cursor = bun_width::graphemes::boundary_after(&self.string(), self.cursor);
                QueryKey::Moved
            }
            KeyCode::Home => {
                self.cursor = 0;
                QueryKey::Moved
            }
            KeyCode::End => {
                self.cursor = len;
                QueryKey::Moved
            }
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'a' => {
                    self.cursor = 0;
                    QueryKey::Moved
                }
                'e' => {
                    self.cursor = len;
                    QueryKey::Moved
                }
                'b' => {
                    self.cursor = bun_width::graphemes::boundary_before(&self.string(), self.cursor);
                    QueryKey::Moved
                }
                'f' => {
                    self.cursor = bun_width::graphemes::boundary_after(&self.string(), self.cursor);
                    QueryKey::Moved
                }
                'd' if len == 0 => QueryKey::Cancel,
                'd' if self.cursor < len => {
                    self.text.remove(self.cursor);
                    QueryKey::Edited
                }
                'h' if self.cursor > 0 => {
                    self.cursor -= 1;
                    self.text.remove(self.cursor);
                    QueryKey::Edited
                }
                'k' => self.kill(self.cursor, len, false, ring),
                'u' => self.kill(0, self.cursor, true, ring),
                'w' => {
                    let mut start = self.cursor;
                    while start > 0 && self.text[start - 1].is_whitespace() {
                        start -= 1;
                    }
                    while start > 0 && !self.text[start - 1].is_whitespace() {
                        start -= 1;
                    }
                    self.kill(start, self.cursor, true, ring)
                }
                'y' => match ring.ring.first().filter(|newest| !newest.text.is_empty()).map(|newest| newest.text.clone()) {
                    Some(newest) => {
                        let start = self.cursor;
                        self.insert(&newest);
                        ring.mode = RingMode::Yanked { start, length: newest.chars().count(), index: 0 };
                        QueryKey::Edited
                    }
                    None => QueryKey::Ignored,
                },
                'g' | 'c' => QueryKey::Cancel,
                _ => QueryKey::Ignored,
            },
            KeyCode::Char(c) if meta => match c.to_ascii_lowercase() {
                'b' => {
                    self.cursor = self.word_start_before();
                    QueryKey::Moved
                }
                'f' => {
                    self.cursor = self.word_end_after();
                    QueryKey::Moved
                }
                'd' => {
                    let end = self.word_end_after();
                    self.kill(self.cursor, end, false, ring)
                }
                // Swap the text just yanked for the next older kill.
                'y' => match ring.mode {
                    RingMode::Yanked { start, length, index } if ring.ring.len() > 1 => {
                        let next = (index + 1) % ring.ring.len();
                        let replacement: Vec<char> = ring.ring[next].text.chars().collect();
                        let end = (start + length).min(self.text.len());
                        let start = start.min(end);
                        let count = replacement.len();
                        self.text.splice(start..end, replacement);
                        self.cursor = start + count;
                        ring.mode = RingMode::Yanked { start, length: count, index: next };
                        QueryKey::Edited
                    }
                    _ => QueryKey::Ignored,
                },
                _ => QueryKey::Ignored,
            },
            KeyCode::Char(c) => {
                let mut buffer = [0; 4];
                self.insert(c.encode_utf8(&mut buffer))
            }
            _ => QueryKey::Ignored,
        }
    }
}

pub(super) struct Picker {
    entries: Result<Vec<Entry>, ()>,
    project: String,
    session: String,
    scope: Scope,
    scans: [Option<Scan>; 3],
    query: Query,
    matches: Vec<usize>,
    focus: usize,
    window: usize,
    hover: Option<usize>,
    vim: bool,
    origin: Option<u16>,
    hits: RefCell<Hits>,
    footer_rows: Cell<usize>,
}

#[derive(Default)]
struct Hits {
    list_top: usize,
    rows: Vec<Option<usize>>,
    columns: (u16, u16),
    cursor: Option<(usize, u16)>,
}

#[derive(Clone, Copy)]
struct Layout {
    list: usize,
    items: usize,
    more_line: bool,
    beside: bool,
    preview: usize,
}

pub(super) enum PickerOutcome {
    Stay,
    Close,
    Use { display: String, pasted: Value },
}

pub(super) fn time_ago(timestamp: i64, now: i64) -> String {
    const UNITS: [(i64, &str); 7] =
        [(31_536_000, "y"), (2_592_000, "mo"), (604_800, "w"), (86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")];
    let seconds = (timestamp - now) / 1000;
    for (size, unit) in UNITS {
        if seconds.abs() >= size {
            let count = seconds / size;
            return if seconds < 0 { format!("{}{unit} ago", count.abs()) } else { format!("in {count}{unit}") };
        }
    }
    if seconds <= 0 { "0s ago".to_string() } else { "in 0s".to_string() }
}

fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let cell = bun_width::width(grapheme);
        if used + cell + 1 > width {
            break;
        }
        out.push_str(grapheme);
        used += cell;
    }
    out.push('\u{2026}');
    out
}

fn wrap_hard(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for word in line.split(' ').filter(|word| !word.is_empty()) {
            let word_width = word.width();
            if used > 0 && used + 1 + word_width <= width {
                row.push(' ');
                row.push_str(word);
                used += 1 + word_width;
                continue;
            }
            if used > 0 {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            for grapheme in bun_width::graphemes::graphemes(word) {
                let cell = bun_width::width(grapheme);
                if used + cell > width && used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                row.push_str(grapheme);
                used += cell;
            }
        }
        rows.push(row);
    }
    rows
}

fn with_commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn pad(spans: &mut Vec<Span<'static>>, used: usize, width: usize) {
    if used < width {
        spans.push(Span::raw(" ".repeat(width - used)));
    }
}

impl Picker {
    fn new(initial: &str, project: String, session: String, vim: bool) -> Self {
        let mut picker = Picker {
            entries: read_entries(),
            project,
            session,
            scope: Scope::Everywhere,
            scans: [None, None, None],
            query: Query::new(initial),
            matches: Vec::new(),
            focus: 0,
            window: 0,
            hover: None,
            vim,
            origin: None,
            hits: RefCell::new(Hits::default()),
            footer_rows: Cell::new(0),
        };
        picker.refilter();
        picker
    }

    fn scan(&mut self) -> &Scan {
        let index = self.scope.index();
        if self.scans[index].is_none() {
            let scan = match &self.entries {
                Err(()) => Scan { items: Vec::new(), status: ScanStatus::Failed },
                Ok(entries) => {
                    let mut seen = HashSet::new();
                    let mut items = Vec::new();
                    let mut text = 0usize;
                    let mut status = ScanStatus::Complete;
                    for (index, entry) in entries.iter().enumerate() {
                        let kept = match self.scope {
                            Scope::Session => entry.session == self.session,
                            Scope::Project => entry.project == self.project,
                            Scope::Everywhere => true,
                        };
                        if !kept || !seen.insert(entry.key()) {
                            continue;
                        }
                        let first_line = entry.display.split('\n').next().unwrap_or("").to_string();
                        items.push(Item { entry: index, lower: entry.display.to_lowercase(), first_line });
                        text += entry.text_length() + SCAN_ENTRY_OVERHEAD;
                        if text >= SCAN_TEXT_LIMIT {
                            status = ScanStatus::Truncated;
                            break;
                        }
                    }
                    Scan { items, status }
                }
            };
            self.scans[index] = Some(scan);
        }
        self.scans[index].as_ref().unwrap()
    }

    fn refilter(&mut self) {
        let query = self.query.string().trim().to_lowercase();
        let scan = self.scan();
        let matches = if query.is_empty() {
            (0..scan.items.len()).collect()
        } else {
            let mut exact = Vec::new();
            let mut loose = Vec::new();
            for (index, item) in scan.items.iter().enumerate() {
                if item.lower.contains(&query) {
                    exact.push(index);
                } else if subsequence(&item.lower, &query) {
                    loose.push(index);
                }
            }
            exact.extend(loose);
            exact
        };
        self.matches = matches;
        self.focus = 0;
        self.window = 0;
        self.hover = None;
    }

    fn item(&self, index: usize) -> Option<(&Item, &Entry)> {
        let scan = self.scans[self.scope.index()].as_ref()?;
        let item = scan.items.get(*self.matches.get(index)?)?;
        let entry = self.entries.as_ref().ok()?.get(item.entry)?;
        Some((item, entry))
    }

    fn move_focus(&mut self, delta: isize, shown: usize) {
        if self.matches.is_empty() {
            return;
        }
        let last = self.matches.len() - 1;
        let focus = (self.focus as isize + delta).clamp(0, last as isize) as usize;
        self.window = if focus < self.window {
            focus
        } else if focus >= self.window + shown {
            focus + 1 - shown
        } else {
            self.window
        };
        self.focus = focus;
        self.hover = None;
    }

    pub(super) fn wheel(&mut self, down: bool, width: usize, rows: usize) {
        let shown = self.layout(width, rows, self.footer(width).len()).items;
        let last_window = self.matches.len().saturating_sub(shown);
        // Newest sits at the bottom, so scrolling down shows newer rows.
        self.window = if down { self.window.saturating_sub(1) } else { (self.window + 1).min(last_window) };
    }

    pub(super) fn set_origin(&mut self, y: Option<u16>) {
        self.origin = y;
    }

    pub(super) fn contains(&self, row: u16) -> bool {
        self.origin.is_some_and(|origin| row >= origin)
    }

    fn list_hit(&self, column: u16, row: u16) -> Option<Option<usize>> {
        let origin = self.origin?;
        let hits = self.hits.borrow();
        let line = (row.checked_sub(origin)? as usize).checked_sub(hits.list_top)?;
        if line >= hits.rows.len() || column < hits.columns.0 || column >= hits.columns.1 {
            return None;
        }
        Some(hits.rows[line])
    }

    pub(super) fn mouse_moved(&mut self, column: u16, row: u16) {
        match self.list_hit(column, row) {
            Some(Some(index)) => self.hover = Some(index),
            Some(None) => {}
            None => self.hover = None,
        }
    }

    pub(super) fn click(&self, column: u16, row: u16) -> PickerOutcome {
        match self.list_hit(column, row).flatten().and_then(|index| self.item(index)) {
            Some((_, entry)) => PickerOutcome::Use { display: entry.display.clone(), pasted: entry.pasted.clone() },
            None => PickerOutcome::Stay,
        }
    }

    fn chosen(&self) -> PickerOutcome {
        match self.item(self.focus) {
            Some((_, entry)) => PickerOutcome::Use { display: entry.display.clone(), pasted: entry.pasted.clone() },
            None => PickerOutcome::Stay,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, width: usize, rows: usize, ring: &mut KillRing) -> PickerOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shown = self.layout(width, rows, self.footer(width).len()).items;
        match crate::keybindings::action(&key, &["HistorySearch"]).as_deref() {
            Some("historySearch:next") => {
                self.move_focus(1, shown);
                return PickerOutcome::Stay;
            }
            Some("historySearch:cycleScope") => {
                self.scope = SCOPES[(self.scope.index() + 1) % SCOPES.len()];
                self.refilter();
                return PickerOutcome::Stay;
            }
            _ => {}
        }
        let page = shown as isize;
        match key.code {
            KeyCode::Up => self.move_focus(1, shown),
            KeyCode::Char('p') if ctrl => self.move_focus(1, shown),
            KeyCode::Down => self.move_focus(-1, shown),
            KeyCode::Char('n') if ctrl => self.move_focus(-1, shown),
            KeyCode::PageUp => self.move_focus(page, shown),
            KeyCode::PageDown => self.move_focus(-page, shown),
            KeyCode::Enter | KeyCode::Tab => return self.chosen(),
            _ => match self.query.key(key, ring) {
                QueryKey::Cancel => return PickerOutcome::Close,
                QueryKey::Edited => self.refilter(),
                QueryKey::Moved | QueryKey::Ignored => {}
            },
        }
        PickerOutcome::Stay
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.query.paste(text) {
            self.refilter();
        }
    }

    fn empty_text(&self) -> String {
        let typed = self.query.string();
        let typed = typed.trim();
        match self.scans[self.scope.index()].as_ref().map(|scan| scan.status) {
            None => "Loading prompts\u{2026}".to_string(),
            Some(ScanStatus::Failed) => "Couldn't read prompt history".to_string(),
            Some(_) if !typed.is_empty() => format!("No prompts match \"{}\"", truncate(typed, 40)),
            Some(_) => "No prompts yet".to_string(),
        }
    }

    fn footer(&self, width: usize) -> Vec<String> {
        let listed = !self.matches.is_empty();
        let mut hints = Vec::new();
        if listed {
            hints.push(crate::keybindings::keys_hint(&["up", "down"], "navigate"));
        }
        let scope = crate::keybindings::hint("historySearch:cycleScope", "HistorySearch", "ctrl+s", "change scope");
        if !scope.is_empty() {
            hints.push(scope);
        }
        if self.vim {
            hints.push("Esc i / for commands".to_string());
        }
        if listed {
            hints.push(crate::keybindings::key_hint("enter", "use"));
        }
        hints.push(crate::keybindings::key_hint("escape", "cancel"));
        let mut lines = wrap_hard(&hints.join(" \u{b7} "), width.saturating_sub(4));
        if listed {
            self.footer_rows.set(lines.len());
        } else {
            let rows = lines.len().max(self.footer_rows.get());
            lines.resize(rows, String::new());
        }
        lines
    }

    fn layout(&self, width: usize, rows: usize, footer: usize) -> Layout {
        let room = rows.saturating_sub(FRAME_ROWS + footer);
        let list = LIST_ROWS.min(room).max(MIN_LIST_ROWS);
        let more_line = list > MIN_LIST_ROWS && self.matches.len() > list;
        let beside = width >= 100;
        let space = if beside { list } else { room.saturating_sub(list) };
        let preview = PREVIEW_ROWS.min(space.saturating_sub(PREVIEW_BORDER));
        Layout {
            list,
            items: if more_line { list - 1 } else { list },
            more_line,
            beside,
            preview: if preview < MIN_PREVIEW_ROWS { 0 } else { preview },
        }
    }

    pub(super) fn lines(&self, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let border = Style::default().add_modifier(Modifier::DIM);
        let inner = width.saturating_sub(4);
        let footer = self.footer(width);
        let layout = self.layout(width, rows, footer.len());
        let mut out = vec![Line::from("\u{2500}".repeat(width))];

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut title = vec![
            Span::raw("  "),
            Span::styled("Search prompts ", bold),
            Span::styled(format!("\u{b7} {}", self.scope.label()), accent.add_modifier(Modifier::BOLD)),
        ];
        if let Some(scan) = self.scans[self.scope.index()].as_ref().filter(|scan| scan.status == ScanStatus::Truncated) {
            title.push(Span::styled(
                format!(" \u{b7} newest {} only", with_commas(scan.items.len())),
                dim.add_modifier(Modifier::BOLD),
            ));
        }
        out.push(Line::from(title));

        // The relative time and first line share the columns the preview
        // leaves; a terminal 100 wide or more puts the preview beside them.
        let beside = layout.beside;
        let list_width = if beside { (width.saturating_sub(6)) / 2 } else { width.saturating_sub(6) };
        let line_width = list_width.saturating_sub(TIME_WIDTH + 1).max(20);
        let preview_width =
            if beside { width.saturating_sub(list_width + 12).max(20) } else { width.saturating_sub(10).max(20) };

        let now = chrono::Utc::now().timestamp_millis();
        let mut list: Vec<(Vec<Span<'static>>, usize, Option<usize>)> = Vec::new();
        if self.matches.is_empty() {
            let text = self.empty_text();
            let used = text.width();
            list.push((vec![Span::styled(text, dim)], used, None));
            list.resize_with(layout.list, || (Vec::new(), 0, None));
        } else {
            let visible = self.matches.len().saturating_sub(self.window).min(layout.items);
            let mut rows_up: Vec<(Vec<Span<'static>>, usize, Option<usize>)> = Vec::new();
            for offset in 0..visible {
                let index = self.window + offset;
                let Some((item, entry)) = self.item(index) else { continue };
                let focused = index == self.focus;
                let more_older =
                    !layout.more_line && offset + 1 == visible && self.window + visible < self.matches.len();
                let more_newer = !layout.more_line && offset == 0 && self.window > 0;
                let gutter = if focused {
                    Span::styled("\u{276f}", accent)
                } else if more_newer {
                    Span::styled("\u{2193}", dim)
                } else if more_older {
                    Span::styled("\u{2191}", dim)
                } else {
                    Span::raw(" ")
                };
                let when = time_ago(entry.timestamp, now);
                let when_width = when.width();
                let first = truncate(&item.first_line, line_width);
                let used = 2 + when_width.max(TIME_WIDTH) + 1 + first.width();
                let line_style = if focused { accent } else { Style::default() };
                rows_up.push((
                    vec![
                        gutter,
                        Span::raw(" "),
                        Span::styled(format!("{when}{}", " ".repeat(TIME_WIDTH.saturating_sub(when_width))), dim),
                        Span::styled(format!(" {first}"), line_style),
                    ],
                    used,
                    Some(index),
                ));
            }
            if layout.more_line {
                let older = self.matches.len() - self.window - visible;
                let mut spans = Vec::new();
                let mut used = 0;
                for (arrow, count) in [("\u{2191}", older), ("\u{2193}", self.window)] {
                    if count == 0 {
                        continue;
                    }
                    let text = format!("{arrow} {count} more");
                    used += 2 + text.width();
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(text, dim));
                }
                rows_up.push((spans, used, None));
            }
            // Newest at the bottom, packed against the filter row.
            list.resize_with(layout.list.saturating_sub(rows_up.len()), || (Vec::new(), 0, None));
            list.extend(rows_up.into_iter().rev());
        }

        // The hovered row, else the focused one, fills the preview.
        let preview_rows = layout.preview;
        let preview = self.item(self.hover.unwrap_or(self.focus)).filter(|_| preview_rows > 0).map(|(_, entry)| {
            let mut wrapped: Vec<String> =
                wrap_hard(&entry.display, preview_width).into_iter().filter(|row| !row.trim().is_empty()).collect();
            let mut more = None;
            if wrapped.len() > preview_rows {
                let hidden = wrapped.len() - (preview_rows - 1);
                wrapped.truncate(preview_rows - 1);
                more = Some(format!("\u{2026} +{hidden} {}", if hidden == 1 { "line" } else { "lines" }));
            }
            (wrapped, more)
        });
        let preview_box = |box_width: usize| -> Vec<Line<'static>> {
            let Some((rows, more)) = &preview else { return Vec::new() };
            let text_width = box_width.saturating_sub(4);
            let mut lines = vec![Line::from(Span::styled(
                format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(box_width.saturating_sub(2))),
                border,
            ))];
            let mut body: Vec<String> = rows.iter().map(|row| truncate(row, text_width)).collect();
            body.extend(more.iter().cloned());
            body.resize(preview_rows, String::new());
            for row in body {
                let used = row.width();
                lines.push(Line::from(vec![
                    Span::styled("\u{2502}", border),
                    Span::raw(" "),
                    Span::styled(row, dim),
                    Span::raw(" ".repeat(text_width.saturating_sub(used))),
                    Span::raw(" "),
                    Span::styled("\u{2502}", border),
                ]));
            }
            lines.push(Line::from(Span::styled(
                format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(box_width.saturating_sub(2))),
                border,
            )));
            lines
        };

        let column = list.iter().map(|(_, used, _)| *used).max().unwrap_or(0);
        let side_by_side = beside && preview.is_some();
        let list_columns = if side_by_side { column } else { inner };
        *self.hits.borrow_mut() = Hits {
            list_top: out.len(),
            rows: list.iter().map(|(_, _, index)| *index).collect(),
            columns: (2, (2 + list_columns).min(u16::MAX as usize) as u16),
            cursor: None,
        };
        // The hovered row takes the tinted background across the list box;
        // a terminal without colour shows the hover as an inverted gutter
        // cell instead.
        let row_spans = |spans: Vec<Span<'static>>, used: usize, index: Option<usize>, fill: usize| {
            let mut row = vec![Span::raw("  ")];
            let hovered = index.is_some() && index == self.hover;
            if hovered && !*NO_COLOR {
                let tint = Style::default().bg(theme.user_bg);
                row.extend(spans.into_iter().map(|span| {
                    let style = span.style.patch(tint);
                    span.style(style)
                }));
                row.push(Span::styled(" ".repeat(fill.saturating_sub(used)), tint));
            } else {
                let mut spans = spans.into_iter();
                if let Some(gutter) = spans.next() {
                    row.push(if hovered {
                        let style = gutter.style.add_modifier(Modifier::REVERSED);
                        gutter.style(style)
                    } else {
                        gutter
                    });
                }
                row.extend(spans);
                pad(&mut row, used + 2, fill + 2);
            }
            row
        };
        if side_by_side {
            let box_width = inner.saturating_sub(column + 2);
            let mut side = preview_box(box_width).into_iter();
            for (spans, used, index) in list {
                let mut row = row_spans(spans, used, index, column);
                row.push(Span::raw("  "));
                if let Some(line) = side.next() {
                    row.extend(line.spans);
                }
                out.push(Line::from(row));
            }
        } else {
            for (spans, used, index) in list {
                let mut row = row_spans(spans, used, index, if index == self.hover { inner } else { used });
                while row.last().is_some_and(|span| span.content.trim().is_empty() && span.style == Style::default()) {
                    row.pop();
                }
                if row.is_empty() {
                    row.push(Span::raw(""));
                }
                out.push(Line::from(row));
            }
            for line in preview_box(inner) {
                let mut row = vec![Span::raw("  ")];
                row.extend(line.spans);
                out.push(Line::from(row));
            }
        }

        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let mut field = vec![Span::raw("  "), Span::styled("\u{2315}", accent), Span::raw(" ")];
        let mut cursor_column = 4;
        if self.query.text.is_empty() {
            field.push(Span::styled("F", reversed));
            field.push(Span::styled("ilter history\u{2026}", dim));
        } else {
            // The text before the cursor scrolls so the cursor cell stays
            // inside the pane.
            let room = inner.saturating_sub(3);
            let mut start = 0;
            let width_of = |from: usize, to: usize| self.query.text[from..to].iter().map(|c| c.width().unwrap_or(0)).sum::<usize>();
            while start < self.query.cursor && width_of(start, self.query.cursor) > room {
                start += 1;
            }
            let mut end = start;
            while end < self.query.text.len() && width_of(start, end + 1) <= room + 1 {
                end += 1;
            }
            let before: String = self.query.text[start..self.query.cursor.max(start)].iter().collect();
            cursor_column += before.width();
            field.push(Span::raw(before));
            let next = bun_width::graphemes::boundary_after(&self.query.string(), self.query.cursor);
            let cell: String = if next > self.query.cursor { self.query.text[self.query.cursor..next].iter().collect() } else { " ".to_string() };
            field.push(Span::styled(cell, reversed));
            if next < end {
                let after: String = self.query.text[next..end].iter().collect();
                field.push(Span::raw(after));
            }
        }
        self.hits.borrow_mut().cursor = Some((out.len(), cursor_column.min(u16::MAX as usize) as u16));
        out.push(Line::from(field));

        // The keys sit one row under the filter (`marginTop: 1`).
        out.push(Line::from(""));
        for row in footer {
            out.push(if row.is_empty() {
                Line::from("")
            } else {
                Line::from(vec![Span::raw("  "), Span::styled(row, dim)])
            });
        }
        out
    }
}

fn subsequence(text: &str, query: &str) -> bool {
    let mut rest = text.chars();
    query.chars().all(|wanted| rest.any(|c| c == wanted))
}

pub(super) struct Inline {
    query: String,
    snapshot: InputState,
    entries: Vec<Entry>,
    next: usize,
    seen: HashSet<String>,
    matched: Option<usize>,
    failed: bool,
}

pub(super) enum Search {
    Picker(Picker),
    Inline(Inline),
}

impl App {
    pub(super) fn open_history_search(&mut self) {
        self.search_hint_at = None;
        if self.fullscreen {
            let project = self.cwd.to_string_lossy().into_owned();
            let picker = Picker::new(&self.input.text, project, self.session_id.clone(), self.vim_enabled);
            self.history_search = Some(Search::Picker(picker));
        } else {
            self.history_search = Some(Search::Inline(Inline {
                query: String::new(),
                snapshot: self.input.clone(),
                entries: read_entries().unwrap_or_default(),
                next: 0,
                seen: HashSet::new(),
                matched: None,
                failed: false,
            }));
        }
    }

    pub(super) fn history_picker_lines(&self, width: usize, rows: usize) -> Option<Vec<Line<'static>>> {
        match &self.history_search {
            Some(Search::Picker(picker)) => Some(picker.lines(width, rows, &self.theme)),
            _ => None,
        }
    }

    pub(super) fn history_picker_wheel(&mut self, down: bool, row: u16) -> bool {
        let (width, rows) = crossterm::terminal::size().map(|(width, rows)| (width as usize, rows as usize)).unwrap_or((80, 24));
        match &mut self.history_search {
            Some(Search::Picker(picker)) if picker.contains(row) => {
                picker.wheel(down, width, rows);
                true
            }
            _ => false,
        }
    }

    pub(super) fn history_picker_cursor(&self) -> Option<(usize, u16)> {
        match &self.history_search {
            Some(Search::Picker(picker)) => picker.hits.borrow().cursor,
            _ => None,
        }
    }

    pub(super) fn set_history_picker_origin(&mut self, y: Option<u16>) {
        if let Some(Search::Picker(picker)) = &mut self.history_search {
            picker.set_origin(y);
        }
    }

    pub(super) fn history_picker_hover(&mut self, column: u16, row: u16) -> bool {
        match &mut self.history_search {
            Some(Search::Picker(picker)) => {
                picker.mouse_moved(column, row);
                true
            }
            _ => false,
        }
    }

    pub(super) fn history_picker_click(&mut self, column: u16, row: u16) -> bool {
        let outcome = match &self.history_search {
            Some(Search::Picker(picker)) => picker.click(column, row),
            _ => return false,
        };
        if let PickerOutcome::Use { display, pasted } = outcome {
            self.use_picked(&display, &pasted);
        }
        true
    }

    fn use_picked(&mut self, display: &str, pasted: &Value) {
        self.history_search = None;
        self.hist_idx = None;
        self.history_draft = None;
        self.recall(display, pasted, None);
    }

    fn recall(&mut self, display: &str, pasted: &Value, cursor: Option<usize>) {
        let mut input = InputState::from_history(display.to_string(), pasted);
        if let Some(cursor) = cursor {
            input.cursor = cursor.min(input.text.chars().count());
            // A match inside a folded paste's label puts the cursor at the
            // label's start: an edit inside it would drop the paste.
            input.snap_paste_cursor();
        }
        self.paste_id = self.paste_id.max(input.pastes.iter().map(|paste| paste.id).max().unwrap_or(0));
        self.replace_prompt_input(input);
    }

    fn match_offset(display: &str, query: &str) -> Option<usize> {
        let mut lower = String::new();
        let mut origin = Vec::new();
        for (index, c) in display.chars().enumerate() {
            for lowered in c.to_lowercase() {
                lower.push(lowered);
                origin.push(index);
            }
        }
        let at = lower.rfind(&query.to_lowercase())?;
        origin.get(lower[..at].chars().count()).copied()
    }

    pub(super) fn history_match_range(&self) -> Option<std::ops::Range<usize>> {
        let Some(Search::Inline(search)) = self.history_search.as_ref() else { return None };
        if search.query.is_empty() || search.failed {
            return None;
        }
        let start = Self::match_offset(&self.input.text, &search.query)?;
        Some(start..start + search.query.chars().count())
    }

    fn inline_scan(&mut self, resume: bool) {
        let Some(Search::Inline(search)) = &mut self.history_search else { return };
        if search.query.is_empty() {
            search.seen.clear();
            search.matched = None;
            search.failed = false;
            search.next = 0;
            let snapshot = search.snapshot.clone();
            self.replace_prompt_input(snapshot);
            return;
        }
        if !resume {
            search.next = 0;
            search.seen.clear();
        }
        let query = search.query.to_lowercase();
        while search.next < search.entries.len() {
            let index = search.next;
            search.next += 1;
            let entry = &search.entries[index];
            if !entry.matches(&query) || !search.seen.insert(entry.key()) {
                continue;
            }
            search.matched = Some(index);
            search.failed = false;
            let cursor = entry.match_offset(&query);
            let (display, pasted) = (entry.display.clone(), entry.pasted.clone());
            self.recall(&display, &pasted, cursor);
            return;
        }
        search.failed = true;
    }

    fn inline_accept(&mut self) {
        let Some(Search::Inline(search)) = self.history_search.take() else { return };
        match search.matched {
            Some(index) => {
                let entry = &search.entries[index];
                let cursor = entry.match_offset(&search.query);
                self.hist_idx = None;
                self.history_draft = None;
                self.recall(&entry.display, &entry.pasted, cursor);
            }
            None => self.replace_prompt_input(search.snapshot),
        }
    }

    fn inline_cancel(&mut self) {
        if let Some(Search::Inline(search)) = self.history_search.take() {
            self.replace_prompt_input(search.snapshot);
        }
    }

    pub(super) async fn history_search_key(&mut self, key: KeyEvent) {
        let before = crate::mods::may_hear("prompt.change").then(|| self.input.text.clone());
        let executes = before.is_some() && matches!(&self.history_search, Some(Search::Inline(_)))
            && crate::keybindings::action(&key, &["HistorySearch"]).as_deref() == Some("historySearch:execute");
        self.history_search_key_run(key).await;
        if let Some(before) = before {
            let origin = if executes { crate::mods::prompt_box::ChangeOrigin::of_write(&self.input.text) } else { crate::mods::prompt_box::ChangeOrigin::History };
            crate::mods::prompt_box::changed(&before, &self.input.text, self.input.cursor, origin);
        }
    }

    async fn history_search_key_run(&mut self, key: KeyEvent) {
        let (width, rows) = crossterm::terminal::size().map(|(width, rows)| (width as usize, rows as usize)).unwrap_or((80, 24));
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let meta = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
        let action = match &self.history_search {
            Some(Search::Inline(_)) => crate::keybindings::action(&key, &["HistorySearch"]),
            _ => None,
        };
        match &mut self.history_search {
            None => {}
            Some(Search::Picker(picker)) => match picker.key(key, width, rows, &mut self.kill_ring) {
                PickerOutcome::Stay => {}
                PickerOutcome::Close => self.history_search = None,
                PickerOutcome::Use { display, pasted } => self.use_picked(&display, &pasted),
            },
            Some(Search::Inline(search)) => match key.code {
                _ if action.as_deref() == Some("historySearch:next") => self.inline_scan(true),
                _ if action.as_deref() == Some("historySearch:cancel") => self.inline_cancel(),
                _ if action.as_deref() == Some("historySearch:accept") => self.inline_accept(),
                _ if action.as_deref() == Some("historySearch:execute") => {
                    let Some(Search::Inline(search)) = self.history_search.take() else { return };
                    let input = if search.query.is_empty() {
                        Some(search.snapshot)
                    } else {
                        search.matched.map(|index| {
                            let entry = &search.entries[index];
                            InputState::from_history(entry.display.clone(), &entry.pasted)
                        })
                    };
                    if let Some(input) = input {
                        self.paste_id = self.paste_id.max(input.pastes.iter().map(|paste| paste.id).max().unwrap_or(0));
                        self.replace_prompt_input(input);
                        self.hist_idx = None;
                        self.history_draft = None;
                        self.submit().await;
                    }
                }
                KeyCode::Backspace | KeyCode::Char('h') if (key.code == KeyCode::Backspace || ctrl) && search.query.is_empty() => {
                    self.inline_cancel();
                }
                KeyCode::Backspace => {
                    search.query.pop();
                    self.inline_scan(false);
                }
                KeyCode::Char('h') if ctrl => {
                    search.query.pop();
                    self.inline_scan(false);
                }
                KeyCode::Char('u') if ctrl => {
                    search.query.clear();
                    self.inline_scan(false);
                }
                KeyCode::Char(c) if !ctrl && !meta => {
                    search.query.push(c);
                    self.inline_scan(false);
                }
                _ => {}
            },
        }
    }

    pub(super) fn history_search_paste(&mut self, text: &str) -> bool {
        match &mut self.history_search {
            None => false,
            Some(Search::Picker(picker)) => {
                picker.paste(text);
                true
            }
            Some(Search::Inline(search)) => {
                let text = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
                if !text.is_empty() {
                    search.query.push_str(&text);
                    self.inline_scan(false);
                }
                true
            }
        }
    }

    pub(super) fn inline_search_status(&self) -> Option<(Vec<Span<'static>>, usize)> {
        let Some(Search::Inline(search)) = &self.history_search else { return None };
        let dim = self.theme.dim_style();
        let label = if search.failed { "no matching prompt:" } else { "search prompts:" };
        let mut spans = vec![
            Span::styled(label, dim),
            Span::raw(" "),
            Span::styled(search.query.clone(), dim),
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
        ];
        let mut width = label.width() + 1 + search.query.width() + 1;
        if self.vim_enabled && search.query.is_empty() {
            const HINT: &str = "esc i / for slash commands";
            spans.push(Span::raw(" "));
            spans.push(Span::styled(HINT, dim));
            width += 1 + HINT.width();
        }
        Some((spans, width))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(display: &str, pasted: Value) -> Entry {
        Entry { display: display.into(), pasted, timestamp: 0, project: String::new(), session: String::new() }
    }

    #[test]
    fn search_reads_inside_collapsed_pasted_text() {
        let pasted = serde_json::json!({
            "1": {"id": 1, "type": "text", "content": "alpha\nNeedle here\ngamma"},
            "2": {"id": 2, "type": "text", "content": "needle inline", "inline": true},
        });
        let found = entry("fix [Pasted text #1 +2 lines] now [Pasted text #2]", pasted);
        assert!(found.matches("needle"));
        assert!(!found.matches("absent"));
        assert_eq!(found.match_offset("needle"), Some("fix [Pasted text #1 +2 lines] now ".chars().count()));
        assert_eq!(found.match_offset("alpha"), Some(4));
        assert_eq!(found.match_offset("fix"), Some(0));
        let inline_only = entry("x [Pasted text #2]", serde_json::json!({"2": {"id": 2, "type": "text", "content": "zeta", "inline": true}}));
        assert!(!inline_only.matches("zeta"));
    }

    fn picker(prompts: &[&str], query: &str) -> Picker {
        let now = chrono::Utc::now().timestamp_millis();
        let entries = prompts
            .iter()
            .rev()
            .enumerate()
            .map(|(age, display)| Entry { timestamp: now - (age as i64 + 1) * 1000, ..entry(display, Value::Null) })
            .collect();
        let mut picker = Picker {
            entries: Ok(entries),
            project: String::new(),
            session: String::new(),
            scope: Scope::Everywhere,
            scans: [None, None, None],
            query: Query::new(query),
            matches: Vec::new(),
            focus: 0,
            window: 0,
            hover: None,
            vim: false,
            origin: None,
            hits: RefCell::new(Hits::default()),
            footer_rows: Cell::new(0),
        };
        picker.refilter();
        picker
    }

    const SEEDED: [&str; 5] = ["alpha one first", "beta two second", "gamma three third", "alpha four fourth", "delta five fifth"];

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn focused(picker: &Picker) -> String {
        picker.item(picker.focus).map(|(_, entry)| entry.display.clone()).unwrap_or_default()
    }

    #[test]
    fn ctrl_r_in_the_picker_steps_to_the_next_older_match() {
        let mut picker = picker(&SEEDED, "alp");
        let mut ring = KillRing::default();
        assert_eq!(focused(&picker), "alpha four fourth");
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(matches!(picker.key(ctrl_r, 110, 42, &mut ring), PickerOutcome::Stay));
        assert_eq!(focused(&picker), "alpha one first");
        picker.key(ctrl_r, 110, 42, &mut ring);
        assert_eq!(focused(&picker), "alpha one first");
        assert_eq!(picker.query.string(), "alp");
    }

    #[test]
    fn picker_draws_a_plain_filter_row_and_the_reference_keys() {
        let theme = Theme::for_name("dark");
        let picker = picker(&SEEDED, "alp");
        let lines = picker.lines(60, 24, &theme);
        let rows = texts(&lines);
        assert_eq!(rows.len(), 21, "{rows:#?}");
        assert_eq!(rows[0], "\u{2500}".repeat(60));
        assert!(lines[0].spans.iter().all(|span| span.style == Style::default()), "the rule is uncoloured");
        assert_eq!(rows[1], "  Search prompts \u{b7} everywhere");
        let title = &lines[1].spans[1];
        assert_eq!((title.style.fg, title.style.add_modifier.contains(Modifier::BOLD)), (None, true));
        assert!(rows[8].ends_with("alpha one first") && rows[8].starts_with("    "));
        assert!(rows[9].starts_with("  \u{276f} ") && rows[9].ends_with("alpha four fourth"));
        assert!(rows[10].starts_with("  \u{256d}") && rows[16].starts_with("  \u{2570}"));
        assert!(rows[11].contains("alpha four fourth"));
        let border = lines[10].spans.iter().find(|span| span.content.contains('\u{256d}')).unwrap();
        assert_eq!((border.style.fg, border.style.add_modifier.contains(Modifier::DIM)), (None, true));
        assert!(lines[16].spans.iter().all(|span| span.style.fg != Some(theme.suggestion)));
        assert_eq!(rows[17], "  \u{2315} alp");
        assert_eq!(picker.hits.borrow().cursor, Some((17, 7)));
        let glyph = lines[17].spans.iter().find(|span| span.content == "\u{2315}").unwrap();
        assert_eq!(glyph.style.fg, Some(theme.suggestion));
        assert_eq!(rows[18], "");
        assert_eq!(rows[19], "  \u{2191}/\u{2193} to navigate \u{b7} ctrl+s to change scope \u{b7} enter to use");
        assert_eq!(rows[20], "  \u{b7} esc to cancel");
        assert!(!rows.iter().skip(17).any(|row| row.contains('\u{256d}') || row.contains('\u{2502}')), "no boxed filter");
    }

    #[test]
    fn picker_without_matches_names_the_query_and_keeps_the_keys_height() {
        let theme = Theme::for_name("dark");
        let mut picker = picker(&SEEDED, "alp");
        picker.lines(60, 24, &theme);
        picker.query = Query::new("zzz");
        picker.refilter();
        let rows = texts(&picker.lines(60, 24, &theme));
        assert_eq!(rows.len(), 14, "{rows:#?}");
        assert_eq!(rows[2], "  No prompts match \"zzz\"");
        assert_eq!(rows[10], "  \u{2315} zzz");
        assert_eq!(rows[12], "  ctrl+s to change scope \u{b7} esc to cancel");
        assert_eq!(rows[13], "");
        assert_eq!(picker.empty_text(), "No prompts match \"zzz\"");
        picker.query = Query::new("");
        picker.entries = Ok(Vec::new());
        picker.scans = [None, None, None];
        picker.refilter();
        assert_eq!(picker.empty_text(), "No prompts yet");
    }

    #[test]
    fn a_full_list_gives_its_top_row_to_the_more_line() {
        let theme = Theme::for_name("dark");
        let prompts: Vec<String> = (1..=12).map(|n| format!("prompt number {n}")).collect();
        let prompts: Vec<&str> = prompts.iter().map(String::as_str).collect();
        let mut picker = picker(&prompts, "");
        let rows = texts(&picker.lines(60, 24, &theme));
        assert_eq!(rows[2], "    \u{2191} 5 more");
        assert!(rows[9].ends_with("prompt number 12"));
        let mut ring = KillRing::default();
        for _ in 0..7 {
            picker.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 60, 24, &mut ring);
        }
        assert_eq!((picker.focus, picker.window), (7, 1));
        let rows = texts(&picker.lines(60, 24, &theme));
        assert_eq!(rows[2], "    \u{2191} 4 more  \u{2193} 1 more");
    }
}
