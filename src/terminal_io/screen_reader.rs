use serde_json::Value;

const TRUSTED: [&str; 3] = ["policySettings", "flagSettings", "userSettings"];

fn trusted_request(sources: &[(String, Value)]) -> bool {
    crate::env_registry::parse_tri(crate::config::launch_env("CLAUDE_AX_SCREEN_READER").as_deref()).is_some()
        || sources.iter().any(|(source, settings)| {
            TRUSTED.contains(&source.as_str())
                && (source != "userSettings" || crate::config::setting_source_enabled(source))
                && (settings.get("axScreenReader").is_some()
                    || crate::env_registry::parse_tri(settings.pointer("/env/CLAUDE_AX_SCREEN_READER").and_then(Value::as_str)).is_some())
        })
}

pub fn banner(source: Option<&str>) -> String {
    match source {
        Some(source) => format!("[Screen Reader Mode: on via {source}]"),
        None => "[Screen Reader Mode: on]".to_string(),
    }
}

pub fn refusal(flag: bool, sources: &[(String, Value)]) -> Option<String> {
    let asked = ["projectSettings", "localSettings"].iter().any(|name| {
        if !crate::config::setting_source_enabled(name) {
            return false;
        }
        let Some((_, settings)) = sources.iter().find(|(source, _)| source == name) else { return false };
        settings.get("axScreenReader") == Some(&Value::Bool(true))
            || settings.get("env").and_then(Value::as_object).is_some_and(|env| {
                env.iter().any(|(key, value)| {
                    key.to_uppercase() == "CLAUDE_AX_SCREEN_READER" && crate::env_registry::parse_bool(value.as_str())
                })
            })
    });
    if !asked || flag || trusted_request(sources) {
        return None;
    }
    let how = "start Claude Code with --ax-screen-reader";
    if !crate::config::setting_source_enabled("userSettings") {
        return Some(format!("Screen reader mode is off: project settings can't turn it on. To turn it on, {how}."));
    }
    let home = crate::platform::home_dir().unwrap_or_default().to_string_lossy().into_owned();
    let path = crate::config::config_dir().join("settings.json").to_string_lossy().replace(['\t', '\n'], " ");
    let shown = match path.strip_prefix(&format!("{home}{}", std::path::MAIN_SEPARATOR)) {
        Some(rest) if !home.is_empty() => format!("~{}{rest}", std::path::MAIN_SEPARATOR),
        _ => path,
    };
    Some(format!(
        "Screen reader mode is off: project settings can't turn it on. To turn it on, {how}, or add \"axScreenReader\": true to your own settings file at {shown} and restart."
    ))
}

static STARTUP: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

pub(crate) fn prepare_startup(source: Option<&str>, flag: bool, sources: &[(String, Value)]) {
    *STARTUP.lock() = match source {
        Some(source) => Some(banner(Some(source))),
        None => refusal(flag, sources),
    };
}

pub(crate) fn announce_startup() {
    if let Some(line) = STARTUP.lock().take() {
        println!("{line}");
        if crate::terminal_setup::screen_reader_on() {
            *ANNOUNCED_AT.lock() = Some(Instant::now());
        }
    }
}

const SEMANTIC_PROMPT: &str = "133";

static TURN_MARKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static MARKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn marks_written() -> usize {
    MARKS.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn prompt_marks(screen_reader: bool, fullscreen: bool, terminal: Option<&str>) -> bool {
    screen_reader && !fullscreen && terminal != Some("WezTerm")
}

pub fn turn_start_mark() -> String {
    super::osc(&[SEMANTIC_PROMPT, "A", "redraw=0"])
}

pub fn turn_done_mark() -> String {
    format!("{}{}", super::osc(&[SEMANTIC_PROMPT, "C"]), super::osc(&[SEMANTIC_PROMPT, "D"]))
}

fn write_mark(mark: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(mark.as_bytes());
    let _ = out.flush();
}

pub fn mark_turn_start(fullscreen: bool) {
    let on = prompt_marks(crate::terminal_setup::screen_reader(), fullscreen, super::terminal().as_deref());
    TURN_MARKED.store(on, std::sync::atomic::Ordering::SeqCst);
    if on {
        MARKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        write_mark(&turn_start_mark());
    }
}

pub fn mark_turn_done(fullscreen: bool) {
    if !TURN_MARKED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if prompt_marks(crate::terminal_setup::screen_reader(), fullscreen, super::terminal().as_deref()) {
        write_mark(&turn_done_mark());
    }
}

use std::time::{Duration, Instant};

const QUEUE_CAP: usize = 16;
const HELD_ROWS: usize = 3;

#[derive(Debug, Default)]
pub struct Queue {
    items: Vec<String>,
    hold: bool,
}

impl Queue {
    fn push(&mut self, text: String, hold: bool) {
        self.items.push(text);
        if hold {
            self.hold = true;
        }
        if self.items.len() > QUEUE_CAP {
            let extra = self.items.len() - QUEUE_CAP;
            self.items.drain(..extra);
        }
    }
}

static QUEUE: parking_lot::Mutex<Queue> = parking_lot::Mutex::new(Queue { items: Vec::new(), hold: false });
static ANNOUNCED_AT: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);
static QUIET_ENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PLAIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RENDERER: parking_lot::Mutex<Option<Renderer>> = parking_lot::Mutex::new(None);

