use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::wrap;
use crate::tui::dialog_guide::Escape;
use crate::tui::markdown::Theme;

const OPTIONS: [(&str, &str); 2] = [
    ("Copy to clipboard", "Copy the conversation to your system clipboard"),
    ("Save to file", "Save the conversation to a file in the current directory"),
];

pub(in crate::tui) const ALREADY_EXISTS: &str = "the file already exists \u{b7} run /export to overwrite it";

pub(in crate::tui) enum Outcome {
    Stay,
    Cancel,
    Copy,
    Save { name: String, overwrite: bool },
}

pub(in crate::tui) struct Export {
    focus: usize,
    naming: bool,
    name: String,
    cursor: usize,
    error: Option<String>,
    overwrite: Option<String>,
    overwrite_focus: usize,
}

impl Export {
    pub fn new(first_prompt: Option<&str>) -> Export {
        let name = default_name(first_prompt);
        let cursor = name.chars().count();
        Export { focus: 0, naming: false, name, cursor, error: None, overwrite: None, overwrite_focus: 0 }
    }

    pub fn confirm_overwrite(&mut self, path: String) {
        self.overwrite = Some(path);
        self.overwrite_focus = 0;
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if let Some(path) = &self.overwrite {
            match key.code {
                KeyCode::Esc => self.overwrite = None,
                KeyCode::Up if self.overwrite_focus == 1 => self.overwrite_focus = 0,
                KeyCode::Down | KeyCode::Tab => self.overwrite_focus ^= 1,
                KeyCode::Enter if self.overwrite_focus == 0 => self.overwrite = None,
                KeyCode::Enter => {
                    let name = path.clone();
                    self.overwrite = None;
                    return Outcome::Save { name, overwrite: true };
                }
                _ => {}
            }
            return Outcome::Stay;
        }
        if self.naming {
            return self.name_key(key);
        }
        match key.code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Up => self.focus = (self.focus + OPTIONS.len() - 1) % OPTIONS.len(),
            KeyCode::Down | KeyCode::Tab => self.focus = (self.focus + 1) % OPTIONS.len(),
            KeyCode::Enter if self.focus == 0 => return Outcome::Copy,
            KeyCode::Enter => self.naming = true,
            _ => {}
        }
        Outcome::Stay
    }

    fn name_key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut chars: Vec<char> = self.name.chars().collect();
        let before = chars.clone();
        match key.code {
            KeyCode::Esc => {
                self.naming = false;
                self.focus = 0;
                self.error = None;
                return Outcome::Stay;
            }
            KeyCode::Enter => {
                let trimmed = self.name.trim();
                if trimmed.is_empty() {
                    self.error = Some("File name is required".into());
                    return Outcome::Stay;
                }
                self.error = None;
                return Outcome::Save { name: trimmed.to_string(), overwrite: false };
            }
            KeyCode::Char('u') if ctrl => {
                chars.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => chars.truncate(self.cursor),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = chars.len(),
            KeyCode::Char('w') if ctrl => {
                let mut start = self.cursor;
                while start > 0 && chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char(ch) if !ctrl => {
                chars.insert(self.cursor, ch);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                chars.remove(self.cursor - 1);
                self.cursor -= 1;
            }
            KeyCode::Delete if self.cursor < chars.len() => {
                chars.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(chars.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = chars.len(),
            _ => {}
        }
        if chars != before {
            self.name = chars.into_iter().collect();
            self.error = None;
        }
        Outcome::Stay
    }

    pub fn rule_color(&self, theme: &Theme) -> Option<Color> {
        self.overwrite.as_ref().map(|_| theme.warning)
    }

    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = Style::default().fg(theme.dim);
        let inner = width.saturating_sub(4).max(1);
        if let Some(path) = &self.overwrite {
            let warning = Style::default().fg(theme.warning);
            let mut out = vec![
                Line::from(Span::styled("\u{2500}".repeat(width), warning)),
                Line::from(vec![Span::raw("  "), Span::styled("Overwrite this file?", warning.add_modifier(Modifier::BOLD))]),
                Line::default(),
                Line::from("  A file with this name is already there."),
            ];
            for row in wrap(&display_path(path), inner) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
            }
            out.push(Line::default());
            for (index, label) in ["No, change the name", "Yes, overwrite"].into_iter().enumerate() {
                let focused = index == self.overwrite_focus;
                let mut row = Line::from(vec![
                    Span::raw("  "),
                    if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
                    Span::styled(label, if focused { accent } else { Style::default() }),
                ]);
                tag_option(std::slice::from_mut(&mut row), "export-overwrite", self.overwrite_focus, index, 2);
                out.push(row);
            }
            out.push(Line::default());
            out.push(guide("enter to confirm \u{b7} esc to go back", Escape::Named("go back"), dim));
            return out;
        }
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![Span::raw("  "), Span::styled("Export conversation", Style::default().add_modifier(Modifier::BOLD))]),
            Line::default(),
        ];
        if self.naming {
            out.push(Line::from("  File name"));
            let chars: Vec<char> = self.name.chars().collect();
            let head: String = chars[..self.cursor].iter().collect();
            let (under, tail) = match chars.get(self.cursor) {
                Some(ch) => (ch.to_string(), chars[self.cursor + 1..].iter().collect::<String>()),
                None => (" ".to_string(), String::new()),
            };
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(">", dim),
                Span::raw(" "),
                Span::raw(head),
                Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)),
                Span::raw(tail),
            ]));
            if let Some(error) = &self.error {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2718} {error}"), Style::default().fg(theme.error))]));
            }
            out.push(Line::default());
            out.push(guide("enter to save \u{b7} esc to go back", Escape::Named("go back"), dim));
            return out;
        }
        let label_width = OPTIONS.iter().map(|(label, _)| label.chars().count()).max().unwrap_or(0);
        // Gutter, pointer and the label column, then two spaces.
        let lead = 2 + 2 + label_width + 2;
        let cap = width.saturating_sub(lead + 2).max(1);
        for (index, (label, description)) in OPTIONS.iter().enumerate() {
            let focused = index == self.focus;
            let first = out.len();
            for (row_index, row) in wrap(description, cap).into_iter().enumerate() {
                if row_index > 0 {
                    out.push(Line::from(vec![Span::raw(" ".repeat(lead)), Span::styled(row, dim)]));
                    continue;
                }
                out.push(Line::from(vec![
                    Span::raw("  "),
                    if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
                    Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                    Span::raw(" ".repeat(label_width - label.chars().count() + 2)),
                    Span::styled(row, dim),
                ]));
            }
            tag_option(&mut out[first..], "export", self.focus, index, OPTIONS.len());
        }
        out.push(Line::default());
        out.push(guide("\u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel", Escape::Cancel, dim));
        out
    }
}

