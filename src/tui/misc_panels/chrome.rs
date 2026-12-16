use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::{head, wrapped};
use crate::chrome::{self, SERVER_NAME};
use crate::tui::markdown::{ansi_color, color, Theme};

const TITLE: &str = "Claude in Chrome";
const ABOUT: &str = "Let Claude use your Chrome browser: open sites, fill forms, take screenshots, and read console logs and network requests.";
const FOOTER: &str = "For one session, start with claude --chrome or claude --no-chrome. Claude Code asks before Claude acts on a site, unless your permission mode or a rule in /permissions answers for you.";
const LEARN_MORE: &str = "Learn more: https://code.claude.com/docs/en/chrome";
const NOT_ENABLED: &str = "Claude in Chrome is off in this session, so reconnecting can't add its browser tools. Exit, then run claude --chrome (add --resume to continue this session).";
const NEEDS_SIGN_IN: &str = "Claude in Chrome needs a claude.ai sign-in, but this session uses an API key or a long-lived token, such as one from claude setup-token. Run /login, exit, unset CLAUDE_CODE_OAUTH_TOKEN if set, then start again with claude --chrome.";
const TURNED_OFF: &str = "Claude in Chrome is off. Open /mcp, select claude-in-chrome, and turn it on.";
const RETRY_HINT: &str = " Select \"Reconnect extension\" to try again, or open /mcp and select claude-in-chrome for details.";
const NO_BROWSERS: &str = "No browsers are connected. Open Chrome with the Claude extension and make sure you're signed in to the same claude.ai account.";
const RECONNECT_AFTER_INSTALL: &str = "Once installed, select \"Reconnect extension\" to connect.";
const UNREACHABLE: &str = "Chrome can't be reached right now. Make sure Chrome is open with the Claude extension and signed in to the same claude.ai account, then try again.";

fn wsl() -> bool {
    cfg!(target_os = "linux") && std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
}

fn blocked_reason(state: Status) -> Option<String> {
    if state == Status::Disabled {
        return Some(TURNED_OFF.into());
    }
    if let Some(block) = chrome::mcp_policy_block() {
        return Some(block.to_string());
    }
    (state == Status::Absent).then(|| if chrome::token_scope_ok() { NOT_ENABLED } else { NEEDS_SIGN_IN }.to_string())
}

fn install_note(state: Status) -> String {
    if matches!(state, Status::Connected | Status::Connecting) {
        return RECONNECT_AFTER_INSTALL.into();
    }
    match blocked_reason(state) {
        None => RECONNECT_AFTER_INSTALL.into(),
        Some(text) if text == NOT_ENABLED => "Once installed, exit, then run claude --chrome (add --resume to continue this session).".into(),
        Some(text) => format!("The extension won't work yet. {text}"),
    }
}

pub(in crate::tui) enum Outcome {
    Stay,
    Close(Option<String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Tone {
    Loading,
    Warning,
    Error,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Install,
    SelectBrowser,
    Permissions,
    Reconnect,
    ToggleDefault,
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Connected,
    Connecting,
    Disabled,
    Failed,
    Absent,
}

fn status() -> Status {
    match crate::mcp::status_of(SERVER_NAME).as_deref() {
        Some("connected" | "cached") => Status::Connected,
        Some("pending") => Status::Connecting,
        Some("disabled") => Status::Disabled,
        Some(_) => Status::Failed,
        None => Status::Absent,
    }
}

struct Browser {
    in_use: bool,
    device_id: String,
    name: String,
    platform: String,
}

enum Picker {
    Loading(oneshot::Receiver<Result<Vec<Browser>, String>>),
    Listed(Vec<Browser>, usize),
    Failed(String),
}

pub(in crate::tui) struct Chrome {
    detecting: Option<oneshot::Receiver<bool>>,
    installed: bool,
    default_on: bool,
    install_clicked: bool,
    focus: usize,
    message: Option<(String, Tone)>,
    reconnecting: Option<oneshot::Receiver<(String, bool)>>,
    recheck: Option<oneshot::Receiver<bool>>,
    picker: Option<Picker>,
    switching: Option<oneshot::Receiver<String>>,
    reader: crate::tui::option_list::Scroll,
}

fn detect() -> oneshot::Receiver<bool> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let installed = match chrome::extension_installed().await {
            Ok(installed) => installed,
            Err(message) => {
                crate::skills::debug_log_at("ERROR", &format!("[Claude in Chrome] Extension detection failed: {message}"));
                false
            }
        };
        let _ = sender.send(installed);
    });
    receiver
}