// User input ends startup silence and dismisses the last non-blocking
// announcement even when the key leaves the underlying form unchanged.
pub(crate) fn input_received() {
    QUIET_ENDED.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(renderer) = RENDERER.lock().as_mut() {
        if renderer.hold_until.is_none() {
            renderer.held.clear();
        }
    }
}

pub fn announce(text: impl Into<String>, hold: bool) {
    QUEUE.lock().push(text.into(), hold);
}

pub fn deletion(killed: &str, masked: bool) -> Option<String> {
    if killed.is_empty() {
        return None;
    }
    if masked {
        return Some("deleted".to_string());
    }
    Some(if killed.trim().is_empty() {
        if killed.contains('\n') {
            "new line".to_string()
        } else if killed.contains('\t') {
            "tab".to_string()
        } else {
            "space".to_string()
        }
    } else {
        killed.replace('\n', " ").trim().to_string()
    })
}

fn env_ms(name: &str) -> Option<u64> {
    crate::env_registry::env_int(name).map(|ms| ms as u64)
}

fn prepark() -> Duration {
    Duration::from_millis(env_ms("CLAUDE_AX_PREPARK_MS").unwrap_or(0).min(5000))
}

fn hold_for() -> Duration {
    Duration::from_millis(env_ms("CLAUDE_AX_ANNOUNCEMENT_HOLD_MS").unwrap_or(1000).min(10_000))
}

fn quiet_left(now: Instant) -> Duration {
    if QUIET_ENDED.load(std::sync::atomic::Ordering::Relaxed) {
        return Duration::ZERO;
    }
    let Some(at) = *ANNOUNCED_AT.lock() else { return Duration::ZERO };
    let window = Duration::from_millis(env_ms("CLAUDE_AX_STARTUP_QUIET_MS").unwrap_or(3000).min(600_000));
    let left = (at + window).saturating_duration_since(now);
    if left.is_zero() {
        QUIET_ENDED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    left
}

pub fn plain() -> bool {
    PLAIN.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn pending() -> bool {
    plain() && RENDERER.lock().as_ref().is_some_and(Renderer::waiting)
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub columns: usize,
    pub rows: usize,
    pub rewrite_held: bool,
    pub prepark: Duration,
    pub hold: Duration,
    pub cursor_up_scrolls: bool,
    pub quiet: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    Clean,
    LastRowAnchored,
    Broken,
}

#[derive(Debug)]
pub struct Renderer {
    prev: Vec<String>,
    startup_pending: bool,
    park: (usize, usize),
    park_declared: bool,
    anchor: Anchor,
    rows_below: usize,
    held: Vec<String>,
    pre_parked: bool,
    prepark_until: Option<Instant>,
    hold_until: Option<Instant>,
    scrolled: Vec<String>,
    window: Vec<String>,
}

impl Default for Renderer {
    fn default() -> Self {
        Renderer {
            prev: Vec::new(),
            startup_pending: false,
            park: (0, 0),
            park_declared: false,
            anchor: Anchor::Clean,
            rows_below: 0,
            held: Vec::new(),
            pre_parked: false,
            prepark_until: None,
            hold_until: None,
            scrolled: Vec::new(),
            window: Vec::new(),
        }
    }
}

fn cells(text: &str) -> usize {
    bun_width::width(text)
}

fn column(column: usize) -> String {
    format!("\x1b[{column}G")
}

fn rows_by(by: i64) -> String {
    match by {
        0 => String::new(),
        by if by < 0 => format!("\x1b[{}A", -by),
        by => format!("\x1b[{by}B"),
    }
}

fn erase_rows(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = String::new();
    for index in 0..count {
        out.push_str("\x1b[2K");
        if index + 1 < count {
            out.push_str("\x1b[1A");
        }
    }
    out.push_str("\x1b[G");
    out
}

fn grapheme_boundary(text: &str, at: usize) -> bool {
    if at == 0 || at >= text.len() {
        return true;
    }
    let mut index = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        if index == at {
            return true;
        }
        if index > at {
            return false;
        }
        index += grapheme.len();
    }
    index == at
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for word in text.split(' ') {
        let word_width = cells(word);
        if used > 0 && used + 1 + word_width > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        } else if used > 0 {
            row.push(' ');
            used += 1;
        }
        if word_width <= width {
            row.push_str(word);
            used += word_width;
            continue;
        }
        for grapheme in bun_width::graphemes::graphemes(word) {
            let size = cells(grapheme);
            if used > 0 && used + size > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push_str(grapheme);
            used += size;
        }
    }
    rows.push(row);
    rows
}