fn tag_option(rows: &mut [Line<'static>], menu: &'static str, from: usize, to: usize, count: usize) {
    let mut keys = crate::tui::hit::tab_steps(KeyCode::Down, from, to, count);
    keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    crate::tui::hit::tag_rows(rows, &crate::tui::hit::Target::option(menu, keys), 2, 0);
}

fn guide(text: &str, escape: Escape, dim: Style) -> Line<'static> {
    Line::from(vec![Span::raw("  "), Span::styled(crate::tui::dialog_guide::guide(text.to_string(), escape), dim)])
}

fn default_name(first_prompt: Option<&str>) -> String {
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M%S");
    let slug = first_prompt.map(slug).unwrap_or_default();
    if slug.is_empty() {
        format!("conversation-{stamp}.txt")
    } else {
        format!("{stamp}-{slug}.txt")
    }
}

fn slug(prompt: &str) -> String {
    let chars: Vec<char> = prompt.chars().collect();
    let head: String = if chars.len() > 50 { chars[..49].iter().collect() } else { prompt.to_string() };
    let kept: String = head
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch.is_whitespace() || *ch == '-')
        .collect();
    let mut out = String::new();
    for ch in kept.chars() {
        let ch = if ch.is_whitespace() { '-' } else { ch };
        if ch == '-' && out.ends_with('-') {
            continue;
        }
        out.push(ch);
    }
    out.trim_matches('-').to_string()
}

