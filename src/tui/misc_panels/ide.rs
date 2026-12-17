use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{head, ide_install, wrapped};
use crate::tui::dialog_guide::Escape;
use crate::ide::Ide;
use crate::tui::markdown::Theme;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(35_000);

pub(in crate::tui) enum Outcome {
    Stay,
    Close(String),
    CloseStyled(String),
    System(String),
}

enum Screen {
    List,
    Enable(usize),
    Disable(bool),
    Connecting {
        ide: Ide,
        task: tokio::task::JoinHandle<anyhow::Result<()>>,
        started: Instant,
    },
    Setup { ides: Vec<&'static str>, focus: usize },
    Installing {
        ide: &'static str,
        task: tokio::task::JoinHandle<Option<ide_install::InstallStatus>>,
    },
    Done(String),
    Open {
        ides: Vec<Ide>,
        focus: usize,
        path: String,
        worktree: bool,
        runner: std::sync::Arc<dyn ide_install::Runner>,
        task: Option<tokio::task::JoinHandle<String>>,
    },
}

pub(in crate::tui) struct IdePicker {
    available: Vec<Ide>,
    unavailable: Vec<Ide>,
    current: Option<Ide>,
    focus: usize,
    checked: Option<usize>,
    screen: Screen,
    cwd: PathBuf,
    welcome: Option<(&'static str, Option<String>)>,
    reader: crate::tui::option_list::Scroll,
}

impl IdePicker {
    pub fn new(cwd: PathBuf) -> IdePicker {
        let all = crate::ide::detect(true);
        let running = if all.is_empty() && !crate::ide::supported_terminal() {
            crate::tips::detect_running_ides()
        } else {
            Vec::new()
        };
        let (available, unavailable): (Vec<Ide>, Vec<Ide>) = all.into_iter().partition(|ide| ide.valid);
        let connected = crate::ide::connected();
        let checked = connected
            .as_ref()
            .and_then(|current| available.iter().position(|ide| ide.url == current.url));
        let current = checked.map(|index| available[index].clone());
        let focus = checked.unwrap_or(available.len());
        let mut picker = IdePicker { available, unavailable, current, focus, checked, screen: Screen::List, cwd, welcome: None, reader: Default::default() };
        match running.as_slice() {
            [] => {}
            [only] => picker.set_up(only),
            _ => picker.screen = Screen::Setup { ides: running, focus: 0 },
        }
        picker
    }

    pub fn open(cwd: PathBuf, worktree: Option<PathBuf>) -> Result<IdePicker, String> {
        let ides: Vec<Ide> = crate::ide::detect(true).into_iter().filter(|ide| ide.valid).collect();
        if ides.is_empty() {
            return Err("No IDEs with the Claude Code extension found.".into());
        }
        let path = worktree.as_deref().unwrap_or(&cwd).to_string_lossy().into_owned();
        let screen = Screen::Open { ides, focus: 0, path, worktree: worktree.is_some(), runner: std::sync::Arc::new(Launch), task: None };
        Ok(IdePicker { available: Vec::new(), unavailable: Vec::new(), current: None, focus: 0, checked: None, screen, cwd, welcome: None, reader: Default::default() })
    }

    fn set_up(&mut self, ide: &'static str) {
        if crate::tui::ask_queue::ide::is_jetbrains(Some(ide)) {
            self.screen = Screen::Done(ide_install::jetbrains_note(ide));
            return;
        }
        let task = tokio::task::spawn_blocking(move || ide_install::install_for_ide(&ide_install::System, ide));
        self.screen = Screen::Installing { ide, task };
    }

    fn global_flag(key: &str) -> Option<bool> {
        crate::config::read_global_root().get(key).and_then(serde_json::Value::as_bool)
    }

    fn asks_enable() -> bool {
        !crate::ide::supported_terminal()
            && Self::global_flag("autoConnectIde") != Some(true)
            && Self::global_flag("hasIdeAutoConnectDialogBeenShown") != Some(true)
    }

