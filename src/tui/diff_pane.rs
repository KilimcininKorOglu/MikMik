use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::KeyEvent;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use serde_json::{json, Value};

use super::markdown::{ContextPalette, Theme};
use super::notifications::{Notification, Priority};
use super::{App, UiItem};
use crate::diff_panel::{self as git, Bodies, Body, DiffData, DiffSource, FileStat, Hunk, Mode, Outcome};
use crate::keybindings as kb;

const PLUGIN_NAME: &str = "cc-plugin-diff";
const STORE_ID: &str = "cc-plugin-diff@builtin";
const PANE_ID: &str = "diff";
const OPEN_KEY: &str = "open";
const AUTO_OPEN_MIN_COLUMNS: u16 = 144;
const MIN_COLUMNS: u16 = 110;
const RIGHT_PADDING: usize = 1;
const PATH_FLOOR: usize = 8;
const PATH_RESERVE: usize = 12;
const DIALOG_PATH_FLOOR: usize = 20;
const DIALOG_PATH_RESERVE: usize = 23;
const DIALOG_ROWS: usize = 5;
const GUTTER_EXTRA: usize = 3;
const LIST_ROWS: usize = 8;
const EARLIER_DIFFS: usize = 20;
const OVERSCAN: usize = 8;
const SCROLL_STEP: usize = 3;
const ASK_BUDGET: usize = 32_000;
const POLL: Duration = Duration::from_millis(2000);
const REFRESH: Duration = Duration::from_millis(150);
const SLOW_MISS: Duration = Duration::from_millis(5000);

fn rest_after(took: Duration, misses: u32) -> Option<Duration> {
    let own = took.min(Duration::from_millis(30_000));
    let backoff = match misses {
        0 => Duration::ZERO,
        n => Duration::from_millis(10_000u64.saturating_mul(1 << (n - 1).min(16))).min(Duration::from_millis(60_000)),
    };
    Some(own.max(backoff)).filter(|rest| *rest > REFRESH)
}
const BAR_MAX: usize = 20;
const BAR_RESERVE: usize = 12;
const BODY_CHARS: usize = 80_000;
const BODY_NODES: usize = 1500;
const HUNK_CHARS: usize = 10_000;
const FILE_FRAME_NODES: usize = 16;
const FOOT_ROWS: usize = 3;
const TAB_WIDTH: usize = 4;
const DOCK_MAX_SHARE: f64 = 0.45;
const DOCK_DEFAULT_MAX: u16 = 90;
const DOCK_DEFAULT_TRANSCRIPT: u16 = 70;
const DOCK_TRANSCRIPT_MIN_COLUMNS: u16 = 60;
const DOCK_MIN_COLUMNS: u16 = 24;
const DOCK_KEY_COLUMNS: u16 = 4;
const INLINE_MIN_ROWS: u16 = 5;
const INLINE_KEY_ROWS: u16 = 1;
const CLOSE_MARK: &str = "\u{2715}";
const SELECTED_MARK: &str = "\u{276f}";
const ASKED_KEEP: usize = 64;

const OUTSIDE_REPOSITORY: &str =
    "The diff panel shows git changes \u{2014} the current directory isn't in a git repository";
const GIT_DID_NOT_ANSWER: &str = "The diff panel couldn't read git state \u{2014} git didn't answer; run /diff again";
const TOO_NARROW: &str = "Resize your terminal to at least 110 columns to show the diff panel";
const DIALOG_DISMISSED: &str = "Diff dialog dismissed";
const PANEL_HIDDEN: &str = "Diff panel hidden";
const PANEL_SHOWN: &str = "Diff panel shown";
const MORE_BELOW: &str = "more below (opt+\u{2193} to scroll)";
const CLOSE_HINT: &str = "/diff to close";
const ASK_CUT_NOTE: &str = "(The rest of this diff was cut: it did not fit in the prompt.)";
const TRUNCATED_FOOTER: &str = "\u{2026} diff truncated (exceeded 400 line limit)";

const EDITING_TOOLS: [&str; 3] = ["Edit", "Write", "NotebookEdit"];
const SHELL_TOOLS: [&str; 2] = ["Bash", "PowerShell"];

#[derive(Clone, Debug, PartialEq)]
enum View {
    Current,
    Turn(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Placement {
    Dock,
    Inline,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DialogView {
    List,
    Detail,
}

#[derive(Clone, Copy, Debug, Default)]
struct Place {
    top: usize,
    list_start: usize,
    columns: usize,
    rows: usize,
}

#[derive(Clone, Debug)]
struct TurnFile {
    path: String,
    hunks: Vec<Hunk>,
    added: u64,
    removed: u64,
    is_truncated: bool,
}

#[derive(Clone, Debug)]
struct Turn {
    index: usize,
    preview: String,
    files: Vec<TurnFile>,
}

struct Model {
    is_loading: bool,
    has_settled: bool,
    is_outside_repository: bool,
    data: Option<DiffData>,
    requested_mode: Mode,
    selected_path: Option<String>,
    is_noise_shown: bool,
    is_pre_session_shown: bool,
    source: View,
    turns: Vec<Turn>,
    bodies: Bodies,
    todos: (usize, usize),
    armed_path: Option<String>,
    placement: Placement,
    is_fullscreen: Option<bool>,
    dialog_view: DialogView,
    place: Place,
    denied: HashSet<String>,
    denied_read: Option<u64>,
}

impl Default for Model {
    fn default() -> Model {
        Model {
            is_loading: false,
            has_settled: false,
            is_outside_repository: false,
            data: None,
            requested_mode: Mode::Session,
            selected_path: None,
            is_noise_shown: false,
            is_pre_session_shown: false,
            source: View::Current,
            turns: Vec::new(),
            bodies: HashMap::new(),
            todos: (0, 0),
            armed_path: None,
            placement: Placement::Dock,
            is_fullscreen: None,
            dialog_view: DialogView::List,
            place: Place::default(),
            denied: HashSet::new(),
            denied_read: None,
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    path: String,
    display_path: String,
    added: u64,
    removed: u64,
    is_untracked: bool,
    is_binary: bool,
    body: Option<Option<Body>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Target {
    File(String),
    ListUp,
    ListDown,
    Noise,
    PreSession,
    Base,
    Ask(String),
    Source,
}

#[derive(Clone, Debug, PartialEq)]
enum Focus {
    Element(Target),
    Mark,
}

#[derive(Default)]
struct Row {
    spans: Vec<Span<'static>>,
    hits: Vec<(usize, usize, Target)>,
}

impl Row {
    fn of(spans: Vec<Span<'static>>) -> Row {
        Row { spans, hits: Vec::new() }
    }

    fn width(&self) -> usize {
        self.spans.iter().map(|span| span.content.as_ref().width()).sum()
    }

    fn push(&mut self, span: Span<'static>) {
        self.spans.push(span);
    }

    fn push_button(&mut self, spans: Vec<Span<'static>>, target: Target) {
        let start = self.width();
        self.spans.extend(spans);
        let end = self.width();
        self.hits.push((start, end, target));
    }
}

struct Painted {
    placement: Placement,
    pane: Rect,
    body: Rect,
    close: (u16, u16),
    hits: Vec<(usize, usize, usize, Target)>,
    focusables: Vec<Target>,
    content_rows: usize,
}

enum Done {
    Diff { epoch: u64, outcome: Outcome, took: Duration },
    Hunks { key: String, bodies: Bodies },
    HeadKey { toplevel: String, key: String },
}

#[derive(Clone, PartialEq)]
struct Ask {
    path: String,
    text: String,
}

pub(super) struct DiffPane {
    model: Model,
    source: Option<Arc<DiffSource>>,
    resolved_outside: bool,
    epoch: u64,
    is_open: bool,
    auto_opened: bool,
    has_turns: bool,
    columns: Option<u16>,
    armed: Option<Ask>,
    pub(super) selection: Option<(Value, String)>,
    edits: u64,
    reads: u64,
    hunk_key: Option<String>,
    hunk_base: Option<String>,
    requested: HashSet<String>,
    head_toplevel: String,
    head_key: String,
    poll_at: Option<Instant>,
    poll_pending: bool,
    fetching: bool,
    fetch_again: bool,
    refresh_at: Option<Instant>,
    slow_misses: u32,
    rest_until: Option<Instant>,
    session_start_ms: f64,
    focused: bool,
    focus: Option<Focus>,
    select_open: Option<usize>,
    offset: usize,
    chosen_dock: Option<u16>,
    chosen_inline: Option<u16>,
    painted: Option<Painted>,
    status: Option<String>,
    sender: Sender<Done>,
    receiver: Receiver<Done>,
    carried: bool,
    repl_tab_diff: bool,
}

use crate::util::now_ms_frac as now_ms;

impl Default for DiffPane {
    fn default() -> DiffPane {
        let (sender, receiver) = channel();
        DiffPane {
            model: Model::default(),
            source: None,
            resolved_outside: false,
            epoch: 0,
            is_open: false,
            auto_opened: false,
            has_turns: false,
            columns: None,
            armed: None,
            selection: None,
            edits: 0,
            reads: 0,
            hunk_key: None,
            hunk_base: None,
            requested: HashSet::new(),
            head_toplevel: String::new(),
            head_key: String::new(),
            poll_at: None,
            poll_pending: false,
            fetching: false,
            fetch_again: false,
            refresh_at: None,
            slow_misses: 0,
            rest_until: None,
            session_start_ms: now_ms(),
            focused: false,
            focus: None,
            select_open: None,
            offset: 0,
            chosen_dock: None,
            chosen_inline: None,
            painted: None,
            status: None,
            sender,
            receiver,
            carried: false,
            repl_tab_diff: false,
        }
    }
}

static AVAILABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    let flag = crate::config::growthbook_feature("tengu_quiet_dolphin").and_then(|value| value.as_bool()).unwrap_or(true);
    let disabled = crate::config::read_config_root()
        .get("enabledPlugins")
        .and_then(|plugins| plugins.get(STORE_ID))
        .and_then(Value::as_bool)
        == Some(false);
    flag && !disabled
});

pub(super) fn available() -> bool {
    *AVAILABLE
}

fn store_path() -> PathBuf {
    use sha2::{Digest, Sha256};
    let root = crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_CACHE_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::config_dir().join("plugins"));
    let safe = STORE_ID.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect::<String>();
    let digest = Sha256::digest(STORE_ID.as_bytes());
    let hex: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    let name: String = safe.chars().take(64).collect();
    root.join("store").join(format!("{name}-{hex}.json"))
}

fn store_get(key: &str) -> Option<Value> {
    let path = store_path();
    let text = std::fs::read_to_string(&path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    if let Ok(file) = std::fs::File::options().write(true).open(&path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    root.get(key).cloned()
}

fn store_set(key: &str, value: Value) {
    let path = store_path();
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    root[key] = value;
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let Ok(text) = serde_json::to_string_pretty(&root) else { return };
    let staging = path.with_extension(format!("json.{}", uuid::Uuid::new_v4()));
    if std::fs::write(&staging, format!("{text}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::rename(&staging, &path).is_err() {
            let _ = std::fs::remove_file(&staging);
        }
    }
}

fn base_key(toplevel: &str) -> String {
    format!("base:{toplevel}")
}

fn asked() -> bool {
    crate::config::read_global_root()
        .pointer("/pluginPanes/asked")
        .and_then(Value::as_array)
        .is_some_and(|asked| asked.iter().any(|entry| entry.get("plugin") == Some(&json!(PLUGIN_NAME)) && entry.get("id") == Some(&json!(PANE_ID))))
}

fn set_asked(on: bool) {
    if asked() == on {
        return;
    }
    let _ = crate::config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let panes = object.entry("pluginPanes").or_insert_with(|| json!({}));
        if !panes.is_object() {
            *panes = json!({});
        }
        let mut list: Vec<Value> = panes.get("asked").and_then(Value::as_array).cloned().unwrap_or_default();
        list.retain(|entry| !(entry.get("plugin") == Some(&json!(PLUGIN_NAME)) && entry.get("id") == Some(&json!(PANE_ID))));
        if on {
            list.push(json!({"plugin": PLUGIN_NAME, "id": PANE_ID}));
            let skip = list.len().saturating_sub(ASKED_KEEP);
            list.drain(..skip);
        }
        panes["asked"] = Value::Array(list);
        Ok(())
    });
}

fn kept_dock_columns() -> Option<u16> {
    crate::config::read_global_root()
        .pointer("/pluginPanes/dockColumns")
        .and_then(Value::as_f64)
        .filter(|cells| cells.is_finite() && *cells >= 1.0)
        .map(|cells| cells.floor().min(u16::MAX as f64) as u16)
}

fn kept_inline_rows() -> Option<u16> {
    crate::config::read_global_root()
        .pointer("/pluginPanes/inlineRows")
        .and_then(Value::as_f64)
        .filter(|cells| cells.is_finite() && *cells >= 1.0)
        .map(|cells| cells.floor().min(u16::MAX as f64) as u16)
}

fn keep_room(dock: Option<u16>, inline: Option<u16>) {
    let _ = crate::config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let panes = object.entry("pluginPanes").or_insert_with(|| json!({}));
        if !panes.is_object() {
            *panes = json!({});
        }
        if let Some(dock) = dock {
            panes["dockColumns"] = json!(dock);
        }
        if let Some(inline) = inline {
            panes["inlineRows"] = json!(inline);
        }
        Ok(())
    });
}

fn checkpointing() -> bool {
    let setting = crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("fileCheckpointingEnabled").and_then(Value::as_bool));
    setting != Some(false) && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING")
}

pub(super) fn dock_columns(columns: u16, chosen: Option<u16>) -> u16 {
    if columns < MIN_COLUMNS {
        return 0;
    }
    let most = ((columns as f64 * DOCK_MAX_SHARE).floor() as u16).min(columns.saturating_sub(DOCK_TRANSCRIPT_MIN_COLUMNS));
    match chosen {
        Some(chosen) => most.min(chosen.max(DOCK_MIN_COLUMNS)),
        None => ((columns as f64 * DOCK_MAX_SHARE).floor() as u16).min(DOCK_DEFAULT_MAX).min(columns.saturating_sub(DOCK_DEFAULT_TRANSCRIPT)),
    }
}

fn inline_rows(rows: u16, fullscreen: bool, chosen: Option<u16>, requested: u16) -> u16 {
    let third = rows / 3;
    let most = if fullscreen { third } else { third.max(rows.saturating_sub(3 + 8)) };
    let least = INLINE_MIN_ROWS.min(most);
    let clamp = |cells: u16| most.min(least.max(cells));
    match chosen {
        Some(chosen) => clamp(chosen),
        None => clamp(requested),
    }
}

fn cells_of(ch: char) -> usize {
    const WIDE: [(u32, u32); 14] = [
        (4352, 4447), (11904, 12350), (12353, 13311), (13312, 19903), (19968, 40959), (40960, 42191), (44032, 55203),
        (63744, 64255), (65072, 65103), (65280, 65376), (65504, 65510), (127744, 128591), (129280, 129535), (131072, 262141),
    ];
    const ZERO: [(u32, u32); 4] = [(768, 879), (8203, 8207), (65024, 65039), (8400, 8447)];
    let code = ch as u32;
    if code < 768 {
        return 1;
    }
    if ZERO.iter().any(|&(low, high)| code >= low && code <= high) {
        0
    } else if WIDE.iter().any(|&(low, high)| code >= low && code <= high) {
        2
    } else {
        1
    }
}

fn cells(text: &str) -> usize {
    text.chars().map(cells_of).sum()
}

fn padded_cells(text: &str) -> usize {
    text.chars().map(|ch| cells_of(ch).max(1)).sum()
}

fn pad_end(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(padded_cells(text))))
}

fn plural(count: i64, noun: &str) -> String {
    if count == 1 { format!("1 {noun}") } else { format!("{count} {noun}s") }
}