pub(in crate::tui) enum SaveError {
    Exists(PathBuf),
    Other(String),
}

pub(in crate::tui) fn target(name: &str, cwd: &Path) -> PathBuf {
    let path = crate::tui::image_paste::command_path(name);
    let trimmed = path.as_ref();
    let named = if has_extension(trimmed) { trimmed.to_string() } else { format!("{trimmed}.txt") };
    let path = match named.strip_prefix("~/") {
        Some(rest) => crate::runtime_env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest),
        None if Path::new(&named).is_absolute() => PathBuf::from(&named),
        None => cwd.join(&named),
    };
    normalize(&path)
}

fn has_extension(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name);
    base != ".." && !matches!(base.rfind('.'), Some(0) | None)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(in crate::tui) fn save(path: &Path, text: &str, overwrite: bool) -> Result<(), SaveError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| SaveError::Other(node_error(&error, "mkdir", &first_missing(parent))))?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(SaveError::Other(format!(
            "Refusing to write through symlink: {}. Resolve the symlink and pass the real target path explicitly.",
            path.display()
        )));
    }
    let temp = PathBuf::from(format!("{}.tmp.{}.{}", path.display(), std::process::id(), random_hex()));
    let write_temp = || -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    if let Err(error) = write_temp() {
        let _ = std::fs::remove_file(&temp);
        return Err(SaveError::Other(node_error(&error, "open", &temp)));
    }
    let placed = if overwrite {
        std::fs::rename(&temp, path).map_err(|error| SaveError::Other(node_error(&error, "rename", &temp)))
    } else {
        match std::fs::hard_link(&temp, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(SaveError::Exists(path.to_path_buf())),
            // A file system without hard links: a plain exclusive create.
            Err(_) => {
                let created = std::fs::OpenOptions::new().write(true).create_new(true).open(path).and_then(|mut file| {
                    use std::io::Write;
                    file.write_all(text.as_bytes())
                });
                match created {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(SaveError::Exists(path.to_path_buf())),
                    Err(error) => Err(SaveError::Other(node_error(&error, "open", path))),
                }
            }
        }
    };
    if !overwrite || placed.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    placed
}

fn first_missing(dir: &Path) -> PathBuf {
    let mut missing = dir.to_path_buf();
    let mut current = dir;
    while let Some(parent) = current.parent() {
        if parent.exists() {
            break;
        }
        missing = parent.to_path_buf();
        current = parent;
    }
    missing
}