    fn asks_disable() -> bool {
        !crate::ide::supported_terminal() && Self::global_flag("autoConnectIde") == Some(true)
    }

    fn set_auto_connect(on: bool) {
        crate::config::set_global_path(&["autoConnectIde"], on.then_some(serde_json::json!(true)));
    }

    fn choose(&mut self) -> Outcome {
        match self.checked {
            Some(_) if Self::asks_enable() => {
                self.screen = Screen::Enable(1);
                Outcome::Stay
            }
            None if Self::asks_disable() => {
                self.screen = Screen::Disable(false);
                Outcome::Stay
            }
            _ => self.select(),
        }
    }

    fn select(&mut self) -> Outcome {
        let Some(index) = self.checked else {
            return match self.current.take() {
                Some(current) => {
                    tokio::spawn(crate::ide::disconnect());
                    Outcome::Close(format!("Disconnected from {}.", current.name))
                }
                None => Outcome::Close("No IDE selected.".into()),
            };
        };
        let ide = self.available[index].clone();
        let task = tokio::spawn(crate::ide::connect(ide.clone()));
        self.screen = Screen::Connecting { ide, task, started: Instant::now() };
        Outcome::Stay
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        let options = self.available.len() + 1;
        match &mut self.screen {
            Screen::Connecting { .. } | Screen::Done(_) => Outcome::Stay,
            Screen::Installing { ide, .. } => match key.code {
                KeyCode::Esc => Outcome::Close(ide_install::still_installing_note(ide)),
                _ => Outcome::Stay,
            },
            Screen::Open { ides, focus, path, worktree, runner, task } => {
                let Some(code) = crate::tui::option_list::read_key(ides.len(), &self.reader, focus, key).map(|key| key.code) else { return Outcome::Stay };
                match code {
                    KeyCode::Esc => Outcome::System("Exited without opening IDE".into()),
                    _ if task.is_some() => Outcome::Stay,
                    KeyCode::Up => {
                        *focus = focus.saturating_sub(1);
                        Outcome::Stay
                    }
                    KeyCode::Down => {
                        *focus = (*focus + 1).min(ides.len().saturating_sub(1));
                        Outcome::Stay
                    }
                    KeyCode::Enter => {
                        let (name, path, worktree, runner) = (ides[*focus].name.clone(), path.clone(), *worktree, runner.clone());
                        *task = Some(tokio::task::spawn_blocking(move || open_project(runner.as_ref(), &name, &path, worktree)));
                        Outcome::Stay
                    }
                    _ => Outcome::Stay,
                }
            }
            Screen::Setup { ides, focus } => match crate::tui::option_list::read_key(ides.len(), &self.reader, focus, key).map(|key| key.code) {
                None => Outcome::Stay,
                Some(code) => match code {
                KeyCode::Esc => Outcome::Close("No IDE selected.".into()),
                KeyCode::Up => {
                    *focus = focus.saturating_sub(1);
                    Outcome::Stay
                }
                KeyCode::Down => {
                    *focus = (*focus + 1).min(ides.len().saturating_sub(1));
                    Outcome::Stay
                }
                KeyCode::Enter => {
                    let ide = ides[*focus];
                    self.set_up(ide);
                    Outcome::Stay
                }
                    _ => Outcome::Stay,
                },
            },
            Screen::Enable(focus) => match key.code {
                KeyCode::Up => {
                    *focus = focus.saturating_sub(1);
                    Outcome::Stay
                }
                KeyCode::Down => {
                    *focus = (*focus + 1).min(1);
                    Outcome::Stay
                }
                KeyCode::Enter => {
                    let yes = *focus == 0;
                    Self::set_auto_connect(yes);
                    crate::config::set_global_path(&["hasIdeAutoConnectDialogBeenShown"], Some(serde_json::json!(true)));
                    self.choose()
                }
                _ => Outcome::Stay,
            },
            // Either answer, or Esc, lets the IDE go; Yes also turns
            // auto-connect off.
            Screen::Disable(yes) => match super::super::risky_confirm::key(yes, &key) {
                super::super::risky_confirm::Answer::Stay => Outcome::Stay,
                super::super::risky_confirm::Answer::Yes => {
                    Self::set_auto_connect(false);
                    self.select()
                }
                super::super::risky_confirm::Answer::No => self.select(),
            },
            Screen::List => match if self.available.is_empty() { Some(key) } else { crate::tui::option_list::read_key(options, &self.reader, &mut self.focus, key) }.map(|key| key.code) {
                None => Outcome::Stay,
                Some(code) => match code {
                KeyCode::Esc => Outcome::Close("IDE selection cancelled".into()),
                KeyCode::Up if !self.available.is_empty() => {
                    self.focus = self.focus.saturating_sub(1);
                    Outcome::Stay
                }
                KeyCode::Down if !self.available.is_empty() => {
                    self.focus = (self.focus + 1).min(options - 1);
                    Outcome::Stay
                }
                KeyCode::Enter if !self.available.is_empty() => {
                    self.checked = (self.focus < self.available.len()).then_some(self.focus);
                    self.choose()
                }
                    _ => Outcome::Stay,
                },
            },
        }
    }

