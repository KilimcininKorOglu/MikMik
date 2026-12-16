use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::{KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use super::App;
use crate::bash_guards::worktree::paths;
use crate::keybindings as kb;

const MIN_COLUMNS: u16 = 110;
const CONTEXT_ROWS: usize = 8;
const READ_CAP: u64 = 1_000_000;
const IMAGE_HEAD: usize = 65_536;
const PREVIEW_LIMIT: u64 = 52_428_800;
const PREVIEW_APP: &str = "/System/Applications/Preview.app";
const COPIED_FOR: Duration = Duration::from_millis(2000);
const DISPATCH_DELAY: Duration = Duration::from_millis(500);
const WHEEL_ROWS: i64 = 3;
pub(super) const MARK_TAG: u8 = 0xC2;
const PATH_HIDDEN: &str = "Path hidden (unsupported characters)";
const LINE_MARK: &str = "\u{258e}";
const TAB_WIDTH: usize = 4;

static SCOPE: parking_lot::RwLock<Option<String>> = parking_lot::RwLock::new(None);
static FOCUS_SEEN: AtomicBool = AtomicBool::new(false);
static MARKS: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
static LISTINGS: LazyLock<parking_lot::Mutex<HashMap<String, HashMap<String, Kind>>>> = LazyLock::new(Default::default);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Other,
}

static PROSE_PATH: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?m)(^|[\s(])(/?[A-Za-z0-9_@.-]+(?:/[A-Za-z0-9_@.-]+)+\.[A-Za-z]{1,8}(?::[0-9]+)?)(?=[\s).,;:!?]|$)").expect("prose path pattern")
});
static PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(/?[A-Za-z0-9_@.-]+(?:/[A-Za-z0-9_@.-]+)+\.[A-Za-z]{1,8})(?::([0-9]+))?$").expect("path pattern")
});
static NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^([A-Za-z0-9_@.-]+\.[A-Za-z]{1,8})(?::([0-9]+))?$").expect("name pattern"));

pub(super) fn note_focus_report() {
    FOCUS_SEEN.store(true, Ordering::Relaxed);
}

fn mouse_clicks_on() -> bool {
    super::mouse_mode::mode() == super::mouse_mode::Mode::Full
}

fn editor_terminal() -> bool {
    super::link_click::Terminal::current().opens_links_itself()
}

const PROFILES: [(&[&str], Option<&str>); 19] = [
    (&["apple_terminal"], None),
    (&["vscode", "codium"], Some("xterm.js")),
    (&["cursor", "windsurf", "antigravity"], Some("xterm.js")),
    (&["xterm.js"], None),
    (&["tmux", "tmux-256color"], None),
    (&["ghostty", "xterm-ghostty"], None),
    (&["vte", "vte-based", "gnome-terminal", "terminator", "tilix"], None),
    (&["kitty", "xterm-kitty"], None),
    (&["konsole"], None),
    (&["wezterm"], None),
    (&["alacritty"], None),
    (&["xterm"], None),
    (&["foot", "foot-extra"], None),
    (&["zellij"], None),
    (&["screen"], None),
    (&["rxvt", "rxvt-unicode-256color"], None),
    (&["mlterm"], None),
    (&["st-256color"], None),
    (&["eterm-color"], None),
];

fn profile(name: Option<&str>) -> Option<(&'static [&'static str], Option<&'static str>)> {
    let name = name?.to_lowercase();
    PROFILES.iter().copied().find(|(names, _)| names.contains(&name.as_str()))
}

fn terminal_profile(reply: Option<&str>, term: Option<&str>, multiplexer: Option<&str>, terminal: Option<&str>) -> Option<&'static str> {
    let candidates: Vec<Option<&str>> = match reply.and_then(|reply| reply.split([' ', '(']).next()) {
        Some(word) => vec![if profile(terminal).and_then(|(_, library)| library) == Some(word) { terminal } else { Some(word) }],
        None if term == Some("xterm") => vec![multiplexer],
        None if term == Some("screen") => vec![multiplexer, terminal],
        None => vec![term, multiplexer, terminal],
    };
    candidates.into_iter().find_map(profile).map(|(names, _)| names[0])
}

pub(super) fn renderer_terminal() -> String {
    let env = |name: &str| crate::config::launch_env(name).filter(|value| !value.is_empty());
    if env("CLAUDE_BG_BACKEND").as_deref() == Some("daemon") {
        return "background".into();
    }
    if env("WT_SESSION").is_some() || crate::platform::platform() == crate::platform::Platform::Wsl {
        return "windows".into();
    }
    if env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return "jetbrains".into();
    }
    let multiplexer = match crate::bg_rv::attacher() {
        Some(attacher) => attacher.mux,
        None => ["TMUX", "STY", "ZELLIJ"].iter().zip(["tmux", "screen", "zellij"]).find(|(name, _)| env(name).is_some()).map(|(_, mux)| mux.to_string()),
    };
    let reply = super::term_query::version_reply();
    let terminal = crate::daemon_client::terminal_name();
    let named = terminal_profile(reply.as_deref(), env("TERM").as_deref(), multiplexer.as_deref(), terminal.as_deref()).map(str::to_string);
    named.or_else(|| reply.as_deref().and_then(|reply| reply.split([' ', '(']).next()).map(str::to_string)).or(terminal).unwrap_or_else(|| "unknown".into()).to_lowercase()
}

pub(super) fn dotted_marks() -> bool {
    draws_dotted(&renderer_terminal())
}

fn draws_dotted(terminal: &str) -> bool {
    ["alacritty", "cursor", "foot", "ghostty", "iterm", "kitty", "vscode", "wezterm"].iter().any(|prefix| terminal.starts_with(prefix))
}

fn marks_on(app: &App, columns: u16) -> bool {
    app.fullscreen
        && mouse_clicks_on()
        && FOCUS_SEEN.load(Ordering::Relaxed)
        && columns >= MIN_COLUMNS
        && !editor_terminal()
        && !app.remote_attached()
}

pub(super) fn begin(app: &mut App, columns: u16) {
    *SCOPE.write() = marks_on(app, columns).then(|| app.cwd.to_string_lossy().into_owned());
    if app.dialog_active() {
        if let Some(view) = app.file_view.as_mut() {
            view.has_keys = false;
        }
    }
}

pub(super) fn scope_key() -> Option<String> {
    SCOPE.read().clone()
}

