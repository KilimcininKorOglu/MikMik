use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use super::markdown::Theme;

const MAX_ROWS: usize = 10;
const SCAN_LIMIT: usize = 5000;
const CACHE_SIZE: usize = 500;
const CACHE_TTL: Duration = Duration::from_millis(300_000);
const INACCESSIBLE_TTL: Duration = Duration::from_millis(15_000);
const FAILED_TTL: Duration = Duration::from_millis(2_500);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    name: String,
    dir: bool,
}

#[derive(Debug, PartialEq)]
pub(super) struct Row {
    pub(super) id: String,
    pub(super) display: String,
    pub(super) dir: bool,
}

struct Scan<T> {
    entries: Vec<T>,
    expires: Instant,
    used: u64,
}

pub(super) struct ScanCache<T = Entry> {
    scans: HashMap<PathBuf, Scan<T>>,
    clock: u64,
}

impl<T> Default for ScanCache<T> {
    fn default() -> Self {
        Self { scans: HashMap::new(), clock: 0 }
    }
}

impl<T: Clone> ScanCache<T> {
    pub(super) fn get(&mut self, dir: &Path, scan: impl FnOnce(&Path) -> std::io::Result<Vec<T>>) -> Vec<T> {
        self.clock += 1;
        let now = Instant::now();
        if let Some(scan) = self.scans.get_mut(dir) {
            if scan.expires > now {
                scan.used = self.clock;
                return scan.entries.clone();
            }
            self.scans.remove(dir);
        }
        let (entries, ttl) = match scan(dir) {
            Ok(entries) => (entries, Some(CACHE_TTL)),
            Err(error) => (Vec::new(), failure_ttl(&error)),
        };
        if let Some(ttl) = ttl {
            if self.scans.len() >= CACHE_SIZE {
                if let Some(oldest) = self.scans.iter().min_by_key(|(_, scan)| scan.used).map(|(path, _)| path.clone()) {
                    self.scans.remove(&oldest);
                }
            }
            self.scans.insert(dir.to_path_buf(), Scan { entries: entries.clone(), expires: now + ttl, used: self.clock });
        }
        entries
    }
}

impl ScanCache {
    fn entries(&mut self, dir: &Path) -> Vec<Entry> {
        self.get(dir, scan)
    }
}

fn scan(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let dir = entry.file_type()?.is_dir();
        entries.push(Entry { name, dir });
    }
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| crate::agent_import::locale_compare(&a.name, &b.name)));
    entries.truncate(SCAN_LIMIT);
    Ok(entries)
}

fn failure_ttl(error: &std::io::Error) -> Option<Duration> {
    match crate::platform::errno(&error)? {
        libc::ENOENT | libc::EACCES | libc::EPERM | libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG | libc::EROFS => {
            Some(INACCESSIBLE_TTL)
        }
        libc::EMFILE => None,
        _ => Some(FAILED_TTL),
    }
}