fn open(url: &'static str) {
    tokio::spawn(async move {
        chrome::open_url(url).await;
    });
}

async fn call_browser_tool(name: &str, args: Value) -> Result<String, String> {
    match crate::mcp::call_tool(&format!("mcp__{SERVER_NAME}__{name}"), args, None).await {
        Ok(result) if result.meta.as_ref().and_then(|meta| meta.pointer("/_meta/toolCallFailureCause")).is_some() => Err(UNREACHABLE.into()),
        Ok(result) if result.is_error => Err(match result.content {
            Value::String(text) if !text.is_empty() => text,
            _ => format!("{name} failed"),
        }),
        Ok(result) => {
            let text = result.content.pointer("/0/text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() || text.starts_with("Browser extension is not connected") {
                Err(UNREACHABLE.into())
            } else {
                Ok(text.to_owned())
            }
        }
        Err(crate::mcp::CallError::UnknownTool) => Err(format!("{name} failed")),
        Err(crate::mcp::CallError::Failed(message)) => Err(message),
    }
}

async fn list_browsers() -> Result<Vec<Browser>, String> {
    let text = call_browser_tool("list_connected_browsers", json!({})).await?;
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| chrome::jsc_json::parse_error(&text).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".into()))?;
    let rows = parsed.as_array().ok_or_else(|| "Claude Code couldn't read the browser list it got back. This is a bug on our side, not a problem with your setup.".to_string())?;
    rows.iter()
        .map(|row| {
            let device_id = row.get("deviceId").and_then(Value::as_str);
            let name = row.get("name").and_then(Value::as_str);
            match (device_id, name) {
                (Some(device_id), Some(name)) => Ok(Browser {
                    in_use: row.get("inUse") == Some(&Value::Bool(true)),
                    device_id: device_id.to_string(),
                    name: name.to_string(),
                    platform: row.get("osPlatform").and_then(Value::as_str).unwrap_or("unknown OS").to_string(),
                }),
                _ => Err("Claude Code couldn't read the browser list it got back. This is a bug on our side, not a problem with your setup.".to_string()),
            }
        })
        .collect()
}

impl Chrome {
    pub fn new() -> Chrome {
        Chrome {
            detecting: Some(detect()),
            installed: false,
            default_on: chrome::default_enabled().unwrap_or(false),
            install_clicked: false,
            focus: 0,
            message: None,
            reconnecting: None,
            recheck: None,
            picker: None,
            switching: None,
            reader: Default::default(),
        }
    }

    fn ready(&self) -> bool {
        self.detecting.is_none()
    }