fn mark_style(url: String) -> Option<Style> {
    let mut marks = MARKS.lock();
    let id = match marks.iter().position(|known| *known == url) {
        Some(id) => id,
        None if marks.len() < 1 << 16 => {
            marks.push(url);
            marks.len() - 1
        }
        None => return None,
    };
    Some(Style::default().add_modifier(Modifier::UNDERLINED).underline_color(Color::Rgb(MARK_TAG, (id >> 8) as u8, id as u8)))
}

pub(super) fn mark_url(id: usize) -> Option<String> {
    MARKS.lock().get(id).cloned()
}

fn dot_segment(path: &str) -> bool {
    path.split('/').any(|segment| segment == "." || segment == "..")
}

fn extension(path: &str) -> String {
    Path::new(path).extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn image_extension(path: &str) -> bool {
    matches!(extension(path).as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
}

fn binary_extension(path: &str) -> bool {
    crate::tools::READ_BINARY_EXTENSIONS.contains(&extension(path).as_str())
}

fn binary_not_image(path: &str) -> bool {
    binary_extension(path) && !image_extension(path)
}

fn inside(path: &str, folder: &str) -> bool {
    path == folder || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/') || folder.ends_with('/'))
}

fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn listed(abs: &str, text: &str, folder: &str) -> bool {
    if !inside(abs, folder) {
        return false;
    }
    let mut listings = LISTINGS.lock();
    let listing = listings.entry(folder.to_string()).or_insert_with(|| {
        let mut entries = HashMap::new();
        let canonical = crate::platform::canonicalize(folder).ok().filter(|real| real.as_os_str() == folder);
        if let Some(real) = canonical {
            if let Ok(read) = std::fs::read_dir(real) {
                for entry in read.flatten() {
                    let kind = match entry.file_type() {
                        Ok(kind) if kind.is_file() => Kind::File,
                        Ok(kind) if kind.is_dir() => Kind::Dir,
                        _ => Kind::Other,
                    };
                    entries.insert(entry.file_name().to_string_lossy().into_owned(), kind);
                }
            }
        }
        entries
    });
    let relative = abs.get(folder.len()..).unwrap_or("").trim_start_matches('/');
    let mut segments = relative.split('/');
    let first = segments.next().unwrap_or("");
    let Some(kind) = listing.get(first) else { return false };
    if segments.next().is_none() {
        *kind != Kind::Dir
    } else {
        *kind != Kind::File && text.contains('/')
    }
}

fn target(path: &str, line: Option<&str>, text: &str, folder: &str) -> Option<String> {
    if dot_segment(path) || binary_not_image(path) {
        return None;
    }
    let abs = paths::resolve(folder, path);
    if !inside(&abs, folder) {
        return None;
    }
    let url = super::md_link::path_url(&abs)?;
    if !listed(&abs, text, folder) {
        return None;
    }
    let within = if Path::new(path).is_absolute() { String::new() } else { format!("?in={}", encode_component(folder)) };
    let line = line.map(|line| format!("#L{line}")).unwrap_or_default();
    Some(format!("{url}{within}{line}"))
}

pub(super) fn prose_marks(text: &str) -> Vec<(String, Option<Style>)> {
    let Some(folder) = SCOPE.read().clone() else {
        return vec![(text.to_string(), None)];
    };
    let mut out = Vec::new();
    let mut at = 0;
    for captures in PROSE_PATH.captures_iter(text).flatten() {
        let Some(found) = captures.get(2) else { continue };
        let Some(parts) = PATH.captures(found.as_str()) else { continue };
        let path = parts.get(1).map_or("", |path| path.as_str());
        let line = parts.get(2).map(|line| line.as_str());
        let Some(style) = target(path, line, found.as_str(), &folder).and_then(mark_style) else { continue };
        if found.start() > at {
            out.push((text[at..found.start()].to_string(), None));
        }
        out.push((found.as_str().to_string(), Some(style)));
        at = found.end();
    }
    if at < text.len() || out.is_empty() {
        out.push((text[at..].to_string(), None));
    }
    out
}

pub(super) fn code_mark(code: &str) -> Option<Style> {
    let folder = SCOPE.read().clone()?;
    let parts = PATH.captures(code).or_else(|| NAME.captures(code))?;
    let path = parts.get(1)?.as_str();
    target(path, parts.get(2).map(|line| line.as_str()), code, &folder).and_then(mark_style)
}

static PRESSES: AtomicU64 = AtomicU64::new(0);
static WAITING: parking_lot::Mutex<Vec<(Instant, u64, Opening)>> = parking_lot::Mutex::new(Vec::new());
static REDRAW: AtomicBool = AtomicBool::new(false);
static RELOAD_PENDING: AtomicBool = AtomicBool::new(false);
const RELOAD_DELAY: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Opening {
    path: String,
    line: Option<usize>,
    within: Option<String>,
}

pub(super) fn note_press() {
    PRESSES.fetch_add(1, Ordering::SeqCst);
}

fn can_show(app: &App, columns: u16) -> bool {
    app.fullscreen && !app.remote_attached() && !super::teams_view::viewing_any(app) && columns >= MIN_COLUMNS && in_git_repo(&app.cwd)
}

fn in_git_repo(cwd: &Path) -> bool {
    static KNOWN: LazyLock<parking_lot::Mutex<HashMap<std::path::PathBuf, bool>>> = LazyLock::new(Default::default);
    *KNOWN.lock().entry(cwd.to_path_buf()).or_insert_with(|| crate::config::is_git_repo(cwd))
}

fn folder(app: &App) -> String {
    app.cwd.to_string_lossy().into_owned()
}

fn unshowable(path: &str) -> bool {
    path.chars().any(|ch| ch.is_control() || ('\u{80}'..='\u{9f}').contains(&ch))
}

fn opening(app: &App, url: &str, columns: u16) -> Option<Opening> {
    let rest = url.get(..5).filter(|head| head.eq_ignore_ascii_case("file:")).map(|_| &url[5..])?;
    let rest = rest.strip_prefix("//")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let rest = &rest[slash..];
    let (rest, hash) = rest.split_once('#').map_or((rest, ""), |(rest, hash)| (rest, hash));
    let (path, query) = rest.split_once('?').map_or((rest, ""), |(path, query)| (path, query));
    let line = hash.strip_prefix('L').filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()));
    let line = match (hash.is_empty(), line) {
        (true, _) => None,
        (false, Some(digits)) => digits.parse().ok(),
        (false, None) => None,
    };
    if path.to_ascii_lowercase().contains("%2f") {
        return None;
    }
    let [path, _] = super::md_link::decoded(path);
    let root = folder(app);
    if !inside(&path, &root) {
        return None;
    }
    let base = Path::new(&path).file_name().map_or("", |name| name.to_str().unwrap_or(""));
    if base.is_empty() || binary_not_image(&path) || unshowable(&path) || !can_show(app, columns) {
        return None;
    }
    let within = query.split('&').find_map(|pair| pair.strip_prefix("in=")).map(|value| super::md_link::decoded(value)[0].clone());
    Some(Opening { path, line, within })
}