fn invisible(ch: char) -> bool {
    const RANGES: [(u32, u32); 28] = [
        (0x00AD, 0x00AD), (0x034F, 0x034F), (0x0600, 0x0605), (0x061C, 0x061C), (0x06DD, 0x06DD), (0x070F, 0x070F),
        (0x0890, 0x0891), (0x08E2, 0x08E2), (0x115F, 0x1160), (0x17B4, 0x17B5), (0x180B, 0x180F), (0x200B, 0x200F),
        (0x202A, 0x202E), (0x2060, 0x206F), (0x3164, 0x3164), (0xFE00, 0xFE0F), (0xFEFF, 0xFEFF), (0xFFA0, 0xFFA0),
        (0xFFF0, 0xFFFB), (0x110BD, 0x110BD), (0x110CD, 0x110CD), (0x13430, 0x1343F), (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A), (0xE0000, 0xE0FFF), (0x0080, 0x009F), (0x0000, 0x001F), (0x007F, 0x007F),
    ];
    let code = ch as u32;
    RANGES.iter().any(|&(low, high)| code >= low && code <= high)
}

fn clean(text: &str) -> String {
    text.replace('\t', &" ".repeat(TAB_WIDTH)).chars().filter(|ch| !invisible(*ch)).collect()
}

fn clean_row(line: &str) -> String {
    let mut chars = line.chars();
    let Some(first) = chars.next() else { return String::new() };
    let rest: Vec<String> = chars.as_str().split('\t').map(clean).collect();
    format!("{first}{}", rest.join("\t"))
}

fn truncate_start(text: &str, width: usize) -> String {
    if padded_cells(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut tail = String::new();
    for ch in chars.iter().rev() {
        let candidate = format!("{ch}{tail}");
        if padded_cells(&candidate) + 1 > width {
            break;
        }
        tail = candidate;
    }
    format!("\u{2026}{tail}")
}

fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        let word_cells = cells(word);
        let mut used = cells(lines.last().map_or("", String::as_str));
        if index != 0 {
            if used >= width {
                lines.push(String::new());
                used = 0;
            }
            lines.last_mut().unwrap().push(' ');
            used += 1;
        }
        if word_cells > width {
            let breaks = 1 + (word_cells as i64 - (width as i64 - used as i64) - 1).div_euclid(width as i64);
            if (((word_cells - 1) / width) as i64) < breaks {
                lines.push(String::new());
            }
            let chars: Vec<char> = word.chars().collect();
            let mut filled = cells(lines.last().unwrap());
            for (at, ch) in chars.iter().enumerate() {
                let cost = cells_of(*ch);
                if filled + cost <= width {
                    lines.last_mut().unwrap().push(*ch);
                } else {
                    lines.push(ch.to_string());
                    filled = 0;
                }
                filled += cost;
                if filled == width && at < chars.len() - 1 {
                    lines.push(String::new());
                    filled = 0;
                }
            }
            continue;
        }
        if used + word_cells > width && used > 0 && word_cells > 0 {
            lines.push(String::new());
        }
        lines.last_mut().unwrap().push_str(word);
    }
    lines
}

fn compare_paths(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |text: &str| -> Vec<(u8, String)> {
        text.chars()
            .map(|ch| if ch.is_alphanumeric() { (1, ch.to_lowercase().collect()) } else { (0, ch.to_string()) })
            .collect()
    };
    key(a).cmp(&key(b)).then_with(|| b.cmp(a))
}

fn count(lines: &[String], keep: impl Fn(&str) -> bool) -> i64 {
    lines.iter().filter(|line| keep(line)).count() as i64
}

fn header_start(start: i64, lines: i64) -> i64 {
    if lines == 0 { (start - 1).max(0) } else { start }
}

fn header_starts(hunk: &Hunk) -> (i64, i64, i64, i64) {
    let old = count(&hunk.lines, |line| !line.starts_with('+'));
    let new = count(&hunk.lines, |line| !line.starts_with('-'));
    (header_start(hunk.old_start, old), old, header_start(hunk.new_start, new), new)
}

fn header(hunk: &Hunk) -> String {
    let (old_start, old, new_start, new) = header_starts(hunk);
    format!("@@ -{old_start},{old} +{new_start},{new} @@")
}

fn source_len(hunk: &Hunk) -> usize {
    header(hunk).chars().count() + hunk.lines.iter().map(|line| 1 + line.chars().count()).sum::<usize>()
}

fn after(hunk: &Hunk, skip: usize) -> Hunk {
    let skip = skip.min(hunk.lines.len());
    let gone = &hunk.lines[..skip];
    Hunk {
        old_start: hunk.old_start + count(gone, |line| !line.starts_with('+')),
        new_start: hunk.new_start + count(gone, |line| !line.starts_with('-')),
        lines: hunk.lines[skip..].to_vec(),
    }
}

fn fitting(lines: &[String], old_start: i64, new_start: i64, budget: usize) -> usize {
    fn digits(n: i64) -> usize {
        n.unsigned_abs().max(1).ilog10() as usize + 1 + usize::from(n < 0)
    }

    let (mut old, mut new, mut used) = (0, 0, 0);
    for (index, line) in lines.iter().enumerate() {
        old += i64::from(!line.starts_with('+'));
        new += i64::from(!line.starts_with('-'));
        used += 1 + line.chars().count();
        let header_len = "@@ -, +, @@".len()
            + digits(header_start(old_start, old)) + digits(old)
            + digits(header_start(new_start, new)) + digits(new);
        if header_len + used > budget {
            return index;
        }
    }
    lines.len()
}

fn split_hunk(hunk: Hunk, budget: usize) -> (Vec<Hunk>, bool) {
    let Hunk { mut old_start, mut new_start, lines } = hunk;
    let mut rest = lines.into_iter();
    let mut pieces = Vec::new();
    let mut cut = false;
    while rest.len() > 0 {
        let kept = fitting(rest.as_slice(), old_start, new_start, budget);
        let mut piece = Hunk { old_start, new_start, lines: rest.by_ref().take(kept.max(1)).collect() };
        if kept == 0 {
            let room = budget.saturating_sub(1 + header(&piece).len()).max(1);
            piece.lines[0] = piece.lines[0].chars().take(room).collect();
            cut = true;
        }
        old_start += count(&piece.lines, |line| !line.starts_with('+'));
        new_start += count(&piece.lines, |line| !line.starts_with('-'));
        pieces.push(piece);
    }
    (pieces, cut)
}

fn cleaned(hunk: &Hunk) -> Hunk {
    Hunk { lines: hunk.lines.iter().filter(|line| git::is_diff_line(line)).map(|line| clean_row(line)).collect(), ..*hunk }
}

fn budgeted(hunks: &[Hunk], chars: usize, nodes: usize) -> (Vec<Hunk>, bool) {
    let mut out: Vec<Hunk> = Vec::new();
    let mut used = 0;
    let mut cut = false;
    for hunk in hunks {
        let (pieces, split_cut) = split_hunk(cleaned(hunk), HUNK_CHARS);
        cut |= split_cut;
        for mut piece in pieces {
            if out.len() + 1 > nodes {
                return (out, true);
            }
            let room = chars.saturating_sub(used);
            let len = source_len(&piece);
            if len > room {
                let kept = fitting(&piece.lines, piece.old_start, piece.new_start, room);
                if kept > 0 {
                    piece.lines.truncate(kept);
                    out.push(piece);
                }
                return (out, true);
            }
            used += len;
            out.push(piece);
        }
    }
    (out, cut)
}

fn hunk_value(hunk: &Hunk) -> Value {
    let (old_start, _, new_start, _) = header_starts(hunk);
    json!({"oldStart": old_start, "newStart": new_start, "lines": hunk.lines})
}

fn turn_file(result: &Value) -> Option<TurnFile> {
    let path = result.get("filePath")?.as_str()?.to_string();
    let hunks: Vec<Hunk> = result
        .get("structuredPatch")
        .and_then(Value::as_array)
        .map(|patch| {
            patch
                .iter()
                .filter_map(|hunk| {
                    let old_start = hunk.get("oldStart")?.as_f64()? as i64;
                    let new_start = hunk.get("newStart")?.as_f64()? as i64;
                    let lines = hunk.get("lines")?.as_array()?;
                    Some(Hunk { old_start, new_start, lines: lines.iter().filter_map(|line| line.as_str().map(str::to_string)).collect() })
                })
                .collect()
        })
        .unwrap_or_default();
    if !hunks.is_empty() {
        let all: Vec<String> = hunks.iter().flat_map(|hunk| hunk.lines.clone()).collect();
        return Some(TurnFile {
            path,
            added: count(&all, |line| line.starts_with('+')) as u64,
            removed: count(&all, |line| line.starts_with('-')) as u64,
            hunks,
            is_truncated: false,
        });
    }
    let created = result.get("type").and_then(Value::as_str) == Some("create");
    let content = result.get("content").and_then(Value::as_str).filter(|_| created)?;
    let rows: Vec<String> = content.split('\n').map(|row| format!("+{row}")).collect();
    Some(TurnFile { path, added: rows.len() as u64, removed: 0, hunks: vec![Hunk { old_start: 0, new_start: 1, lines: rows }], is_truncated: false })
}

const PREVIEW_CHARS: usize = 30;

fn turns_of(items: &[UiItem]) -> Vec<Turn> {
    let starts: Vec<usize> = items.iter().enumerate().filter(|(_, item)| matches!(item, UiItem::User(text) if !text.is_empty())).map(|(index, _)| index).collect();
    let mut turns: Vec<Turn> = starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = starts.get(n + 1).copied().unwrap_or(items.len());
            let prompt = match &items[start] {
                UiItem::User(text) => text.to_string(),
                _ => String::new(),
            };
            let chars: Vec<char> = prompt.chars().collect();
            let preview = if chars.len() <= PREVIEW_CHARS {
                prompt
            } else {
                format!("{}\u{2026}", chars[..PREVIEW_CHARS - 1].iter().collect::<String>())
            };
            let mut merged: Vec<TurnFile> = Vec::new();
            for item in &items[start..end] {
                let UiItem::Tool { result_json: Some(result), .. } = item else { continue };
                let Some(file) = turn_file(result) else { continue };
                match merged.iter_mut().find(|known| known.path == file.path) {
                    Some(known) => {
                        known.hunks.extend(file.hunks);
                        known.added += file.added;
                        known.removed += file.removed;
                    }
                    None => merged.push(file),
                }
            }
            let files = merged
                .into_iter()
                .map(|file| {
                    let (hunks, is_truncated) = git::capped(file.hunks);
                    TurnFile { hunks, is_truncated, ..file }
                })
                .collect();
            Turn { index: n + 1, preview, files }
        })
        .filter(|turn| !turn.files.is_empty())
        .collect();
    turns.reverse();
    turns
}

fn todos_of(items: &[UiItem]) -> (usize, usize) {
    let todos = items.iter().rev().find_map(|item| match item {
        UiItem::Tool { name, input, .. } if name == "TodoWrite" => Some(input.get("todos").and_then(Value::as_array).cloned().unwrap_or_default()),
        _ => None,
    });
    let todos = todos.unwrap_or_default();
    let done = todos.iter().filter(|todo| todo.get("status").and_then(Value::as_str) == Some("completed")).count();
    (done, todos.len())
}

#[derive(Clone, Copy, Default)]
struct Totals {
    files_count: i64,
    lines_added: i64,
    lines_removed: i64,
    not_shown: i64,
}

struct Partition {
    shown: Vec<FileStat>,
    pre_session: Vec<FileStat>,
    noise_count: usize,
    denied_count: usize,
}

struct Empty {
    headline: String,
    hint: Option<String>,
}

struct Shape {
    turn: Option<usize>,
    partition: Partition,
    totals: Totals,
    empty: Option<Empty>,
    line: Option<String>,
    rows: Vec<Entry>,
    earlier: Vec<Entry>,
    earlier_label: Option<String>,
    message: Vec<String>,
    is_untracked_noted: bool,
}

impl Model {
    fn turn(&self) -> Option<usize> {
        match self.source {
            View::Turn(index) => self.turns.iter().position(|turn| turn.index == index),
            View::Current => None,
        }
    }

    fn entry(&self, file: &FileStat) -> Entry {
        Entry {
            path: file.path.clone(),
            display_path: git::display_path(file),
            added: file.added,
            removed: file.removed,
            is_untracked: file.is_untracked,
            is_binary: file.is_binary,
            body: self.bodies.get(&file.path).cloned(),
        }
    }

    fn entries(&self) -> Vec<Entry> {
        if let Some(turn) = self.turn() {
            return self.turns[turn].files.iter().map(turn_entry).collect();
        }
        let mut files: Vec<&FileStat> = self.data.as_ref().map(|data| data.files.iter().filter(|file| !self.denied.contains(&file.path)).collect()).unwrap_or_default();
        files.sort_by(|a, b| compare_paths(&git::display_path(a), &git::display_path(b)));
        files.into_iter().map(|file| self.entry(file)).collect()
    }

    fn window_start(&self, paths: &[String]) -> usize {
        let at = self.selected_path.as_ref().and_then(|selected| paths.iter().position(|path| path == selected)).unwrap_or(0);
        at.saturating_sub(DIALOG_ROWS / 2).min(paths.len().saturating_sub(DIALOG_ROWS))
    }

    fn title(&self) -> (String, String) {
        if let Some(turn) = self.turn() {
            let turn = &self.turns[turn];
            let subtitle = if turn.preview.is_empty() { String::new() } else { format!("\"{}\"", turn.preview) };
            return (format!("Turn {}", turn.index), subtitle);
        }
        let data = self.data.as_ref();
        match data {
            Some(data) if data.is_unborn => ("Staged and new files".into(), "(no commits yet)".into()),
            Some(DiffData { source: git::Source::Branch { base_branch }, .. }) => ("Branch changes".into(), format!("(vs {base_branch})")),
            _ => ("Uncommitted changes".into(), "(git diff HEAD)".into()),
        }
    }

    fn empty(&self, files_count: i64) -> Option<Empty> {
        let Some(data) = &self.data else {
            return Some(Empty {
                headline: "Diff unavailable".into(),
                hint: Some("Couldn't read the git diff \u{2014} it will retry on the next change".into()),
            });
        };
        if files_count > 0 {
            return None;
        }
        if data.is_untracked_withheld {
            return Some(Empty { headline: "No tracked changes".into(), hint: Some(untracked_note()) });
        }
        if data.is_unborn {
            return Some(Empty { headline: "No commits yet".into(), hint: Some("Nothing to diff against until the repo's first commit".into()) });
        }
        Some(match data.mode {
            Mode::Uncommitted => Empty { headline: "No uncommitted changes".into(), hint: None },
            Mode::Branch => match &data.source {
                git::Source::Branch { base_branch } => Empty { headline: format!("No changes vs {base_branch}"), hint: None },
                git::Source::WorkingTree { base } => Empty {
                    headline: format!("No changes vs {base}"),
                    hint: Some(format!("No base branch to compare against \u{2014} showing changes vs {base}")),
                },
            },
            Mode::Session => Empty { headline: "No changes this session".into(), hint: None },
        })
    }

    fn base_line(&self) -> String {
        let data = self.data.as_ref();
        let pending = data.is_some_and(|data| self.requested_mode != data.mode);
        let tail = if pending { "\u{2026}" } else { "" };
        let base = match data.map(|data| &data.source) {
            Some(git::Source::WorkingTree { base }) => base.clone(),
            _ => "HEAD".to_string(),
        };
        let label = match self.requested_mode {
            Mode::Session => "this session".to_string(),
            Mode::Uncommitted => format!("uncommitted (vs {base})"),
            Mode::Branch => match data.map(|data| &data.source) {
                Some(git::Source::Branch { base_branch }) => format!("branch vs {base_branch}"),
                _ if !pending && data.is_some_and(|data| data.mode == Mode::Branch) => format!("vs {base} (no base branch)"),
                _ => "branch diff".to_string(),
            },
        };
        format!("{label}{tail}")
    }

    fn partition(&self) -> Partition {
        let mut files: Vec<FileStat> = self.data.as_ref().map(|data| data.files.clone()).unwrap_or_default();
        files.sort_by(|a, b| compare_paths(&git::display_path(a), &git::display_path(b)));
        let total = files.len();
        files.retain(|file| !self.denied.contains(&file.path));
        let denied_count = total - files.len();
        let (pre_session, current): (Vec<FileStat>, Vec<FileStat>) = files.into_iter().partition(|file| file.is_pre_session);
        let quiet: Vec<FileStat> = current.iter().filter(|file| !git::is_noise(&file.path)).cloned().collect();
        let noise_count = current.len() - quiet.len();
        Partition { shown: if self.is_noise_shown { current } else { quiet }, pre_session, noise_count, denied_count }
    }

