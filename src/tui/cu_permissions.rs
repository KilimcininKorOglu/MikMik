//! The computer-use macOS permission panel (2.1.337 `uje`, 337 @359,864,347).
//! It shows the live Accessibility and Screen Recording state, opens System
//! Settings at the matching privacy pane, and closes on "Try again" or Esc.
//! The state is read with the non-prompting preflights only.
use std::cell::Cell;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use super::markdown::Theme;
use super::mcp_elicitation::{Dialog, Outcome};
use super::misc_panels::wrap;

/// `params.mode` of the terminal request that opens this panel.
pub(crate) const MODE: &str = "computer-use-permissions";
const TITLE: &str = "Computer use needs macOS permissions";
const GUIDE: &str = "enter to confirm \u{b7} esc to cancel";
/// 337 `OHt`: how often the grants are read again while one is missing.
const POLL: Duration = Duration::from_millis(2000);
/// The dialog frame's side padding (337 `Ve`).
const FRAME: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    OpenAccessibility,
    OpenScreenRecording,
    Retry,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::OpenAccessibility => "Open System Settings \u{2192} Accessibility",
            Self::OpenScreenRecording => "Open System Settings \u{2192} Screen Recording",
            Self::Retry => "Try again",
        }
    }
}

pub(super) struct Panel {
    terminal: String,
    options: Vec<Action>,
    /// The grants as last read: Accessibility, Screen Recording.
    states: Cell<(bool, bool)>,
    read_at: Cell<Option<Instant>>,
    /// A System Settings row was chosen (337 `lo`).
    opened: bool,
    focus: usize,
    interrupts: super::dialog_guide::Presses,
}

impl Panel {
    pub(super) fn new(params: &Value) -> Option<Self> {
        let accessibility = params.get("accessibility")?.as_bool()?;
        let screen_recording = params.get("screenRecording")?.as_bool()?;
        let terminal = params.get("terminal")?.as_str()?.to_string();
        // The rows follow the state the panel opened with (337 `Ao`).
        let mut options = Vec::with_capacity(3);
        if !accessibility { options.push(Action::OpenAccessibility); }
        if !screen_recording { options.push(Action::OpenScreenRecording); }
        options.push(Action::Retry);
        Some(Self {
            terminal,
            options,
            states: Cell::new((accessibility, screen_recording)),
            read_at: Cell::new(None),
            opened: false,
            focus: 0,
            interrupts: Default::default(),
        })
    }

    /// 337 `od(vo, ko ? null : OHt, {immediate: true})`: read the grants on
    /// mount and every two seconds until both are on.
    fn refresh(&self, now: Instant) {
        if self.states.get() == (true, true) {
            return;
        }
        if self.read_at.get().is_none_or(|at| now.duration_since(at) >= POLL) {
            self.states.set(crate::mcp::policy::computer_use::permission_states());
            self.read_at.set(Some(now));
        }
        if self.states.get() != (true, true) {
            super::frame_clock::redraw_at(self.read_at.get().unwrap_or(now) + POLL);
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if let Some(cancel) = self.interrupts.press(&key, Instant::now()) {
            return cancel.then(|| close("cancel"));
        }
        let count = self.options.len();
        match key.code {
            KeyCode::Esc => Some(close("cancel")),
            KeyCode::Up => { self.focus = (self.focus + count - 1) % count; None }
            KeyCode::Down => { self.focus = (self.focus + 1) % count; None }
            KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => { self.focus = (self.focus + count - 1) % count; None }
            KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => { self.focus = (self.focus + 1) % count; None }
            KeyCode::Enter => match self.options[self.focus] {
                Action::OpenAccessibility => {
                    self.opened = true;
                    crate::mcp::policy::computer_use::open_privacy_pane("Accessibility");
                    None
                }
                Action::OpenScreenRecording => {
                    self.opened = true;
                    crate::mcp::policy::computer_use::open_privacy_pane("ScreenCapture");
                    None
                }
                Action::Retry => Some(close("accept")),
            },
            _ => None,
        }
    }

    pub(super) fn lines(&self, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.refresh(Instant::now());
        let width = columns.max(1);
        let reader = super::panel::screen_reader_mode();
        // 337 `Vpn`: the body pads one cell, none for a screen reader.
        let pad = usize::from(!reader);
        let frame = if reader { "" } else { "  " };
        let indent = " ".repeat(if reader { 0 } else { FRAME } + pad);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut lines = Vec::new();
        if !reader {
            lines.push(Line::raw("\u{2500}".repeat(width)));
        }
        lines.push(Line::from(vec![Span::raw(frame), Span::styled(TITLE, Style::default().add_modifier(Modifier::BOLD))]));
        lines.push(Line::default());
        lines.extend(std::iter::repeat_n(Line::default(), pad));
        let (accessibility, screen_recording) = self.states.get();
        let state = |granted: bool| if granted { "\u{2714} granted" } else { "\u{2718} not granted" };
        lines.push(Line::raw(format!("{indent}Accessibility: {}", state(accessibility))));
        lines.push(Line::raw(format!("{indent}Screen Recording: {}", state(screen_recording))));
        lines.push(Line::default());
        let missing = if self.opened && !(accessibility && screen_recording) { " Not in the list? Click + below the list." } else { "" };
        let hint = format!(
            "In System Settings, turn on {}, then select \"Try again\". macOS may require you to restart Claude Code after granting Screen Recording.{missing}",
            self.terminal
        );
        let room = width.saturating_sub(2 * indent.len()).max(1);
        for row in wrap(&hint, room) {
            lines.push(Line::from(vec![Span::raw(indent.clone()), Span::styled(row, dim)]));
        }
        lines.push(Line::default());
        for (index, action) in self.options.iter().enumerate() {
            if index == self.focus {
                lines.push(Line::from(vec![Span::raw(indent.clone()), Span::styled(format!("\u{276f} {}", action.label()), accent)]));
            } else {
                lines.push(Line::raw(format!("{indent}  {}", action.label())));
            }
        }
        lines.extend(std::iter::repeat_n(Line::default(), pad));
        lines.push(Line::default());
        let guide = self.interrupts.pending()
            .and_then(|key| super::dialog_guide::second_press(key, false, super::dialog_guide::Escape::Cancel))
            .unwrap_or_else(|| GUIDE.to_string());
        lines.push(Line::from(vec![Span::raw(frame), Span::styled(guide, dim)]));
        lines
    }
}

fn close(action: &str) -> Outcome {
    Outcome::Reply(json!({ "action": action }))
}

/// What an open MCP or computer-use question shows.
pub(super) enum Prompt {
    Form(Dialog),
    Permissions(Panel),
}

impl Prompt {
    pub(super) fn new(server: &str, params: &Value, can_wait: bool, legacy: bool) -> Option<Self> {
        if server == "computer-use" && params.get("mode").and_then(Value::as_str) == Some(MODE) {
            return Panel::new(params).map(Self::Permissions);
        }
        Dialog::new(server, params, can_wait, legacy).map(Self::Form)
    }

