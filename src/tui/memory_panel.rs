use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use bun_width::StringWidth;

use super::option_list::{self, Item, Row};
use super::{App, UiItem};
use crate::config;
use crate::memory_dream::{self, RAISE_REFUSED};
use crate::tui::markdown::Theme;
use crate::api::ContentBlock;

const LEARN_MORE: &str = "Learn more: https://code.claude.com/docs/en/memory";
const CANCELLED: &str = "Closed memory";
const GUIDE: &str = "\u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to close";
const GUIDE_TOGGLE: &str = "\u{2191}/\u{2193} to navigate \u{b7} space to toggle \u{b7} esc to close";
const GUIDE_FIXED: &str = "\u{2191}/\u{2193} to navigate \u{b7} esc to close";

static LAST_PICK: Mutex<Option<PathBuf>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Toggles,
    List,
}

struct Entry {
    label: String,
    description: String,
    target: Target,
}

#[derive(Clone)]
enum Target {
    File(PathBuf),
    Folder(String),
}

struct Dream {
    enabled: bool,
    last: Mutex<(bool, f64)>,
    cwd: PathBuf,
    bare: bool,
}

struct Toggle {
    label: &'static str,
    value: bool,
    disabled: bool,
    description: Option<String>,
}

pub(super) struct MemoryPanel {
    files: Vec<Entry>,
    folder: Entry,
    team: Option<Entry>,
    auto_memory: bool,
    dream: Option<Dream>,
    raise_allowed: bool,
    folder_shown: bool,
    focus: Focus,
    toggle: usize,
    cursor: usize,
    scroll: option_list::Scroll,
    edit: Option<PathBuf>,
}

impl MemoryPanel {
    fn new(cwd: &Path, bare: bool, raise_allowed: bool) -> MemoryPanel {
        let user = config::config_dir().join("CLAUDE.md");
        let project = cwd.join("CLAUDE.md");
        let user_dir = config::config_dir();
        let checked_in = config::git_is_repo(cwd);
        let same = |a: &Path, b: &Path| {
            a == b || crate::platform::canonicalize(a).ok().zip(crate::platform::canonicalize(b).ok()).is_some_and(|(a, b)| a == b)
        };
        let saved_in_user = format!("Saved in {}", tilde_path(&user));
        let entry = |path: &Path| {
            let user_scope = same(path, &user) || path.starts_with(&user_dir);
            let (label, description) = if same(path, &user) {
                ("User instructions".to_string(), saved_in_user.clone())
            } else if same(path, &project) {
                let verb = if checked_in { "Checked in at" } else { "Saved in" };
                ("Project instructions".to_string(), format!("{verb} ./CLAUDE.md"))
            } else {
                let description = if user_scope { saved_in_user.clone() } else { String::new() };
                (display_path(path, cwd), description)
            };
            Entry { label, description, target: Target::File(path.to_path_buf()) }
        };
        let loaded: Vec<_> = config::collect_memory(cwd, bare)
            .into_iter()
            .filter(|file| file.kind.reported_to_hooks() && !file.path.to_string_lossy().starts_with('<'))
            .collect();
        let mut files: Vec<Entry> = loaded.iter().map(|file| entry(&file.path)).collect();
        if !loaded.iter().any(|file| same(&file.path, &user)) {
            files.push(entry(&user));
        }
        if !loaded.iter().any(|file| same(&file.path, &project)) {
            files.push(entry(&project));
        }
        let auto_dir = config::auto_memory_path(cwd, bare).unwrap_or_else(|| config::memory_project_dir(cwd).join("memory"));
        let folder = Entry {
            label: "Open auto-memory folder".into(),
            description: String::new(),
            target: Target::Folder(format!("{}/", auto_dir.display())),
        };
        let team = memory_dream::has_team_store().then(|| Entry {
            label: "Open team memory folder".into(),
            description: String::new(),
            target: Target::Folder(memory_dream::team_memory_dir(&auto_dir)),
        });
        let auto_memory = config::auto_memory_enabled();
        let dream = (auto_memory && memory_dream::available()).then(|| Dream {
            enabled: memory_dream::enabled(),
            last: Mutex::new((memory_dream::is_running(), memory_dream::last_dreamt(cwd, bare))),
            cwd: cwd.to_path_buf(),
            bare,
        });
        let mut panel = MemoryPanel {
            files,
            folder,
            team,
            auto_memory,
            dream,
            raise_allowed,
            folder_shown: auto_memory,
            focus: Focus::List,
            toggle: 0,
            cursor: 0,
            scroll: option_list::Scroll::default(),
            edit: None,
        };
        panel.toggle = panel.last_toggle();
        let last = LAST_PICK.lock().ok().and_then(|pick| pick.clone());
        if let Some(last) = last {
            if let Some(index) = panel.entries().iter().position(|entry| matches!(&entry.target, Target::File(path) if *path == last)) {
                panel.cursor = index;
            }
        }
        panel
    }