    fn shape(&self) -> Shape {
        let turn = self.turn();
        let partition = self.partition();
        let data = self.data.as_ref();
        let totals = match (turn, data) {
            (Some(turn), _) => turn_totals(&self.turns[turn]),
            (None, Some(data)) => {
                let pre = &partition.pre_session;
                let files_count = data.stats.files_count as i64 - pre.len() as i64;
                Totals {
                    files_count,
                    lines_added: data.stats.lines_added as i64 - pre.iter().map(|file| file.added as i64).sum::<i64>(),
                    lines_removed: data.stats.lines_removed as i64 - pre.iter().map(|file| file.removed as i64).sum::<i64>(),
                    not_shown: (files_count - (data.files.len() as i64 - pre.len() as i64)).max(0),
                }
            }
            (None, None) => Totals::default(),
        };
        let empty = if turn.is_some() { None } else { self.empty(totals.files_count) };
        let (notes, has_rows): (Vec<String>, bool) = if turn.is_some() {
            (Vec::new(), !self.turns[turn.unwrap()].files.is_empty())
        } else if let Some(empty) = &empty {
            (empty.hint.iter().cloned().collect(), false)
        } else if data.is_some_and(|data| data.files.is_empty() && totals.files_count > 0) {
            (vec!["Too many changed files to show diff".into(), "Per-file diff is skipped above 500 files".into()], false)
        } else if partition.shown.is_empty() && (partition.noise_count > 0 || partition.denied_count > 0) {
            (hidden_only_notes(partition.denied_count, if self.is_noise_shown { 0 } else { partition.noise_count }), false)
        } else {
            (Vec::new(), true)
        };
        let rows = match turn {
            Some(turn) => self.turns[turn].files.iter().map(turn_entry).collect(),
            None if has_rows => partition.shown.iter().map(|file| self.entry(file)).collect(),
            None => Vec::new(),
        };
        let earlier: Vec<Entry> = if turn.is_some() { Vec::new() } else { partition.pre_session.iter().map(|file| self.entry(file)).collect() };
        let shows_base = data.is_some_and(|data| !data.is_unborn && (self.requested_mode != Mode::Session || data.mode != Mode::Session));
        let line = match turn {
            Some(turn) => Some(format!("Turn {} \"{}\"", self.turns[turn].index, self.turns[turn].preview)),
            None if shows_base => Some(self.base_line()),
            None => (data.is_some_and(|data| data.is_unborn) && totals.files_count > 0).then(|| "no commits yet \u{2014} showing staged and new files".to_string()),
        };
        let toggle = if self.is_pre_session_shown { "hide" } else { "show" };
        let earlier_label = (!earlier.is_empty()).then(|| format!("+{} edited before this session ({toggle})", plural(earlier.len() as i64, "file")));
        let message = match &empty {
            Some(empty) => std::iter::once(empty.headline.clone()).chain(notes.iter().cloned()).collect(),
            None if has_rows => Vec::new(),
            None => notes,
        };
        Shape {
            turn,
            is_untracked_noted: turn.is_none() && data.is_some_and(|data| data.is_untracked_withheld) && empty.is_none(),
            partition,
            totals,
            empty,
            line: line.map(|line| clean(&line)),
            rows,
            earlier,
            earlier_label,
            message,
        }
    }
}

fn turn_entry(file: &TurnFile) -> Entry {
    Entry {
        path: file.path.clone(),
        display_path: file.path.clone(),
        added: file.added,
        removed: file.removed,
        is_untracked: false,
        is_binary: false,
        body: Some(Some(Body { hunks: file.hunks.clone(), is_truncated: file.is_truncated, is_large: false })),
    }
}

fn turn_totals(turn: &Turn) -> Totals {
    Totals {
        files_count: turn.files.len() as i64,
        lines_added: turn.files.iter().map(|file| file.added as i64).sum(),
        lines_removed: turn.files.iter().map(|file| file.removed as i64).sum(),
        not_shown: 0,
    }
}

fn untracked_note() -> String {
    "Untracked files unavailable (git could not list them); not counted".to_string()
}

fn hidden_only_notes(denied: usize, hidden_noise: usize) -> Vec<String> {
    let (headline, hint) = match (denied > 0, hidden_noise > 0) {
        (true, true) => ("Only hidden files changed", "Read-denied, test, and generated files are hidden in this panel"),
        (true, false) => ("Only read-denied files changed", "Read-denied files are hidden in this panel"),
        _ => ("Only tests and generated files changed", "Tests and generated files are hidden \u{b7} click \"show\" above to view them"),
    };
    vec![headline.to_string(), hint.to_string()]
}

fn notes_of(entry: &Entry) -> Option<Vec<String>> {
    if entry.is_untracked {
        let plain = !entry.path.is_empty()
            && entry.path.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '/' | '@' | '+' | '-'));
        let second = if plain {
            format!("Run `git add :/{}` to see line counts.", entry.path)
        } else {
            "Stage it with git add to see line counts.".to_string()
        };
        return Some(vec!["New file not yet staged.".into(), second]);
    }
    if entry.is_binary {
        return Some(vec!["Binary file - cannot display diff".into()]);
    }
    match &entry.body {
        None => Some(vec!["Loading diff\u{2026}".into()]),
        Some(None) => Some(vec!["Diff unavailable".into()]),
        Some(Some(body)) if body.is_large => Some(vec!["Large file - diff exceeds 1 MB limit".into()]),
        Some(Some(body)) if body.hunks.is_empty() => Some(vec!["No diff content".into()]),
        Some(Some(_)) => None,
    }
}

struct Paint<'a> {
    theme: &'a Theme,
    columns: usize,
    rows: usize,
    opaque_bg: bool,
    focus: Option<&'a Focus>,
    has_turns: bool,
    source_label: String,
    select_open: Option<usize>,
    select_options: Vec<String>,
    close_hint: bool,
}

impl Paint<'_> {
    fn dim(&self) -> Style {
        self.theme.dim_style()
    }

    fn focused(&self, target: &Target) -> bool {
        self.focus == Some(&Focus::Element(target.clone()))
    }

    fn dim_line(&self, text: &str) -> Row {
        Row::of(vec![Span::styled(super::truncate_width(text, self.columns), self.dim())])
    }

    fn rule(&self) -> Row {
        Row::of(vec![Span::styled("\u{2500}".repeat(self.columns.max(1)), self.dim())])
    }

    fn button(&self, label: &str, target: &Target, plain: bool, dim: bool) -> Vec<Span<'static>> {
        let focused = self.focused(target);
        let mut style = Style::default();
        if focused {
            style = style.add_modifier(Modifier::REVERSED);
        }
        if dim && !focused {
            style = self.dim();
        }
        if plain {
            vec![Span::styled(label.to_string(), style)]
        } else {
            vec![Span::styled(format!("[ {label} ]"), style.add_modifier(Modifier::BOLD))]
        }
    }

    fn stats(&self, added: u64, removed: u64) -> Vec<Span<'static>> {
        let (green, red) = super::focus_view::diff_word_colors(self.theme);
        let mut spans = Vec::new();
        if added > 0 {
            spans.push(Span::styled(format!("+{added}"), Style::default().fg(green)));
        }
        if added > 0 && removed > 0 {
            spans.push(Span::raw(" "));
        }
        if removed > 0 {
            spans.push(Span::styled(format!("-{removed}"), Style::default().fg(red)));
        }
        spans
    }

    fn spread(&self, left: Row, right: Row) -> Row {
        let right_width = right.width();
        let room = self.columns.saturating_sub(right_width);
        let mut row = clip(left, room);
        let mut gap = self.columns.saturating_sub(row.width() + right_width);
        if super::panel::screen_reader_mode() {
            gap = gap.min(1);
        }
        row.push(Span::raw(" ".repeat(gap)));
        let shift = row.width();
        for (start, end, target) in right.hits {
            row.hits.push((start + shift, end + shift, target));
        }
        row.spans.extend(right.spans);
        row
    }

    fn source_select(&self) -> Option<Row> {
        if !self.has_turns {
            return None;
        }
        let focused = self.focused(&Target::Source);
        let mut label = Style::default();
        if focused {
            label = label.add_modifier(Modifier::BOLD);
        }
        let mut value = Style::default();
        if focused && self.select_open.is_none() {
            value = value.add_modifier(Modifier::REVERSED);
        }
        let mut row = Row::default();
        row.push_button(
            vec![
                Span::styled("source: ", label),
                Span::styled(self.source_label.clone(), value),
                Span::styled(if self.select_open.is_some() { " \u{25b4}" } else { " \u{25be}" }, self.dim()),
            ],
            Target::Source,
        );
        Some(row)
    }

    fn select_rows(&self) -> Vec<Row> {
        let Some(highlight) = self.select_open else { return Vec::new() };
        self.select_options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let style = if index == highlight { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
                Row::of(vec![Span::styled(super::truncate_width(&format!("  {option}"), self.columns), style)])
            })
            .collect()
    }

    fn header(&self, totals: Option<Totals>, controls: bool) -> Row {
        let mut left = Row::default();
        if let Some(totals) = totals {
            left.push(Span::styled(plural(totals.files_count, "file"), Style::default().add_modifier(Modifier::BOLD)));
            left.push(Span::raw(" changed "));
            for span in self.stats(totals.lines_added.max(0) as u64, totals.lines_removed.max(0) as u64) {
                left.push(span);
            }
        }
        let mut right = Row::default();
        if controls {
            if let Some(select) = self.source_select() {
                let shift = right.width();
                for (start, end, target) in select.hits {
                    right.hits.push((start + shift, end + shift, target));
                }
                right.spans.extend(select.spans);
            }
            let spans = self.button("", &Target::Base, true, false);
            right.push_button(spans, Target::Base);
        }
        let room = self.columns.saturating_sub(left.width() + right.width());
        if self.close_hint && room >= CLOSE_HINT.len() + 4 {
            let mut hinted = Row::of(vec![Span::raw("  "), Span::styled(CLOSE_HINT, self.dim()), Span::raw("  ")]);
            let shift = hinted.width();
            hinted.hits = right.hits.into_iter().map(|(start, end, target)| (start + shift, end + shift, target)).collect();
            hinted.spans.extend(right.spans);
            right = hinted;
        }
        self.spread(left, right)
    }

    fn progress(&self, todos: (usize, usize)) -> Vec<Row> {
        let (done, total) = todos;
        if total == 0 {
            return Vec::new();
        }
        let width = self.columns.saturating_sub(BAR_RESERVE).clamp(1, BAR_MAX);
        let filled = ((done as f64 / total as f64) * width as f64).round() as usize;
        vec![
            Row::default(),
            Row::of(vec![
                Span::styled("\u{2588}".repeat(filled), Style::default().fg(self.theme.success)),
                Span::styled("\u{2591}".repeat(width.saturating_sub(filled)), self.dim()),
                Span::raw(" "),
                Span::styled(format!("{done}/{total}"), self.dim()),
            ]),
        ]
    }

    fn file_row(&self, entry: &Entry) -> Row {
        let stats_text = [(entry.added > 0).then(|| format!("+{}", entry.added)), (entry.removed > 0).then(|| format!("-{}", entry.removed))]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let path = truncate_start(&clean(&entry.display_path), self.columns.saturating_sub(PATH_RESERVE).max(PATH_FLOOR));
        let label = pad_end(&path, self.columns.saturating_sub(stats_text.chars().count()));
        let target = Target::File(entry.path.clone());
        let mut left = Row::default();
        left.push_button(self.button(&label, &target, true, true), target);
        self.spread(left, Row::of(self.stats(entry.added, entry.removed)))
    }

    fn dialog_row(&self, entry: &Entry, note: Option<&str>, selected: bool) -> Row {
        let room = self.columns.saturating_sub(DIALOG_PATH_RESERVE).max(DIALOG_PATH_FLOOR);
        let mark = if selected { SELECTED_MARK } else { " " };
        let label = format!("{mark} {}", truncate_start(&clean(&entry.display_path), room));
        let target = Target::File(entry.path.clone());
        let mut left = Row::default();
        left.push_button(self.button(&label, &target, true, false), target);
        let right = match note {
            Some(note) => Row::of(vec![Span::styled(note.to_string(), self.dim().add_modifier(Modifier::ITALIC))]),
            None => Row::of(self.stats(entry.added, entry.removed)),
        };
        self.spread(left, right)
    }

    fn name_row(&self, entry: &Entry, is_truncated: bool, askable: bool, armed: bool) -> Row {
        let flags: Vec<&str> = [entry.is_untracked.then_some("untracked"), is_truncated.then_some("truncated")].into_iter().flatten().collect();
        let suffix = if flags.is_empty() { String::new() } else { format!(" ({})", flags.join(", ")) };
        let ask = Target::Ask(entry.path.clone());
        let mut right = Row::default();
        if askable {
            right.push_button(self.button(if armed { "asked \u{2713}" } else { "ask" }, &ask, false, false), ask);
        }
        let room = self.columns.saturating_sub(right.width() + suffix.width());
        let mut left = Row::default();
        left.push(Span::styled(truncate_start(&clean(&entry.display_path), room), Style::default().add_modifier(Modifier::BOLD)));
        left.push(Span::styled(suffix, self.dim()));
        self.spread(left, right)
    }

    fn legend_row(&self, entry: &Entry) -> Row {
        let path = truncate_start(&clean(&entry.display_path), self.columns.saturating_sub(PATH_RESERVE).max(PATH_FLOOR));
        let left = Row::of(vec![Span::styled(path, self.dim())]);
        self.spread(left, Row::of(self.stats(entry.added, entry.removed)))
    }

    fn toggle(&self, label: &str, target: Target) -> Vec<Row> {
        wrap_words(label, self.columns)
            .into_iter()
            .map(|text| {
                let mut row = Row::default();
                row.push_button(self.button(text.trim(), &target, true, true), target.clone());
                row
            })
            .collect()
    }

    fn note(&self, text: &str) -> Vec<Row> {
        wrap_words(text, self.columns)
            .into_iter()
            .map(|line| Row::of(vec![Span::styled(line, self.dim().add_modifier(Modifier::ITALIC))]))
            .collect()
    }

    fn code(&self, hunk: &Hunk, path: &str) -> Vec<Row> {
        super::patch_preview_on(&[hunk_value(hunk)], self.columns, 0, Some((path, None)), self.opaque_bg, self.theme).into_iter().map(|line| Row::of(line.spans)).collect()
    }
}

fn clip(row: Row, width: usize) -> Row {
    if row.width() <= width {
        return row;
    }
    let mut out = Row::default();
    let mut used = 0;
    for span in row.spans {
        let text = span.content.to_string();
        let span_width = text.width();
        if used + span_width < width {
            used += span_width;
            out.spans.push(Span::styled(text, span.style));
            continue;
        }
        let cut = super::truncate_width(&text, width - used);
        out.spans.push(Span::styled(cut, span.style));
        break;
    }
    out.hits = row.hits.into_iter().filter(|(start, _, _)| *start < width).map(|(start, end, target)| (start, end.min(width), target)).collect();
    out
}

enum Segment {
    Rule,
    Name { entry: Entry, is_truncated: bool, askable: bool },
    RuleUnder,
    Hunk { hunk: Hunk, path: String, line_rows: Vec<usize>, rows: usize },
    Note(String),
    Footer,
    Blank,
    Text(String),
    Toggle(String),
    Legend(Entry),
}

impl Segment {
    fn rows(&self) -> usize {
        match self {
            Segment::Hunk { rows, .. } => *rows,
            _ => 1,
        }
    }
}