    fn actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        if !self.installed {
            actions.push(Action::Install);
        }
        if status() == Status::Connected {
            actions.push(Action::SelectBrowser);
        }
        actions.extend([Action::Permissions, Action::Reconnect, Action::ToggleDefault]);
        actions
    }

    pub fn poll(&mut self) -> Option<Outcome> {
        if let Some(receiver) = self.detecting.as_mut() {
            match receiver.try_recv() {
                Ok(installed) => {
                    self.installed = installed;
                    self.detecting = None;
                }
                Err(oneshot::error::TryRecvError::Closed) => self.detecting = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = self.recheck.as_mut() {
            match receiver.try_recv() {
                Ok(installed) => {
                    self.installed = installed;
                    if installed {
                        self.install_clicked = false;
                    }
                    self.recheck = None;
                }
                Err(oneshot::error::TryRecvError::Closed) => self.recheck = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some(receiver) = self.reconnecting.as_mut() {
            match receiver.try_recv() {
                Ok((message, true)) => {
                    self.reconnecting = None;
                    open(chrome::RECONNECT_URL);
                    return Some(Outcome::Close(Some(format!(
                        "{message} Its browser tools are back in this session. If a browser action still doesn't work, check that Chrome is open and the extension is signed in."
                    ))));
                }
                Ok((message, false)) => {
                    self.reconnecting = None;
                    self.message = Some((format!("{message}{RETRY_HINT}"), Tone::Error));
                }
                Err(oneshot::error::TryRecvError::Closed) => self.reconnecting = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        match self.picker.as_mut() {
            Some(Picker::Loading(receiver)) => match receiver.try_recv() {
                Ok(Ok(browsers)) => {
                    let focus = browsers.iter().position(|browser| browser.in_use).unwrap_or(0);
                    self.picker = Some(Picker::Listed(browsers, focus));
                }
                Ok(Err(message)) => {
                    crate::skills::debug_log_at("DEBUG", "chrome_browser_picker list_failed");
                    self.picker = Some(Picker::Failed(message));
                }
                Err(oneshot::error::TryRecvError::Closed) => self.picker = Some(Picker::Failed(UNREACHABLE.into())),
                Err(oneshot::error::TryRecvError::Empty) => {}
            },
            _ => {}
        }
        if let Some(receiver) = self.switching.as_mut() {
            match receiver.try_recv() {
                Ok(result) => return Some(Outcome::Close(Some(result))),
                Err(oneshot::error::TryRecvError::Closed) => self.switching = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        None
    }

    fn reconnect(&mut self) {
        self.message = Some(("Reconnecting\u{2026}".into(), Tone::Loading));
        let (sender, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let outcome = match crate::mcp::reconnect_server(SERVER_NAME).await {
                Err(error) if crate::mcp::status_of(SERVER_NAME).is_none() => {
                    (crate::tui::mcp_panel::reconnect_error(SERVER_NAME, &error), false)
                }
                _ => {
                    let message = crate::tui::mcp_panel::reconnect_message(SERVER_NAME);
                    let success = message.starts_with("Reconnected to ") && !message.contains(", but ");
                    (message, success)
                }
            };
            let _ = sender.send(outcome);
        });
        self.reconnecting = Some(receiver);
    }

    fn reconnect_or_explain(&mut self) {
        match blocked_reason(status()) {
            Some(text) => self.message = Some((text, Tone::Warning)),
            None => self.reconnect(),
        }
    }

    fn choose(&mut self, action: Action) {
        match action {
            Action::Install => {
                self.focus = 0;
                self.install_clicked = true;
                open(chrome::INSTALL_URL);
            }
            Action::Reconnect => {
                self.focus = 0;
                self.recheck = Some(detect());
                if self.reconnecting.is_some() {
                    return;
                }
                match status() {
                    Status::Connected | Status::Connecting => {
                        self.message = None;
                        open(chrome::RECONNECT_URL);
                    }
                    _ => self.reconnect_or_explain(),
                }
            }
            Action::Permissions => {
                self.focus = 0;
                open(chrome::PERMISSIONS_URL);
            }
            Action::ToggleDefault => {
                self.default_on = !self.default_on;
                chrome::set_default_enabled(self.default_on);
            }
            Action::SelectBrowser => {
                let (sender, receiver) = oneshot::channel();
                tokio::spawn(async move {
                    let _ = sender.send(list_browsers().await);
                });
                self.picker = Some(Picker::Loading(receiver));
            }
        }
    }

    fn switch_to(&mut self, browser: &Browser) {
        let (sender, receiver) = oneshot::channel();
        let device = browser.device_id.clone();
        let name = browser.name.clone();
        tokio::spawn(async move {
            let result = match call_browser_tool("select_browser", json!({"deviceId": device})).await {
                Ok(_) => format!("Switched to browser \"{name}\" for Chrome actions."),
                Err(message) => {
                    crate::skills::debug_log_at("ERROR", &format!("claude-in-chrome select_browser failed: {message}"));
                    format!("Couldn't switch browser: {message}")
                }
            };
            let _ = sender.send(result);
        });
        self.switching = Some(receiver);
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        if !self.ready() {
            return if key.code == KeyCode::Esc { Outcome::Close(None) } else { Outcome::Stay };
        }
        if wsl() || !chrome::subscriber() {
            return if key.code == KeyCode::Esc { Outcome::Close(None) } else { Outcome::Stay };
        }
        if let Some(picker) = self.picker.as_mut() {
            match picker {
                Picker::Listed(browsers, focus) if !browsers.is_empty() => {
                    let Some(key) = crate::tui::option_list::read_key(browsers.len(), &self.reader, focus, key) else { return Outcome::Stay };
                    match key.code {
                        KeyCode::Up => *focus = focus.saturating_sub(1),
                        KeyCode::Down => *focus = (*focus + 1).min(browsers.len() - 1),
                        KeyCode::Enter if self.switching.is_none() => {
                            let picked = Browser {
                                in_use: browsers[*focus].in_use,
                                device_id: browsers[*focus].device_id.clone(),
                                name: browsers[*focus].name.clone(),
                                platform: String::new(),
                            };
                            self.switch_to(&picked);
                        }
                        KeyCode::Esc => {
                            self.picker = None;
                            self.focus = 0;
                        }
                        _ => {}
                    }
                }
                Picker::Listed(..) if self.switching.is_some() => {}
                _ => {
                    if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                        self.picker = None;
                        self.focus = 0;
                    }
                }
            }
            return Outcome::Stay;
        }
        let actions = self.actions();
        match key.code {
            KeyCode::Esc => Outcome::Close(None),
            KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                Outcome::Stay
            }
            KeyCode::Down => {
                self.focus = (self.focus + 1).min(actions.len() - 1);
                Outcome::Stay
            }
            KeyCode::Enter => {
                let action = actions[self.focus.min(actions.len() - 1)];
                self.choose(action);
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    }

    pub fn lines(&self, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
        if !self.ready() {
            return Vec::new();
        }
        let accent = match crate::system_theme::resolve(theme_name) {
            "light-ansi" => ansi_color("yellow"),
            "dark-ansi" => ansi_color("yellowBright"),
            _ => color(251, 188, 4),
        };
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let success = Style::default().fg(theme.success);
        let warning = Style::default().fg(theme.warning);
        let error = Style::default().fg(theme.error);
        let info = Style::default().fg(theme.suggestion);
        let status_line = |out: &mut Vec<Line<'static>>, icon: &str, text: &str, style: Style| {
            let rows = super::wrap(text, inner.saturating_sub(2).max(1));
            for (index, row) in rows.into_iter().enumerate() {
                let lead = if index == 0 { Span::styled(format!("{icon} "), style) } else { Span::raw("  ") };
                out.push(Line::from(vec![Span::raw("  "), lead, Span::styled(row, style)]));
            }
        };
        let mut out = head(width, TITLE, accent);
        out.push(Line::default());
        wrapped(&mut out, "  ", ABOUT, inner, Style::default());
        let wsl = wsl();
        let subscriber = chrome::subscriber();
        if wsl {
            status_line(&mut out, "\u{2139}", "Claude in Chrome is not supported in WSL", info);
        }
        if !subscriber {
            status_line(&mut out, "\u{2139}", "Claude in Chrome requires a claude.ai subscription", info);
        }
        if !wsl && subscriber {
            let state = status();
            let mut rows: Vec<(&str, Vec<Span<'static>>)> = vec![(
                "Status",
                match state {
                    Status::Connected => vec![Span::styled("\u{2714} ", success), Span::styled("enabled", success)],
                    Status::Connecting => vec![Span::styled("connecting\u{2026}", dim)],
                    Status::Failed => vec![Span::styled("\u{26a0} ", warning), Span::styled("not connected", warning)],
                    Status::Disabled => vec![Span::styled("\u{25ef} turned off in /mcp", dim)],
                    Status::Absent => vec![Span::styled("\u{25ef} not enabled in this session", dim)],
                },
            )];
            rows.push((
                "Extension",
                if self.installed {
                    vec![Span::styled("\u{2714} ", success), Span::styled("installed", success)]
                } else {
                    vec![Span::styled("\u{26a0} ", warning), Span::styled("not detected", warning)]
                },
            ));
            if state == Status::Connected {
                if let Some(name) = chrome::paired_device_name() {
                    rows.push(("Browser", vec![Span::raw(name)]));
                }
            }
            rows.push((
                "By default",
                if self.default_on {
                    vec![Span::styled("\u{2714} ", success), Span::raw("on")]
                } else {
                    vec![Span::raw("\u{25ef} "), Span::raw("off")]
                },
            ));
            let label_width = rows.iter().map(|(label, _)| label.chars().count() + 1).max().unwrap_or(0);
            for (label, value) in rows {
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(format!("{label}:{}", " ".repeat(label_width - label.chars().count() - 1)), Style::default().add_modifier(ratatui::style::Modifier::BOLD)),
                    Span::raw("  "),
                ];
                spans.extend(value);
                out.push(Line::from(spans));
            }
            out.push(Line::default());
            match &self.picker {
                Some(picker) if state == Status::Connected => self.picker_lines(&mut out, picker, inner, theme),
                _ => {
                    let focus_style = Style::default().fg(theme.suggestion);
                    let needs = if self.installed { "" } else { " (needs extension)" };
                    for (index, action) in self.actions().into_iter().enumerate() {
                        let focused = index == self.focus;
                        let label_style = if focused { focus_style } else { Style::default() };
                        let mut spans = vec![
                            Span::raw("  "),
                            if focused { Span::styled("\u{276f} ", focus_style) } else { Span::raw("  ") },
                        ];
                        match action {
                            Action::Install => spans.push(Span::styled("Install Chrome extension", label_style)),
                            Action::SelectBrowser => spans.push(Span::styled("Choose browser", label_style)),
                            Action::Permissions => {
                                spans.push(Span::styled("Manage permissions", label_style));
                                spans.push(Span::styled(needs, dim));
                            }
                            Action::Reconnect => {
                                spans.push(Span::styled("Reconnect extension", label_style));
                                spans.push(Span::styled(needs, dim));
                            }
                            Action::ToggleDefault => spans.push(Span::styled(
                                if self.default_on { "Turn off by default" } else { "Turn on by default" },
                                label_style,
                            )),
                        }
                        out.push(Line::from(spans));
                    }
                }
            }
            match &self.message {
                Some((text, Tone::Loading)) => out.push(Line::from(vec![Span::raw("  "), Span::styled(text.clone(), dim)])),
                Some((text, Tone::Warning)) => status_line(&mut out, "\u{26a0}", text, warning),
                Some((text, Tone::Error)) => status_line(&mut out, "\u{2718}", text, error),
                None if self.install_clicked => status_line(&mut out, "\u{2139}", &install_note(state), info),
                None => {}
            }
            wrapped(&mut out, "  ", FOOTER, inner, dim);
        }
        wrapped(&mut out, "  ", LEARN_MORE, inner, dim);
        out.push(Line::default());
        let close = crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "close");
        let guide = if !wsl && subscriber { crate::keybindings::byline(&[crate::keybindings::key_hint("enter", "select"), close]) } else { close };
        out.push(super::guide(&guide, crate::tui::dialog_guide::Escape::Named("close"), theme));
        out
    }

    fn picker_lines(&self, out: &mut Vec<Line<'static>>, picker: &Picker, inner: usize, theme: &Theme) {
        let dim = theme.dim_style();
        let focus_style = Style::default().fg(theme.suggestion);
        let back = |out: &mut Vec<Line<'static>>| {
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("\u{276f} ", focus_style), Span::styled("\u{2039} Back", focus_style)]));
        };
        match picker {
            Picker::Loading(_) => {
                out.push(Line::from(vec![Span::raw("  "), Span::styled("Looking for connected browsers\u{2026}", dim)]));
                back(out);
            }
            Picker::Failed(detail) => {
                let error = Style::default().fg(theme.error);
                out.push(Line::from(vec![Span::raw("  "), Span::styled("\u{2718} ", error), Span::styled("Couldn't list connected browsers", error)]));
                wrapped(out, "    ", detail, inner.saturating_sub(2).max(1), dim);
                back(out);
            }
            Picker::Listed(browsers, _) if browsers.is_empty() => {
                wrapped(out, "  ", NO_BROWSERS, inner, Style::default());
                back(out);
            }
            Picker::Listed(browsers, focus) => {
                let lead = if browsers.len() == 1 {
                    "One browser is connected:".to_string()
                } else {
                    format!("Choose which browser to use ({} connected):", browsers.len())
                };
                out.push(Line::from(vec![Span::raw("  "), Span::raw(lead)]));
                out.push(Line::default());
                if let Some(read) = crate::tui::option_list::read_by_number(|| browser_rows(browsers), inner, &self.reader) {
                    out.extend(read.into_iter().map(|line| crate::tui::option_list::indent("  ", line)));
                    return;
                }
                let start = focus.saturating_sub(4).min(browsers.len().saturating_sub(5));
                for (index, browser) in browsers.iter().enumerate().skip(start).take(5) {
                    let focused = index == *focus;
                    let mut spans = vec![
                        Span::raw("  "),
                        if focused { Span::styled("\u{276f} ", focus_style) } else { Span::raw("  ") },
                        Span::styled(browser.name.clone(), if focused { focus_style } else { Style::default() }),
                    ];
                    if browser.in_use {
                        spans.push(Span::raw(" "));
                        spans.push(Span::styled("\u{2714}", Style::default().fg(theme.success).patch(crate::terminal_io::screen_reader::spoken(CURRENT))));
                    }
                    spans.push(Span::styled(format!("  {}", browser.platform), dim));
                    out.push(Line::from(spans));
                }
            }
        }
    }
}