fn sanitize(text: &str) -> String {
    text.chars().filter(|ch| *ch == '\n' || !ch.is_control()).collect()
}

impl Renderer {
    fn waiting(&self) -> bool {
        self.startup_pending || self.prepark_until.is_some() || self.hold_until.is_some()
    }

    pub fn document(&mut self, window: Vec<String>) -> (Vec<String>, usize) {
        let common = |a: &[String], b: &[String]| a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let mut best = (0, common(&self.window, &window));
        for shift in 1..self.window.len() {
            let shared = common(&self.window[shift..], &window);
            if shared > best.1 {
                best = (shift, shared);
            }
        }
        self.scrolled.extend(self.window.drain(..best.0));
        self.window = window;
        let mut rows = self.scrolled.clone();
        rows.extend(self.window.iter().cloned());
        (rows, self.scrolled.len())
    }

    pub fn render(&mut self, mut rows: Vec<String>, caret: Option<(usize, usize)>, settings: &Settings, now: Instant, queue: &mut Queue) -> (String, bool) {
        self.startup_pending = !settings.quiet.is_zero();
        if self.startup_pending {
            return (String::new(), true);
        }
        if let Some(until) = self.prepark_until {
            if now < until {
                return (String::new(), true);
            }
            self.prepark_until = None;
        }
        if let Some(until) = self.hold_until {
            if now < until {
                return (String::new(), true);
            }
            self.hold_until = None;
        }
        let width = settings.columns.max(1);
        let screen = settings.rows.max(1);
        let fresh: Vec<String> = std::mem::take(&mut queue.items).iter().map(|text| sanitize(text)).filter(|text| !text.is_empty()).collect();
        if !fresh.is_empty() {
            self.held = fresh.clone();
        }
        let base = rows.len();
        let mut first_announced: Option<usize> = None;
        for text in &self.held {
            for line in text.split('\n') {
                if first_announced.is_none() && !fresh.is_empty() {
                    first_announced = Some(rows.len());
                }
                if line.is_empty() {
                    rows.push(String::new());
                } else {
                    rows.extend(wrap(line, width).into_iter().map(|row| row.trim_end().to_string()));
                }
            }
        }
        let hold = if std::mem::take(&mut queue.hold) { settings.hold } else { Duration::ZERO };
        let prev = std::mem::take(&mut self.prev);
        let extra = rows.len() - base;
        let too_many = extra > HELD_ROWS.min(screen / 4);
        if too_many {
            self.held.clear();
        }
        let changed_under = prev.len() != rows.len() || rows[..base].iter().enumerate().any(|(index, row)| prev.get(index) != Some(row));
        if fresh.is_empty() && extra > 0 && (too_many || (!settings.rewrite_held && changed_under)) {
            self.held.clear();
            rows.truncate(base);
        }
        let last = rows.len().saturating_sub(1);
        let target = caret.unwrap_or((last, rows.get(last).map_or(0, |row| cells(row))));
        let mut first = prev.iter().zip(&rows).take_while(|(a, b)| a == b).count();
        if let Some(at) = first_announced {
            first = first.min(at);
        }
        let same = first == prev.len() && first == rows.len();
        let park = self.park;
        if same && target == park {
            let mut out = String::new();
            if self.pre_parked {
                self.pre_parked = false;
                out = column(target.1 + 1);
            }
            self.park_declared = caret.is_some();
            self.prev = prev;
            return (out, false);
        }
        let window_top = prev.len() as i64 - screen as i64;
        let anchored = self.anchor == Anchor::Clean
            || (self.anchor == Anchor::LastRowAnchored && first + 1 == prev.len() && park.0 == first && target.0 == first);
        let in_place = !same
            && first_announced.is_none()
            && !self.pre_parked
            && anchored
            && prev.len() == rows.len()
            && first as i64 >= window_top
            && park.0 as i64 >= window_top;
        if in_place {
            let (old, new) = (&prev[first], &rows[first]);
            let rest_same = (first + 1..prev.len()).all(|index| prev[index] == rows[index]);
            if new.starts_with(old.as_str()) && !new.contains('\t') {
                let added = if rest_same { &new[old.len()..] } else { "" };
                let from = if added.is_empty() { 0 } else { cells(old) };
                if !added.is_empty()
                    && added.chars().next().is_some_and(|ch| cells(ch.encode_utf8(&mut [0; 4])) > 0)
                    && from + cells(added) == cells(new)
                    && grapheme_boundary(new, old.len())
                {
                    let mut out = String::new();
                    if first != park.0 {
                        out.push_str(&rows_by(first as i64 - park.0 as i64));
                    }
                    out.push_str(&column(from + 1));
                    out.push_str(added);
                    out.push_str(&column(target.1 + 1));
                    if target.0 != first {
                        out.push_str(&rows_by(target.0 as i64 - first as i64));
                    }
                    self.prev = rows;
                    self.park = target;
                    self.park_declared = caret.is_some();
                    return (out, false);
                }
            }
            // A row that only lost its end: erase from where it now ends.
            if old.starts_with(new.as_str()) && !old.contains('\t') {
                let removed = if rest_same { &old[new.len()..] } else { "" };
                let from = if removed.is_empty() { 0 } else { cells(new) };
                let words = !removed.chars().any(char::is_whitespace) || removed.chars().all(char::is_whitespace);
                if !removed.is_empty()
                    && removed.chars().next().is_some_and(|ch| cells(ch.encode_utf8(&mut [0; 4])) > 0)
                    && from + cells(removed) == cells(old)
                    && grapheme_boundary(old, new.len())
                    && words
                    && caret.is_some()
                    && self.park_declared
                    && park.0 == first
                    && park.1 == cells(old)
                {
                    let mut out = column(from + 1);
                    out.push_str("\x1b[K");
                    out.push_str(&column(target.1 + 1));
                    if target.0 != first {
                        out.push_str(&rows_by(target.0 as i64 - first as i64));
                    }
                    self.prev = rows;
                    self.park = target;
                    self.park_declared = caret.is_some();
                    return (out, false);
                }
            }
        }
        if !same && first < rows.len() && first_announced.is_none() && !self.pre_parked && !settings.prepark.is_zero() {
            self.pre_parked = true;
            self.prepark_until = Some(now + settings.prepark);
            self.prev = prev;
            return ("\x1b[G".to_string(), true);
        }
        let last_prev = prev.len().saturating_sub(1) as i64;
        let below = self.rows_below as i64;
        let at_row = if below > 0 { (park.0 as i64).max(prev.len() as i64 - screen as i64 + below) } else { park.0 as i64 };
        let mut out = if at_row != last_prev { rows_by(last_prev - at_row) } else { String::new() };
        // Blank rows above the window that only moved up do not make the
        // rows under them count as changed.
        let mut first = first as i64;
        if window_top > first && window_top < rows.len() as i64 {
            let (mut old, mut new) = (first as usize, first as usize);
            let top = window_top as usize;
            while new < top {
                if rows[new].is_empty() {
                    new += 1;
                    continue;
                }
                while old < top && prev[old].is_empty() {
                    old += 1;
                }
                if old == top || prev[old] != rows[new] {
                    break;
                }
                old += 1;
                new += 1;
            }
            if new == top {
                first = window_top;
            }
        }
        let first = first as usize;
        let emptied = first == rows.len() && first > 0;
        let above = window_top > first as i64 || (emptied && window_top == first as i64);
        let erased = (prev.len() - first.min(prev.len())).min(screen);
        let text = rows[first.min(rows.len())..].join("\r\n");
        let bottom = screen as i64 - 1;
        let mut lowest = bottom - below;
        let top_erased = (lowest - erased as i64 + 1).max(0);
        if same {
        } else if first == prev.len() {
            out.push_str(&if first > 0 { format!("\r\n{text}") } else { text });
            lowest = bottom.min(lowest + (rows.len() - first) as i64);
        } else if first == rows.len() {
            let up = first > 0 && !above;
            out.push_str(&erase_rows(erased));
            if up {
                out.push_str(&rows_by(-1));
            }
            lowest = if up { (top_erased - 1).max(0) } else { top_erased };
        } else {
            out.push_str(&erase_rows(erased));
            out.push_str(&text);
            lowest = bottom.min(top_erased + (rows.len() - first) as i64 - 1);
        }
        self.rows_below = if settings.cursor_up_scrolls { 0 } else { (bottom - lowest).max(0) as usize };
        let below = self.rows_below as i64;
        let cursor_row = if below > 0 { (target.0 as i64).max(rows.len() as i64 - screen as i64 + below) } else { target.0 as i64 };
        out.push_str(&column(target.1 + 1));
        if cursor_row != last as i64 {
            out.push_str(&rows_by(cursor_row - last as i64));
        }
        if first_announced.is_some() && !hold.is_zero() {
            self.hold_until = Some(now + hold);
        }
        let ends_on_last = target.0 == rows.len().saturating_sub(1);
        if !same {
            let written = rows.len() - first.min(rows.len());
            let shrank = rows.len() < prev.len();
            let fits = prev.len() <= screen;
            self.anchor = if above && written < screen {
                Anchor::Broken
            } else if written >= rows.len().min(screen) {
                Anchor::Clean
            } else if written > 0 {
                match self.anchor {
                    Anchor::Broken => if ends_on_last { Anchor::LastRowAnchored } else { Anchor::Broken },
                    Anchor::LastRowAnchored => if ends_on_last { Anchor::LastRowAnchored } else { Anchor::Broken },
                    Anchor::Clean if shrank && !fits => if ends_on_last { Anchor::LastRowAnchored } else { Anchor::Broken },
                    Anchor::Clean => Anchor::Clean,
                }
            } else if self.anchor == Anchor::LastRowAnchored {
                Anchor::Broken
            } else if shrank && self.anchor == Anchor::Clean && !fits {
                if ends_on_last { Anchor::LastRowAnchored } else { Anchor::Broken }
            } else {
                self.anchor
            };
        } else if self.anchor == Anchor::LastRowAnchored && (park.0 != prev.len().saturating_sub(1) || target.0 != last) {
            self.anchor = Anchor::Broken;
        }
        self.prev = rows;
        self.park = target;
        self.park_declared = caret.is_some();
        self.pre_parked = false;
        (out, false)
    }
}