    pub fn connecting(&self) -> bool {
        matches!(self.screen, Screen::Connecting { .. })
    }

    pub fn poll(&mut self) -> Option<Outcome> {
        match &self.screen {
            Screen::Done(note) => return Some(Outcome::CloseStyled(note.clone())),
            Screen::Installing { ide, task } if task.is_finished() => {
                let ide = *ide;
                let Screen::Installing { task, .. } = std::mem::replace(&mut self.screen, Screen::List) else { unreachable!() };
                let status = futures_util::FutureExt::now_or_never(task).and_then(Result::ok).flatten();
                if let Some(status) = status.as_ref().filter(|status| status.installed && !status.previously_installed) {
                    self.welcome = Some((ide, status.installed_version.clone()));
                }
                return Some(Outcome::CloseStyled(ide_install::outcome_note(ide, status.as_ref())));
            }
            Screen::Open { task: Some(task), .. } if task.is_finished() => {
                let Screen::Open { task: Some(task), .. } = std::mem::replace(&mut self.screen, Screen::List) else { unreachable!() };
                return futures_util::FutureExt::now_or_never(task).and_then(Result::ok).map(Outcome::CloseStyled);
            }
            _ => {}
        }
        let Screen::Connecting { ide, task, started } = &self.screen else { return None };
        if task.is_finished() {
            let connected = crate::ide::connected().is_some_and(|current| current.url == ide.url);
            return Some(Outcome::Close(if connected {
                format!("Connected to {}.", ide.name)
            } else {
                format!("Couldn't connect to {}.", ide.name)
            }));
        }
        if started.elapsed() >= CONNECT_TIMEOUT {
            task.abort();
            return Some(Outcome::Close(format!("Connection to {} timed out.", ide.name)));
        }
        None
    }

    pub fn take_welcome(&mut self) -> Option<(&'static str, Option<String>)> {
        self.welcome.take()
    }