    pub(super) fn waiting(server: &str, params: &Value) -> Option<Self> {
        Dialog::waiting(server, params).map(Self::Form)
    }

    pub(super) fn typing(&self) -> bool {
        matches!(self, Self::Form(dialog) if dialog.typing())
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Outcome> {
        match self {
            Self::Form(dialog) => dialog.key(key),
            Self::Permissions(panel) => panel.key(key),
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Self::Form(dialog) = self {
            dialog.paste(text);
        }
    }

    pub(super) fn lines(&self, columns: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        match self {
            Self::Form(dialog) => dialog.lines(columns, height, fullscreen, theme),
            Self::Permissions(panel) => panel.lines(columns, theme),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// 2.1.346 draws the panel as separate rows: the title, one row per grant,
    /// the hint, then one row per choice (paired capture, 120 columns).
    #[test]
    fn permission_panel_draws_one_row_per_grant_and_choice() {
        let mut panel = Panel::new(&json!({"accessibility": false, "screenRecording": false, "terminal": "your terminal app"})).unwrap();
        panel.read_at.set(Some(Instant::now()));
        let theme = Theme::default();
        let rule = "\u{2500}".repeat(120);
        assert_eq!(text(&panel.lines(120, &theme)), [
            rule.as_str(),
            "  Computer use needs macOS permissions",
            "",
            "",
            "   Accessibility: \u{2718} not granted",
            "   Screen Recording: \u{2718} not granted",
            "",
            "   In System Settings, turn on your terminal app, then select \"Try again\". macOS may require you to restart Claude",
            "   Code after granting Screen Recording.",
            "",
            "   \u{276f} Open System Settings \u{2192} Accessibility",
            "     Open System Settings \u{2192} Screen Recording",
            "     Try again",
            "",
            "",
            "  enter to confirm \u{b7} esc to cancel",
        ]);
        assert!(panel.key(key(KeyCode::Down)).is_none());
        assert!(panel.key(key(KeyCode::Down)).is_none());
        assert!(panel.key(key(KeyCode::Down)).is_none(), "the choices wrap");
        assert_eq!(text(&panel.lines(120, &theme))[10], "   \u{276f} Open System Settings \u{2192} Accessibility");
        assert!(matches!(panel.key(key(KeyCode::Up)), None));
        assert!(matches!(panel.key(key(KeyCode::Enter)), Some(Outcome::Reply(answer)) if answer["action"] == "accept"));
    }

    #[test]
    fn granted_rows_are_left_out_and_esc_closes() {
        let mut panel = Panel::new(&json!({"accessibility": true, "screenRecording": false, "terminal": "Ghostty, the app Claude Code runs in"})).unwrap();
        panel.read_at.set(Some(Instant::now()));
        let rows = text(&panel.lines(80, &Theme::default()));
        assert!(rows.contains(&"   Accessibility: \u{2714} granted".to_string()));
        assert!(rows.iter().any(|row| row.contains("turn on Ghostty, the app Claude Code runs in, then")));
        assert!(!rows.iter().any(|row| row.contains("\u{2192} Accessibility")));
        assert!(matches!(panel.key(key(KeyCode::Esc)), Some(Outcome::Reply(answer)) if answer["action"] == "cancel"));
    }
}
