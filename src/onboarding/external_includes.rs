use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

use super::{gate_theme, screen_gate_palette, trust_palette, wrap};

const LISTED: usize = 8;

const NOTICE: &str = "This project's CLAUDE.md or .claude/rules imports files outside the current working directory. Never allow this for third-party repositories.";
const IMPORTANT: &str = "Important: Only use Claude Code with files you trust. Accessing untrusted files may pose security risks https://code.claude.com/docs/en/security";

pub struct ExternalIncludesGate {
    paths: Vec<PathBuf>,
    cursor: usize,
    theme: String,
    accent: Color,
    selected: Color,
    hint: Color,
    hint_mod: Modifier,
}

impl ExternalIncludesGate {
    pub fn new(includes: Vec<(PathBuf, PathBuf)>) -> ExternalIncludesGate {
        let mut paths: Vec<PathBuf> = Vec::new();
        for (path, _) in includes {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        let theme = gate_theme();
        let (accent, selected, hint, hint_mod) = trust_palette(&theme);
        ExternalIncludesGate { paths, cursor: 0, theme, accent, selected, hint, hint_mod }
    }

    pub async fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) -> Result<bool> {
        let auto_theme = self.theme == "auto";
        let color_level = if matches!(self.theme.as_str(), "auto" | "dark" | "light") {
            crate::daemon_client::claude_color_level(std::io::stdout().is_terminal())
        } else {
            0
        };
        let mut theme_watch = crate::system_theme::Watch::default();
        theme_watch.follow(auto_theme);
        loop {
            (self.accent, self.selected, self.hint, self.hint_mod) = screen_gate_palette(&self.theme, false, color_level);
            terminal.draw(|frame| self.draw(frame))?;
            if event::poll(Duration::from_millis(40))? {
                let event = event::read()?;
                theme_watch.handle(&event);
                if let Event::Key(key) = event {
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat {
                        if let Some(answer) = self.key(key.code, key.modifiers.contains(KeyModifiers::CONTROL)) {
                            std::io::Write::write_all(terminal.backend_mut(), b"\x1b[1;1H\x1b[J")?;
                            ratatui::backend::Backend::flush(terminal.backend_mut())?;
                            return Ok(answer);
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    fn key(&mut self, code: KeyCode, ctrl: bool) -> Option<bool> {
        match code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('k') | KeyCode::Char('j') => {
                self.cursor = 1 - self.cursor;
                None
            }
            KeyCode::Char('1') => Some(false),
            KeyCode::Char('2') => Some(true),
            KeyCode::Enter => Some(self.cursor == 1),
            KeyCode::Esc => Some(false),
            KeyCode::Char('c') | KeyCode::Char('C') if ctrl => Some(false),
            _ => None,
        }
    }

    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let dim = Style::default().fg(self.hint);
        let text_width = width.saturating_sub(4);
        let mut lines: Vec<Line<'static>> = vec![
            Line::from(""),
            Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(self.accent))),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "Allow external CLAUDE.md file imports?",
                    Style::default().fg(self.accent).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(""),
        ];
        for row in wrap(NOTICE, text_width) {
            lines.push(Line::from(format!("  {row}")));
        }
        lines.push(Line::from(""));
        if !self.paths.is_empty() {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled("External imports:", dim)]));
            let shown = if self.paths.len() <= LISTED { self.paths.len() } else { LISTED - 2 };
            for path in &self.paths[..shown] {
                let text = middle_truncate(&path.to_string_lossy(), width.saturating_sub(4));
                lines.push(Line::from(vec![Span::raw("  "), Span::styled(format!("  {text}"), dim)]));
            }
            let hidden = self.paths.len() - shown;
            if hidden > 0 {
                let noun = if hidden == 1 { "import" } else { "imports" };
                lines.push(Line::from(Span::styled(format!("    \u{2026} +{hidden} {noun} not shown."), dim)));
                lines.push(Line::from(Span::styled("    Yes covers those too, plus any this project adds later.", dim)));
            }
            lines.push(Line::from(""));
        }
        for row in wrap(IMPORTANT, text_width) {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        lines.push(Line::from(""));
        for (index, label) in ["No, disable external imports", "Yes, allow external imports"].iter().enumerate() {
            if index == self.cursor {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("\u{276F}", Style::default().fg(self.selected)),
                    Span::raw(" "),
                    Span::styled((*label).to_string(), Style::default().fg(self.selected)),
                ]));
            } else {
                lines.push(Line::from(format!("    {label}")));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::raw("  "), Span::styled("enter to confirm \u{00B7} esc to disable", dim)]));
        lines
    }

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(Paragraph::new(self.lines(area.width as usize)), area);
    }
}

fn middle_truncate(text: &str, width: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width || width < 2 {
        return text.to_string();
    }
    let keep = width - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    format!("{}\u{2026}{}", chars[..head].iter().collect::<String>(), chars[chars.len() - tail..].iter().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_paths_keep_both_ends() {
        assert_eq!(middle_truncate("/a/very/long/path.md", 10), "/a/ve\u{2026}h.md");
        assert_eq!(middle_truncate("/a.md", 10), "/a.md");
    }

    #[test]
    fn escape_declines_and_enter_follows_the_cursor() {
        let mut gate = ExternalIncludesGate::new(vec![(PathBuf::from("/x.md"), PathBuf::from("/p/CLAUDE.md"))]);
        assert_eq!(gate.key(KeyCode::Enter, false), Some(false));
        assert_eq!(gate.key(KeyCode::Down, false), None);
        assert_eq!(gate.key(KeyCode::Enter, false), Some(true));
        assert_eq!(gate.key(KeyCode::Esc, false), Some(false));
    }
}