    pub fn lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let focus_style = Style::default().fg(theme.suggestion);
        let row = |focused: bool, mark: bool, label: &str| {
            Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", focus_style) } else { Span::raw(" ") },
                Span::raw(" "),
                if mark { Span::styled("\u{2714}", Style::default().fg(theme.success).patch(crate::terminal_io::screen_reader::spoken(CURRENT))) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(label.to_string(), if focused { focus_style } else { Style::default() }),
            ])
        };
        let choice = |focused: bool, label: &str| {
            Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", focus_style) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(label.to_string(), if focused { focus_style } else { Style::default() }),
            ])
        };
        match &self.screen {
            Screen::Connecting { ide, .. } => {
                return vec![Line::from(Span::styled(format!("Connecting to {}\u{2026}", ide.name), dim))];
            }
            Screen::Installing { ide, .. } => {
                return vec![Line::from(Span::styled(format!("{} (esc to stop waiting)", ide_install::installing_text(ide)), dim))];
            }
            Screen::Done(_) => return Vec::new(),
            Screen::Setup { ides, focus } => {
                let mut out = head(width, "Set up Claude Code in an IDE", accent);
                out.push(Line::default());
                let read = crate::tui::option_list::read_by_number(
                    || ides.iter().map(|ide| item(crate::tui::ask_queue::ide::display_name(Some(ide)), false, None)).collect(),
                    width.saturating_sub(2),
                    &self.reader,
                );
                match read {
                    Some(read) => out.extend(read.into_iter().map(|line| crate::tui::option_list::indent("  ", line))),
                    None => {
                        for (index, ide) in ides.iter().enumerate() {
                            out.push(choice(*focus == index, &crate::tui::ask_queue::ide::display_name(Some(ide))));
                        }
                    }
                }
                out.push(Line::default());
                out.push(super::guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
                return out;
            }
            Screen::Open { ides, focus, .. } => {
                let mut out = head(width, "Open the project in an IDE", accent);
                out.push(Line::default());
                match crate::tui::option_list::read_by_number(|| ides.iter().map(|ide| item(ide.name.clone(), false, None)).collect(), width.saturating_sub(2), &self.reader) {
                    Some(read) => out.extend(read.into_iter().map(|line| crate::tui::option_list::indent("  ", line))),
                    None => out.extend(ides.iter().enumerate().map(|(index, ide)| choice(*focus == index, &ide.name))),
                }
                out.push(Line::default());
                let guide = crate::keybindings::byline(&[
                    crate::keybindings::key_hint("enter", "select"),
                    crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "cancel"),
                ]);
                out.push(super::guide(&guide, Escape::Cancel, theme));
                return out;
            }
            Screen::Enable(focus) => {
                let mut out = head(width, "Connect to your IDE automatically?", accent);
                out.push(Line::default());
                out.push(choice(*focus == 0, "Yes, connect at startup"));
                out.push(choice(*focus == 1, "No, connect with /ide"));
                out.push(Line::default());
                out.push(super::guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
                return out;
            }
            Screen::Disable(yes) => {
                let mut out = head(width, "Stop connecting to your IDE automatically?", accent);
                wrapped(&mut out, "  ", "You can also change this in /config", inner, dim);
                out.push(Line::default());
                out.push(choice(*yes, "Yes, stop connecting"));
                out.push(choice(!*yes, "No, keep connecting"));
                out.push(Line::default());
                out.push(super::guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
                return out;
            }
            Screen::List => {}
        }
        let mut out = head(width, "Connect to an IDE", accent);
        out.push(Line::default());
        if self.available.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::raw("No available IDEs detected")]));
            for line in empty_detail().split('\n') {
                wrapped(&mut out, "  ", line, inner, dim);
            }
        } else if let Some(read) = crate::tui::option_list::read_by_number(|| self.list_rows(), width.saturating_sub(2), &self.reader) {
            out.extend(read.into_iter().map(|line| crate::tui::option_list::indent("  ", line)));
        } else {
            for (index, ide) in self.available.iter().enumerate() {
                out.push(row(self.focus == index, self.checked == Some(index), &ide.name));
                let twins = self.available.iter().filter(|other| other.name == ide.name).count();
                if twins > 1 && !ide.workspace_folders.is_empty() {
                    let description = crate::ide::format_workspace_folders(&ide.workspace_folders, 100, &self.cwd);
                    wrapped(&mut out, "      ", &description, width.saturating_sub(6).max(1), dim);
                }
            }
            out.push(row(self.focus == self.available.len(), self.checked.is_none(), "None"));
            if self.available.iter().any(|ide| ide.name == "VS Code" || ide.name == "Visual Studio Code") {
                out.push(Line::default());
                let info = Style::default().fg(theme.suggestion);
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("\u{2139} ", info),
                    Span::styled("Only one Claude Code session can connect to VS Code at a time", info),
                ]));
            }
            if !crate::ide::supported_terminal() {
                out.push(Line::default());
                wrapped(&mut out, "  ", "To connect automatically, use /config or the --ide flag", inner, dim);
            }
        }
        if !self.unavailable.is_empty() {
            out.push(Line::default());
            wrapped(
                &mut out,
                "  ",
                &format!(
                    "Found {} other running {} not open in the current directory.",
                    self.unavailable.len(),
                    if self.unavailable.len() == 1 { "IDE" } else { "IDEs" }
                ),
                inner,
                dim,
            );
            out.push(Line::default());
            for ide in self.unavailable.iter().take(4) {
                let text = format!(
                    "{}: {}",
                    ide.name,
                    crate::ide::format_workspace_folders(&ide.workspace_folders, 100, &self.cwd)
                );
                out.push(Line::from(vec![Span::raw("     \u{25cf} "), Span::styled(text, dim)]));
            }
            if self.unavailable.len() > 4 {
                let more = self.unavailable.len() - 4;
                out.push(Line::from(Span::styled(
                    format!("     \u{2026} +{more} {}", if more == 1 { "IDE" } else { "IDEs" }),
                    dim,
                )));
            }
        }
        out.push(Line::default());
        out.push(super::guide(&crate::keybindings::confirm_guide(), Escape::Cancel, theme));
        out
    }

    fn list_rows(&self) -> Vec<crate::tui::option_list::Row> {
        let mut rows: Vec<crate::tui::option_list::Row> = self
            .available
            .iter()
            .enumerate()
            .map(|(index, ide)| {
                let twins = self.available.iter().filter(|other| other.name == ide.name).count();
                let description = (twins > 1 && !ide.workspace_folders.is_empty())
                    .then(|| crate::ide::format_workspace_folders(&ide.workspace_folders, 100, &self.cwd));
                item(ide.name.clone(), self.checked == Some(index), description)
            })
            .collect();
        rows.push(item("None".into(), self.checked.is_none(), None));
        rows
    }
}

