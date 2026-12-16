use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::markdown::Theme;

pub(in crate::tui) struct SessionUrl {
    url: String,
    qr: Vec<String>,
}

impl SessionUrl {
    pub fn new(url: String) -> SessionUrl {
        let qr = crate::qr::render_lines_with_margin(&url, 0);
        SessionUrl { url, qr }
    }

    pub fn key(&self, key: KeyEvent) -> bool {
        key.code == KeyCode::Esc
    }

    pub fn lines(&self, width: usize, ide: Color, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width), dim)),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Cloud session", Style::default().add_modifier(Modifier::BOLD)),
            ]),
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Open in browser: ", dim),
                Span::styled(self.url.clone(), Style::default().fg(ide)),
            ]),
            Line::from(vec![Span::raw("  "), Span::styled("(Esc to cancel)", dim)]),
            Line::default(),
        ];
        out.extend(self.qr.iter().map(|row| Line::from(vec![Span::raw("  "), Span::raw(row.clone())])));
        out
    }
}