fn segments(model: &Model, shape: &Shape) -> (Vec<Segment>, Vec<(String, usize)>) {
    let columns = model.place.columns;
    let file_segments = |entry: &Entry| -> Vec<Segment> {
        let notes = notes_of(entry);
        let pieces: Vec<(Vec<Hunk>, bool)> = entry
            .body
            .as_ref()
            .and_then(|body| body.as_ref())
            .map(|body| body.hunks.iter().map(|hunk| split_hunk(cleaned(hunk), HUNK_CHARS)).collect())
            .unwrap_or_default();
        let is_truncated = entry.body.as_ref().and_then(|body| body.as_ref()).is_some_and(|body| body.is_truncated)
            || pieces.iter().any(|(_, cut)| *cut);
        let mut out = vec![
            Segment::Rule,
            Segment::Name { entry: entry.clone(), is_truncated, askable: notes.is_none() },
            Segment::RuleUnder,
        ];
        match notes {
            Some(notes) => out.extend(notes.into_iter().map(Segment::Note)),
            None => {
                for hunk in pieces.into_iter().flat_map(|(hunks, _)| hunks) {
                    let last_old = hunk.old_start + count(&hunk.lines, |line| !line.starts_with('+')) - 1;
                    let last_new = hunk.new_start + count(&hunk.lines, |line| !line.starts_with('-')) - 1;
                    let gutter = last_old.max(last_new).max(1).to_string().len() + GUTTER_EXTRA;
                    let width = columns.saturating_sub(gutter).max(1);
                    let line_rows: Vec<usize> = hunk
                        .lines
                        .iter()
                        .map(|line| {
                            let body: String = line.chars().skip(1).collect();
                            cells(&clean(&body.replace('\t', &" ".repeat(TAB_WIDTH)))).div_ceil(width).max(1)
                        })
                        .collect();
                    let rows = line_rows.iter().sum();
                    out.push(Segment::Hunk { hunk, path: entry.path.clone(), line_rows, rows });
                }
            }
        }
        if is_truncated {
            out.push(Segment::Footer);
        }
        out
    };
    let mut out = Vec::new();
    if !shape.message.is_empty() {
        out.push(Segment::Blank);
        out.extend(shape.message.iter().map(|text| Segment::Text(clean(text))));
        out.push(Segment::Blank);
    } else {
        for entry in &shape.rows {
            out.extend(file_segments(entry));
            out.push(Segment::Blank);
        }
    }
    if let Some(label) = &shape.earlier_label {
        out.push(Segment::Toggle(label.clone()));
    }
    if model.is_pre_session_shown && !shape.earlier.is_empty() {
        out.push(Segment::Blank);
        out.extend(shape.earlier.iter().cloned().map(Segment::Legend));
        if shape.earlier.len() > EARLIER_DIFFS {
            out.push(Segment::Text(format!("diffs hidden above {EARLIER_DIFFS} files")));
        } else {
            for entry in &shape.earlier {
                out.extend(file_segments(entry));
            }
        }
    }
    let mut tops = Vec::new();
    let mut at = 0;
    for (index, segment) in out.iter().enumerate() {
        if let (Segment::Rule, Some(Segment::Name { entry, .. })) = (segment, out.get(index + 1)) {
            tops.push((entry.path.clone(), at));
        }
        at += segment.rows();
    }
    (out, tops)
}

fn list_window(model: &Model, shape: &Shape) -> (usize, usize, usize) {
    let start = model.place.list_start.min(shape.rows.len().saturating_sub(LIST_ROWS));
    let shown = shape.rows.len().saturating_sub(start).min(LIST_ROWS);
    (start, shown, shape.rows.len() - start - shown)
}

struct Metrics {
    visible_rows: usize,
    max_top: usize,
    tops: Vec<(String, usize)>,
    list_top: usize,
    list_end: usize,
}

fn metrics(model: &Model, shape: &Shape, segments: &[Segment], tops: Vec<(String, usize)>) -> Metrics {
    let (_, shown, below) = list_window(model, shape);
    let (start, _, _) = list_window(model, shape);
    let noise = shape.turn.is_none() && shape.partition.noise_count > 0;
    let quiet = shape.message.is_empty();
    let listed = quiet && (!shape.rows.is_empty() || noise);
    let list_rows = if listed {
        shown
            + usize::from(start > 0)
            + usize::from(below > 0 || shape.totals.not_shown > 0)
            + usize::from(shape.is_untracked_noted)
            + usize::from(noise)
            + 2
    } else {
        usize::from(quiet)
    };
    let head = 1 + usize::from(shape.line.is_some()) + if model.todos.1 > 0 { 2 } else { 0 };
    let visible_rows = model.place.rows.saturating_sub(head + list_rows);
    let extent: usize = segments.iter().map(Segment::rows).sum();
    let list_top = head + 1;
    Metrics {
        visible_rows,
        max_top: extent.saturating_sub(visible_rows),
        tops,
        list_top,
        list_end: if listed { list_top + list_rows - 2 } else { list_top },
    }
}

fn hunk_window(hunk: &Hunk, line_rows: &[usize], skip: usize, take: usize) -> Hunk {
    let (mut seen, mut skipped, mut taken_rows, mut taken) = (0, 0, 0, 0);
    for &rows in line_rows {
        if seen + rows <= skip {
            skipped += 1;
        } else if taken_rows < take {
            taken_rows += rows;
            taken += 1;
        }
        seen += rows;
    }
    let mut rest = after(hunk, skipped);
    rest.lines.truncate(taken);
    rest
}

impl DiffPane {
    fn source_options(&self) -> Vec<String> {
        std::iter::once("Current".to_string()).chain(self.model.turns.iter().map(|turn| format!("T{}", turn.index))).collect()
    }

    fn source_label(&self) -> String {
        match self.model.source {
            View::Current => "Current".into(),
            View::Turn(index) => format!("T{index}"),
        }
    }

    fn paint<'a>(&'a self, theme: &'a Theme, columns: usize, rows: usize) -> Paint<'a> {
        Paint {
            theme,
            columns,
            rows,
            opaque_bg: self.model.placement == Placement::Dock,
            focus: if self.focused { self.focus.as_ref() } else { None },
            has_turns: !self.model.turns.is_empty(),
            source_label: self.source_label(),
            select_open: self.select_open,
            select_options: self.source_options(),
            close_hint: false,
        }
    }

    fn pending(&self, paint: &Paint) -> Option<Vec<Row>> {
        let model = &self.model;
        if model.is_outside_repository {
            return Some(vec![paint.dim_line(OUTSIDE_REPOSITORY)]);
        }
        (model.data.is_none() && !model.has_settled).then(|| self.centered(paint, vec![paint.header(None, false)], &["Loading diff\u{2026}".to_string()], None))
    }

    fn centered(&self, paint: &Paint, top: Vec<Row>, message: &[String], earlier: Option<Vec<Row>>) -> Vec<Row> {
        let lines: Vec<String> = message.iter().flat_map(|text| wrap_words(&clean(text), paint.columns)).collect();
        let foot = if earlier.is_some() { FOOT_ROWS } else { 0 };
        let extra = earlier.as_ref().map_or(0, |rows| rows.len().saturating_sub(1));
        let room = paint.rows as i64 - top.len() as i64 - 1 - foot as i64;
        let above = (room - lines.len() as i64).div_euclid(2);
        let mut out = Vec::new();
        let tops = top.len();
        out.extend(top);
        out.push(Row::default());
        let fits = room - above - lines.len() as i64 >= 0;
        if !fits {
            out.extend(lines.iter().map(|line| Row::of(vec![Span::styled(line.clone(), paint.dim())])));
            match earlier {
                Some(rows) => out.extend(rows),
                None => out.push(Row::default()),
            }
            return out;
        }
        for _ in 0..above.max(0) {
            out.push(Row::default());
        }
        for line in &lines {
            let indent = paint.columns.saturating_sub(line.width()) / 2;
            out.push(Row::of(vec![Span::raw(" ".repeat(indent)), Span::styled(line.clone(), paint.dim())]));
        }
        let column_end = (tops + 1 + room.max(0) as usize).saturating_sub(extra);
        while out.len() < column_end {
            out.push(Row::default());
        }
        if let Some(rows) = earlier {
            out.push(Row::default());
            out.extend(rows);
            out.push(Row::default());
        }
        out
    }

    fn list(&self, paint: &Paint, shape: &Shape) -> Vec<Row> {
        let model = &self.model;
        let (start, shown, below) = list_window(model, shape);
        let noise = shape.turn.is_none() && shape.partition.noise_count > 0;
        let not_shown = shape.totals.not_shown;
        let tail = [(below > 0).then(|| format!("{below} {MORE_BELOW}")), (not_shown > 0).then(|| format!("{not_shown} not shown"))]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        let mut out = Vec::new();
        if start > 0 {
            let mut row = Row::default();
            row.push_button(paint.button(&format!("\u{2191} {start} more above"), &Target::ListUp, true, true), Target::ListUp);
            out.push(clip(row, paint.columns));
        }
        out.extend(shape.rows[start..start + shown].iter().map(|entry| paint.file_row(entry)));
        if below > 0 {
            let mut row = Row::default();
            row.push_button(paint.button(&format!("\u{2193} {tail}"), &Target::ListDown, true, true), Target::ListDown);
            out.push(clip(row, paint.columns));
        } else if not_shown > 0 {
            out.push(paint.dim_line(&format!("\u{2026} {tail}")));
        }
        if shape.is_untracked_noted {
            out.push(paint.dim_line(&untracked_note()));
        }
        if noise {
            let toggle = if model.is_noise_shown { "hide" } else { "show" };
            out.extend(paint.toggle(&format!("{}/generated ({toggle})", plural(shape.partition.noise_count as i64, "test")), Target::Noise));
        }
        out
    }

    fn diffs(&self, paint: &Paint, segments: &[Segment], metrics: &Metrics, top: usize) -> Vec<Row> {
        let budget = metrics.visible_rows + OVERSCAN;
        let top = top.min(metrics.max_top);
        let mut out = Vec::new();
        let (mut at, mut drawn, mut chars) = (0, 0, 0);
        for segment in segments {
            let rows = segment.rows();
            if at + rows > top && drawn < budget {
                let skip = top.saturating_sub(at);
                let take = budget - drawn;
                match segment {
                    Segment::Rule | Segment::RuleUnder => out.push(paint.rule()),
                    Segment::Blank => out.push(Row::default()),
                    Segment::Name { entry, is_truncated, askable } => {
                        out.push(paint.name_row(entry, *is_truncated, *askable, self.model.armed_path.as_deref() == Some(entry.path.as_str())));
                    }
                    Segment::Hunk { hunk, path, line_rows, .. } => {
                        let shown = hunk_window(hunk, line_rows, skip, take);
                        chars += source_len(&shown);
                        if chars > BODY_CHARS {
                            out.push(Row::of(vec![Span::styled("\u{2026}", paint.dim().add_modifier(Modifier::ITALIC))]));
                        } else {
                            out.extend(paint.code(&shown, path));
                        }
                    }
                    Segment::Note(text) => out.extend(paint.note(text)),
                    Segment::Footer => out.push(Row::of(vec![Span::styled(TRUNCATED_FOOTER, paint.dim().add_modifier(Modifier::ITALIC))])),
                    Segment::Text(text) => out.push(paint.dim_line(text)),
                    Segment::Toggle(label) => out.extend(paint.toggle(label, Target::PreSession)),
                    Segment::Legend(entry) => out.push(paint.legend_row(entry)),
                }
                drawn += rows - skip;
            }
            at += rows;
        }
        out
    }

    fn dock_rows(&self, paint: &Paint) -> Vec<Row> {
        if let Some(rows) = self.pending(paint) {
            return rows;
        }
        let model = &self.model;
        let shape = model.shape();
        let quiet = shape.message.is_empty();
        let centred = !quiet && !(model.is_pre_session_shown && !shape.earlier.is_empty());
        let list = self.list(paint, &shape);
        let mut top = vec![paint.header(if shape.empty.is_some() { None } else { Some(shape.totals) }, true)];
        if let Some(line) = &shape.line {
            top.push(paint.dim_line(line));
        }
        top.extend(paint.progress(model.todos));
        if centred {
            let mut head = top;
            head.extend(list);
            let earlier = shape.earlier_label.as_ref().map(|label| paint.toggle(label, Target::PreSession));
            return self.centered(paint, head, &shape.message, earlier);
        }
        let mut out = top;
        if quiet {
            if list.is_empty() {
                out.push(Row::default());
            } else {
                out.push(Row::default());
                out.extend(list);
                out.push(Row::default());
            }
        }
        let (segments, tops) = segments(model, &shape);
        let metrics = metrics(model, &shape, &segments, tops);
        out.extend(self.diffs(paint, &segments, &metrics, model.place.top));
        out
    }

    fn detail_rows(&self, paint: &Paint, entry: &Entry) -> Vec<Row> {
        let notes = notes_of(entry);
        let hunks = if notes.is_some() { Vec::new() } else { entry.body.clone().flatten().map(|body| body.hunks).unwrap_or_default() };
        let (shown, cut) = budgeted(&hunks, BODY_CHARS.saturating_sub(clean(&entry.display_path).chars().count()), BODY_NODES - FILE_FRAME_NODES);
        let is_truncated = entry.body.as_ref().and_then(|body| body.as_ref()).is_some_and(|body| body.is_truncated) || cut;
        let mut out = vec![paint.name_row(entry, is_truncated, notes.is_none(), self.model.armed_path.as_deref() == Some(entry.path.as_str())), paint.rule()];
        match notes {
            Some(notes) => {
                for note in notes {
                    out.extend(paint.note(&note));
                }
            }
            None => {
                for hunk in &shown {
                    out.extend(paint.code(hunk, &entry.path));
                }
            }
        }
        if is_truncated {
            out.push(Row::of(vec![Span::styled(TRUNCATED_FOOTER, paint.dim().add_modifier(Modifier::ITALIC))]));
        }
        out
    }

    fn dialog_rows(&self, paint: &Paint) -> Vec<Row> {
        if let Some(rows) = self.pending(paint) {
            return rows;
        }
        let model = &self.model;
        let turn = model.turn();
        let entries = model.entries();
        let totals = match turn {
            Some(turn) => Some(turn_totals(&model.turns[turn])),
            None => model.data.as_ref().map(|data| Totals {
                files_count: data.stats.files_count as i64,
                lines_added: data.stats.lines_added as i64,
                lines_removed: data.stats.lines_removed as i64,
                not_shown: 0,
            }),
        };
        let selected = entries.iter().find(|entry| Some(&entry.path) == model.selected_path.as_ref());
        let current = selected.or(entries.first());
        let detail = model.dialog_view == DialogView::Detail && selected.is_some();
        let paths: Vec<String> = entries.iter().map(|entry| entry.path.clone()).collect();
        let start = model.window_start(&paths);
        let window: Vec<&Entry> = entries.iter().skip(start).take(DIALOG_ROWS).collect();
        let below = entries.len() - start - window.len();
        let many = entries.len() > DIALOG_ROWS;
        let too_many = turn.is_none() && model.data.as_ref().is_some_and(|data| data.stats.files_count > 0) && entries.is_empty();
        let empty_text = if turn.is_some() {
            "No file changes in this turn"
        } else if too_many {
            "Too many files to display details"
        } else {
            "No changes yet"
        };
        let (title, subtitle) = model.title();
        let mut title_row = Row::of(vec![Span::raw(clean(&title))]);
        if !subtitle.is_empty() {
            title_row.push(Span::styled(format!(" {}", clean(&subtitle)), paint.dim()));
        }
        let mut out = vec![clip(title_row, paint.columns), Row::default()];
        if let Some(totals) = totals {
            let mut row = Row::of(vec![Span::styled(format!("{} changed ", plural(totals.files_count, "file")), paint.dim())]);
            for span in paint.stats(totals.lines_added.max(0) as u64, totals.lines_removed.max(0) as u64) {
                row.push(span);
            }
            out.push(clip(row, paint.columns));
        }
        if let Some(select) = paint.source_select() {
            out.push(clip(select, paint.columns));
            out.extend(paint.select_rows());
        }
        out.push(Row::default());
        if entries.is_empty() {
            out.push(paint.dim_line(empty_text));
        } else if detail {
            out.extend(self.detail_rows(paint, selected.unwrap()));
        } else {
            let more = |arrow: &str, count: usize| -> Option<Row> {
                if !many {
                    return None;
                }
                Some(if count > 0 {
                    paint.dim_line(&format!(" {arrow} {}", plural(count as i64, "file").replacen(' ', " more ", 1)))
                } else {
                    paint.dim_line(" ")
                })
            };
            out.extend(more("\u{2191}", start));
            for entry in window {
                let note = if entry.is_untracked {
                    Some("untracked")
                } else if entry.is_binary {
                    Some("Binary file")
                } else {
                    None
                };
                let selected = current.is_some_and(|current| current.path == entry.path);
                out.push(paint.dialog_row(entry, note, selected));
            }
            out.extend(more("\u{2193}", below));
        }
        out.push(Row::default());
        out.push(paint.dim_line(if detail {
            "\u{2191}/\u{2193} to scroll \u{b7} esc to go back"
        } else {
            "\u{2191}/\u{2193} to select \u{b7} enter to view \u{b7} esc to close"
        }));
        out
    }