pub(super) fn clicked(app: &App, url: &str, mark: bool, osc_link: bool, modifiers: KeyModifiers) -> bool {
    let terminal = super::link_click::Terminal::current();
    let web = url.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("http:")) || url.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("https:"));
    let ours = !terminal.opens_links_itself() && (mark || !terminal.desktop_host() || !(web || osc_link));
    if !ours || modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return false;
    }
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    let Some(open) = opening(app, url, columns) else { return false };
    let presses = PRESSES.load(Ordering::SeqCst);
    let mut waiting = WAITING.lock();
    waiting.clear();
    waiting.push((Instant::now() + DISPATCH_DELAY, presses, open));
    true
}

pub(super) fn service(app: &mut App) {
    let now = Instant::now();
    let due: Vec<(u64, Opening)> = {
        let mut waiting = WAITING.lock();
        let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *waiting).into_iter().partition(|(at, _, _)| *at <= now);
        *waiting = kept;
        due.into_iter().map(|(_, presses, open)| (presses, open)).collect()
    };
    for (presses, open) in due {
        if presses == PRESSES.load(Ordering::SeqCst) {
            open_clicked(app, open);
        }
    }
    if let Some(view) = app.file_view.as_mut() {
        view.poll_preview();
        view.poll_load();
    }
    let sequence = crate::checkpoints::track_sequence();
    let reload = app.file_view.as_mut().is_some_and(|view| view.reload_due(sequence, now));
    if reload {
        if let Some(mut view) = app.file_view.take() {
            view.applied = sequence;
            start_load(app, &mut view);
            app.file_view = Some(view);
        }
    }
    RELOAD_PENDING.store(app.file_view.as_ref().is_some_and(|view| view.applied != sequence), Ordering::Relaxed);
}

pub(super) fn waiting() -> bool {
    !WAITING.lock().is_empty() || REDRAW.swap(false, Ordering::Relaxed) || RELOAD_PENDING.load(Ordering::Relaxed)
}

fn open_clicked(app: &mut App, open: Opening) {
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    if !can_show(app, columns) {
        return;
    }
    let root = folder(app);
    let mut candidates = vec![open.path.clone()];
    let mut from = open.within.clone().unwrap_or_else(|| root.clone());
    let relative = relative(&from, &open.path);
    while inside(&from, &root) && from.len() > root.len() {
        from = Path::new(&from).parent().map_or_else(|| "/".to_string(), |parent| parent.to_string_lossy().into_owned());
        candidates.push(paths::resolve(&from, &relative));
    }
    let chosen = candidates.iter().find(|candidate| readable(app, candidate, &root)).cloned().unwrap_or(open.path);
    show(app, chosen, open.line);
}

fn relative(from: &str, to: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|part| !part.is_empty()).collect();
    let to: Vec<&str> = to.split('/').filter(|part| !part.is_empty()).collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

fn readable(app: &App, path: &str, root: &str) -> bool {
    inside(path, root) && !denied(&app.rt, path) && canonical(&app.rt, path, root).is_some()
}

fn denied(rt: &crate::tools::Runtime, path: &str) -> bool {
    crate::turn_reminders::read_denied(rt, Path::new(path))
}

fn canonical(rt: &crate::tools::Runtime, path: &str, root: &str) -> Option<String> {
    let real = crate::platform::canonicalize(path).ok()?.to_string_lossy().into_owned();
    let root = crate::platform::canonicalize(root).map_or_else(|_| root.to_string(), |real| real.to_string_lossy().into_owned());
    (inside(&real, &root) && !unshowable(&real) && !denied(rt, &real)).then_some(real)
}

fn show(app: &mut App, path: String, line: Option<usize>) {
    if app.file_view.as_ref().is_some_and(|view| view.path == path && view.line == line) {
        return;
    }
    let has_keys = app.file_view.as_ref().is_some_and(|view| view.has_keys);
    let mut view = FileView::new(path, line);
    view.has_keys = has_keys;
    start_load(app, &mut view);
    app.file_view = Some(view);
}

fn start_load(app: &App, view: &mut FileView) {
    let slot = Arc::new(parking_lot::Mutex::new(None));
    view.loading = Some(slot.clone());
    let (rt, root, path) = (app.rt.clone(), folder(app), view.path.clone());
    std::thread::spawn(move || {
        let loaded = load(&rt, &root, &path);
        *slot.lock() = Some(loaded);
        REDRAW.store(true, Ordering::Relaxed);
    });
}

pub(super) fn close(app: &mut App) {
    app.file_view = None;
}

#[derive(Clone, Debug, PartialEq)]
enum Load {
    Loading,
    Ready { lines: Vec<String> },
    Error,
    Binary,
    Image { real: String, format: &'static str, dimensions: Option<(u32, u32)>, bytes: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Preview {
    Idle,
    Opening,
    Opened,
    Failed,
}

#[derive(Clone, Copy, Debug, Default)]
struct Painted {
    pane: Rect,
    back: Rect,
    header: Rect,
    preview: Option<Rect>,
    body_rows: usize,
    content_rows: usize,
}

#[derive(Debug)]
pub(super) struct FileView {
    path: String,
    line: Option<usize>,
    has_keys: bool,
    load: Load,
    anchor: Option<(usize, i64)>,
    copied_at: Option<Instant>,
    hover: Option<(u16, u16)>,
    preview: Preview,
    preview_result: Option<Arc<parking_lot::Mutex<Option<bool>>>>,
    loading: Option<Arc<parking_lot::Mutex<Option<Load>>>>,
    painted: Option<Painted>,
    applied: u64,
    watched: (u64, Instant),
}

impl FileView {
    fn new(path: String, line: Option<usize>) -> FileView {
        FileView {
            path,
            line,
            has_keys: false,
            load: Load::Loading,
            anchor: None,
            copied_at: None,
            hover: None,
            preview: Preview::Idle,
            preview_result: None,
            loading: None,
            painted: None,
            applied: crate::checkpoints::track_sequence(),
            watched: (crate::checkpoints::track_sequence(), Instant::now()),
        }
    }