    fn entries(&self) -> Vec<&Entry> {
        let mut out: Vec<&Entry> = self.files.iter().collect();
        if self.folder_shown {
            out.push(&self.folder);
            if let Some(team) = &self.team {
                out.push(team);
            }
        }
        out
    }

    pub fn lines(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let body = self.body(width, term_rows, fullscreen, theme);
        if fullscreen {
            return super::panel::fullscreen_frame(body, width, theme);
        }
        body
    }

    fn body(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let inner = width.saturating_sub(4).max(1);
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![Span::raw("  "), Span::styled("Memory", Style::default().add_modifier(Modifier::BOLD))]),
            Line::default(),
        ];
        let toggles = self.focus == Focus::Toggles;
        let form = self.toggles();
        let column = form.iter().map(|row| row.label.width()).max().unwrap_or(0);
        for (index, row) in form.iter().enumerate() {
            let current = index == self.toggle;
            let focused = toggles && current;
            let value_style = if row.disabled {
                dim
            } else if focused {
                accent
            } else {
                Style::default()
            };
            out.push(Line::from(vec![
                Span::raw("  "),
                if current { Span::styled("\u{276f}", if toggles { accent } else { dim }) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(row.label, if focused { accent } else { Style::default() }),
                Span::raw(" ".repeat(column - row.label.width() + 2)),
                Span::styled(if row.value { "on" } else { "off" }, value_style),
            ]));
            if let Some(description) = &row.description {
                out.push(Line::from(vec![Span::raw("    "), Span::styled(option_list::truncate(description, inner), dim)]));
            }
        }
        out.push(Line::default());
        let rows: Vec<Row> = self
            .entries()
            .into_iter()
            .map(|entry| {
                let long = entry.description.width() > 30;
                Row::Item(Item {
                    icon: None,
                    icon_style: None,
                    label: entry.label.clone(),
                    meta: if long { Vec::new() } else { vec![entry.description.clone()] },
                    description: long.then(|| entry.description.clone()),
                })
            })
            .collect();
        let chrome = if self.dream.is_some() { 11 } else { 9 };
        let visible = option_list::visible_rows(term_rows, chrome, fullscreen);
        for line in option_list::render(&rows, self.cursor, toggles, visible, inner, theme, Style::default().fg(theme.suggestion), &self.scroll) {
            out.push(option_list::indent("  ", line));
        }
        out.push(Line::default());
        for row in option_list::wrap(LEARN_MORE, inner) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        let guide = if !toggles {
            GUIDE
        } else if form.get(self.toggle).is_some_and(|row| !row.disabled) {
            GUIDE_TOGGLE
        } else {
            GUIDE_FIXED
        };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim)]));
        out
    }

    fn raise_refused(&self) -> bool {
        !self.auto_memory && !self.raise_allowed
    }

    fn toggles(&self) -> Vec<Toggle> {
        let refused = self.raise_refused();
        let mut rows = vec![Toggle {
            label: "Auto-memory",
            value: self.auto_memory,
            disabled: refused,
            description: refused.then(|| format!("off \u{b7} {RAISE_REFUSED}")),
        }];
        if let Some(dream) = &self.dream {
            let row = self.dream_row(dream);
            rows.push(Toggle {
                label: "Auto-dream",
                value: self.auto_memory && dream.enabled,
                disabled: !row.toggleable,
                description: Some(row.description()),
            });
        }
        rows
    }

    fn last_toggle(&self) -> usize {
        usize::from(self.dream.is_some())
    }

    fn dream_row(&self, dream: &Dream) -> memory_dream::Row {
        let running = memory_dream::is_running();
        let last = {
            let mut seen = dream.last.lock().unwrap_or_else(|error| error.into_inner());
            if seen.0 != running {
                *seen = (running, memory_dream::last_dreamt(&dream.cwd, dream.bare));
            }
            seen.1
        };
        memory_dream::row(self.auto_memory, dream.enabled, running, Some(last), self.raise_allowed, memory_dream::now_ms())
    }

    fn toggles_key(&mut self, up: bool, down: bool, flip: bool) -> Option<(&'static str, bool)> {
        if down {
            if self.toggle < self.last_toggle() {
                self.toggle += 1;
            } else {
                self.focus = Focus::List;
            }
        } else if up {
            self.toggle = self.toggle.saturating_sub(1);
        } else if flip {
            return self.flip();
        }
        None
    }

    fn enter_toggles(&mut self) {
        self.focus = Focus::Toggles;
        self.toggle = self.last_toggle();
    }

    fn flip(&mut self) -> Option<(&'static str, bool)> {
        if self.toggle == 0 {
            if self.raise_refused() {
                return None;
            }
            self.auto_memory = !self.auto_memory;
            return Some(("autoMemoryEnabled", self.auto_memory));
        }
        let dream = self.dream.as_ref()?;
        if !self.dream_row(dream).toggleable {
            return None;
        }
        let on = !(self.auto_memory && dream.enabled);
        if on && !self.raise_allowed {
            return None;
        }
        self.dream.as_mut()?.enabled = on;
        Some(("autoDreamEnabled", on))
    }
}