    fn dialog_rows_wanted(&self) -> usize {
        let model = &self.model;
        let entries = model.entries();
        let has_header = model.turn().is_some() || model.data.is_some();
        let many = entries.len() > DIALOG_ROWS;
        let selected = entries.iter().find(|entry| Some(&entry.path) == model.selected_path.as_ref());
        let detail = model.dialog_view == DialogView::Detail && selected.is_some();
        let paths: Vec<String> = entries.iter().map(|entry| entry.path.clone()).collect();
        let start = model.window_start(&paths);
        let hunk_rows: usize = selected
            .and_then(|entry| entry.body.clone().flatten())
            .map(|body| body.hunks.iter().map(|hunk| 1 + hunk.lines.len()).sum())
            .unwrap_or(0);
        let window = entries.len().saturating_sub(start).min(DIALOG_ROWS);
        let list = if entries.is_empty() { 1 } else { window + if many { 2 } else { 0 } };
        let body = if detail { 2 + hunk_rows.max(1) } else { list };
        2 + usize::from(has_header) + usize::from(!model.turns.is_empty()) + 2 + body + 1
    }
}

impl DiffPane {
    fn viewport(&mut self, columns: u16, fullscreen: bool) {
        self.columns = Some(columns);
        self.model.is_fullscreen = Some(fullscreen);
    }

    fn resolve(&mut self, cwd: &std::path::Path) -> bool {
        if self.source.is_some() || self.resolved_outside {
            return true;
        }
        match DiffSource::resolve(cwd) {
            Err(()) => false,
            Ok(None) => {
                self.resolved_outside = true;
                true
            }
            Ok(Some(source)) => {
                let source = Arc::new(source);
                let toplevel = source.repository.toplevel.clone();
                self.source = Some(source);
                self.watch_head(&toplevel);
                if let Some(mode) = store_get(&base_key(&toplevel)).and_then(|value| value.as_str().and_then(Mode::parse)) {
                    self.model.requested_mode = mode;
                }
                true
            }
        }
    }

    fn watch_head(&mut self, toplevel: &str) {
        if self.head_toplevel == toplevel {
            return;
        }
        self.head_toplevel = toplevel.to_string();
        self.head_key.clear();
        self.poll_at = Some(Instant::now() + POLL);
    }

    pub(super) fn showing(&self) -> bool {
        self.is_open
    }

    fn read_key(&self, data: &DiffData) -> String {
        format!("{}|{}", self.reads, data.base_ref)
    }

    fn wanted_files(&self) -> Vec<FileStat> {
        let model = &self.model;
        let files = model.data.as_ref().map(|data| data.files.clone()).unwrap_or_default();
        if model.placement == Placement::Inline {
            if model.turn().is_some() {
                return Vec::new();
            }
            let entries = model.entries();
            let paths: Vec<String> = entries.iter().map(|entry| entry.path.clone()).collect();
            let start = model.window_start(&paths);
            let window: Vec<&String> = paths.iter().skip(start).take(DIALOG_ROWS).collect();
            return files.into_iter().filter(|file| window.contains(&&file.path)).collect();
        }
        let partition = model.partition();
        let mut out = partition.shown;
        if model.is_pre_session_shown && partition.pre_session.len() <= EARLIER_DIFFS {
            out.extend(partition.pre_session);
        }
        out
    }

    fn fetch_bodies(&mut self, now: bool) {
        let (Some(data), Some(source)) = (self.model.data.clone(), self.source.clone()) else {
            self.hunk_key = None;
            self.hunk_base = None;
            self.requested.clear();
            self.model.bodies.clear();
            return;
        };
        let key = self.read_key(&data);
        if self.hunk_key.as_deref() != Some(key.as_str()) {
            self.hunk_key = Some(key.clone());
            self.requested.clear();
        }
        if self.hunk_base.as_deref() != Some(data.base_ref.as_str()) {
            self.hunk_base = Some(data.base_ref.clone());
            self.model.bodies.clear();
        }
        let files: Vec<FileStat> = self.wanted_files().into_iter().filter(|file| !self.requested.contains(&file.path)).collect();
        if files.is_empty() {
            return;
        }
        self.requested.extend(files.iter().map(|file| file.path.clone()));
        if now {
            let bodies = source.fetch_hunks(&data, &files);
            self.take_bodies(&key, bodies);
            return;
        }
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let bodies = source.fetch_hunks(&data, &files);
            let _ = sender.send(Done::Hunks { key, bodies });
            super::frame_clock::wake();
        });
    }

    fn take_bodies(&mut self, key: &str, bodies: Bodies) {
        if self.hunk_key.as_deref() == Some(key) && !bodies.is_empty() {
            self.model.bodies.extend(bodies);
        }
    }

    fn fetch(&mut self, items: &[UiItem], now: bool) {
        if self.fetching {
            self.fetch_again = true;
            return;
        }
        self.fetching = true;
        self.model.is_loading = self.model.data.is_none();
        let Some(source) = self.source.clone() else {
            self.finish_fetch(Outcome::NoRepository, items, now, Duration::ZERO);
            return;
        };
        let mode = self.model.requested_mode;
        let start = self.session_start_ms;
        if now {
            let started = Instant::now();
            let outcome = source.fetch_diff(mode, start);
            self.finish_fetch(outcome, items, true, started.elapsed());
            return;
        }
        let sender = self.sender.clone();
        let epoch = self.epoch;
        std::thread::spawn(move || {
            let started = Instant::now();
            let outcome = source.fetch_diff(mode, start);
            let _ = sender.send(Done::Diff { epoch, outcome, took: started.elapsed() });
            super::frame_clock::wake();
        });
    }

    fn rest_after_read(&mut self, took: Duration, read: bool) {
        self.slow_misses = if !read && took >= SLOW_MISS { self.slow_misses + 1 } else { 0 };
        self.rest_until = rest_after(took, self.slow_misses).map(|rest| Instant::now() + rest);
    }

    fn finish_fetch(&mut self, outcome: Outcome, items: &[UiItem], now: bool, took: Duration) {
        self.rest_after_read(took, matches!(outcome, Outcome::Data(_)));
        let model = &mut self.model;
        model.is_loading = false;
        model.has_settled = true;
        model.is_outside_repository = matches!(outcome, Outcome::NoRepository);
        match outcome {
            Outcome::Data(data) => {
                model.data = Some(data);
                self.reads += 1;
            }
            Outcome::Unavailable => {}
            Outcome::NoRepository => model.data = None,
        }
        self.model.turns = turns_of(items);
        self.model.todos = todos_of(items);
        if let View::Turn(index) = self.model.source {
            if !self.model.turns.iter().any(|turn| turn.index == index) {
                self.model.source = View::Current;
            }
        }
        self.fetch_bodies(now);
        self.fetching = false;
        if self.fetch_again {
            self.fetch_again = false;
            self.refresh_at = Some(Instant::now() + REFRESH);
        }
    }

    fn refresh_soon(&mut self) {
        self.refresh_at = Some(Instant::now() + REFRESH);
    }

    fn reset_view(&mut self) {
        let model = &mut self.model;
        model.selected_path = None;
        model.dialog_view = DialogView::List;
        model.place.top = 0;
        model.place.list_start = 0;
        self.offset = 0;
        self.select_open = None;
    }
}

fn placement_for(app: &App, columns: u16) -> Placement {
    let chosen = app.diff_pane.chosen_dock.or_else(kept_dock_columns);
    if app.fullscreen && dock_columns(columns, chosen) > 0 { Placement::Dock } else { Placement::Inline }
}

#[derive(PartialEq)]
enum Opened {
    Placed,
    Withdrawn,
}

fn open(app: &mut App, by_person: bool) -> Opened {
    let classic = app.diff_pane.model.is_fullscreen == Some(false);
    app.diff_pane.reset_view();
    let edits = app.diff_pane.edits;
    if !classic {
        app.diff_pane.fetch(&app.items, true);
    }
    let columns = app.diff_pane.columns.unwrap_or(80);
    if !by_person {
        let threshold = if asked() { MIN_COLUMNS } else { AUTO_OPEN_MIN_COLUMNS };
        if columns < threshold {
            return Opened::Withdrawn;
        }
    } else {
        set_asked(true);
    }
    let placement = placement_for(app, columns);
    let pane = &mut app.diff_pane;
    pane.is_open = true;
    pane.model.placement = placement;
    if classic {
        pane.focused = true;
        pane.focus = None;
    }
    pane.poll_at = Some(Instant::now() + POLL);
    if classic || pane.edits != edits {
        pane.fetch(&app.items, false);
    }
    Opened::Placed
}

fn close(app: &mut App, by_person: bool) {
    let pane = &mut app.diff_pane;
    pane.is_open = false;
    pane.focused = false;
    pane.focus = None;
    pane.select_open = None;
    pane.painted = None;
    if by_person {
        set_asked(false);
        if pane.model.is_fullscreen != Some(false) {
            store_set(OPEN_KEY, Value::Bool(false));
        }
    }
}

fn auto_open(app: &mut App) {
    let pane = &app.diff_pane;
    if pane.is_open || pane.auto_opened || !available() {
        return;
    }
    let stored = store_get(OPEN_KEY);
    let threshold = if stored == Some(Value::Bool(true)) { MIN_COLUMNS } else { AUTO_OPEN_MIN_COLUMNS };
    let wide = pane.columns.is_some_and(|columns| columns >= threshold);
    if stored == Some(Value::Bool(false)) || pane.model.is_fullscreen != Some(true) || !wide {
        return;
    }
    if !checkpointing() {
        return;
    }
    let cwd = app.cwd.clone();
    if !app.diff_pane.resolve(&cwd) || app.diff_pane.source.is_none() {
        return;
    }
    app.diff_pane.auto_opened = true;
    app.diff_pane.auto_opened = open(app, false) != Opened::Withdrawn;
}

fn carry_preference(pane: &mut DiffPane) {
    if pane.carried {
        return;
    }
    pane.carried = true;
    let saved = crate::config::read_global_root().get("diffSidebarOpen").and_then(Value::as_bool);
    let stored = store_get(OPEN_KEY);
    if stored.is_none() {
        if let Some(saved) = saved {
            store_set(OPEN_KEY, Value::Bool(saved));
        }
    }
    if stored.and_then(|value| value.as_bool()).or(saved) == Some(true) {
        set_asked(true);
    }
}

fn session_started(app: &mut App) {
    app.diff_pane.has_turns = !turns_of(&app.items).is_empty();
    if app.diff_pane.has_turns {
        auto_open(app);
    }
}

pub(super) fn poll(app: &mut App) {
    if !available() {
        return;
    }
    carry_preference(&mut app.diff_pane);
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    let first = app.diff_pane.columns.is_none();
    app.diff_pane.viewport(columns, app.fullscreen);
    if first {
        session_started(app);
    }
    while let Ok(done) = app.diff_pane.receiver.try_recv() {
        super::frame_clock::changed();
        match done {
            Done::Diff { epoch, outcome, took } => {
                if epoch != app.diff_pane.epoch {
                    app.diff_pane.fetching = false;
                    continue;
                }
                let items = std::mem::take(&mut app.items);
                app.diff_pane.finish_fetch(outcome, &items, false, took);
                app.items = items;
            }
            Done::Hunks { key, bodies } => app.diff_pane.take_bodies(&key, bodies),
            Done::HeadKey { toplevel, key } => {
                let pane = &mut app.diff_pane;
                pane.poll_pending = false;
                if pane.head_toplevel != toplevel {
                    continue;
                }
                let moved = !pane.head_key.is_empty() && pane.head_key != key;
                pane.head_key = key;
                if moved {
                    pane.refresh_soon();
                }
            }
        }
    }
    refresh_denied(app);
    let now = Instant::now();
    let pane = &mut app.diff_pane;
    if let Some(until) = pane.rest_until.filter(|until| pane.refresh_at.is_some_and(|at| now >= at) && now < *until) {
        pane.refresh_at = Some(until + REFRESH);
    } else if pane.refresh_at.is_some_and(|at| now >= at) {
        pane.refresh_at = None;
        super::frame_clock::changed();
        let items = std::mem::take(&mut app.items);
        app.diff_pane.fetch(&items, false);
        app.items = items;
    }
    let pane = &mut app.diff_pane;
    if pane.poll_at.is_some_and(|at| now >= at) {
        pane.poll_at = Some(now + POLL);
        if pane.showing() && !pane.poll_pending {
            if let Some(source) = pane.source.clone() {
                pane.poll_pending = true;
                let sender = pane.sender.clone();
                std::thread::spawn(move || {
                    let key = source.head_key();
                    let _ = sender.send(Done::HeadKey { toplevel: source.repository.toplevel.clone(), key });
                    super::frame_clock::wake();
                });
            }
        }
    }
    // The debounced refresh, and the head poll (`POLL`) while the pane shows.
    let pane = &app.diff_pane;
    if let Some(at) = pane.refresh_at {
        super::frame_clock::pass_at(at);
    }
    if let Some(at) = pane.poll_at.filter(|_| pane.showing()) {
        super::frame_clock::pass_at(at);
    }
}

fn refresh_denied(app: &mut App) {
    let reads = app.diff_pane.reads;
    if app.diff_pane.model.denied_read == Some(reads) {
        return;
    }
    app.diff_pane.model.denied_read = Some(reads);
    let mut bases = vec![app.cwd.clone()];
    if let Some(source) = &app.diff_pane.source {
        let toplevel = std::path::PathBuf::from(&source.repository.toplevel);
        if toplevel != app.cwd {
            bases.insert(0, toplevel);
        }
    }
    let denied: HashSet<String> = match &app.diff_pane.model.data {
        Some(data) => data
            .files
            .iter()
            .filter(|file| bases.iter().any(|base| crate::turn_reminders::read_denied(&app.rt, &base.join(&file.path))))
            .map(|file| file.path.clone())
            .collect(),
        None => HashSet::new(),
    };
    let armed = app.diff_pane.armed.as_ref().map(|ask| ask.path.clone()).filter(|path| denied.contains(path));
    app.diff_pane.model.denied = denied;
    if let Some(path) = armed {
        refuse_ask(app, &path, "denied");
    }
}

pub(super) fn tool_finished(app: &mut App, name: &str, failed: bool) {
    if !available() {
        return;
    }
    let editing = EDITING_TOOLS.contains(&name);
    let moved = if editing { !failed } else { SHELL_TOOLS.contains(&name) };
    if !moved {
        return;
    }
    app.diff_pane.edits += 1;
    if app.diff_pane.showing() {
        app.diff_pane.refresh_soon();
    }
    if editing {
        app.diff_pane.has_turns = true;
        auto_open(app);
    }
}

