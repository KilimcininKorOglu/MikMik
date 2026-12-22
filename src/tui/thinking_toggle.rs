use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::{color, Theme};
use super::misc_panels::{hint, wrap, MiscPanel};
use super::notifications::{Notification, Priority, Tone};
use super::App;

const OPTIONS: [(bool, &str, &str); 2] = [
    (true, "Enabled", "MikMik will think before responding"),
    (false, "Disabled", "MikMik will respond without extended thinking"),
];

const WARNING: &str = "Changing thinking mode mid-conversation will increase latency and may reduce quality. For best results, set this at the start of a session.";

pub(super) struct Dialog {
    current: bool,
    focus: bool,
    mid_conversation: bool,
    pending: Option<bool>,
}

pub(super) fn open_from_key(app: &mut App) {
    app.show_help = false;
    if let Some(reason) = crate::thinking::always_on_reason(&app.model) {
        app.notifications.add(Notification::text("thinking-always-on", reason, None, Priority::Immediate), Instant::now());
        return;
    }
    let current = crate::thinking::session_enabled();
    let mid_conversation = app.messages.iter().any(|message| message.role == "assistant");
    app.misc_panel = Some(MiscPanel::Thinking(Dialog { current, focus: current, mid_conversation, pending: None }));
    app.repin();
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::Thinking(dialog)) = app.misc_panel.as_mut() else { return };
    if let Some(choice) = dialog.pending {
        match key.code {
            KeyCode::Enter => apply(app, choice),
            KeyCode::Esc => {
                dialog.pending = None;
                dialog.focus = dialog.current;
            }
            _ => {}
        }
        return;
    }
    let choice = match key.code {
        KeyCode::Up | KeyCode::Down => {
            dialog.focus = !dialog.focus;
            return;
        }
        KeyCode::Enter => dialog.focus,
        KeyCode::Char(digit @ ('1' | '2')) => OPTIONS[usize::from(digit == '2')].0,
        KeyCode::Esc => {
            app.misc_panel = None;
            app.repin();
            return;
        }
        _ => return,
    };
    if dialog.mid_conversation && choice != dialog.current {
        dialog.pending = Some(choice);
    } else {
        apply(app, choice);
    }
}

fn apply(app: &mut App, on: bool) {
    crate::thinking::set_session_enabled(on);
    app.misc_panel = None;
    let (text, tone) = if on { ("Thinking on", Some(Tone::Suggestion)) } else { ("Thinking off", None) };
    let note = Notification::text("thinking-toggled-hotkey", text, tone, Priority::Immediate).timeout(Duration::from_secs(3));
    app.notifications.add(note, Instant::now());
    app.repin();
}

fn remember(theme_name: &str, theme: &Theme) -> Color {
    if crate::system_theme::resolve(theme_name) == "light" {
        color(0, 0, 255)
    } else {
        theme.suggestion
    }
}

pub(super) fn lines(dialog: &Dialog, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let paragraph = |out: &mut Vec<Line<'static>>, text: &str, style: Style| {
        for row in wrap(text, inner) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
        }
    };
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(theme.suggestion))),
        Line::from(vec![
            Span::raw("  "),
            Span::styled("Toggle thinking mode", Style::default().fg(remember(theme_name, theme)).add_modifier(Modifier::BOLD)),
        ]),
    ];
    paragraph(&mut out, "Enable or disable thinking for this session.", theme.dim_style());
    out.push(Line::default());
    if dialog.pending.is_some() {
        let warning = Style::default().fg(theme.warning);
        paragraph(&mut out, WARNING, warning);
        out.push(Line::default());
        paragraph(&mut out, "Do you want to proceed?", warning);
    } else {
        option_rows(&mut out, dialog, width, theme);
    }
    out.push(Line::default());
    out.push(hint(&crate::keybindings::confirm_guide(), theme));
    out
}

fn option_rows(out: &mut Vec<Line<'static>>, dialog: &Dialog, width: usize, theme: &Theme) {
    let accent = Style::default().fg(theme.suggestion);
    let success = Style::default().fg(theme.success);
    let dim = theme.dim_style();
    let label_width = |value: bool, label: &str| label.width() + if value == dialog.current { 2 } else { 0 };
    let column = OPTIONS.iter().map(|(value, label, _)| label_width(*value, label)).max().unwrap_or(0);
    let description_at = 7 + column + 2;
    let cap = width.saturating_sub(description_at + 1).max(1);
    for (index, (value, label, description)) in OPTIONS.iter().enumerate() {
        let focused = *value == dialog.focus;
        let selected = *value == dialog.current;
        let label_style = if selected {
            success
        } else if focused {
            accent
        } else {
            Style::default()
        };
        let mut head = vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
            Span::raw(" "),
            Span::styled(format!("{}. ", index + 1), dim),
            Span::styled(label.to_string(), label_style),
        ];
        if selected {
            head.push(Span::raw(" "));
            head.push(Span::styled("\u{2714}", success));
        }
        head.push(Span::raw(" ".repeat(column - label_width(*value, label) + 2)));
        for (row, text) in wrap(description, cap).into_iter().enumerate() {
            let mut spans = if row == 0 { std::mem::take(&mut head) } else { vec![Span::raw(" ".repeat(description_at))] };
            spans.push(Span::styled(text, dim));
            out.push(Line::from(spans));
        }
    }
}