fn tilde_path(path: &Path) -> String {
    if let Some(home) = crate::platform::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

fn display_path(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        return relative.display().to_string();
    }
    tilde_path(path)
}

fn shown_path(path: &Path, cwd: &Path) -> String {
    let text = path.display().to_string();
    let home = crate::platform::home_string();
    let base = cwd.display().to_string();
    let tilde = (!home.is_empty() && text.starts_with(&home)).then(|| format!("~{}", &text[home.len()..]));
    let dot = text.starts_with(&base).then(|| {
        let rest = text[base.len()..].trim_start_matches('/');
        format!("./{rest}")
    });
    match (tilde, dot) {
        (Some(tilde), Some(dot)) => if tilde.len() <= dot.len() { tilde } else { dot },
        (Some(path), None) | (None, Some(path)) => path,
        (None, None) => text,
    }
}

pub(super) fn open(app: &mut App) {
    let raise_allowed = memory_dream::raise_allowed(&app.rt);
    app.memory_panel = Some(MemoryPanel::new(&app.cwd, app.rt.bare, raise_allowed));
    app.repin();
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(panel) = app.memory_panel.as_mut() else {
        return;
    };
    panel.folder_shown = panel.auto_memory;
    let count = panel.entries().len();
    panel.cursor = panel.cursor.min(count.saturating_sub(1));
    let key = if panel.focus == Focus::List {
        let Some(key) = option_list::read_key(count, &panel.scroll, &mut panel.cursor, key) else { return };
        key
    } else {
        key
    };
    // The list is a Select inside the dialog frame, whose cancel is the
    // Confirmation key.
    let action = crate::keybindings::action(&key, &["Confirmation", "Select"]);
    let up = action.as_deref() == Some("select:previous");
    let down = action.as_deref() == Some("select:next");
    if matches!(action.as_deref(), Some("select:cancel" | "confirm:no")) {
        app.memory_panel = None;
        finish(app, CANCELLED.to_string(), false);
        return;
    }
    match panel.focus {
        Focus::Toggles => {
            let sideways = matches!(key.code, KeyCode::Left | KeyCode::Right) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            let flip = sideways || matches!(action.as_deref(), Some("select:accept" | "confirm:toggle"));
            if let Some((setting, value)) = panel.toggles_key(up, down, flip) {
                config::set_config_setting(setting, serde_json::Value::Bool(value));
                config::reload_settings();
                if setting == "autoMemoryEnabled" {
                    app.reread_instructions(if value { "auto_memory_back_on" } else { "auto_memory_off" });
                }
            }
        }
        Focus::List => {
            if up {
                if panel.cursor == 0 {
                    panel.enter_toggles();
                } else {
                    panel.cursor -= 1;
                }
            } else if down {
                panel.cursor = if panel.cursor + 1 >= count { 0 } else { panel.cursor + 1 };
            } else if action.as_deref() == Some("select:accept") {
                let target = panel.entries().get(panel.cursor).map(|entry| entry.target.clone());
                match target {
                    Some(Target::Folder(dir)) => open_folder(&dir),
                    Some(Target::File(path)) => {
                        if let Ok(mut last) = LAST_PICK.lock() {
                            *last = Some(path.clone());
                        }
                        panel.edit = Some(path);
                    }
                    None => {}
                }
            }
        }
    }
}