pub(super) fn conversation_replaced(app: &mut App, resumed: bool) {
    super::file_view::close(app);
    if !available() {
        return;
    }
    let reopen = app.diff_pane.showing() && !resumed;
    if app.diff_pane.is_open && resumed {
        close(app, false);
    }
    let pane = &mut app.diff_pane;
    pane.selection = None;
    pane.source = None;
    pane.resolved_outside = false;
    pane.epoch += 1;
    pane.head_toplevel.clear();
    pane.head_key.clear();
    pane.fetching = false;
    pane.fetch_again = false;
    pane.auto_opened = false;
    pane.has_turns = false;
    pane.hunk_key = None;
    pane.hunk_base = None;
    pane.requested.clear();
    disarm(app);
    let model = &mut app.diff_pane.model;
    model.selected_path = None;
    model.source = View::Current;
    model.turns.clear();
    model.bodies.clear();
    if !resumed {
        app.diff_pane.session_start_ms = now_ms();
    }
    if reopen {
        let cwd = app.cwd.clone();
        app.diff_pane.resolve(&cwd);
        let items = std::mem::take(&mut app.items);
        app.diff_pane.fetch(&items, false);
        app.items = items;
    }
    if resumed {
        session_started(app);
    }
}

pub(super) fn command(app: &mut App) -> Option<String> {
    let cwd = app.cwd.clone();
    let answered = app.diff_pane.resolve(&cwd) || app.diff_pane.resolve(&cwd);
    if app.diff_pane.source.is_none() {
        return Some(if answered { OUTSIDE_REPOSITORY } else { GIT_DID_NOT_ANSWER }.to_string());
    }
    let fullscreen = app.fullscreen;
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    app.diff_pane.viewport(columns, fullscreen);
    let opening = !app.diff_pane.is_open;
    if opening && fullscreen && columns < MIN_COLUMNS {
        return Some(TOO_NARROW.to_string());
    }
    if opening {
        if open(app, true) == Opened::Withdrawn {
            return Some(TOO_NARROW.to_string());
        }
    } else {
        close(app, false);
    }
    if !fullscreen {
        return (!opening).then(|| DIALOG_DISMISSED.to_string());
    }
    store_set(OPEN_KEY, Value::Bool(opening));
    Some(if opening { PANEL_SHOWN } else { PANEL_HIDDEN }.to_string())
}

fn toggle_repl_tab(app: &mut App) -> bool {
    if !app.fullscreen {
        return false;
    }
    let showing = app.diff_pane.repl_tab_diff;
    if showing {
        app.diff_pane.repl_tab_diff = false;
        crate::config::set_global_setting("diffSidebarOpen", Value::Bool(false));
        return true;
    }
    let cwd = app.cwd.clone();
    app.diff_pane.resolve(&cwd);
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    let refusal = if app.diff_pane.source.is_none() {
        Some(("no-git", "The diff panel shows git changes \u{2014} the current directory isn\u{2019}t in a git repository".to_string()))
    } else if columns < MIN_COLUMNS {
        Some(("too-narrow", format!("Resize your terminal to at least {MIN_COLUMNS} columns to show the diff panel")))
    } else {
        None
    };
    match refusal {
        Some((reason, text)) => {
            let note = Notification::text(format!("diff-sidebar-{reason}"), text, None, Priority::Immediate).timeout(Duration::from_millis(3000));
            app.notifications.add(note, Instant::now());
        }
        None => {
            app.diff_pane.repl_tab_diff = true;
            crate::config::set_global_setting("diffSidebarOpen", Value::Bool(true));
        }
    }
    true
}

fn select_file(app: &mut App, path: &str) {
    let pane = &mut app.diff_pane;
    let dock = pane.model.placement == Placement::Dock;
    pane.model.selected_path = Some(path.to_string());
    if dock {
        let shape = pane.model.shape();
        let (segments, tops) = segments(&pane.model, &shape);
        let metrics = metrics(&pane.model, &shape, &segments, tops);
        if let Some((_, top)) = metrics.tops.iter().find(|(known, _)| known == path) {
            pane.model.place.top = *top;
        }
    } else {
        pane.model.dialog_view = DialogView::Detail;
        pane.offset = 0;
    }
    pane.fetch_bodies(false);
}

fn scroll_list(pane: &mut DiffPane, by: i64) {
    let shape = pane.model.shape();
    let most = shape.rows.len().saturating_sub(LIST_ROWS) as i64;
    let start = pane.model.place.list_start.min(most as usize) as i64;
    pane.model.place.list_start = (start + by).clamp(0, most.max(0)) as usize;
}

fn scroll_diffs(pane: &mut DiffPane, by: i64, content_rows: usize, body_rows: usize) {
    let shape = pane.model.shape();
    let (segments, tops) = segments(&pane.model, &shape);
    let metrics = metrics(&pane.model, &shape, &segments, tops);
    let size = by.unsigned_abs() as usize;
    let to_end = size >= content_rows && content_rows > body_rows;
    let page = !to_end && size >= body_rows;
    let step = if to_end {
        metrics.max_top
    } else if page {
        metrics.visible_rows.max(1)
    } else {
        size * SCROLL_STEP
    } as i64;
    let top = pane.model.place.top as i64 + by.signum() * step;
    pane.model.place.top = top.clamp(0, metrics.max_top as i64) as usize;
}

fn toggle_noise(pane: &mut DiffPane) {
    pane.model.is_noise_shown = !pane.model.is_noise_shown;
    pane.fetch_bodies(false);
}

fn toggle_pre_session(pane: &mut DiffPane) {
    pane.model.is_pre_session_shown = !pane.model.is_pre_session_shown;
    pane.fetch_bodies(false);
}

fn cycle_base(app: &mut App) {
    let pane = &mut app.diff_pane;
    let at = git::MODES.iter().position(|mode| *mode == pane.model.requested_mode).unwrap_or(0);
    let next = git::MODES[(at + 1) % git::MODES.len()];
    if next == pane.model.requested_mode {
        return;
    }
    pane.model.requested_mode = next;
    if let Some(data) = &pane.model.data {
        store_set(&base_key(&data.repository.toplevel), Value::String(next.as_str().into()));
    }
    let items = std::mem::take(&mut app.items);
    app.diff_pane.fetch(&items, false);
    app.items = items;
}

fn choose_source(pane: &mut DiffPane, value: &str) {
    pane.model.source = match value.strip_prefix('T').and_then(|index| index.parse().ok()) {
        Some(index) => View::Turn(index),
        None => View::Current,
    };
    pane.model.selected_path = None;
    pane.model.dialog_view = DialogView::List;
}

fn ask_text(path: &str, hunks: &[Hunk]) -> String {
    let rows: Vec<String> = hunks
        .iter()
        .flat_map(|hunk| std::iter::once(format!("@@ -{} +{} @@", hunk.old_start, hunk.new_start)).chain(hunk.lines.iter().cloned()))
        .take(git::LINE_LIMIT)
        .collect();
    format!("The user attached the diff of {path} from the diff pane to this prompt:\n{}", rows.join("\n"))
}

fn fit_ask(text: &str, budget: usize) -> Option<String> {
    if text.chars().count() <= budget {
        return Some(text.to_string());
    }
    let mut kept = Vec::new();
    let mut used = ASK_CUT_NOTE.chars().count();
    for line in text.split('\n') {
        let cost = line.chars().count() + 1;
        if used + cost > budget {
            break;
        }
        kept.push(line);
        used += cost;
    }
    (kept.len() > 1).then(|| format!("{}\n{ASK_CUT_NOTE}", kept.join("\n")))
}

fn set_status(app: &mut App, text: Option<String>) {
    const KEY: &str = "plugin-status-cc-plugin-diff";
    app.notifications.remove(KEY, Instant::now());
    if let Some(text) = &text {
        let note = Notification::text(KEY, text.clone(), None, Priority::Medium).timeout(Duration::from_secs(86_400));
        app.notifications.add(note, Instant::now());
    }
    app.diff_pane.status = text;
}

fn disarm(app: &mut App) {
    app.diff_pane.armed = None;
    app.diff_pane.model.armed_path = None;
    if app.diff_pane.status.is_some() {
        set_status(app, None);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum ReadCheck {
    Open,
    Closed,
    Denied,
    Untold,
}

fn read_check(rt: &crate::tools::Runtime, tools: &[crate::api::ToolDef], path: &str) -> ReadCheck {
    let cwd = rt.cwd();
    for tool in ["Read", "Grep", "Glob"] {
        if !crate::tools::available(rt, tools, tool) {
            continue;
        }
        let input = if tool == "Read" { json!({ "file_path": path }) } else { json!({ "pattern": "x", "path": path }) };
        let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        match policy.judge_at(&cwd, tool, &input) {
            crate::permissions::Verdict::Deny(_) => {
                if policy.matched_rule(&cwd, tool, &input, true).is_some_and(|rule| rule.starts_with("Read(")) {
                    return ReadCheck::Denied;
                }
            }
            _ => return if tool == "Read" { ReadCheck::Open } else { ReadCheck::Closed },
        }
    }
    ReadCheck::Untold
}

fn folded(name: &str) -> String {
    crate::unicode_norm::nfkc(name).to_lowercase().chars().filter(|c| !crate::agent_hooks::is_format_char(*c)).collect()
}

fn folder_segments(path: &str) -> Vec<&str> {
    let parts: Vec<&str> = path.split(['/', '\\']).collect();
    parts[..parts.len().saturating_sub(1)].iter().copied().filter(|part| !part.is_empty()).collect()
}

fn in_downloads(path: &str) -> bool {
    folder_segments(path).iter().any(|part| folded(part).contains("-downloads"))
}

fn split_name(path: &str) -> (&str, &str) {
    let at = if path.starts_with('/') { path.rfind('/') } else { path.rfind(['/', '\\']) };
    match at {
        Some(at) => (&path[..=at], &path[at + 1..]),
        None => ("", path),
    }
}

fn attachable(path: &str) -> bool {
    if path != path.trim() || in_downloads(path) {
        return false;
    }
    let mut missing: Vec<&str> = Vec::new();
    let mut probe = path;
    let real = loop {
        match crate::platform::canonicalize(probe) {
            Ok(real) => break real.to_string_lossy().into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR) => {
                let (folder, name) = split_name(probe.trim_end_matches(['/', '\\']));
                if name.is_empty() || folder.is_empty() {
                    return false;
                }
                missing.insert(0, name);
                probe = folder;
            }
            Err(_) => return false,
        }
    };
    let head = if missing.is_empty() { real.as_str() } else { real.trim_end_matches(['/', '\\']) };
    let resolved = std::iter::once(head).chain(missing.iter().copied()).collect::<Vec<_>>().join("/");
    let short_name = |part: &&str| part.as_bytes().windows(2).any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit());
    if path.starts_with('/') != resolved.starts_with('/') || in_downloads(&resolved) || folder_segments(&resolved).iter().any(short_name) {
        return false;
    }
    if missing.len() > 1 {
        return true;
    }
    let (folder, name) = split_name(&resolved);
    let lead = folded(&format!(".{name}."));
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    !entries.flatten().map(|entry| folded(&entry.file_name().to_string_lossy())).any(|entry| {
        entry.strip_prefix(&lead).is_some_and(|rest| rest.len() > ".json".len() && rest.ends_with(".json"))
    })
}

fn ask_refusal(app: &App, file: &FileStat) -> Option<&'static str> {
    let mut bases = vec![app.cwd.clone()];
    if let Some(source) = &app.diff_pane.source {
        let toplevel = PathBuf::from(&source.repository.toplevel);
        if toplevel != app.cwd {
            bases.insert(0, toplevel);
        }
    }
    let names = std::iter::once(&file.path).chain(file.renamed_from.as_ref());
    let paths: Vec<String> = bases
        .iter()
        .flat_map(|base| names.clone().map(move |name| format!("{}/{name}", base.to_string_lossy().trim_end_matches(['/', '\\']))))
        .collect();
    let checks: Vec<ReadCheck> = paths.iter().map(|path| read_check(&app.rt, &app.tools, path)).collect();
    if checks.contains(&ReadCheck::Denied) {
        return Some("denied");
    }
    (!(checks.iter().all(|check| *check == ReadCheck::Open) && paths.iter().all(|path| attachable(path)))).then_some("unsure")
}

fn refuse_ask(app: &mut App, path: &str, why: &str) {
    if app.diff_pane.armed.as_ref().is_some_and(|ask| ask.path == path) {
        disarm(app);
    }
    let reason = if why == "denied" {
        format!("{} is read-denied; its diff was not attached", clean(path))
    } else {
        format!("{}'s diff can't be attached from here", clean(path))
    };
    let text = match &app.diff_pane.armed {
        Some(ask) => format!("{reason}; {} still rides your next prompt", clean(&ask.path)),
        None => reason,
    };
    set_status(app, Some(text));
    if why == "denied" {
        app.diff_pane.refresh_soon();
    }
}

fn toggle_ask(app: &mut App, path: &str) {
    if app.diff_pane.armed.as_ref().is_some_and(|ask| ask.path == path) {
        disarm(app);
        return;
    }
    let listed = app.diff_pane.model.data.as_ref().and_then(|data| data.files.iter().find(|file| file.path == path)).cloned();
    let refusal = match &listed {
        Some(file) => ask_refusal(app, file),
        None => Some("unsure"),
    };
    if let Some(why) = refusal {
        refuse_ask(app, path, why);
        return;
    }
    let model = &app.diff_pane.model;
    let hunks = model
        .turn()
        .and_then(|turn| model.turns[turn].files.iter().find(|file| file.path == path).map(|file| file.hunks.clone()))
        .or_else(|| model.bodies.get(path).cloned().flatten().map(|body| body.hunks))
        .unwrap_or_default();
    app.diff_pane.armed = Some(Ask { path: path.to_string(), text: ask_text(path, &hunks) });
    app.diff_pane.model.armed_path = Some(path.to_string());
    set_status(app, Some(format!("{} rides your next prompt (press asked \u{2713} to drop it)", clean(path))));
}

pub(super) fn take_ask(app: &mut App) -> Option<String> {
    let ask = app.diff_pane.armed.clone()?;
    match fit_ask(&ask.text, ASK_BUDGET) {
        None => {
            disarm(app);
            set_status(app, Some(format!("{}'s diff did not fit in the prompt and was dropped", clean(&ask.path))));
            None
        }
        Some(text) => {
            disarm(app);
            Some(text)
        }
    }
}

fn press(app: &mut App, target: &Target) {
    match target {
        Target::File(path) => select_file(app, path),
        Target::ListUp => scroll_list(&mut app.diff_pane, -1),
        Target::ListDown => scroll_list(&mut app.diff_pane, 1),
        Target::Noise => toggle_noise(&mut app.diff_pane),
        Target::PreSession => toggle_pre_session(&mut app.diff_pane),
        Target::Base => cycle_base(app),
        Target::Ask(path) => toggle_ask(app, path),
        Target::Source => {
            let pane = &mut app.diff_pane;
            pane.select_open = match pane.select_open {
                Some(_) => None,
                None => Some(pane.source_options().iter().position(|option| *option == pane.source_label()).unwrap_or(0)),
            };
        }
    }
}

pub(super) fn action(app: &mut App, action: &str) -> bool {
    if action == "app:toggleReplTab" {
        return toggle_repl_tab(app);
    }
    let Some(painted) = app.diff_pane.painted.as_ref().filter(|_| app.diff_pane.is_open) else { return false };
    let target = match action {
        "app:cycleDiffBase" => Target::Base,
        "app:diffFileListUp" => Target::ListUp,
        "app:diffFileListDown" => Target::ListDown,
        _ => return false,
    };
    if !painted.focusables.contains(&target) {
        return false;
    }
    press(app, &target);
    true
}

pub(super) fn takes_prompt_keys(app: &App) -> bool {
    app.diff_pane.is_open && app.diff_pane.model.placement == Placement::Inline
}

pub(super) fn reaches_diff_panel(app: &App) -> bool {
    app.diff_pane.is_open && app.diff_pane.painted.as_ref().is_some_and(|painted| painted.focusables.contains(&Target::Base))
}

fn ring(painted: &Painted) -> Vec<Focus> {
    painted.focusables.iter().cloned().map(Focus::Element).chain(std::iter::once(Focus::Mark)).collect()
}

fn step_ring(pane: &mut DiffPane, by: i64) {
    let Some(painted) = &pane.painted else { return };
    let ring = ring(painted);
    let len = ring.len() as i64;
    let at = pane.focus.as_ref().and_then(|focus| ring.iter().position(|stop| stop == focus));
    let next = match at {
        Some(at) => (at as i64 + by).rem_euclid(len),
        None if by > 0 => 0,
        None => len - 1,
    };
    pane.focus = ring.get(next as usize).cloned();
    pane.select_open = None;
}