pub(super) fn starts_path(word: &str) -> bool {
    word.starts_with("~/")
        || word.starts_with('/')
        || word.starts_with("./")
        || word.starts_with("../")
        || matches!(word, "~" | "." | "..")
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn expand(word: &str, cwd: &Path) -> Option<PathBuf> {
    let word = word.trim();
    if word.contains('\0') {
        return None;
    }
    let home = || crate::platform::home_dir().unwrap_or_default();
    let path = if word == "~" {
        home()
    } else if let Some(rest) = word.strip_prefix("~/") {
        home().join(rest)
    } else {
        cwd.join(word)
    };
    Some(normalize(&path))
}

pub(super) fn path_rows(cache: &mut ScanCache, word: &str, cwd: &Path) -> Vec<Row> {
    let Some(resolved) = expand(word, cwd) else { return Vec::new() };
    let (dir, prefix) = if word.ends_with('/') {
        (resolved, "")
    } else {
        let dir = resolved.parent().map_or_else(|| resolved.clone(), Path::to_path_buf);
        (dir, word.rsplit('/').next().unwrap_or(word))
    };
    let prefix = prefix.to_lowercase();
    let lead = word.rfind('/').map_or("", |at| &word[..=at]);
    cache
        .entries(&dir)
        .into_iter()
        .filter(|entry| entry.name.to_lowercase().starts_with(&prefix))
        .take(MAX_ROWS)
        .map(|entry| {
            let id = format!("{lead}{}", entry.name);
            let display = if entry.dir { format!("{id}/") } else { id.clone() };
            Row { id, display, dir: entry.dir }
        })
        .collect()
}

fn carried_selection(old: &[Row], selected: Option<usize>, new: &[Row]) -> Option<usize> {
    if new.is_empty() {
        return None;
    }
    let Some(id) = selected.and_then(|index| old.get(index)).map(|row| &row.id) else { return Some(0) };
    Some(new.iter().position(|row| &row.id == id).unwrap_or(0))
}

pub(super) enum Key {
    Pass,
    Used,
    Take(String, usize),
}

#[derive(Default)]
pub(super) struct PathMenu {
    rows: Vec<Row>,
    selected: Option<usize>,
    seen: Option<String>,
    dismissed: Option<String>,
    cache: ScanCache,
}

impl PathMenu {
    pub(super) fn is_open(&self) -> bool {
        !self.rows.is_empty()
    }

    pub(super) fn refresh(&mut self, line: Option<&str>, cursor: usize, cwd: impl FnOnce() -> PathBuf) {
        if self.seen.as_deref() == line {
            return;
        }
        self.seen = line.map(str::to_string);
        let Some(line) = line else {
            self.rows.clear();
            self.selected = None;
            return;
        };
        if self.dismissed.as_deref() == Some(line) {
            return;
        }
        self.dismissed = None;
        let rows = if line.trim().is_empty() {
            Vec::new()
        } else {
            let before: String = line.chars().take(cursor).collect();
            let word = &before[before.rfind(' ').map_or(0, |at| at + 1)..];
            if !word.is_empty() && (starts_path(word) || word.contains('/')) {
                path_rows(&mut self.cache, word, &cwd())
            } else {
                Vec::new()
            }
        };
        self.selected = carried_selection(&self.rows, self.selected, &rows);
        self.rows = rows;
    }

    fn close(&mut self) {
        self.rows.clear();
        self.selected = None;
    }

    pub(super) fn key(&mut self, key: KeyEvent, line: &str, cursor: usize) -> Key {
        if self.rows.is_empty() {
            return Key::Pass;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let meta = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
        let last = self.rows.len() - 1;
        match key.code {
            KeyCode::Tab if !shift => {
                let row = &self.rows[self.selected.unwrap_or(0).min(last)];
                let chars: Vec<char> = line.chars().collect();
                let cursor = cursor.min(chars.len());
                let start = chars[..cursor].iter().rposition(|&c| c == ' ').map_or(0, |at| at + 1);
                let taken = if row.dir { row.display.clone() } else { format!("{} ", row.display) };
                let mut text: String = chars[..start].iter().collect();
                text.push_str(&taken);
                let at = start + taken.chars().count();
                text.extend(&chars[cursor..]);
                self.close();
                Key::Take(text, at)
            }
            KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || ctrl => {
                self.selected = Some(match self.selected {
                    Some(index) if index > 0 => index - 1,
                    _ => last,
                });
                Key::Used
            }
            KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || ctrl => {
                self.selected = Some(match self.selected {
                    Some(index) if index < last => index + 1,
                    _ => 0,
                });
                Key::Used
            }
            KeyCode::Esc => {
                self.close();
                self.dismissed = Some(line.to_string());
                Key::Used
            }
            KeyCode::Enter if !shift && !meta => {
                // A backslash before the cursor makes the key a newline.
                if cursor == 0 || line.chars().nth(cursor - 1) != Some('\\') {
                    self.close();
                }
                Key::Pass
            }
            _ => Key::Pass,
        }
    }

    pub(super) fn lines(&self, columns: usize, height: usize, theme: &Theme) -> Option<Vec<Line<'static>>> {
        if self.rows.is_empty() {
            return None;
        }
        let m = super::menu_rows(height);
        let lane = self.rows.iter().map(|row| row.display.width()).max().unwrap_or(0) + 5;
        let index = self.selected.unwrap_or(0).min(self.rows.len() - 1);
        let from = index.saturating_sub(m);
        let to = (index + m + 1).min(self.rows.len());
        let (start, end) = window(index - from, to - from, m);
        let mut lines: Vec<Line<'static>> = self.rows[from + start..from + end]
            .iter()
            .enumerate()
            .map(|(offset, row)| row_line(&row.display, self.selected == Some(from + start + offset), lane, columns, theme))
            .collect();
        lines.resize(m, Line::raw(""));
        Some(lines)
    }
}

pub(super) fn window(selected: usize, len: usize, m: usize) -> (usize, usize) {
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = 1;
    let mut above = 0;
    while start > 0 && used < m && above + 1 <= m / 2 {
        start -= 1;
        above += 1;
    }
    used += above;
    while end < len && used + 1 <= m {
        used += 1;
        end += 1;
    }
    while start > 0 && used + 1 <= m {
        start -= 1;
        used += 1;
    }
    (start, end)
}

pub(super) fn row_line(display: &str, selected: bool, lane: usize, columns: usize, theme: &Theme) -> Line<'static> {
    let width = lane.min(columns.saturating_sub(4));
    let room = width.saturating_sub(2);
    let mut text = display.to_string();
    if text.width() > room {
        text = if text.contains('/') || text.contains('\\') {
            super::truncate_head(&text, room)
        } else {
            super::truncate_chars(&text, room)
        };
    }
    let style = if selected { Style::default().fg(theme.suggestion) } else { Style::default().fg(theme.dim) };
    let pad = width.saturating_sub(text.width() + 2);
    Line::from(vec![
        Span::raw("  "),
        Span::styled(if selected { "❯ " } else { "  " }, style),
        Span::styled(text, style),
        Span::styled(" ".repeat(pad), style),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("shell-complete-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["src", "Scripts", "docs", ".git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["setup.py", "src/main.rs", "src/lib.rs", ".env"] {
            std::fs::write(root.join(file), "").unwrap();
        }
        root
    }

    fn shown(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.display.as_str()).collect()
    }

    #[test]
    fn a_path_word_lists_directories_first_without_hidden_entries() {
        let root = fixture("order");
        let mut cache = ScanCache::default();
        assert_eq!(shown(&path_rows(&mut cache, "./", &root)), ["./docs/", "./Scripts/", "./src/", "./setup.py"]);
        assert_eq!(shown(&path_rows(&mut cache, "./s", &root)), ["./Scripts/", "./src/", "./setup.py"]);
        assert_eq!(shown(&path_rows(&mut cache, "src/m", &root)), ["src/main.rs"]);
        assert_eq!(path_rows(&mut cache, "src/m", &root)[0].id, "src/main.rs");
        assert!(path_rows(&mut cache, "missing/", &root).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_the_word_at_the_cursor_and_only_a_path_is_completed() {
        let root = fixture("word");
        let mut menu = PathMenu::default();
        menu.refresh(Some("ls src"), 6, || root.clone());
        assert!(!menu.is_open());
        menu.refresh(Some("ls src/"), 7, || root.clone());
        assert_eq!(shown(&menu.rows), ["src/lib.rs", "src/main.rs"]);
        assert_eq!(menu.selected, Some(0));
        menu.refresh(None, 0, || root.clone());
        assert!(!menu.is_open());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tab_writes_the_row_and_a_file_gets_a_space() {
        let root = fixture("tab");
        let mut menu = PathMenu::default();
        menu.refresh(Some("cat ./se"), 8, || root.clone());
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        match menu.key(tab, "cat ./se", 8) {
            Key::Take(text, at) => assert_eq!((text.as_str(), at), ("cat ./setup.py ", 15)),
            _ => panic!("tab not taken"),
        }
        menu.refresh(Some("cd ./s"), 6, || root.clone());
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert!(matches!(menu.key(down, "cd ./s", 6), Key::Used));
        match menu.key(tab, "cd ./s", 6) {
            Key::Take(text, at) => assert_eq!((text.as_str(), at), ("cd ./src/", 9)),
            _ => panic!("tab not taken"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn esc_keeps_the_rows_away_until_the_line_changes() {
        let root = fixture("esc");
        let mut menu = PathMenu::default();
        menu.refresh(Some("ls ./"), 5, || root.clone());
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(menu.key(esc, "ls ./", 5), Key::Used));
        menu.seen = None;
        menu.refresh(Some("ls ./"), 5, || root.clone());
        assert!(!menu.is_open());
        menu.refresh(Some("ls ./s"), 6, || root.clone());
        assert!(menu.is_open());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_window_keeps_half_the_menu_above_the_selection() {
        assert_eq!(window(0, 10, 6), (0, 6));
        assert_eq!(window(5, 11, 6), (2, 8));
        assert_eq!(window(9, 10, 6), (4, 10));
    }
}