fn open_folder(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    let dir = std::path::PathBuf::from(dir);
    std::thread::spawn(move || crate::platform::opener::open_path(&dir));
}

pub(super) fn editor() -> Option<(String, Option<&'static str>)> {
    for name in ["VISUAL", "EDITOR"] {
        if let Some(value) = crate::runtime_env::var(name).ok().filter(|value| !value.is_empty()) {
            return Some((value, Some(if name == "VISUAL" { "$VISUAL" } else { "$EDITOR" })));
        }
    }
    let path = crate::runtime_env::var_os("PATH")?;
    ["code", "vi", "nano"]
        .into_iter()
        .find(|name| std::env::split_paths(&path).any(|dir| is_executable(&dir.join(name))))
        .map(|name| (name.to_string(), None))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

pub(super) fn is_gui(command: &str) -> bool {
    super::prompt_editor::windowed_editor(command).is_some()
}

pub(super) async fn run_pending_edit(app: &mut App, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) {
    let Some(path) = app.memory_panel.as_mut().and_then(|panel| panel.edit.take()) else {
        return;
    };
    let shown = shown_path(&path, &app.cwd);
    let text = match prepare(&path) {
        Err(error) => format!("Couldn't open {shown}: {error}"),
        Ok(()) => match editor() {
            None => format!("Couldn't open {shown} in an editor. If no editor is configured, set $EDITOR or $VISUAL, then run /memory again."),
            Some((command, source)) => {
                if launch(&command, &path, terminal).await {
                    let hint = match source {
                        Some(name) => format!("> Using {name}=\"{command}\". To change editor, set $EDITOR or $VISUAL environment variable."),
                        None => "> To use a different editor, set the $EDITOR or $VISUAL environment variable.".to_string(),
                    };
                    format!("Opened {shown}\n\n{hint}")
                } else {
                    format!("Couldn't open {shown} in an editor. If no editor is configured, set $EDITOR or $VISUAL, then run /memory again.")
                }
            }
        },
    };
    app.memory_panel = None;
    finish(app, text, true);
}

fn prepare(path: &Path) -> std::io::Result<()> {
    let user_dir = config::config_dir();
    if path.starts_with(&user_dir) {
        std::fs::create_dir_all(&user_dir)?;
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

struct EditorAlternateScreen;

impl Drop for EditorAlternateScreen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    }
}

pub(super) async fn launch(command: &str, path: &Path, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) -> bool {
    let argv = crate::platform::shell::editor_words(command);
    let Some((program, args)) = argv.split_first() else { return false };
    if is_gui(command) {
        let mut child = if cfg!(windows) {
            let shown = path.display().to_string();
            if let Some(found) = super::prompt_editor::cmd_metacharacter(&shown) {
                crate::skills::debug_log_at("ERROR", &super::prompt_editor::cmd_refusal_log(found, &shown));
                return false;
            }
            crate::platform::shell::node_shell(&format!("{command} \"{shown}\""))
        } else {
            let mut child = crate::platform::command(program);
            child.args(args).arg(path);
            child
        };
        child.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        crate::platform::process_group(&mut child);
        return match child.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                true
            }
            Err(_) => false,
        };
    }
    let _ = terminal.show_cursor();
    #[cfg(unix)]
    let interrupt = super::EditorInterrupt::ignore().ok();
    if !super::restore_terminal() {
        return false;
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen);
    let alternate_screen = EditorAlternateScreen;
    let status = super::run_editor(&argv, path).await;
    drop(alternate_screen);
    if let Ok(restored) = super::setup_terminal() {
        *terminal = restored;
    }
    #[cfg(unix)]
    drop(interrupt);
    let _ = terminal.clear();
    status.is_ok()
}