fn step_elements(app: &mut App, by: i64) {
    let pane = &mut app.diff_pane;
    let Some(elements) = pane.painted.as_ref().map(|painted| painted.focusables.clone()) else { return };
    if pane.model.placement == Placement::Inline && pane.model.dialog_view == DialogView::List {
        if let Some(Focus::Element(Target::File(path))) = &pane.focus {
            let entries = pane.model.entries();
            let at = entries.iter().position(|entry| &entry.path == path).unwrap_or(0) as i64;
            let next = at + by;
            if next >= 0 && (next as usize) < entries.len() {
                let path = entries[next as usize].path.clone();
                pane.model.selected_path = Some(path.clone());
                pane.focus = Some(Focus::Element(Target::File(path)));
                pane.fetch_bodies(false);
                return;
            }
            if next < 0 && elements.first() == Some(&Target::Source) {
                pane.focus = Some(Focus::Element(Target::Source));
            }
            return;
        }
    }
    let elements = &elements;
    if elements.is_empty() {
        return;
    }
    let len = elements.len() as i64;
    let at = match &pane.focus {
        Some(Focus::Element(target)) => elements.iter().position(|known| known == target).map(|at| at as i64),
        _ => None,
    };
    let from = at.unwrap_or(if by > 0 { -1 } else { len });
    pane.focus = Some(Focus::Element(elements[(from + by).rem_euclid(len) as usize].clone()));
}

fn host_scroll(pane: &mut DiffPane, by: i64) {
    let Some((body_rows, content)) = pane.painted.as_ref().map(|painted| (painted.body.height as usize, painted.content_rows)) else { return };
    if pane.model.placement == Placement::Dock {
        scroll_diffs(pane, by, content, body_rows);
        return;
    }
    let most = content.saturating_sub(body_rows) as i64;
    pane.offset = (pane.offset as i64 + by).clamp(0, most.max(0)) as usize;
}

fn overflows(pane: &DiffPane) -> bool {
    pane.painted.as_ref().is_some_and(|painted| painted.content_rows > painted.body.height as usize)
}

fn close_by_person(app: &mut App) {
    let pane = &mut app.diff_pane;
    if pane.model.placement == Placement::Inline && pane.model.dialog_view == DialogView::Detail {
        pane.model.dialog_view = DialogView::List;
        pane.offset = 0;
        pane.focused = true;
        pane.focus = pane.model.selected_path.clone().map(|path| Focus::Element(Target::File(path)));
        return;
    }
    close(app, true);
}

fn resize(app: &mut App, grow: bool) {
    let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let pane = &mut app.diff_pane;
    match pane.model.placement {
        Placement::Dock => {
            let current = dock_columns(columns, pane.chosen_dock.or_else(kept_dock_columns));
            let wanted = if grow { current + DOCK_KEY_COLUMNS } else { current.saturating_sub(DOCK_KEY_COLUMNS) };
            let next = dock_columns(columns, Some(wanted));
            if next != current {
                pane.chosen_dock = Some(next);
                keep_room(Some(next), None);
            }
        }
        Placement::Inline => {
            let fullscreen = app.fullscreen;
            let current = inline_rows(rows, fullscreen, pane.chosen_inline.or_else(kept_inline_rows), pane.dialog_rows_wanted() as u16 + 2);
            let wanted = if grow { current + INLINE_KEY_ROWS } else { current.saturating_sub(INLINE_KEY_ROWS) };
            let next = inline_rows(rows, fullscreen, Some(wanted), 0);
            if next != current {
                pane.chosen_inline = Some(next);
                keep_room(None, Some(next));
            }
        }
    }
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> bool {
    if !app.diff_pane.is_open {
        return false;
    }
    if !app.diff_pane.focused {
        match kb::action(&key, app.prompt_contexts()).as_deref() {
            Some("abovePrompt:focus") => {
                app.diff_pane.focused = true;
                app.diff_pane.focus = None;
                return true;
            }
            Some("chat:cancel")
                if app.diff_pane.model.placement == Placement::Inline
                    && app.diff_pane.model.is_fullscreen == Some(false)
                    && app.input.text.is_empty()
                    && !app.streaming =>
            {
                close_by_person(app);
                return true;
            }
            _ => return false,
        }
    }
    if let Some(highlight) = app.diff_pane.select_open {
        let options = app.diff_pane.source_options();
        match kb::action(&key, &["AbovePromptSelect"]).as_deref() {
            Some("abovePrompt:highlightNext") => app.diff_pane.select_open = Some((highlight + 1).min(options.len().saturating_sub(1))),
            Some("abovePrompt:highlightPrevious") => app.diff_pane.select_open = Some(highlight.saturating_sub(1)),
            Some("abovePrompt:press") => {
                let value = options.get(highlight).cloned().unwrap_or_default();
                app.diff_pane.select_open = None;
                choose_source(&mut app.diff_pane, &value);
            }
            Some("abovePrompt:leave") => app.diff_pane.select_open = None,
            Some("abovePrompt:next") => step_ring(&mut app.diff_pane, 1),
            Some("abovePrompt:previous") => step_ring(&mut app.diff_pane, -1),
            _ => return false,
        }
        return true;
    }
    let action = kb::action(&key, &["Pane"]);
    let Some(action) = action else { return false };
    let classic = app.diff_pane.model.is_fullscreen == Some(false);
    match action.as_str() {
        "abovePrompt:next" => step_ring(&mut app.diff_pane, 1),
        "abovePrompt:previous" => step_ring(&mut app.diff_pane, -1),
        "abovePrompt:press" => match app.diff_pane.focus.clone() {
            Some(Focus::Element(target)) => press(app, &target),
            Some(Focus::Mark) => close_by_person(app),
            None => {}
        },
        "abovePrompt:leave" => {
            if classic {
                close_by_person(app);
            } else {
                app.diff_pane.focused = false;
                app.diff_pane.focus = None;
            }
        }
        "pane:scrollUp" | "pane:scrollDown" => {
            let by = if action == "pane:scrollUp" { -1 } else { 1 };
            if overflows(&app.diff_pane) {
                host_scroll(&mut app.diff_pane, by);
            } else {
                step_elements(app, by);
            }
        }
        "pane:pageUp" | "pane:pageDown" | "pane:top" | "pane:bottom" => {
            let (body, content) = app.diff_pane.painted.as_ref().map_or((1, 1), |painted| (painted.body.height as i64, painted.content_rows as i64));
            let by = match action.as_str() {
                "pane:pageUp" => -body,
                "pane:pageDown" => body,
                "pane:top" => -content,
                _ => content,
            };
            host_scroll(&mut app.diff_pane, by);
        }
        "pane:grow" => resize(app, true),
        "pane:shrink" => resize(app, false),
        "pane:close" => close_by_person(app),
        _ => return false,
    }
    true
}

fn inside(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x && column < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height
}

fn selected_lines(text: &str, path: Option<&str>) -> Option<(Value, String)> {
    if text.trim().is_empty() {
        return None;
    }
    let count = text.trim_end().lines().count();
    let mut record = json!({"type":"selected_lines_in_diff", "lineCount":count, "content":text});
    let mut location = String::new();
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        record["filePath"] = json!(path);
        let shown = crate::tools::path_display::escape_controls(path).replace('<', "&lt;").replace('>', "&gt;");
        location = format!(" (in {shown})");
    }
    let mut units = 0;
    let mut content = String::new();
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > 2000 {
            content.push_str("\n... (truncated)");
            break;
        }
        content.push(ch);
    }
    let noun = if count == 1 { "line" } else { "lines" };
    let content = crate::prompt::escape_reminder_close(&content);
    Some((record, format!("The user selected the following {count} {noun} from the diff view{location}:\n{content}\n\nThis may or may not be related to the current task.")))
}

pub(super) fn capture_selection(app: &mut App, buffer: &ratatui::buffer::Buffer, range: super::selection::Range) {
    let pane = &mut app.diff_pane;
    let Some(painted) = pane.painted.as_ref().filter(|_| pane.is_open) else { return };
    let body = painted.body;
    let (a, b) = range;
    if !inside(body, a.0, a.1) || !inside(body, b.0, b.1) {
        return;
    }
    // Restrict continuation rows to the pane, never the adjacent conversation.
    let (start, end) = if a.1 <= b.1 { (a, b) } else { (b, a) };
    let text = (start.1..=end.1).map(|row| {
        let left = if row == start.1 { start.0 } else { body.x };
        let right = if row == end.1 { end.0 } else { body.right() - 1 };
        super::selection::text(buffer, ((left, row), (right, row)))
    }).collect::<Vec<_>>().join("\n");
    let model = &pane.model;
    let path = match painted.placement {
        Placement::Inline => model.selected_path.clone(),
        Placement::Dock => {
            let shape = model.shape();
            let (segments, tops) = segments(model, &shape);
            let metrics = metrics(model, &shape, &segments, tops);
            let first = model.place.rows.saturating_sub(metrics.visible_rows);
            usize::from(start.1 - body.y).checked_sub(first).and_then(|row| {
                let at = row + model.place.top.min(metrics.max_top);
                metrics.tops.into_iter().rev().find(|(_, top)| *top <= at).map(|(path, _)| path)
            })
        }
    };
    if let Some(selection) = selected_lines(&text, path.as_deref()) {
        pane.selection = Some(selection);
    }
}

pub(super) fn wheel(app: &mut App, column: u16, row: u16, down: bool) -> bool {
    let pane = &mut app.diff_pane;
    let Some((placement, body_y, content, body)) = pane
        .painted
        .as_ref()
        .filter(|painted| pane.is_open && inside(painted.pane, column, row))
        .map(|painted| (painted.placement, painted.body.y, painted.content_rows, painted.body.height as usize))
    else {
        return false;
    };
    let by = if down { 1 } else { -1 };
    if placement == Placement::Inline {
        host_scroll(pane, by);
        return true;
    }
    let pointer = row.saturating_sub(body_y) as usize;
    let shape = pane.model.shape();
    let (segments, tops) = segments(&pane.model, &shape);
    let metrics = metrics(&pane.model, &shape, &segments, tops);
    if pointer >= metrics.list_top && pointer < metrics.list_end && shape.rows.len() > LIST_ROWS {
        scroll_list(pane, by);
    } else {
        scroll_diffs(pane, by, content, body);
    }
    true
}

pub(super) fn click(app: &mut App, column: u16, row: u16) -> bool {
    let pane = &mut app.diff_pane;
    let Some((rect, close, body_x, body_y, hits)) = pane
        .painted
        .as_ref()
        .filter(|_| pane.is_open)
        .map(|painted| (painted.pane, painted.close, painted.body.x, painted.body.y, painted.hits.clone()))
    else {
        return false;
    };
    if !inside(rect, column, row) {
        if pane.focused {
            pane.focused = false;
            pane.focus = None;
            pane.select_open = None;
        }
        return false;
    }
    if (column, row) == close {
        close_by_person(app);
        return true;
    }
    let local_row = row.saturating_sub(body_y) as usize;
    let local_column = column.saturating_sub(body_x) as usize;
    let hit = hits
        .iter()
        .find(|(at_row, start, end, _)| *at_row == local_row && local_column >= *start && local_column < *end)
        .map(|(_, _, _, target)| target.clone());
    let pane = &mut app.diff_pane;
    match hit {
        Some(target) => {
            if pane.focused {
                pane.focus = Some(Focus::Element(target.clone()));
            }
            press(app, &target);
        }
        None => {
            pane.focused = true;
            pane.focus = None;
        }
    }
    true
}

pub(super) fn sidebar_background(theme: &Theme) -> Color {
    let truecolor = !crate::bg_rv::background_session()
        && crate::daemon_client::claude_color_level(std::io::IsTerminal::is_terminal(&std::io::stdout())) >= 3;
    let rgb = |(r, g, b): (u8, u8, u8)| if truecolor { Color::Rgb(r, g, b) } else { super::markdown::color(r, g, b) };
    match theme.context_palette {
        ContextPalette::Dark | ContextPalette::DarkDaltonized => rgb((38, 38, 38)),
        ContextPalette::Light => rgb((245, 245, 245)),
        ContextPalette::LightDaltonized => rgb((235, 235, 235)),
        ContextPalette::DarkAnsi => Color::DarkGray,
        ContextPalette::LightAnsi => Color::Gray,
    }
}

pub(super) fn dock_split(app: &mut App, chat: Rect) -> (Rect, Option<Rect>) {
    if !app.diff_pane.is_open || !app.fullscreen {
        return (chat, None);
    }
    let chosen = app.diff_pane.chosen_dock.or_else(kept_dock_columns);
    let width = dock_columns(chat.width, chosen);
    let placement = if width > 0 { Placement::Dock } else { Placement::Inline };
    note_placement(&mut app.diff_pane, placement);
    if width == 0 || chat.height == 0 {
        return (chat, None);
    }
    let width = width.min(chat.width);
    (Rect { width: chat.width - width, ..chat }, Some(Rect { x: chat.x + chat.width - width, width, ..chat }))
}

fn note_placement(pane: &mut DiffPane, placement: Placement) {
    if pane.model.placement != placement {
        pane.model.placement = placement;
        pane.fetch_bodies(false);
    }
}

fn into_lines(rows: Vec<Row>, columns: usize, background: Option<Color>) -> (Vec<Line<'static>>, Vec<(usize, usize, usize, Target)>) {
    let mut lines = Vec::with_capacity(rows.len());
    let mut hits = Vec::new();
    for (index, row) in rows.into_iter().enumerate() {
        let row = clip(row, columns);
        for (start, end, target) in row.hits {
            hits.push((index, start, end, target));
        }
        let mut spans = row.spans;
        if let Some(background) = background {
            for span in &mut spans {
                if span.style.bg.is_none() {
                    span.style = span.style.bg(background);
                }
            }
        }
        lines.push(Line::from(spans));
    }
    (lines, hits)
}

fn focusables(hits: &[(usize, usize, usize, Target)]) -> Vec<Target> {
    let mut out: Vec<Target> = Vec::new();
    for (_, _, _, target) in hits {
        if !out.contains(target) {
            out.push(target.clone());
        }
    }
    out
}

pub(super) fn draw_dock(app: &mut App, f: &mut Frame, dock: Rect) {
    let theme = app.theme.clone();
    let background = sidebar_background(&theme);
    f.render_widget(Clear, dock);
    let fill = Paragraph::new("").style(Style::default().bg(background));
    f.render_widget(fill, dock);
    let lit = app.diff_pane.focused;
    let grip_style = if lit { Style::default().fg(theme.suggestion) } else { Style::default().add_modifier(Modifier::DIM) };
    let grip: Vec<Line> = (0..dock.height).map(|_| Line::from(Span::styled("\u{2502}", grip_style.bg(background)))).collect();
    f.render_widget(Paragraph::new(grip), Rect { width: 1, ..dock });
    let width = dock.width.saturating_sub(1);
    if width == 0 || dock.height == 0 {
        return;
    }
    let pane_rect = Rect { x: dock.x + 1, width, ..dock };
    let body = Rect { y: pane_rect.y + 1, height: pane_rect.height.saturating_sub(2), ..pane_rect };
    let columns = (width as usize).saturating_sub(RIGHT_PADDING).max(1);
    let close_hint = !app.diff_pane.focused && !app.dialog_active();
    let pane = &mut app.diff_pane;
    pane.model.place.columns = columns;
    pane.model.place.rows = body.height as usize;
    let rows = {
        let mut paint = pane.paint(&theme, columns, body.height as usize);
        paint.close_hint = close_hint;
        pane.dock_rows(&paint)
    };
    let (lines, hits) = into_lines(rows, columns, Some(background));
    let content_rows = lines.len();
    let mark_focused = pane.focused && pane.focus == Some(Focus::Mark);
    let mark_style = if mark_focused { Style::default().add_modifier(Modifier::REVERSED) } else { theme.dim_style() };
    let close = (pane_rect.x + width.saturating_sub(2), pane_rect.y);
    f.render_widget(Paragraph::new(Line::from(Span::styled(CLOSE_MARK, mark_style.bg(background)))), Rect { x: close.0, y: close.1, width: 1, height: 1 });
    let shown: Vec<Line> = lines.into_iter().take(body.height as usize).collect();
    f.render_widget(Paragraph::new(shown), Rect { width: columns as u16, ..body });
    pane.painted = Some(Painted {
        placement: Placement::Dock,
        pane: dock,
        body: Rect { width: columns as u16, ..body },
        close,
        focusables: focusables(&hits),
        hits,
        content_rows,
    });
}