fn random_hex() -> String {
    uuid::Uuid::new_v4().as_bytes()[..6].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn node_error(error: &std::io::Error, call: &str, path: &Path) -> String {
    let Some(errno) = crate::platform::errno(&error) else { return error.to_string() };
    let (code, description) = match errno {
        libc::EACCES => ("EACCES", "permission denied"),
        libc::EPERM => ("EPERM", "operation not permitted"),
        libc::ENOENT => ("ENOENT", "no such file or directory"),
        libc::ENOTDIR => ("ENOTDIR", "not a directory"),
        libc::EISDIR => ("EISDIR", "illegal operation on a directory"),
        libc::EEXIST => ("EEXIST", "file already exists"),
        libc::ENOSPC => ("ENOSPC", "no space left on device"),
        libc::EROFS => ("EROFS", "read-only file system"),
        libc::ENAMETOOLONG => ("ENAMETOOLONG", "name too long"),
        libc::ELOOP => ("ELOOP", "too many symbolic links encountered"),
        #[cfg(unix)]
        libc::EDQUOT => ("EDQUOT", "disk quota exceeded"),
        libc::EXDEV => ("EXDEV", "cross-device link not permitted"),
        _ => return error.to_string(),
    };
    format!("{code}: {description}, {call} '{}'", path.display())
}

const PATH_LIMIT: usize = 160;

pub(in crate::tui) fn display_path(path: &str) -> String {
    let clean: String = path
        .chars()
        .map(|ch| {
            let code = ch as u32;
            let control = code < 0x20 || (0x7f..=0x9f).contains(&code);
            let invisible = matches!(code, 0x061c | 0x2028 | 0x2029 | 0x202a..=0x202e | 0x2066..=0x2069 | 0xe000..=0xf8ff);
            if control || invisible { '\u{fffd}' } else { ch }
        })
        .collect();
    let units = clean.encode_utf16().count();
    if units <= PATH_LIMIT {
        return clean;
    }
    let chars: Vec<char> = clean.chars().collect();
    let mut width = 0;
    let mut start = chars.len();
    while start > 0 {
        let next = bun_width::CharWidth::width(chars[start - 1]).unwrap_or(0);
        if width + next > PATH_LIMIT {
            break;
        }
        width += next;
        start -= 1;
    }
    let tail: String = chars[start..].iter().collect();
    format!("[+{} chars] \u{2026}{tail}", units - tail.encode_utf16().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_matches_the_reference() {
        assert_eq!(slug("hello there friend"), "hello-there-friend");
        assert_eq!(
            slug("Hello, World! What's up?  \u{dc}n\u{ef}code \u{2713} test_under/slash This is a very long prompt that goes on and on beyond fifty characters"),
            "hello-world-whats-up-ncode-testundersl"
        );
    }

    #[test]
    fn target_adds_txt_only_without_an_extension() {
        let cwd = Path::new("/w");
        assert_eq!(target("out", cwd), PathBuf::from("/w/out.txt"));
        assert_eq!(target("  sub/x.md ", cwd), PathBuf::from("/w/sub/x.md"));
        assert_eq!(target(".hidden", cwd), PathBuf::from("/w/.hidden.txt"));
        assert_eq!(target("../a", cwd), PathBuf::from("/a.txt"));
        assert_eq!(target("/abs/f.log", cwd), PathBuf::from("/abs/f.log"));
    }

    #[test]
    fn save_is_create_only_until_overwrite_is_confirmed() {
        let dir = std::env::temp_dir().join(format!("export-save-{}", random_hex()));
        let path = dir.join("nested").join("out.txt");
        assert!(save(&path, "one", false).is_ok());
        assert!(matches!(save(&path, "two", false), Err(SaveError::Exists(found)) if found == path));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        assert!(save(&path, "two", true).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary file is left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_a_symlink_either_way() {
        let dir = std::env::temp_dir().join(format!("export-link-{}", random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("link.txt");
        crate::platform::symlink(dir.join("real.txt"), &link).unwrap();
        for overwrite in [false, true] {
            match save(&link, "x", overwrite) {
                Err(SaveError::Other(message)) => assert!(message.starts_with("Refusing to write through symlink: "), "{message}"),
                _ => panic!("a link must be refused"),
            }
        }
        assert!(!dir.join("real.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn going_back_from_the_name_reopens_the_picker_on_its_first_option() {
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut export = Export::new(Some("hello"));
        assert!(matches!(export.key(press(KeyCode::Down)), Outcome::Stay));
        assert!(matches!(export.key(press(KeyCode::Enter)), Outcome::Stay));
        assert!(export.naming);
        export.key(press(KeyCode::Char('x')));
        let typed = export.name.clone();
        export.key(press(KeyCode::Esc));
        assert!(!export.naming);
        assert_eq!(export.focus, 0);
        assert_eq!(export.name, typed);
    }

    #[test]
    fn long_paths_keep_their_tail() {
        let long = format!("/{}", "a".repeat(200));
        let shown = display_path(&long);
        assert!(shown.starts_with("[+41 chars] \u{2026}"), "{shown}");
        assert!(shown.ends_with(&"a".repeat(160)));
        assert_eq!(display_path("/short\u{7}x"), "/short\u{fffd}x");
    }
}