const LABEL_TAG: u8 = 0xC3;
const LABEL_CAP: usize = 4096;
static LABELS: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

pub const CLAUDE: &str = "claude:";
pub const YOU: &str = "you:";
pub const ERROR: &str = "error:";
pub const HIDDEN: &str = "";
pub const SELECTED: &str = "(selected)";

pub fn tool_spoken(error: bool) -> ratatui::style::Style {
    spoken(if error { "tool error:" } else { "tool:" })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Success,
    Error,
    Warning,
    Info,
    Pending,
    Loading,
    Running,
    Working,
}

impl Status {
    pub fn of_icon(icon: &str) -> Option<Status> {
        Some(match icon {
            "\u{2714}" => Status::Success,
            "\u{2718}" => Status::Error,
            "\u{26a0}" => Status::Warning,
            "\u{2139}" => Status::Info,
            "\u{25ef}" => Status::Pending,
            "\u{2026}" => Status::Loading,
            "\u{23fa}" | "\u{25cf}" => Status::Running,
            "\u{2022}" => Status::Working,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Status::Success => "done:",
            Status::Error => "failed:",
            Status::Warning => "warning:",
            Status::Info => "note:",
            Status::Pending => "pending:",
            Status::Loading => "loading:",
            Status::Running => "running:",
            Status::Working => "working:",
        }
    }
}

pub fn selected(text: &str) -> ratatui::style::Style {
    if !tagging() {
        return ratatui::style::Style::default();
    }
    spoken(&format!("{} {SELECTED}", text.trim()))
}

pub fn more(count: usize, below: bool) -> String {
    format!("{count} more {}", if below { "below" } else { "above" })
}

pub fn spoken(label: &str) -> ratatui::style::Style {
    let style = ratatui::style::Style::default();
    if !tagging() {
        return style;
    }
    match intern(label) {
        Some(id) => style.underline_color(ratatui::style::Color::Rgb(LABEL_TAG, (id >> 8) as u8, id as u8)),
        None => style,
    }
}

fn intern(label: &str) -> Option<usize> {
    let mut labels = LABELS.lock();
    if let Some(id) = labels.iter().position(|known| known == label) {
        return Some(id);
    }
    (labels.len() < LABEL_CAP).then(|| {
        labels.push(label.to_string());
        labels.len() - 1
    })
}

fn tagging() -> bool {
    #[cfg(test)]
    if TAGGING.with(std::cell::Cell::get) {
        return true;
    }
    crate::terminal_setup::screen_reader_on()
}

#[cfg(test)]
thread_local! {
    static TAGGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub fn tag_labels(on: bool) {
    TAGGING.with(|tagging| tagging.set(on));
}

pub fn said(style: ratatui::style::Style) -> Option<String> {
    let ratatui::style::Color::Rgb(LABEL_TAG, high, low) = style.underline_color? else { return None };
    LABELS.lock().get((usize::from(high) << 8) | usize::from(low)).cloned()
}

fn label_of<'a>(cell: &ratatui::buffer::Cell, labels: &'a [String]) -> Option<(usize, &'a str)> {
    let ratatui::style::Color::Rgb(LABEL_TAG, high, low) = cell.underline_color else { return None };
    let id = (usize::from(high) << 8) | usize::from(low);
    labels.get(id).map(|label| (id, label.as_str()))
}

#[cfg(test)]
pub fn window_rows(buffer: &ratatui::buffer::Buffer) -> Vec<String> {
    spoken_rows(buffer, &mut None)
}

fn spoken_rows(buffer: &ratatui::buffer::Buffer, caret: &mut Option<(usize, usize)>) -> Vec<String> {
    let labels = LABELS.lock();
    let area = buffer.area;
    let mut rows = Vec::with_capacity(area.height as usize);
    for y in area.top()..area.bottom() {
        let mut row = String::new();
        let mut x = area.left();
        // The label run under way: its id, whether it is hidden, and whether
        // its last cell was blank.
        let mut run: Option<(usize, bool, bool)> = None;
        let mut swallow = false;
        while x < area.right() {
            let cell = &buffer[(x, y)];
            let symbol = cell.symbol();
            let blank = symbol.trim().is_empty();
            x += (cells(symbol).max(1)) as u16;
            match label_of(cell, &labels) {
                Some((id, label)) => {
                    if matches!(&run, Some((known, _, _)) if *known == id) {
                        if let Some((_, _, last_blank)) = &mut run {
                            *last_blank = blank;
                        }
                    } else {
                        end_run(&mut row, run.take(), &mut swallow);
                        swallow = false;
                        row.push_str(label);
                        run = Some((id, label.is_empty(), blank));
                    }
                }
                None => {
                    end_run(&mut row, run.take(), &mut swallow);
                    if swallow && blank {
                        continue;
                    }
                    swallow = false;
                    row.push_str(symbol);
                }
            }
        }
        end_run(&mut row, run.take(), &mut swallow);
        row.truncate(row.trim_end().len());
        // Spoken prefixes can be wider than the icons they replace. Count
        // their extra physical rows before parking at the prompt.
        if cells(&row) > usize::from(area.width) {
            let lines = wrap(&row, usize::from(area.width));
            if let Some((y, _)) = caret {
                if *y > rows.len() {
                    *y += lines.len() - 1;
                }
            }
            rows.extend(lines);
        } else {
            rows.push(row);
        }
    }
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows
}

fn end_run(row: &mut String, run: Option<(usize, bool, bool)>, swallow: &mut bool) {
    let Some((_, hidden, last_blank)) = run else { return };
    if hidden {
        *swallow = true;
    } else if last_blank {
        row.push(' ');
    }
}

pub fn frame(buffer: &ratatui::buffer::Buffer, caret: Option<(u16, u16)>, document: Option<Vec<String>>) {
    use std::io::Write;
    let now = Instant::now();
    let mut renderer = RENDERER.lock();
    let renderer = renderer.get_or_insert_with(Renderer::default);
    let mut caret = caret.map(|(x, y)| (usize::from(y), usize::from(x)));
    let window = document.unwrap_or_else(|| spoken_rows(buffer, &mut caret));
    let (mut rows, top) = renderer.document(window);
    let caret = caret.map(|(y, x)| (top + y, x));
    if let Some((row, _)) = caret {
        while rows.len() <= row {
            rows.push(String::new());
        }
    }
    let settings = Settings {
        columns: usize::from(buffer.area.width),
        rows: usize::from(buffer.area.height),
        rewrite_held: crate::env_registry::env_tri("CLAUDE_AX_REWRITE_HELD_ANNOUNCEMENT").unwrap_or(false),
        prepark: prepark(),
        hold: hold_for(),
        cursor_up_scrolls: crate::runtime_env::var_os("WT_SESSION").is_some_and(|value| !value.is_empty()),
        quiet: quiet_left(now),
    };
    let (out, _) = renderer.render(rows, caret, &settings, now, &mut QUEUE.lock());
    // The first plain frame shows the terminal's own cursor, which the
    // styled writer may have hidden (`nativeCursorEnabled`).
    let first = !PLAIN.swap(true, std::sync::atomic::Ordering::Relaxed);
    let out = if first { format!("\x1b[?25h{out}") } else { out };
    if !out.is_empty() {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_banner_names_its_source() {
        assert_eq!(super::banner(Some("flag")), "[Screen Reader Mode: on via flag]");
        assert_eq!(super::banner(None), "[Screen Reader Mode: on]");
    }

    #[test]
    fn prompt_marks_are_semantic_prompt_sequences_in_screen_reader_mode_only() {
        assert!(super::prompt_marks(true, false, Some("iTerm.app")));
        assert!(super::prompt_marks(true, false, None));
        assert!(!super::prompt_marks(false, false, Some("iTerm.app")));
        assert!(!super::prompt_marks(true, true, Some("iTerm.app")));
        assert!(!super::prompt_marks(true, false, Some("WezTerm")));
        if super::super::terminal().as_deref() != Some("kitty") {
            assert_eq!(super::turn_start_mark(), "\x1b]133;A;redraw=0\x07");
            assert_eq!(super::turn_done_mark(), "\x1b]133;C\x07\x1b]133;D\x07");
        }
    }

    fn settings() -> super::Settings {
        super::Settings {
            columns: 20,
            rows: 10,
            rewrite_held: false,
            prepark: std::time::Duration::ZERO,
            hold: std::time::Duration::from_millis(1000),
            cursor_up_scrolls: false,
            quiet: std::time::Duration::ZERO,
        }
    }

    fn rows(text: &[&str]) -> Vec<String> {
        text.iter().map(|row| row.to_string()).collect()
    }

    #[test]
    fn startup_stays_pending_until_the_first_frame_is_drawn() {
        let mut renderer = super::Renderer::default();
        let mut queue = super::Queue::default();
        let mut settings = settings();
        let now = std::time::Instant::now();
        settings.quiet = std::time::Duration::from_millis(1);
        assert!(renderer.render(rows(&["$"]), Some((0, 1)), &settings, now, &mut queue).0.is_empty());
        assert!(renderer.waiting());
        settings.quiet = std::time::Duration::ZERO;
        let (out, _) = renderer.render(rows(&["$"]), Some((0, 1)), &settings, now, &mut queue);
        assert!(out.contains('$'));
        assert!(!renderer.waiting());
    }

    #[test]
    fn deleted_text_is_said_as_its_words_or_what_kind_of_blank_it_was() {
        use super::deletion;
        assert_eq!(deletion("hello world\n", false).as_deref(), Some("hello world"));
        assert_eq!(deletion("two\nlines", false).as_deref(), Some("two lines"));
        assert_eq!(deletion("  ", false).as_deref(), Some("space"));
        assert_eq!(deletion(" \n", false).as_deref(), Some("new line"));
        assert_eq!(deletion("\t", false).as_deref(), Some("tab"));
        assert_eq!(deletion("secret", true).as_deref(), Some("deleted"));
        assert_eq!(deletion("", false), None);
    }

    #[test]
    fn the_plain_renderer_writes_only_what_changed_and_parks_at_the_caret() {
        let mut renderer = super::Renderer::default();
        let mut queue = super::Queue::default();
        let now = std::time::Instant::now();
        let s = settings();
        let (out, held) = renderer.render(rows(&["a", "> "]), Some((1, 2)), &s, now, &mut queue);
        assert_eq!((out.as_str(), held), ("a\r\n> \x1b[3G", false), "the first frame is written whole");
        let (out, _) = renderer.render(rows(&["a", "> x"]), Some((1, 3)), &s, now, &mut queue);
        assert_eq!(out, "\x1b[3Gx\x1b[4G", "a typed character is written in place, without parking first");
        let (out, _) = renderer.render(rows(&["a", "> "]), Some((1, 2)), &s, now, &mut queue);
        assert_eq!(out, "\x1b[3G\x1b[K\x1b[3G", "a deleted end is erased in place");
        let (out, _) = renderer.render(rows(&["a", "> "]), Some((1, 2)), &s, now, &mut queue);
        assert_eq!(out, "", "nothing changed, nothing written");
    }

    #[test]
    fn an_announcement_is_a_row_under_the_frame_until_the_frame_changes() {
        let mut renderer = super::Renderer::default();
        let mut queue = super::Queue::default();
        let now = std::time::Instant::now();
        let s = settings();
        renderer.render(rows(&["a", "> "]), Some((1, 2)), &s, now, &mut queue);
        queue.push("[plan mode on]".to_string(), false);
        let (out, _) = renderer.render(rows(&["a", "> "]), Some((1, 2)), &s, now, &mut queue);
        assert_eq!(out, "\r\n[plan mode on]\x1b[3G\x1b[1A");
        let (out, _) = renderer.render(rows(&["a", "> y"]), Some((1, 3)), &s, now, &mut queue);
        assert_eq!(out, "\x1b[1B\x1b[2K\x1b[1A\x1b[2K\x1b[G> y\x1b[4G", "the next change takes the announcement's row back");
    }

    #[test]
    fn a_held_announcement_holds_the_next_frames_and_prepark_waits_at_the_row_start() {
        let mut renderer = super::Renderer::default();
        let mut queue = super::Queue::default();
        let now = std::time::Instant::now();
        let s = settings();
        renderer.render(rows(&["a"]), Some((0, 1)), &s, now, &mut queue);
        queue.push("[accept edits on]".to_string(), true);
        let (out, held) = renderer.render(rows(&["a"]), Some((0, 1)), &s, now, &mut queue);
        assert!(!held && out.contains("[accept edits on]"));
        let (out, held) = renderer.render(rows(&["b"]), Some((0, 1)), &s, now + std::time::Duration::from_millis(500), &mut queue);
        assert_eq!((out.as_str(), held), ("", true), "held for CLAUDE_AX_ANNOUNCEMENT_HOLD_MS");
        let (_, held) = renderer.render(rows(&["b"]), Some((0, 1)), &s, now + std::time::Duration::from_millis(1000), &mut queue);
        assert!(!held);
        let parked = super::Settings { prepark: std::time::Duration::from_millis(50), ..s };
        let (out, held) = renderer.render(rows(&["c"]), Some((0, 1)), &parked, now + std::time::Duration::from_millis(2000), &mut queue);
        assert_eq!((out.as_str(), held), ("\x1b[G", true), "CLAUDE_AX_PREPARK_MS parks at the row's start first");
        let (out, held) = renderer.render(rows(&["c"]), Some((0, 1)), &parked, now + std::time::Duration::from_millis(2100), &mut queue);
        assert!(!held && out.ends_with("c\x1b[2G"), "{out:?}");
    }

    #[test]
    fn rows_that_scroll_off_the_window_stay_in_the_document() {
        let mut renderer = super::Renderer::default();
        assert_eq!(renderer.document(rows(&["a", "b", "c"])), (rows(&["a", "b", "c"]), 0));
        assert_eq!(renderer.document(rows(&["b", "c", "d"])), (rows(&["a", "b", "c", "d"]), 1));
        assert_eq!(renderer.document(rows(&["b", "c", "e"])), (rows(&["a", "b", "c", "e"]), 1));
    }

    #[test]
    fn spoken_error_prefixes_wrap_without_losing_the_prompt_position() {
        use ratatui::style::Style;
        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 12, 3));
        super::tag_labels(true);
        buffer.set_string(0, 0, "*", super::spoken(super::ERROR));
        buffer.set_string(2, 0, "bad input", Style::default());
        buffer.set_string(0, 1, "*", super::tool_spoken(true));
        buffer.set_string(2, 1, "文件", Style::default());
        buffer.set_string(0, 2, "$", Style::default());
        super::tag_labels(false);
        let mut caret = Some((2, 1));
        assert_eq!(super::spoken_rows(&buffer, &mut caret), rows(&["error: bad", "input", "tool error:", "文件", "$"]));
        assert_eq!(caret, Some((4, 1)));
        assert_eq!(super::wrap("文件", 1), rows(&["文", "件"]));
    }

    #[test]
    fn a_glyph_with_a_spoken_label_is_said_as_the_label() {
        use ratatui::style::{Color, Style};
        let tag = |label: &str| {
            let id = super::intern(label).expect("room for the label");
            Style::default().underline_color(Color::Rgb(super::LABEL_TAG, (id >> 8) as u8, id as u8))
        };
        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 24, 4));
        buffer.set_string(0, 0, "*", tag(super::CLAUDE));
        buffer.set_string(2, 0, "Hello", Style::default());
        buffer.set_string(0, 1, "> ", tag(super::YOU));
        buffer.set_string(2, 1, "hi", Style::default());
        buffer.set_string(0, 2, ">", tag(super::HIDDEN));
        buffer.set_string(2, 2, "Yes", Style::default());
        buffer.set_string(1, 3, "v 3 more", tag(&super::more(3, true)));
        assert_eq!(super::window_rows(&buffer), rows(&["claude: Hello", "you: hi", "Yes", " 3 more below"]));
        assert_eq!(super::Status::of_icon("\u{2714}").map(super::Status::label), Some("done:"));
        assert_eq!(super::Status::of_icon("\u{25ef}").map(super::Status::label), Some("pending:"));
    }
}