const CURRENT: &str = "current:";

fn item(label: String, current: bool, description: Option<String>) -> crate::tui::option_list::Row {
    crate::tui::option_list::Row::Item(crate::tui::option_list::Item {
        icon: current.then(|| "\u{2714}".to_string()),
        icon_style: current.then(|| crate::terminal_io::screen_reader::spoken(CURRENT)),
        label,
        meta: Vec::new(),
        description,
    })
}

struct Launch;

impl ide_install::Runner for Launch {
    fn run(&self, program: &str, args: &[&str]) -> ide_install::Output {
        match crate::platform::command(program).args(args).stdin(std::process::Stdio::null()).output() {
            Ok(output) => ide_install::Output {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                spawn_error: None,
            },
            Err(error) => ide_install::Output { spawn_error: Some(error.to_string()), ..ide_install::Output::default() },
        }
    }
}

fn open_project(runner: &dyn ide_install::Runner, name: &str, path: &str, worktree: bool) -> String {
    let place = if worktree { "worktree" } else { "project" };
    let strong = ide_install::bold(name);
    let Some(tool) = ide_install::kind_of(name).and_then(|kind| ide_install::named_cli(runner, kind, name)) else {
        return format!("Open the {place} in {strong} yourself: {path}");
    };
    let mut code = runner.run(&tool, &[path]).code;
    if code != Some(0) && !ide_install::basename(&tool).starts_with("code") {
        code = runner.run("code", &[path]).code;
    }
    if code == Some(0) {
        format!("Opened {place} in {strong}")
    } else {
        format!("Couldn't open in {name}. Open it yourself: {path}")
    }
}