const CURRENT: &str = "current:";

fn browser_rows(browsers: &[Browser]) -> Vec<crate::tui::option_list::Row> {
    use crate::tui::option_list::{Item, Row};
    browsers
        .iter()
        .map(|browser| {
            let paired = browser.in_use;
            Row::Item(Item {
                icon: paired.then(|| "\u{2714}".to_string()),
                icon_style: paired.then(|| crate::terminal_io::screen_reader::spoken(CURRENT)),
                label: browser.name.clone(),
                meta: vec![browser.platform.clone()],
                description: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn double_interrupt_closes_chrome_during_detection() {
        use crate::tui::{App, misc_panels::MiscPanel};
        let cwd = std::env::temp_dir().join(format!("chrome-interrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        for ch in ['c', 'd'] {
            let (_send, detecting) = oneshot::channel();
            app.misc_panel = Some(MiscPanel::Chrome(Chrome {
                detecting: Some(detecting), installed: false, default_on: false, install_clicked: false,
                focus: 0, message: None, reconnecting: None, recheck: None, picker: None,
                switching: None, reader: Default::default(),
            }));
            let key = KeyEvent::new(KeyCode::Char(ch), crossterm::event::KeyModifiers::CONTROL);
            app.handle_key(key).await.unwrap();
            assert!(app.misc_panel.is_some());
            app.handle_key(key).await.unwrap();
            assert!(app.misc_panel.is_none());
        }
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[test]
    fn the_install_note_follows_why_reconnecting_cannot_help() {
        assert_eq!(install_note(Status::Connected), RECONNECT_AFTER_INSTALL);
        assert_eq!(install_note(Status::Connecting), RECONNECT_AFTER_INSTALL);
        assert_eq!(
            install_note(Status::Disabled),
            "The extension won't work yet. Claude in Chrome is off. Open /mcp, select claude-in-chrome, and turn it on."
        );
        assert_eq!(blocked_reason(Status::Disabled).as_deref(), Some(TURNED_OFF));
    }

    #[test]
    fn a_screen_reader_reads_the_browsers_by_number_with_the_current_one() {
        use crate::terminal_io::screen_reader;
        screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let browsers = vec![
            Browser { in_use: false, device_id: "d1".into(), name: "Work Chrome".into(), platform: "macOS".into() },
            Browser { in_use: true, device_id: "d2".into(), name: "Home Chrome".into(), platform: "Windows".into() },
        ];
        let reader = crate::tui::option_list::Scroll::default();
        let read = crate::tui::option_list::read_by_number(|| browser_rows(&browsers), 60, &reader).expect("read by number");
        crate::tui::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        let text: Vec<String> = read.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, ["1. Work Chrome, macOS", "2. current: Home Chrome, Windows", "Select with numbers [1-2]. Then Enter to submit:"]);
    }
}