fn finish(app: &mut App, text: String, markdown: bool) {
    record_local(app, "memory", &text);
    app.items.push(if markdown { UiItem::MemoryResult(text) } else { UiItem::CommandResult(text) });
}

pub(super) fn record_local(app: &mut App, name: &str, text: &str) {
    let error = match app.rt.session.lock() {
        Ok(mut guard) => guard
            .as_mut()
            .and_then(|session| session.record_interactive_local(name, "", text).err().map(|error| error.to_string())),
        Err(error) => Some(error.to_string()),
    };
    if let Some(error) = error {
        app.push_notice(format!("Could not record /{name} in the session transcript: {error}"));
    }
    app.context_pending.push(ContentBlock::text(format!(
        "<command-name>/{name}</command-name>\n            <command-message>{name}</command-message>\n            <command-args></command-args>\n"
    )));
    app.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{text}</local-command-stdout>\n")));
    app.hint_at = std::time::Instant::now();
    app.repin();
}

pub(super) fn result_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let mut out: Vec<Line<'static>> = Vec::new();
    let lead = |out: &mut Vec<Line<'static>>, mut spans: Vec<Span<'static>>| {
        let head = if out.is_empty() { Span::styled("  \u{23bf}  ", dim) } else { Span::raw("     ") };
        spans.insert(0, head);
        out.push(Line::from(spans));
    };
    for line in text.split('\n') {
        if line.is_empty() {
            if out.is_empty() {
                lead(&mut out, Vec::new());
            } else {
                out.push(Line::default());
            }
        } else if let Some(quote) = line.strip_prefix("> ") {
            for row in option_list::wrap(quote, width.saturating_sub(7)) {
                lead(&mut out, vec![
                    Span::styled("\u{258e}", Style::default().add_modifier(Modifier::DIM)),
                    Span::raw(" "),
                    Span::styled(row, Style::default().add_modifier(Modifier::ITALIC)),
                ]);
            }
        } else {
            for row in option_list::wrap(line, width.saturating_sub(5)) {
                lead(&mut out, vec![Span::raw(row)]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(auto_memory: bool, raise_allowed: bool) -> MemoryPanel {
        MemoryPanel {
            files: Vec::new(),
            folder: Entry { label: "Open auto-memory folder".into(), description: String::new(), target: Target::Folder("/tmp/m/".into()) },
            team: None,
            auto_memory,
            dream: None,
            raise_allowed,
            folder_shown: auto_memory,
            focus: Focus::Toggles,
            toggle: 0,
            cursor: 0,
            scroll: option_list::Scroll::default(),
            edit: None,
        }
    }

    fn dreaming(auto_memory: bool, enabled: bool, raise_allowed: bool, last: f64) -> MemoryPanel {
        let mut panel = panel(auto_memory, raise_allowed);
        panel.dream = Some(Dream { enabled, last: Mutex::new((false, last)), cwd: PathBuf::from("/nonexistent"), bare: false });
        panel.toggle = panel.last_toggle();
        panel
    }

    fn row_after<'a>(lines: &'a [String], label: &str) -> &'a [String] {
        let at = lines.iter().position(|line| line.contains(label)).expect("the row");
        &lines[at..]
    }

    fn text(panel: &MemoryPanel) -> Vec<String> {
        panel.lines(100, 40, false, &Theme::default()).iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn an_off_toggle_that_cannot_be_raised_says_why_and_stays_off() {
        let refused = panel(false, false);
        let lines = text(&refused);
        let row = lines.iter().position(|line| line.contains("Auto-memory")).expect("the toggle row");
        assert_eq!(lines[row], "  \u{276f} Auto-memory  off");
        assert_eq!(lines[row + 1], "    off \u{b7} can't be turned on here; use a session started outside Claude Code");
        assert!(refused.raise_refused());
        let on = panel(true, false);
        assert!(!on.raise_refused(), "turning it off still works");
        assert!(text(&on).iter().any(|line| line == "  \u{276f} Auto-memory  on"));
        assert!(!text(&on).iter().any(|line| line.contains("can't be turned on here")));
        assert!(!panel(false, true).raise_refused());
    }

    #[test]
    fn without_the_dream_on_offer_the_form_keeps_its_one_row() {
        let mut only = panel(true, true);
        assert!(!text(&only).iter().any(|line| line.contains("Auto-dream")));
        assert_eq!(only.toggles().len(), 1);
        assert_eq!(only.toggles_key(false, true, false), None);
        assert!(only.focus == Focus::List, "Down from the only toggle reaches the list");
    }

    #[test]
    fn the_auto_dream_row_sits_under_auto_memory_with_its_last_run() {
        let theme = Theme::default();
        let mut never = dreaming(true, true, true, 0.0);
        never.focus = Focus::List;
        let lines = text(&never);
        let rows = row_after(&lines, "Auto-memory");
        assert_eq!(rows[..3], ["    Auto-memory  on", "  \u{276f} Auto-dream   on", "    never"]);
        let drawn = never.lines(100, 40, false, &theme);
        let dream = drawn.iter().find(|line| line.to_string().contains("Auto-dream")).expect("the row");
        assert_eq!(dream.spans[1].style, theme.dim_style(), "a dim pointer while the list has the keys");
        let three_hours = (memory_dream::now_ms() - 3 * 3_600_000 - 5_000) as f64;
        let lines = text(&dreaming(true, false, true, three_hours));
        assert_eq!(row_after(&lines, "Auto-dream")[..2], ["  \u{276f} Auto-dream   off", "    last ran 3h ago"]);
    }

    #[test]
    fn auto_dream_reads_off_and_stays_put_while_auto_memory_is_off() {
        let theme = Theme::default();
        let mut off = dreaming(false, true, true, 0.0);
        let lines = text(&off);
        assert_eq!(row_after(&lines, "Auto-dream")[..2], ["  \u{276f} Auto-dream   off", "    off while auto-memory is off"]);
        let drawn = off.lines(100, 40, false, &theme);
        let dream = drawn.iter().find(|line| line.to_string().contains("Auto-dream")).expect("the row");
        assert_eq!(dream.spans[5].style, theme.dim_style(), "a toggle that cannot change reads dim");
        assert_eq!(off.flip(), None);
        assert!(off.dream.as_ref().is_some_and(|dream| dream.enabled), "the setting is untouched");
        let mut turned_off = dreaming(true, true, true, 0.0);
        turned_off.toggle = 0;
        assert_eq!(turned_off.flip(), Some(("autoMemoryEnabled", false)));
        let lines = text(&turned_off);
        assert_eq!(row_after(&lines, "Auto-dream")[..2], ["    Auto-dream   off", "    off while auto-memory is off"]);
    }

    #[test]
    fn auto_dream_flips_and_writes_its_setting() {
        let mut dream = dreaming(true, false, true, 0.0);
        assert_eq!(dream.toggles_key(false, false, true), Some(("autoDreamEnabled", true)));
        assert_eq!(row_after(&text(&dream), "Auto-dream")[0], "  \u{276f} Auto-dream   on");
        assert_eq!(dream.toggles_key(false, false, true), Some(("autoDreamEnabled", false)));
        assert_eq!(row_after(&text(&dream), "Auto-dream")[0], "  \u{276f} Auto-dream   off");
        let mut refused = dreaming(true, false, false, 0.0);
        assert_eq!(row_after(&text(&refused), "Auto-dream")[1], "    off \u{b7} can't be turned on here; use a session started outside Claude Code");
        assert_eq!(refused.flip(), None);
        assert_eq!(dreaming(true, true, false, 0.0).flip(), Some(("autoDreamEnabled", false)), "turning it off still works");
    }

    #[test]
    fn the_toggles_move_as_one_form() {
        let mut form = dreaming(true, true, true, 0.0);
        form.focus = Focus::List;
        form.toggle = 0;
        form.enter_toggles();
        assert!(form.focus == Focus::Toggles && form.toggle == 1, "Up from the list lands on the last toggle");
        assert_eq!(form.toggles_key(true, false, false), None);
        assert_eq!(form.toggle, 0);
        assert_eq!(row_after(&text(&form), "Auto-memory")[..2], ["  \u{276f} Auto-memory  on", "    Auto-dream   on"]);
        form.toggles_key(true, false, false);
        assert!(form.focus == Focus::Toggles && form.toggle == 0, "Up stops at the first toggle");
        form.toggles_key(false, true, false);
        assert_eq!(form.toggle, 1);
        form.toggles_key(false, true, false);
        assert!(form.focus == Focus::List && form.toggle == 1, "Down past the last toggle reaches the list");
    }

    #[test]
    fn the_team_folder_follows_the_auto_memory_folder() {
        let mut shared = panel(true, true);
        shared.team = Some(Entry { label: "Open team memory folder".into(), description: String::new(), target: Target::Folder("/tmp/m/team/".into()) });
        let labels: Vec<&str> = shared.entries().iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(labels, ["Open auto-memory folder", "Open team memory folder"]);
        assert!(matches!(&shared.entries()[1].target, Target::Folder(dir) if dir == "/tmp/m/team/"));
        assert!(text(&shared).iter().any(|line| line.contains("Open team memory folder")));
        shared.folder_shown = false;
        assert!(shared.entries().is_empty());
    }

    #[test]
    fn the_dialog_chrome_is_uncoloured_and_fullscreen_keeps_the_margin() {
        let theme = Theme::for_name("dark");
        let mut open = panel(true, true);
        open.focus = Focus::List;
        let classic = open.lines(60, 40, false, &theme);
        assert!(classic[0].spans.iter().all(|span| span.style == Style::default()));
        let title = classic[1].spans.iter().find(|span| span.content == "Memory").expect("the title");
        assert_eq!(title.style, Style::default().add_modifier(Modifier::BOLD));
        let guide = classic.last().expect("the guide");
        assert_eq!(guide.to_string(), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to close");
        assert!(guide.spans.iter().all(|span| !span.style.add_modifier.contains(Modifier::ITALIC)));
        let framed = open.lines(60, 40, true, &theme);
        assert_eq!(framed[0].to_string(), "\u{2594}".repeat(60));
        assert!(framed[0].spans.iter().all(|span| span.style == Style::default()));
        let rows = |lines: &[Line<'static>]| lines.iter().map(|line| line.to_string()).collect::<Vec<_>>();
        assert_eq!(rows(&framed[1..]), rows(&classic[1..]));
    }

    #[test]
    fn the_guide_follows_the_focused_row() {
        let guide = |panel: &MemoryPanel| text(panel).last().cloned().unwrap_or_default();
        let mut dream = dreaming(true, true, true, 0.0);
        assert_eq!(guide(&dream), "  \u{2191}/\u{2193} to navigate \u{b7} space to toggle \u{b7} esc to close");
        dream.focus = Focus::List;
        assert_eq!(guide(&dream), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to close");
        assert_eq!(guide(&dreaming(false, true, true, 0.0)), "  \u{2191}/\u{2193} to navigate \u{b7} esc to close");
        assert_eq!(guide(&panel(false, false)), "  \u{2191}/\u{2193} to navigate \u{b7} esc to close", "a refused Auto-memory");
    }

    #[test]
    fn shown_path_prefers_the_shorter_relative_form() {
        let cwd = Path::new("/work/project");
        assert_eq!(shown_path(Path::new("/work/project/CLAUDE.md"), cwd), "./CLAUDE.md");
        assert_eq!(shown_path(Path::new("/elsewhere/CLAUDE.md"), cwd), "/elsewhere/CLAUDE.md");
    }

    #[test]
    fn gui_editors_are_told_apart() {
        assert!(is_gui("code -w"));
        assert!(!is_gui("/usr/bin/vi"));
        assert!(!is_gui("nano"));
    }

    #[test]
    fn quote_lines_wrap_behind_the_bar() {
        let text = "Opened ./CLAUDE.md\n\n> Using $EDITOR=\"/usr/bin/true\". To change editor, set $EDITOR or $VISUAL environment variable.";
        let lines: Vec<String> = result_lines(text, 60, &Theme::default())
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert_eq!(lines[0], "  \u{23bf}  Opened ./CLAUDE.md");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "     \u{258e} Using $EDITOR=\"/usr/bin/true\". To change editor, set");
        assert_eq!(lines[3], "     \u{258e} $EDITOR or $VISUAL environment variable.");
    }

    #[test]
    fn account_memory_write_dialog_renders_and_resolves() {
        let mut dlg = AccountMemoryWriteDialog::new("Save preference", "Always use --release");
        let lines = dlg.render_lines(60, &Theme::default());
        let joined: String = lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("Account memory"));
        assert!(joined.contains("Save preference"));
        assert!(joined.contains("Always use --release"));
        assert_eq!(dlg.confirm(), AccountMemoryDecision::Allow);
        dlg.move_selection(1);
        assert_eq!(dlg.confirm(), AccountMemoryDecision::AllowAlways);
        dlg.move_selection(1);
        assert_eq!(dlg.confirm(), AccountMemoryDecision::Deny);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountMemoryDecision {
    Allow,
    AllowAlways,
    Deny,
}

#[derive(Clone, Debug)]
pub struct AccountMemoryWriteDialog {
    pub title: String,
    pub preview: String,
    pub selected: usize,
}

impl AccountMemoryWriteDialog {
    pub fn new(title: impl Into<String>, preview: impl Into<String>) -> Self {
        Self { title: title.into(), preview: preview.into(), selected: 0 }
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = 3isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    pub fn confirm(&self) -> AccountMemoryDecision {
        match self.selected {
            0 => AccountMemoryDecision::Allow,
            1 => AccountMemoryDecision::AllowAlways,
            _ => AccountMemoryDecision::Deny,
        }
    }

    pub fn render_lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = vec![
            Line::from(Span::styled("Account memory write confirmation", Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD))),
            Line::from(Span::raw(self.title.clone())),
        ];
        for row in option_list::wrap(&self.preview, width.saturating_sub(4).max(10)) {
            out.push(Line::from(Span::styled(format!("  {row}"), theme.dim_style())));
        }
        let choices = ["Yes, save to account memory", "Yes, allow account memory edits this session", "No, keep local only"];
        for (idx, label) in choices.iter().enumerate() {
            let prefix = if idx == self.selected { "❯ " } else { "  " };
            let style = if idx == self.selected { Style::default().fg(theme.suggestion) } else { Style::default() };
            out.push(Line::from(Span::styled(format!("{prefix}{label}"), style)));
        }
        out
    }
}