    fn reload_due(&mut self, sequence: u64, now: Instant) -> bool {
        if self.watched.0 != sequence {
            self.watched = (sequence, now);
        }
        self.applied != sequence && now.saturating_duration_since(self.watched.1) >= RELOAD_DELAY
    }

    fn poll_preview(&mut self) {
        let Some(result) = &self.preview_result else { return };
        let Some(opened) = *result.lock() else { return };
        self.preview = if opened { Preview::Opened } else { Preview::Failed };
        self.preview_result = None;
    }

    fn poll_load(&mut self) {
        let Some(slot) = &self.loading else { return };
        let Some(loaded) = slot.lock().take() else { return };
        self.load = loaded;
        self.loading = None;
    }
}

fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        let control = matches!(code, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f..=0x9f | 0xfeff);
        if !control {
            out.push(ch);
        } else if code < 32 {
            out.push(char::from_u32(0x2400 + code).unwrap_or('?'));
        } else if code == 127 {
            out.push('\u{2421}');
        } else {
            out.push_str(&format!("<U+{code:04X}>"));
        }
    }
    out
}

fn image_format(head: &[u8]) -> Option<&'static str> {
    if head.len() < 4 {
        return None;
    }
    if head.starts_with(&[137, 80, 78, 71]) {
        Some("image/png")
    } else if head.starts_with(&[255, 216, 255]) {
        Some("image/jpeg")
    } else if head.len() >= 6 && head.starts_with(b"GIF8") && (head[4] == b'7' || head[4] == b'9') && head[5] == b'a' {
        Some("image/gif")
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn jpeg_frame(head: &[u8]) -> Option<usize> {
    if !head.starts_with(&[255, 216]) {
        return None;
    }
    let mut at = 2;
    while at + 9 < head.len() {
        if head[at] != 255 {
            return None;
        }
        let marker = head[at + 1];
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            return Some(at);
        }
        let length = usize::from(u16::from_be_bytes([head[at + 2], head[at + 3]]));
        at += 2 + length;
    }
    None
}

fn image_size(head: &[u8]) -> Option<(u32, u32)> {
    if head.len() < 10 {
        return None;
    }
    let be16 = |at: usize| u32::from(u16::from_be_bytes([head[at], head[at + 1]]));
    let le16 = |at: usize| u32::from(u16::from_le_bytes([head[at], head[at + 1]]));
    if head.starts_with(&[137, 80, 78, 71]) && head.len() >= 24 {
        let be32 = |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        return Some((be32(16), be32(20)));
    }
    if head.starts_with(b"GIF") {
        return Some((le16(6), le16(8)));
    }
    if let Some(frame) = jpeg_frame(head) {
        return Some((be16(frame + 7), be16(frame + 5)));
    }
    if head.starts_with(&[255, 216]) {
        return None;
    }
    if head.len() >= 30 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        match &head[12..16] {
            b"VP8 " => return Some((le16(26) & 16383, le16(28) & 16383)),
            b"VP8L" => {
                let bits = u32::from_le_bytes([head[21], head[22], head[23], head[24]]);
                return Some(((bits & 16383) + 1, ((bits >> 14) & 16383) + 1));
            }
            b"VP8X" => {
                let le24 = |at: usize| u32::from(head[at]) | (u32::from(head[at + 1]) << 8) | (u32::from(head[at + 2]) << 16);
                return Some((le24(24) + 1, le24(27) + 1));
            }
            _ => {}
        }
    }
    None
}

fn head_of(path: &str, cap: usize) -> Option<(Vec<u8>, u64)> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut head = vec![0; cap.min(size as usize)];
    let read = file.read(&mut head).ok()?;
    head.truncate(read);
    Some((head, size))
}