fn empty_detail() -> String {
    if crate::runtime_env::var("TERMINAL_EMULATOR").is_ok_and(|value| value == "JetBrains-JediTerm") {
        "Install the plugin and restart your IDE: https://code.claude.com/docs/en/jetbrains".into()
    } else if crate::runtime_env::var("TERM_PROGRAM").is_ok_and(|value| value == "vscode") {
        "Make sure your IDE has the Claude Code extension installed and is running.\nTo install it yourself, see https://code.claude.com/docs/en/vs-code#install-the-extension".into()
    } else {
        "Make sure your IDE has the Claude Code extension or plugin installed and is running.".into()
    }
}

pub(in crate::tui) fn selection_line(parts: &[(String, bool)], theme: &Theme) -> Line<'static> {
    let dim = theme.dim_style();
    let mut spans = vec![Span::styled("  \u{23bf} \u{a0}", dim)];
    for (text, strong) in parts {
        spans.push(Span::styled(text.clone(), if *strong { dim.add_modifier(Modifier::BOLD) } else { dim }));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(screen: Screen) -> IdePicker {
        IdePicker { available: Vec::new(), unavailable: Vec::new(), current: None, focus: 0, checked: None, screen, cwd: PathBuf::from("/"), welcome: None, reader: Default::default() }
    }

    #[test]
    fn a_screen_reader_reads_the_ides_by_number() {
        use crate::terminal_io::screen_reader;
        let ide = |name: &str, port: u16| Ide {
            name: name.into(), url: format!("ws://127.0.0.1:{port}"), port, workspace_folders: vec!["/w".into()],
            valid: true, contains_cwd: true, auth_token: None, running_in_windows: false,
        };
        let mut picker = picker(Screen::List);
        picker.available = vec![ide("Cursor", 1), ide("Windsurf", 2)];
        picker.checked = Some(1);
        picker.focus = 1;
        screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let theme = Theme::for_name("dark");
        let shown = super::super::render_rows(picker.lines(80, Color::Reset, &theme), 80);
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        assert!(matches!(picker.key(press(KeyCode::Down)), Outcome::Stay));
        let moved = picker.focus;
        picker.key(press(KeyCode::Char('3')));
        picker.key(press(KeyCode::Enter));
        crate::tui::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        for want in ["  1. Cursor", "  2. current: Windsurf", "  3. None", "  Select with numbers [1-3]. Then Enter to submit:"] {
            assert!(shown.iter().any(|row| row.trim_end() == want), "{want:?} in {shown:?}");
        }
        assert_eq!(moved, 1, "arrows move nothing");
        assert_eq!((picker.focus, picker.checked), (2, None), "Enter on `3` picked None");
    }

    struct Tools {
        codes: Vec<(&'static str, i32)>,
        ran: std::sync::Mutex<Vec<String>>,
    }

    impl ide_install::Runner for Tools {
        fn run(&self, program: &str, args: &[&str]) -> ide_install::Output {
            let program = program.trim_end_matches(".cmd");
            if program == "ps" {
                return ide_install::Output::default();
            }
            self.ran.lock().unwrap().push(format!("{program} {}", args.join(" ")));
            ide_install::Output { code: self.codes.iter().find(|(known, _)| *known == program).map(|(_, code)| *code), ..ide_install::Output::default() }
        }
    }

    fn tools(codes: &[(&'static str, i32)]) -> std::sync::Arc<Tools> {
        std::sync::Arc::new(Tools { codes: codes.to_vec(), ran: Default::default() })
    }

    fn ide(name: &str, port: u16) -> Ide {
        Ide {
            name: name.into(), url: format!("ws://127.0.0.1:{port}"), port, workspace_folders: vec!["/work/app".into()],
            valid: true, contains_cwd: true, auth_token: None, running_in_windows: false,
        }
    }

    #[tokio::test]
    async fn a_screen_reader_reads_the_ides_to_open_by_number_and_opens_the_typed_one() {
        let runner = tools(&[("windsurf", 1), ("code", 0)]);
        let mut picker = picker(Screen::Open {
            ides: vec![ide("Cursor", 1), ide("Windsurf", 2)], focus: 0, path: "/work/app".into(), worktree: false, runner: runner.clone(), task: None,
        });
        crate::tui::panel::set_screen_reader(Some(true));
        let theme = Theme::for_name("dark");
        let shown = super::super::render_rows(picker.lines(80, Color::Reset, &theme), 80);
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        let moved = picker.key(press(KeyCode::Down));
        picker.key(press(KeyCode::Char('2')));
        picker.key(press(KeyCode::Enter));
        crate::tui::panel::set_screen_reader(None);
        for want in ["  Open the project in an IDE", "  1. Cursor", "  2. Windsurf", "  Select with numbers [1-2]. Then Enter to submit:"] {
            assert!(shown.iter().any(|row| row.trim_end() == want), "{want:?} in {shown:?}");
        }
        assert!(matches!(moved, Outcome::Stay));
        let outcome = loop {
            if let Some(outcome) = picker.poll() {
                break outcome;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(matches!(outcome, Outcome::CloseStyled(line) if line == "Opened project in \x1b[1mWindsurf\x1b[22m"));
        assert_eq!(*runner.ran.lock().unwrap(), ["windsurf /work/app", "code /work/app"]);
    }

    #[test]
    fn opening_says_how_the_launch_went() {
        let failing = tools(&[("code", 1)]);
        assert_eq!(open_project(failing.as_ref(), "Visual Studio Code", "/p", false), "Couldn't open in Visual Studio Code. Open it yourself: /p");
        assert_eq!(*failing.ran.lock().unwrap(), ["code /p"]);
        let codium = tools(&[("codium", 0)]);
        assert_eq!(open_project(codium.as_ref(), "VSCodium", "/wt", true), "Opened worktree in \x1b[1mVSCodium\x1b[22m");
        let none = tools(&[]);
        assert_eq!(open_project(none.as_ref(), "IntelliJ IDEA", "/p", false), "Open the project in \x1b[1mIntelliJ IDEA\x1b[22m yourself: /p");
        assert!(none.ran.lock().unwrap().is_empty());
        let picker = picker(Screen::Open { ides: vec![ide("Cursor", 1)], focus: 0, path: "/p".into(), worktree: false, runner: none, task: None });
        let mut picker = picker;
        assert!(matches!(picker.key(KeyEvent::new(KeyCode::Esc, crossterm::event::KeyModifiers::NONE)), Outcome::System(line) if line == "Exited without opening IDE"));
    }

    #[test]
    fn dialogs_use_the_2_1_337_wording() {
        let theme = Theme::for_name("dark");
        let rows = |picker: &IdePicker| super::super::render_rows(picker.lines(80, Color::Reset, &theme), 80).join("\n");
        let list = rows(&picker(Screen::List));
        assert!(list.contains("Connect to an IDE"));
        assert!(list.contains("No available IDEs detected"));
        let enable = rows(&picker(Screen::Enable(0)));
        assert!(enable.contains("Connect to your IDE automatically?") && enable.contains("Yes, connect at startup") && enable.contains("No, connect with /ide"));
        let disable = rows(&picker(Screen::Disable(false)));
        assert!(disable.contains("Stop connecting to your IDE automatically?") && disable.contains("❯ No, keep connecting"));
    }

    #[test]
    fn stop_connecting_question_jumps_back_to_no() {
        let mut picker = picker(Screen::Disable(false));
        let press = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        assert!(matches!(picker.key(press(KeyCode::Up)), Outcome::Stay));
        assert!(matches!(picker.screen, Screen::Disable(true)));
        for code in [KeyCode::Home, KeyCode::PageUp] {
            picker.screen = Screen::Disable(true);
            assert!(matches!(picker.key(press(code)), Outcome::Stay));
            assert!(matches!(picker.screen, Screen::Disable(false)), "{code:?} lands on No");
        }
    }
}