pub(super) fn inline_lines(app: &mut App, width: u16, height: u16) -> Vec<Line<'static>> {
    if !app.diff_pane.is_open || (app.fullscreen && placement_for(app, width) == Placement::Dock) {
        return Vec::new();
    }
    note_placement(&mut app.diff_pane, Placement::Inline);
    let theme = app.theme.clone();
    let fullscreen = app.fullscreen;
    let pane = &mut app.diff_pane;
    let columns = (width as usize).saturating_sub(4).max(1);
    let wanted = pane.dialog_rows_wanted() as u16 + 2;
    let total = inline_rows(height, fullscreen, pane.chosen_inline.or_else(kept_inline_rows), wanted);
    let body_rows = total.saturating_sub(2) as usize;
    pane.model.place.columns = columns;
    pane.model.place.rows = body_rows;
    let rows = {
        let paint = pane.paint(&theme, columns, body_rows);
        if pane.model.is_fullscreen != Some(false) && pane.columns.is_some_and(|columns| columns < MIN_COLUMNS) {
            vec![paint.dim_line(TOO_NARROW)]
        } else {
            pane.dialog_rows(&paint)
        }
    };
    let mut rows = rows;
    let reader = super::panel::screen_reader_mode();
    if reader {
        rows.retain(|row| row.width() > 0);
    }
    let (lines, hits) = into_lines(rows, columns, None);
    let content_rows = lines.len();
    let shown_rows = body_rows.min(content_rows);
    pane.offset = pane.offset.min(content_rows.saturating_sub(shown_rows));
    let border = if pane.focused { Style::default() } else { theme.dim_style() };
    let inner = width.saturating_sub(2) as usize;
    let mark_style = if pane.focused && pane.focus == Some(Focus::Mark) { Style::default().add_modifier(Modifier::REVERSED) } else { theme.dim_style() };
    let mark_at = inner.saturating_sub(2);
    let mut top = vec![Span::styled("\u{256d}", border), Span::styled("\u{2500}".repeat(mark_at), border)];
    top.push(Span::styled(CLOSE_MARK, mark_style));
    top.push(Span::styled("\u{2500}".repeat(inner.saturating_sub(mark_at + 1)), border));
    top.push(Span::styled("\u{256e}", border));
    let mut out = if reader { Vec::new() } else { vec![Line::from(top)] };
    for line in lines.into_iter().skip(pane.offset).take(shown_rows) {
        if reader {
            out.push(line);
            continue;
        }
        let used = line.width();
        let mut spans = vec![Span::styled("\u{2502}", border), Span::raw(" ")];
        spans.extend(line.spans);
        spans.push(Span::raw(" ".repeat(columns.saturating_sub(used))));
        spans.push(Span::raw(" "));
        spans.push(Span::styled("\u{2502}", border));
        out.push(Line::from(spans));
    }
    if reader {
        out.push(Line::from("close panel"));
    } else {
        out.push(Line::from(vec![
            Span::styled("\u{2570}", border),
            Span::styled("\u{2500}".repeat(inner), border),
            Span::styled("\u{256f}", border),
        ]));
    }
    let offset = pane.offset;
    let hits: Vec<(usize, usize, usize, Target)> = hits
        .into_iter()
        .filter(|(row, ..)| *row >= offset && *row < offset + shown_rows)
        .map(|(row, start, end, target)| (row - offset, start, end, target))
        .collect();
    let all = focusables(&hits);
    if pane.focused && pane.focus.is_none() {
        let selected = pane.model.selected_path.clone().map(Target::File);
        pane.focus = selected.filter(|target| all.contains(target)).or_else(|| all.iter().find(|target| matches!(target, Target::File(_))).cloned()).map(Focus::Element);
    }
    pane.painted = Some(Painted {
        placement: Placement::Inline,
        pane: Rect { x: 0, y: 0, width, height: out.len() as u16 },
        body: Rect { x: if reader { 0 } else { 2 }, y: u16::from(!reader), width: columns as u16, height: shown_rows as u16 },
        close: if reader { (0, shown_rows as u16) } else { ((1 + mark_at) as u16, 0) },
        focusables: all,
        hits,
        content_rows,
    });
    if !reader {
        out.push(Line::default());
    }
    out
}

pub(super) fn place_inline(app: &mut App, area: Rect) {
    if let Some(painted) = app.diff_pane.painted.as_mut().filter(|painted| painted.placement == Placement::Inline) {
        painted.pane.x += area.x;
        painted.pane.y += area.y;
        painted.body.x += area.x;
        painted.body.y += area.y;
        painted.close = (painted.close.0 + area.x, painted.close.1 + area.y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_lines_in_diff_ignores_blank_selections_and_counts_trimmed_lines() {
        assert!(selected_lines(" \n", Some("a")).is_none());
        let (row, text) = selected_lines("+ok\n", Some("a.rs")).unwrap();
        assert_eq!(row["lineCount"], 1);
        assert_eq!(text, "The user selected the following 1 line from the diff view (in a.rs):\n+ok\n\n\nThis may or may not be related to the current task.");
        assert_eq!(selected_lines("-x\n+y", None).unwrap().1, "The user selected the following 2 lines from the diff view:\n-x\n+y\n\nThis may or may not be related to the current task.");
    }

    #[tokio::test]
    async fn the_open_inline_pane_takes_the_shortcuts_hint() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("diff-pane-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.mode = crate::permissions::Mode::Manual;
        assert!(!takes_prompt_keys(&app));
        assert!(app.manual_status(110).1.contains("? for shortcuts") || app.status_line_configured());
        app.diff_pane.is_open = true;
        app.diff_pane.model.placement = Placement::Inline;
        assert!(takes_prompt_keys(&app));
        assert!(!app.manual_status(110).1.contains("? for shortcuts"));
        app.diff_pane.model.placement = Placement::Dock;
        assert!(!takes_prompt_keys(&app));
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }

    #[test]
    fn reader_diff_announces_the_selected_file_next_to_its_stats() {
        let theme = Theme::for_name("dark");
        let paint = Paint { theme: &theme, columns: 88, rows: 20, focus: None, has_turns: false, source_label: String::new(), select_open: None, select_options: Vec::new(), close_hint: false, opaque_bg: false };
        let entry = Entry { path: "b.txt".into(), display_path: "b.txt".into(), added: 1, removed: 1, is_binary: false, is_untracked: false, body: None };
        super::super::panel::set_screen_reader(Some(true));
        let row = paint.dialog_row(&entry, None, true);
        super::super::panel::set_screen_reader(None);
        let shown: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(shown, "❯ b.txt +1 -1");
    }

    #[test]
    fn dock_takes_its_default_share() {
        assert_eq!(dock_columns(109, None), 0);
        assert_eq!(dock_columns(110, None), 40);
        assert_eq!(dock_columns(144, None), 64);
        assert_eq!(dock_columns(240, None), 90);
        assert_eq!(dock_columns(144, Some(10)), 24);
    }

    #[test]
    fn store_file_is_named_as_the_engine_names_it() {
        let name = store_path().file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("cc-plugin-diff_builtin-"));
        assert_eq!(name.len(), "cc-plugin-diff_builtin-".len() + 12 + ".json".len());
    }

    #[test]
    fn long_hunks_split_under_the_budget() {
        let hunk = Hunk { old_start: 1, new_start: 1, lines: (0..50).map(|n| format!("+{}", "x".repeat(n * 10))).collect() };
        let (pieces, cut) = split_hunk(hunk, 1000);
        assert!(!cut);
        assert!(pieces.iter().all(|piece| source_len(piece) <= 1000));
        assert_eq!(pieces.iter().map(|piece| piece.lines.len()).sum::<usize>(), 50);
    }

    #[test]
    fn split_hunk_budgets_count_digits_and_zero_side_offsets() {
        let hunk = Hunk { old_start: 10, new_start: 9, lines: vec!["+界".into(); 10] };
        let (pieces, cut) = split_hunk(hunk, 45);
        assert!(!cut);
        assert_eq!(pieces.iter().map(header).collect::<Vec<_>>(), ["@@ -9,0 +9,9 @@", "@@ -9,0 +18,1 @@"]);

        let hunk = Hunk { old_start: 10, new_start: 9, lines: vec!["+界abc".into(), "-xx".into(), " z".into()] };
        let (pieces, cut) = split_hunk(hunk, 19);
        assert!(cut);
        assert_eq!(pieces.iter().map(header).collect::<Vec<_>>(), ["@@ -9,0 +9,1 @@", "@@ -10,1 +9,0 @@", "@@ -11,1 +10,1 @@"]);
        assert_eq!(pieces[0].lines, ["+界a"]);
        assert_eq!(pieces[1].lines, ["-x"]);
        assert_eq!(pieces[2].lines, [" "]);
    }

    #[test]
    fn asked_diffs_are_cut_by_lines() {
        let text = format!("head\n{}", "line\n".repeat(20));
        let cut = fit_ask(&text, 80).unwrap();
        assert!(cut.ends_with(ASK_CUT_NOTE));
        assert!(fit_ask("one very long line", 5).is_none());
    }

    #[test]
    fn words_wrap_and_break() {
        assert_eq!(wrap_words("No changes this session", 10), vec!["No changes", " this ", "session"]);
    }

    #[test]
    fn the_pre_session_toggle_wraps_its_label_whole() {
        let theme = Theme::for_name("dark");
        let paint = Paint { theme: &theme, columns: 39, rows: 36, focus: None, has_turns: false, source_label: String::new(), select_open: None, select_options: Vec::new(), close_hint: false, opaque_bg: false };
        let rows = paint.toggle("+3 files edited before this session (show)", Target::PreSession);
        let text: Vec<String> = rows.iter().map(|row| row.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, ["+3 files edited before this session", "(show)"]);
        assert_eq!(rows[1].hits, vec![(0, 6, Target::PreSession)]);
        let pane = DiffPane::default();
        let out = pane.centered(&paint, vec![Row::default()], &["No changes this session".to_string()], Some(rows));
        let drawn: Vec<String> = out.iter().map(|row| row.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(out.len(), 36, "{drawn:#?}");
        assert_eq!(drawn[32..], ["", "+3 files edited before this session", "(show)", ""]);
    }

    #[test]
    fn read_denied_files_leave_the_list_and_name_the_empty_state() {
        let file = |path: &str| FileStat {
            path: path.into(),
            renamed_from: None,
            added: 1,
            removed: 0,
            is_binary: false,
            is_untracked: false,
            is_pre_session: false,
            status: None,
        };
        let mut model = Model {
            data: Some(DiffData {
                repository: git::Repository { toplevel: "/r".into(), git_dir: "/r/.git".into(), common_dir: "/r/.git".into() },
                mode: Mode::Uncommitted,
                stats: git::Stats { files_count: 2, lines_added: 2, lines_removed: 0 },
                files: vec![file("secret.env"), file("src/foo.test.ts")],
                source: git::Source::WorkingTree { base: "HEAD".into() },
                base_ref: "HEAD".into(),
                is_unborn: false,
                stale_paths: Vec::new(),
                is_untracked_withheld: false,
            }),
            ..Model::default()
        };
        model.denied.insert("secret.env".into());
        let shape = model.shape();
        assert!(shape.rows.is_empty());
        if git::is_noise("src/foo.test.ts") {
            assert_eq!(shape.message, ["Only hidden files changed", "Read-denied, test, and generated files are hidden in this panel"]);
        }
        model.data.as_mut().unwrap().files.pop();
        assert_eq!(model.shape().message, ["Only read-denied files changed", "Read-denied files are hidden in this panel"]);
    }

    #[test]
    fn an_asked_diff_is_vouched_for_only_where_its_file_resolves_cleanly() {
        let root = std::env::temp_dir().join(format!("diff-ask-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Team-Downloads")).unwrap();
        std::fs::write(root.join("kept.rs"), "x").unwrap();
        std::fs::write(root.join(".draft.rs.lock.json"), "{}").unwrap();
        let at = |name: &str| root.join(name).to_string_lossy().into_owned();
        assert!(attachable(&at("kept.rs")));
        assert!(attachable(&at("fresh.rs")));
        assert!(attachable(&at("new/dir/fresh.rs")));
        assert!(!attachable(&at("draft.rs")));
        assert!(!attachable(&at("Team-Downloads/kept.rs")));
        assert!(!attachable(&format!(" {}", at("kept.rs"))));
        assert!(!attachable("relative.rs"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn slow_git_reads_space_the_next_refresh_out() {
        let ms = Duration::from_millis;
        assert_eq!(rest_after(ms(100), 0), None);
        assert_eq!(rest_after(ms(2_000), 0), Some(ms(2_000)));
        assert_eq!(rest_after(ms(45_000), 0), Some(ms(30_000)));
        assert_eq!(rest_after(ms(6_000), 1), Some(ms(10_000)));
        assert_eq!(rest_after(ms(6_000), 3), Some(ms(40_000)));
        assert_eq!(rest_after(ms(6_000), 9), Some(ms(60_000)));
        let mut pane = DiffPane::default();
        pane.rest_after_read(ms(6_000), false);
        pane.rest_after_read(ms(6_000), false);
        assert_eq!(pane.slow_misses, 2);
        assert!(pane.rest_until.is_some_and(|until| until > Instant::now() + ms(19_000)));
        pane.rest_after_read(ms(20), true);
        assert_eq!((pane.slow_misses, pane.rest_until), (0, None));
    }

    #[test]
    fn a_files_hunks_colour_their_code_by_its_path() {
        let mut model = Model {
            data: Some(DiffData {
                repository: git::Repository { toplevel: "/r".into(), git_dir: "/r/.git".into(), common_dir: "/r/.git".into() },
                mode: Mode::Uncommitted,
                stats: git::Stats { files_count: 1, lines_added: 1, lines_removed: 1 },
                files: vec![FileStat { path: "src/a.rs".into(), renamed_from: None, added: 1, removed: 1, is_binary: false, is_untracked: false, is_pre_session: false, status: None }],
                source: git::Source::WorkingTree { base: "HEAD".into() },
                base_ref: "HEAD".into(),
                is_unborn: false,
                stale_paths: Vec::new(),
                is_untracked_withheld: false,
            }),
            ..Model::default()
        };
        model.place.columns = 80;
        let lines = [" fn main() {", "-    let total = 1;", "+    let total = 2;", " }"].map(String::from).to_vec();
        model.bodies.insert("src/a.rs".into(), Some(Body { hunks: vec![Hunk { old_start: 1, new_start: 1, lines }], is_truncated: false, is_large: false }));
        let shape = model.shape();
        let (segments, _) = segments(&model, &shape);
        let (hunk, path) = segments.iter().find_map(|segment| match segment {
            Segment::Hunk { hunk, path, .. } => Some((hunk, path)),
            _ => None,
        }).expect("a hunk segment");
        assert_eq!(path, "src/a.rs");
        let theme = Theme::for_name_with_color_level("dark", 3);
        let paint = Paint { theme: &theme, columns: 80, rows: 40, focus: None, has_turns: false, source_label: String::new(), select_open: None, select_options: Vec::new(), close_hint: false, opaque_bg: false };
        let rows = paint.code(hunk, path);
        let fg = |row: &Row, text: &str| row.spans.iter().find(|span| span.content == text).unwrap_or_else(|| panic!("{text:?} in {:?}", row.spans)).style.fg;
        assert_eq!(fg(&rows[0], "fn"), Some(ratatui::style::Color::Rgb(102, 217, 239)), "the storage keyword takes Monokai's cyan");
        assert_eq!(fg(&rows[2], "let"), Some(ratatui::style::Color::Rgb(102, 217, 239)));
    }
}