fn load(rt: &crate::tools::Runtime, root: &str, path: &str) -> Load {
    let root = root.to_string();
    let abs = paths::resolve(&root, path);
    if !inside(&abs, &root) || denied(rt, &abs) {
        return Load::Error;
    }
    let Some(real) = canonical(rt, &abs, &root) else { return Load::Error };
    if image_extension(&real) {
        return match head_of(&real, IMAGE_HEAD).and_then(|(head, bytes)| image_format(&head).map(|format| (format, image_size(&head), bytes))) {
            Some((format, dimensions, bytes)) => Load::Image { real, format, dimensions, bytes },
            None => Load::Binary,
        };
    }
    let Ok(meta) = std::fs::metadata(&real) else { return Load::Error };
    if !meta.is_file() || meta.len() > READ_CAP {
        return Load::Error;
    }
    let Ok(bytes) = std::fs::read(&real) else { return Load::Error };
    if binary_extension(&real) {
        return Load::Binary;
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.contains('\0') {
        return Load::Binary;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = text.strip_suffix('\n').unwrap_or(text);
    let code = printable(&format!("{text}\n"));
    let mut lines: Vec<String> = code.split('\n').map(str::to_string).collect();
    lines.pop();
    Load::Ready { lines }
}

fn highlighted(app: &App) -> bool {
    !super::syntax_off(&app.panel_user)
}

fn expand_tabs(line: &str) -> String {
    line.replace('\t', &" ".repeat(TAB_WIDTH))
}

fn indent_tabs(line: &str) -> String {
    let tabs = line.len() - line.trim_start_matches('\t').len();
    if tabs == 0 {
        return line.to_string();
    }
    format!("{}{}", "  ".repeat(tabs), &line[tabs..])
}

fn stop_tabs(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    if !spans.iter().any(|span| span.content.contains('\t')) {
        return spans;
    }
    let mut shown = String::new();
    let mut column = 0;
    spans
        .into_iter()
        .map(|span| {
            let mut text = String::new();
            for (index, part) in span.content.split('\t').enumerate() {
                let piece = if index == 0 { part.to_string() } else { format!("{}{part}", " ".repeat(8 - column % 8)) };
                let tail_start = shown.char_indices().rev().nth(255).map_or(0, |(at, _)| at);
                let tail = &shown[tail_start..];
                column += if piece.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
                    piece.len()
                } else {
                    format!("{tail}{piece}").width().saturating_sub(tail.width())
                };
                text.push_str(&piece);
                shown.push_str(&piece);
            }
            Span::styled(text, span.style)
        })
        .collect()
}

fn stop_tabs_text(line: &str) -> String {
    stop_tabs(vec![Span::raw(line.to_string())]).into_iter().map(|span| span.content.into_owned()).collect()
}

fn may_wrap(line: &str, width: usize) -> bool {
    let units = line.encode_utf16().count();
    let ascii = line.trim_end_matches('\r').bytes().all(|byte| (0x20..=0x7e).contains(&byte));
    units * if ascii { 1 } else { 8 } > width
}

fn line_rows(line: &str, numbered: bool, width: usize, wraps: bool) -> Vec<String> {
    if numbered {
        let read = indent_tabs(line);
        let shown = stop_tabs_text(&read);
        return if may_wrap(&read, width) { super::hard_wrap_width(&shown, width) } else { vec![shown] };
    }
    let line = expand_tabs(line);
    if !wraps || !may_wrap(&line, width) {
        return vec![line];
    }
    super::misc_panels::wrap_ansi(line.trim_end_matches('\r'), width, false)
}

fn layout(lines: &[String], numbered: bool, code_width: usize) -> (usize, Vec<Vec<String>>) {
    let digits = lines.len().to_string().len();
    let width = if numbered { code_width.saturating_sub(digits + 2).max(1) } else { code_width };
    let wraps = numbered || lines.iter().any(|line| expand_tabs(line).width() > width);
    (digits, lines.iter().map(|line| line_rows(line, numbered, width, wraps)).collect())
}

fn starts(rows: &[Vec<String>]) -> Vec<usize> {
    let mut out = vec![0];
    for line in rows {
        out.push(out.last().copied().unwrap_or(0) + line.len());
    }
    out
}

fn split_rows(spans: Vec<Span<'static>>, rows: &[String]) -> Option<Vec<Vec<Span<'static>>>> {
    let mut pieces = spans.into_iter().peekable();
    let mut offset = 0;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut rest = row.as_str();
        let mut cut = Vec::new();
        while !rest.is_empty() {
            let span = pieces.peek()?;
            let end = span.content.len().min(offset + rest.len());
            let text = span.content.get(offset..end)?;
            rest = rest.strip_prefix(text)?;
            if offset == 0 && end == span.content.len() {
                cut.push(pieces.next()?);
            } else {
                cut.push(Span::styled(text.to_owned(), span.style));
                offset = end;
                if offset == span.content.len() {
                    pieces.next();
                    offset = 0;
                }
            }
        }
        out.push(cut);
    }
    pieces.all(|span| span.content.is_empty()).then_some(out)
}

fn offset(anchor: Option<(usize, i64)>, line: Option<usize>, tops: &[usize], body: usize, max: usize) -> usize {
    let total = tops.last().copied().unwrap_or(0);
    let context = CONTEXT_ROWS.min(body / 2) as i64;
    let (index, row) = anchor.unwrap_or((line.unwrap_or(1).max(1) - 1, -context));
    let top = tops.get(index).copied().filter(|_| index < tops.len() - 1).unwrap_or(total) as i64;
    (top + row).clamp(0, max as i64) as usize
}

fn pane_columns(columns: u16) -> u16 {
    ((columns as f64 * 0.45).floor() as u16).min(90).min(columns.saturating_sub(70))
}

pub(super) fn split(app: &mut App, chat: Rect) -> (Rect, Option<Rect>) {
    if app.file_view.is_none() || !can_show(app, chat.width) || chat.height == 0 {
        return (chat, None);
    }
    let width = pane_columns(chat.width).min(chat.width);
    if width == 0 {
        return (chat, None);
    }
    (Rect { width: chat.width - width, ..chat }, Some(Rect { x: chat.x + chat.width - width, width, ..chat }))
}

fn cut_front(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "\u{2026}".to_string();
    }
    let graphemes: Vec<&str> = bun_width::graphemes::graphemes(text).collect();
    let mut used = 0;
    let mut start = graphemes.len();
    for index in (0..graphemes.len()).rev() {
        let cells = bun_width::width(graphemes[index]);
        if used + cells > width - 1 {
            break;
        }
        used += cells;
        start = index;
    }
    format!("\u{2026}{}", graphemes[start..].concat())
}

fn shown_path(app: &App, path: &str) -> Option<String> {
    let root = folder(app);
    let abs = paths::resolve(&root, path);
    let shown = if inside(&abs, &root) && abs != root { relative(&root, &abs) } else { abs.clone() };
    (!unshowable(&abs) && !unshowable(&shown)).then_some(shown)
}

fn copy_warning(text: &str) -> Option<&'static str> {
    (crate::terminal_io::osc52_utf8_bug() && !text.is_ascii()).then_some("VS Code 1.123/1.124 will mojibake this paste \u{2014} update to \u{2265}1.125")
}

fn hovered(view: &FileView, rect: Rect) -> bool {
    view.hover.is_some_and(|(x, y)| x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom())
}

