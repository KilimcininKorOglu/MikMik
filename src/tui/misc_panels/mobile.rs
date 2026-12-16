use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::markdown::Theme;

pub(super) const MOBILE_URL: &str = "https://claude.ai/mobile?entrypoint=claude_code_cli";
pub(super) const MOBILE_ADDRESS: &str = "claude.ai/mobile";

pub(super) const TITLE: &str = "Get the Claude app on your phone";
pub(super) const SCAN_PROMPT: &str = "Scan the QR code, or visit ";

pub(in crate::tui) struct Dialog {
    code: Vec<String>,
}

impl Dialog {
    pub(super) fn new() -> Dialog {
        Dialog { code: crate::qr::render_lines_with_margin(MOBILE_URL, 2) }
    }

    pub(super) fn key(&self, key: KeyEvent) -> bool {
        matches!(key.code, KeyCode::Esc) || (key.code == KeyCode::Char('q') && !key.modifiers.intersects(
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT,
        ))
    }

    pub(super) fn lines(&self, accent: ratatui::style::Color, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = vec![
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(TITLE, Style::default().add_modifier(Modifier::BOLD)),
            ]),
        ];
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(SCAN_PROMPT, theme.dim_style()),
            Span::styled(MOBILE_ADDRESS, Style::default().fg(accent)),
        ]));
        out.push(Line::default());
        for row in &self.code {
            out.push(Line::from(vec![Span::raw("  "), Span::raw(row.clone())]));
        }
        out.push(Line::default());
        out.push(super::guide("Esc to close", crate::tui::dialog_guide::Escape::Named("close"), theme));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_encodes_the_deep_link() {
        assert!(!Dialog::new().code.is_empty());
        assert_eq!(MOBILE_URL, "https://claude.ai/mobile?entrypoint=claude_code_cli");
    }

    #[test]
    fn the_prompt_names_the_app_address() {
        assert_eq!(format!("{SCAN_PROMPT}{MOBILE_ADDRESS}"), "Scan the QR code, or visit claude.ai/mobile");
        assert_eq!(TITLE, "Get the Claude app on your phone");
    }
}
