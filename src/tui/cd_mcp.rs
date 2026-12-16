use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;
use super::misc_panels::wrap;

pub(super) struct CdMcp {
    pub(super) names: Vec<String>,
    cursor: usize,
    checked: Vec<bool>,
    pub(super) moved: Option<super::cd_command::Moved>,
}

pub(super) struct Choice {
    pub(super) approved: Vec<String>,
    pub(super) enable_all: bool,
}

pub(super) enum Answer {
    Stay,
    Done(Choice),
}

const NOTE: &str = "MCP servers may execute code or access system resources. All tool calls require approval. Learn more in the MCP documentation.";

impl CdMcp {
    pub(super) fn new(names: Vec<String>, moved: super::cd_command::Moved) -> CdMcp {
        let cursor = if names.len() == 1 { 2 } else { 0 };
        let checked = vec![true; names.len()];
        CdMcp { names, cursor, checked, moved: Some(moved) }
    }

    fn rows(&self) -> usize {
        if self.names.len() == 1 { 3 } else { self.names.len() + 1 }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Answer {
        let reject = Answer::Done(Choice { approved: Vec::new(), enable_all: false });
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(self.rows() - 1),
            KeyCode::Char(' ' | '\u{3000}') if self.names.len() > 1 && self.cursor < self.names.len() => {
                self.checked[self.cursor] = !self.checked[self.cursor];
            }
            KeyCode::Enter => return self.confirm(),
            KeyCode::Esc => return reject,
            KeyCode::Char('c') | KeyCode::Char('C') if key.modifiers.contains(KeyModifiers::CONTROL) => return reject,
            _ => {}
        }
        Answer::Stay
    }

    fn confirm(&mut self) -> Answer {
        if self.names.len() == 1 {
            let approved = if self.cursor < 2 { self.names.clone() } else { Vec::new() };
            return Answer::Done(Choice { approved, enable_all: self.cursor == 1 });
        }
        if self.cursor < self.names.len() {
            self.checked[self.cursor] = !self.checked[self.cursor];
            return Answer::Stay;
        }
        let approved = self.names.iter().zip(&self.checked).filter(|(_, on)| **on).map(|(name, _)| name.clone()).collect();
        Answer::Done(Choice { approved, enable_all: false })
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let warn = Style::default().fg(theme.warning);
        let dim = theme.dim_style();
        let single = self.names.len() == 1;
        let title = if single {
            format!("New MCP server found in this project: {}", self.names[0])
        } else {
            format!("{} new MCP servers found in this project", self.names.len())
        };
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width), warn)),
            Line::from(vec![Span::raw("  "), Span::styled(title, warn.add_modifier(Modifier::BOLD))]),
        ];
        if !single {
            out.push(Line::from(Span::styled("  Select any you wish to enable.", dim)));
        }
        out.push(Line::default());
        for row in wrap(NOTE, width.saturating_sub(4)) {
            out.push(Line::from(format!("  {row}")));
        }
        out.push(Line::default());
        let pointer = |index: usize, label: String| -> Line<'static> {
            if index == self.cursor {
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled("\u{276f}", Style::default().fg(theme.suggestion)),
                    Span::raw(" "),
                    Span::styled(label, Style::default().fg(theme.suggestion)),
                ])
            } else {
                Line::from(format!("    {label}"))
            }
        };
        if single {
            for (index, label) in [
                "Use this MCP server",
                "Use this and all future MCP servers in this project",
                "Continue without using this MCP server",
            ]
            .iter()
            .enumerate()
            {
                out.push(pointer(index, (*label).to_string()));
            }
        } else {
            for (index, name) in self.names.iter().enumerate() {
                let mark = if self.checked[index] { "\u{2714}" } else { " " };
                let focused = index == self.cursor;
                let pick = Style::default().fg(theme.suggestion);
                out.push(Line::from(vec![
                    Span::raw(if focused { "  " } else { "    " }),
                    Span::styled(if focused { "\u{276f} " } else { "" }, pick),
                    Span::styled(format!("[{mark}]"), Style::default().fg(theme.success)),
                    Span::raw(" "),
                    Span::styled(name.clone(), if focused { pick } else { Style::default() }),
                ]));
            }
            let focused = self.cursor == self.names.len();
            let label = Style::default().add_modifier(Modifier::BOLD);
            out.push(Line::from(vec![
                Span::raw(if focused { "  " } else { "    " }),
                Span::styled(if focused { "\u{276f} " } else { "" }, Style::default().fg(theme.suggestion)),
                Span::raw("   "),
                Span::styled("Enable selected", if focused { label.fg(theme.suggestion) } else { label }),
            ]));
        }
        if single {
            out.push(Line::default());
        }
        let footer = if single {
            "Enter to confirm \u{b7} Esc to reject".to_string()
        } else {
            let reject = crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "reject all");
            crate::keybindings::byline(&["Space to select".to_string(), reject])
        };
        out.push(Line::from(vec![Span::raw(if single { "  " } else { " " }), Span::styled(footer, dim)]));
        out
    }
}