pub(super) fn draw(app: &mut App, f: &mut Frame, area: Rect) {
    let numbered = highlighted(app);
    let theme = app.theme.clone();
    let shown = app.file_view.as_ref().and_then(|view| shown_path(app, &view.path));
    let Some(view) = app.file_view.as_mut() else { return };
    view.poll_load();
    f.render_widget(Clear, area);
    let now = Instant::now();
    if view.copied_at.is_some_and(|at| now.duration_since(at) >= COPIED_FOR) {
        view.copied_at = None;
    }
    let copied = view.copied_at.is_some();
    let ring = view.has_keys;
    if ring {
        let lit = Style::default().fg(theme.suggestion);
        for y in area.y..area.bottom() {
            f.buffer_mut().set_string(area.x, y, "\u{2502}", lit);
        }
    }
    let left = area.x + 1;
    let width = area.width.saturating_sub(3);
    let code_width = (width as usize).max(20);
    let top = area.y + 1;
    let bottom = area.bottom().saturating_sub(1);
    let row = |y: u16| Rect { x: left, y, width, height: u16::from(y < bottom) };
    let mut y = top;
    let back = row(y);
    let back_lit = hovered(view, Rect { width: area.right().saturating_sub(left), ..back });
    let back_style = if back_lit { Style::default().add_modifier(Modifier::UNDERLINED) } else { theme.dim_style() };
    f.render_widget(Paragraph::new(Line::from(Span::styled("\u{2190} back", back_style))), back);
    y += 2;
    let header = row(y);
    let header_lit = hovered(view, Rect { width: area.right().saturating_sub(left), ..header });
    let mut spans = match &shown {
        Some(path) => {
            let room = code_width.saturating_sub(8 + if copied { 10 } else { 0 });
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if header_lit {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            vec![Span::styled(cut_front(path, room), style)]
        }
        None => vec![Span::styled(PATH_HIDDEN, theme.dim_style())],
    };
    if let Some(line) = view.line {
        spans.push(Span::raw(format!(":{line}")));
    }
    if copied {
        spans.push(Span::styled(" (copied)", Style::default().fg(theme.success)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), header);
    y += 2;
    if copied {
        if let Some(warning) = shown.as_deref().and_then(copy_warning) {
            let lines = super::misc_panels::wrap_ansi(warning, (width as usize).saturating_sub(2).max(1), true);
            for (index, text) in lines.into_iter().enumerate() {
                if y >= bottom {
                    break;
                }
                let icon = if index == 0 { "\u{26a0} " } else { "  " };
                f.render_widget(Paragraph::new(Line::from(vec![Span::styled(icon, Style::default().fg(theme.warning)), Span::styled(text, Style::default().fg(theme.warning))])), row(y));
                y += 1;
            }
        }
    }
    let mut painted = Painted { pane: area, back, header, preview: None, body_rows: 0, content_rows: 0 };
    // The view's contents stay put while it is drawn (no copy of the file
    // a frame).
    let load = std::mem::replace(&mut view.load, Load::Loading);
    match &load {
        Load::Ready { lines } => {
            let (digits, rows) = layout(&lines, numbered, code_width);
            let tops = starts(&rows);
            let total = tops.last().copied().unwrap_or(0);
            let ends_early = view.line.unwrap_or(1) > lines.len();
            let fixed = usize::from(ends_early);
            let room = usize::from(bottom.saturating_sub(y));
            let mut body = room.saturating_sub(fixed);
            let mut max = total.saturating_sub(body);
            let counter = !numbered && max > 0;
            if counter {
                body = body.saturating_sub(1);
                max = total.saturating_sub(body);
            }
            let at = offset(view.anchor, view.line, &tops, body, max);
            let first = tops.iter().rposition(|start| *start <= at).unwrap_or(0).min(lines.len().saturating_sub(1));
            let mut highlighter = numbered.then(|| super::markdown::FileHighlighter::new(&view.path, lines.get(first).map(|line| indent_tabs(line)).as_deref(), &theme));
            if counter {
                f.render_widget(Paragraph::new(Span::styled(format!("Line {} of {}", first + 1, lines.len()), theme.dim_style())), row(y));
                y += 1;
            }
            if ends_early {
                f.render_widget(Paragraph::new(Span::styled(format!("The file ends at line {}", lines.len()), theme.dim_style())), row(y));
                y += 1;
            }
            let skip = at.saturating_sub(tops.get(first).copied().unwrap_or(0));
            let mut drawn = 0;
            'lines: for (index, parts) in rows.iter().enumerate().skip(first) {
                let marked = numbered && view.line == Some(index + 1);
                let coloured = highlighter.as_mut().map(|highlighter| {
                    let spans = stop_tabs(highlighter.line(&indent_tabs(&lines[index])));
                    split_rows(spans, parts).unwrap_or_else(|| parts.iter().map(|text| highlighter.line(text)).collect())
                });
                for (part, text) in parts.iter().enumerate() {
                    if index == first && part < skip {
                        continue;
                    }
                    if drawn >= body || y >= bottom {
                        break 'lines;
                    }
                    let mut spans = Vec::new();
                    if numbered {
                        let gutter = if part == 0 { format!(" {:>digits$} ", index + 1) } else { " ".repeat(digits + 2) };
                        if marked {
                            spans.push(Span::styled(format!("{LINE_MARK}{}", &gutter[1..]), Style::default().add_modifier(Modifier::BOLD)));
                        } else {
                            spans.push(Span::styled(gutter, theme.dim_style()));
                        }
                        if let Some(rows) = &coloured {
                            spans.extend(rows[part].iter().cloned());
                        }
                    } else {
                        spans.push(Span::raw(text.clone()));
                    }
                    let mut line = Line::from(spans);
                    if marked {
                        line = line.style(Style::default().bg(theme.user_bg));
                    }
                    let rect = row(y);
                    if marked {
                        f.buffer_mut().set_style(Rect { width: (code_width as u16).min(rect.width), ..rect }, Style::default().bg(theme.user_bg));
                    }
                    f.render_widget(Paragraph::new(line), rect);
                    y += 1;
                    drawn += 1;
                }
            }
            painted.body_rows = body;
            painted.content_rows = total;
        }
        Load::Loading => {
            f.render_widget(Paragraph::new(Span::styled("Loading file\u{2026}", theme.dim_style())), row(y));
        }
        Load::Error => {
            let style = Style::default().fg(theme.error);
            f.render_widget(Paragraph::new(Line::from(vec![Span::styled("\u{2718} ", style), Span::styled("File could not be read", style)])), row(y));
        }
        Load::Binary => {
            f.render_widget(Paragraph::new(Span::styled("Binary file", theme.dim_style().add_modifier(Modifier::ITALIC))), row(y));
        }
        Load::Image { format, dimensions, bytes, .. } => {
            let mut summary = format.trim_start_matches("image/").to_uppercase();
            if let Some((w, h)) = dimensions {
                summary.push_str(&format!(" \u{b7} {w}\u{d7}{h}"));
            }
            summary.push_str(&format!(" \u{b7} {}", crate::tools::persist::format_size(*bytes as usize)));
            f.render_widget(Paragraph::new(Span::styled(summary, theme.dim_style())), row(y));
            y += 2;
            if cfg!(target_os = "macos") && y < bottom {
                if *bytes > PREVIEW_LIMIT {
                    let text = format!("Too large to open (limit {})", crate::tools::persist::format_size(PREVIEW_LIMIT as usize));
                    f.render_widget(Paragraph::new(Span::styled(text, theme.dim_style())), row(y));
                } else {
                    let button = row(y);
                    let lit = hovered(view, Rect { width: area.right().saturating_sub(left), ..button });
                    let mut style = Style::default().fg(theme.suggestion);
                    if lit {
                        style = style.add_modifier(Modifier::UNDERLINED);
                    }
                    let mut spans = vec![Span::styled("Open in Preview \u{2192}", style)];
                    match view.preview {
                        Preview::Idle => {}
                        Preview::Opening => spans.push(Span::styled(" (opening\u{2026})", theme.dim_style())),
                        Preview::Opened => spans.push(Span::styled(" (opened)", Style::default().fg(theme.success))),
                        Preview::Failed => spans.push(Span::styled(" (couldn't open)", Style::default().fg(theme.error))),
                    }
                    f.render_widget(Paragraph::new(Line::from(spans)), button);
                    painted.preview = Some(Rect { width: area.right().saturating_sub(left), ..button });
                }
            }
        }
    }
    view.load = load;
    view.painted = Some(painted);
}

fn scroll(app: &mut App, by: i64) {
    let numbered = highlighted(app);
    let Some(view) = app.file_view.as_mut() else { return };
    let Some(painted) = view.painted else { return };
    let Load::Ready { lines } = &view.load else { return };
    let code_width = (painted.pane.width.saturating_sub(3) as usize).max(20);
    let (_, rows) = layout(lines, numbered, code_width);
    let tops = starts(&rows);
    let total = tops.last().copied().unwrap_or(0);
    let max = total.saturating_sub(painted.body_rows);
    let at = offset(view.anchor, view.line, &tops, painted.body_rows, max) as i64;
    let next = (at + by).clamp(0, max as i64) as usize;
    let index = tops.iter().rposition(|start| *start <= next).unwrap_or(0);
    view.anchor = Some((index, (next - tops[index]) as i64));
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> bool {
    if app.file_view.is_none() || !app.fullscreen {
        return false;
    }
    let has_keys = app.file_view.as_ref().is_some_and(|view| view.has_keys);
    if kb::action(&key, app.prompt_contexts()).as_deref() == Some("abovePrompt:focus") {
        if let Some(view) = app.file_view.as_mut() {
            view.has_keys = !view.has_keys;
        }
        return true;
    }
    if !has_keys {
        return false;
    }
    let Some(action) = kb::action(&key, &["Pane"]) else { return false };
    let (body, content) = app
        .file_view
        .as_ref()
        .and_then(|view| view.painted)
        .map_or((1, 1), |painted| (painted.body_rows as i64, painted.content_rows as i64));
    match action.as_str() {
        "pane:scrollUp" => scroll(app, -1),
        "pane:scrollDown" => scroll(app, 1),
        "pane:pageUp" => scroll(app, -body),
        "pane:pageDown" => scroll(app, body),
        "pane:top" => scroll(app, -content),
        "pane:bottom" => scroll(app, content),
        "pane:close" => close(app),
        "abovePrompt:leave" => {
            if let Some(view) = app.file_view.as_mut() {
                view.has_keys = false;
            }
        }
        "abovePrompt:press" | "abovePrompt:next" | "abovePrompt:previous" => {}
        _ => return false,
    }
    true
}

fn within(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
}

pub(super) fn hover(app: &mut App, column: u16, row: u16) {
    if let Some(view) = app.file_view.as_mut() {
        view.hover = Some((column, row));
    }
}

pub(super) fn wheel(app: &mut App, column: u16, row: u16, down: bool) -> bool {
    let over = app.file_view.as_ref().and_then(|view| view.painted).is_some_and(|painted| within(painted.pane, column, row));
    if over {
        scroll(app, if down { WHEEL_ROWS } else { -WHEEL_ROWS });
    }
    over
}

pub(super) fn click(app: &mut App, column: u16, row: u16) -> bool {
    let Some(painted) = app.file_view.as_ref().and_then(|view| view.painted) else { return false };
    if !within(painted.pane, column, row) {
        return false;
    }
    let reach = |rect: Rect| Rect { width: painted.pane.right().saturating_sub(rect.x), ..rect };
    if within(reach(painted.back), column, row) {
        close(app);
        return true;
    }
    if within(reach(painted.header), column, row) {
        let shown = app.file_view.as_ref().and_then(|view| shown_path(app, &view.path));
        if let Some(text) = shown {
            if super::write_osc52(&text).is_ok() {
                if let Some(view) = app.file_view.as_mut() {
                    view.copied_at = Some(Instant::now());
                }
            }
        }
        return true;
    }
    if painted.preview.is_some_and(|rect| within(rect, column, row)) {
        open_preview(app);
        return true;
    }
    false
}

fn open_preview(app: &mut App) {
    let root = folder(app);
    let Some(view) = app.file_view.as_ref() else { return };
    if view.preview == Preview::Opening {
        return;
    }
    let Load::Image { real, .. } = &view.load else { return };
    let real = real.clone();
    let allowed = !denied(&app.rt, &real)
        && canonical(&app.rt, &real, &root).is_some_and(|path| image_extension(&path))
        && head_of(&real, IMAGE_HEAD).is_some_and(|(head, size)| size <= PREVIEW_LIMIT && image_format(&head).is_some());
    let result = Arc::new(parking_lot::Mutex::new(None));
    let Some(view) = app.file_view.as_mut() else { return };
    view.preview = Preview::Opening;
    view.preview_result = Some(result.clone());
    std::thread::spawn(move || {
        let opened = allowed
            && cfg!(target_os = "macos")
            && crate::platform::command("open")
                .args(["-a", PREVIEW_APP, "--", &real])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
        *result.lock() = Some(opened);
        REDRAW.store(true, Ordering::Relaxed);
    });
}

pub(super) fn mark_at(column: u16, row: u16) -> Option<String> {
    super::hit::mark_at(column, row).and_then(mark_url)
}

pub(super) fn may_open(app: &App, modifiers: KeyModifiers) -> bool {
    let (columns, _) = crossterm::terminal::size().unwrap_or((80, 24));
    !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && can_show(app, columns)
}

pub(super) fn link_under(buffer: &Buffer, column: u16, row: u16) -> Option<(String, bool, bool)> {
    if let Some(url) = mark_at(column, row) {
        return Some((url, true, false));
    }
    super::link_click::link_at(buffer, column, row).map(|(url, osc)| (url, false, osc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_paths_match_the_reference_pattern_with_its_lookahead() {
        let found = |text: &str| -> Vec<String> {
            PROSE_PATH.captures_iter(text).flatten().filter_map(|captures| captures.get(2).map(|path| path.as_str().to_string())).collect()
        };
        assert_eq!(found("see src/main.rs:12, then (lib/a.ts)."), vec!["src/main.rs:12", "lib/a.ts"]);
        assert_eq!(found("src/foo.test.ts is fine"), vec!["src/foo.test.ts"]);
        assert!(found("src/foo.ts-x").is_empty(), "a path must end at a space or punctuation");
        assert!(found("main.rs alone").is_empty(), "prose needs a folder");
        assert!(found("x/src/a.rs").len() == 1);
        assert!(found("ax/src/a.rsq1").is_empty());
    }

    #[test]
    fn the_scroll_keeps_eight_rows_above_the_named_line_and_reaches_the_end() {
        let tops: Vec<usize> = (0..=100).collect();
        assert_eq!(offset(None, Some(50), &tops, 20, 80), 41, "line 50 starts at row 49, eight rows of context");
        assert_eq!(offset(None, Some(50), &tops, 10, 90), 44, "context is at most half the body");
        assert_eq!(offset(None, Some(3), &tops, 20, 80), 0);
        assert_eq!(offset(None, Some(500), &tops, 20, 80), 80, "a line past the end scrolls to the end");
        assert_eq!(offset(Some((10, 2)), Some(50), &tops, 20, 80), 12);
    }

    #[test]
    fn a_clicked_file_is_read_as_text_binary_or_an_image() {
        assert_eq!(printable("a\u{1}b\u{7f}\u{85}"), "a\u{2401}b\u{2421}<U+0085>");
        let png = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 1, 0, 0, 0, 0, 200];
        assert_eq!(image_format(&png), Some("image/png"));
        assert_eq!(image_size(&png), Some((256, 200)));
        let gif = *b"GIF89a\x10\x00\x20\x00rest";
        assert_eq!((image_format(&gif), image_size(&gif)), (Some("image/gif"), Some((16, 32))));
        assert_eq!(image_format(b"%PDF-1.7"), None);
        assert!(binary_not_image("a/b.zip") && !binary_not_image("a/b.png") && !binary_not_image("a/b.rs"));
        assert_eq!(cut_front("src/deep/path/file.rs", 10), "\u{2026}h/file.rs");
        assert_eq!(relative("/w/p", "/w/p/src/a.rs"), "src/a.rs");
        assert_eq!(encode_component("/a b/c"), "%2Fa%20b%2Fc");
        assert_eq!(pane_columns(110), 40);
        assert_eq!(pane_columns(240), 90);
    }

    #[test]
    fn long_lines_wrap_under_the_gutter_and_count_their_rows() {
        let lines = vec!["short".to_string(), "x".repeat(50)];
        let (digits, rows) = layout(&lines, true, 23);
        assert_eq!(digits, 1);
        assert_eq!(rows[0].len(), 1);
        assert_eq!(rows[1].len(), 3, "50 cells in a 20-cell code column");
        assert_eq!(starts(&rows), vec![0, 1, 4]);
    }

    #[test]
    fn marks_dot_their_underline_only_on_the_terminals_that_draw_one() {
        assert_eq!(terminal_profile(None, Some("xterm-ghostty"), None, None), Some("ghostty"));
        assert_eq!(terminal_profile(Some("xterm.js(5.5.0)"), Some("xterm-256color"), None, Some("windsurf")), Some("cursor"), "an xterm.js answer names the editor it runs in");
        assert_eq!(terminal_profile(Some("tmux 3.4"), Some("tmux-256color"), Some("tmux"), Some("ghostty")), Some("tmux"), "tmux answers for itself");
        assert_eq!(terminal_profile(None, Some("xterm"), Some("screen"), Some("kitty")), Some("screen"), "a plain xterm TERM goes by the multiplexer");
        assert_eq!(terminal_profile(None, Some("xterm-256color"), None, Some("Apple_Terminal")), Some("apple_terminal"));
        assert_eq!(terminal_profile(Some("iTerm2 3.5.0"), Some("xterm-256color"), None, Some("iTerm.app")), None, "no profile: the answer's first word names it");
        for dotted in ["ghostty", "cursor", "iterm2", "iterm.app", "kitty", "wezterm", "vscode", "foot", "alacritty"] {
            assert!(draws_dotted(dotted), "{dotted}");
        }
        for plain in ["apple_terminal", "tmux", "screen", "konsole", "xterm", "windows", "jetbrains", "unknown"] {
            assert!(!draws_dotted(plain), "{plain}");
        }
    }

    #[test]
    fn a_highlighted_line_is_cut_into_its_wrapped_rows() {
        let red = Style::default().fg(Color::Red);
        let rows = split_rows(vec![Span::styled("let x", red), Span::raw(" = 1;")], &["let".into(), " x = ".into(), "1;".into()]).expect("rows are the line");
        assert_eq!(rows[0], vec![Span::styled("let", red)]);
        assert_eq!(rows[1], vec![Span::styled(" x", red), Span::raw(" = ")]);
        assert_eq!(rows[2], vec![Span::raw("1;")]);
        assert!(split_rows(vec![Span::raw("abc")], &["ab".into()]).is_none(), "rows that drop text are coloured alone");
    }

    #[test]
    fn split_rows_keeps_unicode_fragments_and_empty_spans_at_breaks() {
        let red = Style::default().fg(Color::Red);
        let spans = vec![Span::styled("é界x", red), Span::raw(""), Span::raw("!")];
        let rows = split_rows(spans, &["é".into(), "".into(), "界".into(), "x".into(), "!".into()]).unwrap();
        assert_eq!(rows, vec![
            vec![Span::styled("é", red)], vec![], vec![Span::styled("界", red)],
            vec![Span::styled("x", red)], vec![Span::raw(""), Span::raw("!")],
        ]);
        assert!(split_rows(vec![Span::raw("界")], &["a".into(), "bc".into()]).is_none());
    }

    #[test]
    fn highlighted_code_indents_leading_tabs_by_two_and_stops_the_rest_at_eight() {
        assert_eq!(indent_tabs("\t\tx\ty"), "    x\ty", "`RIe` turns only the leading tabs into two spaces");
        assert_eq!(stop_tabs_text("    x\ty"), "    x   y", "the next tab runs to column 8");
        let red = Style::default().fg(Color::Red);
        let spans = stop_tabs(vec![Span::styled("ab", red), Span::raw("\tc\td")]);
        assert_eq!(spans, vec![Span::styled("ab", red), Span::raw("      c       d")], "stops count across the pieces");
        assert_eq!(stop_tabs_text("\u{4e16}\tx"), "\u{4e16}      x", "a wide character takes two columns");
        let (_, rows) = layout(&["\tif x:\tpass".to_string()], true, 40);
        assert_eq!(rows[0], vec!["  if x: pass".to_string()]);
    }

    #[test]
    fn the_view_reads_its_file_again_once_the_edit_sequence_holds_for_150_ms() {
        let start = Instant::now();
        let mut view = FileView::new("a.rs".into(), None);
        view.applied = 5;
        view.watched = (5, start);
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert!(!view.reload_due(5, at(1_000)), "nothing moved");
        assert!(!view.reload_due(6, at(10)), "an edit waits out the delay");
        assert!(!view.reload_due(7, at(100)), "another edit starts the wait again");
        assert!(!view.reload_due(7, at(249)));
        assert!(view.reload_due(7, at(250)));
        view.applied = 7;
        assert!(!view.reload_due(7, at(400)), "a read already went with this sequence");
    }
}
