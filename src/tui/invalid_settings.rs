use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::markdown::Theme;
use super::permission_dialog::wrap_runs;
use crate::managed_settings::SettingsFileError;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Answer {
    Continue,
    Fix,
    Exit,
}

const EXIT_WINDOW: Duration = Duration::from_millis(800);

struct Dialog<'a> {
    errors: &'a [SettingsFileError],
    managed_warnings: bool,
    focus: usize,
    exit_pending: Option<(Instant, &'static str)>,
}

impl Dialog<'_> {
    fn has_errors(&self) -> bool {
        self.errors.iter().any(SettingsFileError::stops)
    }

    fn options(&self) -> [(&'static str, Answer); 3] {
        if self.has_errors() {
            [("Fix with MikMik", Answer::Fix), ("Exit and fix manually", Answer::Exit), ("Continue without these settings", Answer::Continue)]
        } else {
            [("Continue", Answer::Continue), ("Fix with MikMik", Answer::Fix), ("Exit and fix manually", Answer::Exit)]
        }
    }

    fn cancel(&self) -> Answer {
        if self.has_errors() { Answer::Exit } else { Answer::Continue }
    }

    fn key(&mut self, key: KeyEvent) -> Option<Answer> {
        let options = self.options();
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            let name = match key.code {
                KeyCode::Char('c') => "Ctrl-C",
                KeyCode::Char('d') => "Ctrl-D",
                KeyCode::Char('p') => {
                    self.focus = self.focus.saturating_sub(1);
                    return None;
                }
                KeyCode::Char('n') => {
                    self.focus = (self.focus + 1).min(options.len() - 1);
                    return None;
                }
                _ => return None,
            };
            if self.exit_pending.is_some_and(|(at, pending)| pending == name && at.elapsed() < EXIT_WINDOW) {
                return Some(Answer::Exit);
            }
            self.exit_pending = Some((Instant::now(), name));
            return None;
        }
        match key.code {
            KeyCode::Esc => Some(self.cancel()),
            KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                None
            }
            KeyCode::Down => {
                self.focus = (self.focus + 1).min(options.len() - 1);
                None
            }
            KeyCode::Enter => Some(options[self.focus].1),
            KeyCode::Char(digit @ '1'..='3') => Some(options[digit as usize - '1' as usize].1),
            _ => None,
        }
    }

    fn label(error: &SettingsFileError) -> Option<String> {
        if error.path.is_empty() {
            return None;
        }
        let mut parts: Vec<&str> = error.path.split('.').collect();
        let last = parts.pop().unwrap_or_default();
        match error.invalid_value.as_deref() {
            Some(value) if last.parse::<i64>().is_ok() => {
                parts.push(value);
                Some(parts.join("."))
            }
            _ => Some(error.path.clone()),
        }
    }

    fn lines(&self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        let columns = width.max(1) as usize;
        let warning = Style::default().fg(theme.warning);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut out = vec![Line::default(), Line::from(Span::styled("\u{2500}".repeat(columns), warning))];
        let title = if self.has_errors() { "Settings Error" } else { "Settings Warning" };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(title, warning.add_modifier(Modifier::BOLD))]));
        let mut files: Vec<&str> = Vec::new();
        for error in self.errors {
            let name = if error.file.is_empty() { "(file not specified)" } else { error.file.as_str() };
            if !files.contains(&name) {
                files.push(name);
            }
        }
        files.sort_unstable();
        for file in files {
            out.push(Line::default());
            let mut rows: Vec<&SettingsFileError> = self
                .errors
                .iter()
                .filter(|error| (if error.file.is_empty() { "(file not specified)" } else { error.file.as_str() }) == file)
                .collect();
            rows.sort_by(|a, b| match (a.path.is_empty(), b.path.is_empty()) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.path.cmp(&b.path),
            });
            out.push(Line::from(vec![Span::raw("  "), Span::raw(file.to_string())]));
            for (index, error) in rows.iter().enumerate() {
                let glyph = if index + 1 == rows.len() { "\u{2514} " } else { "\u{251c} " };
                let runs: Vec<(String, Style)> = match Self::label(error) {
                    Some(label) => vec![(format!("{label}: "), Style::default()), (error.message.clone(), dim)],
                    None => {
                        let text = match (error.line, error.column) {
                            (Some(line), Some(column)) => format!("{} (line {line}, column {column})", error.message),
                            (Some(line), None) => format!("{} (line {line})", error.message),
                            _ => error.message.clone(),
                        };
                        vec![(text, dim)]
                    }
                };
                for (n, row) in wrap_runs(&runs, columns.saturating_sub(6)).into_iter().enumerate() {
                    let mut spans = vec![Span::raw("  "), if n == 0 { Span::styled(glyph, dim) } else { Span::raw("  ") }];
                    spans.extend(row);
                    out.push(Line::from(spans));
                }
            }
            let mut tips: Vec<(Option<&str>, Option<&str>)> = Vec::new();
            for error in &rows {
                if error.suggestion.is_some() || error.doc_link.is_some() {
                    let tip = (error.suggestion.as_deref(), error.doc_link.as_deref());
                    if !tips.contains(&tip) {
                        tips.push(tip);
                    }
                }
            }
            for (suggestion, link) in tips {
                out.push(Line::default());
                if let Some(text) = suggestion {
                    for row in wrap_runs(&[(text.to_string(), dim)], columns.saturating_sub(4)) {
                        let mut spans = vec![Span::raw("  ")];
                        spans.extend(row);
                        out.push(Line::from(spans));
                    }
                }
                if let Some(link) = link {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled("Learn more: ", dim), Span::styled(link.to_string(), dim)]));
                }
            }
        }
        out.push(Line::default());
        for row in wrap_runs(&[(self.note().to_string(), dim)], columns.saturating_sub(4)) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(row);
            out.push(Line::from(spans));
        }
        out.push(Line::default());
        for (index, (label, _)) in self.options().iter().enumerate() {
            let focused = index == self.focus;
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), dim),
                Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        let footer = match self.exit_pending {
            Some((at, name)) if at.elapsed() < EXIT_WINDOW => format!("Press {name} again to exit"),
            _ => "enter to confirm \u{b7} esc to cancel".to_string(),
        };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(footer, dim)]));
        out
    }

    fn note(&self) -> &'static str {
        let has_errors = self.has_errors();
        let guard = self.errors.iter().any(|error| error.doc_link.is_some() && error.message.contains("PreToolUse/PermissionRequest"));
        if has_errors && guard {
            "Files with errors are skipped entirely, not just the invalid settings, unless the error says otherwise."
        } else if has_errors {
            "Files with errors are skipped entirely, not just the invalid settings."
        } else if self.managed_warnings {
            "The values listed above were replaced with their restrictive reading or skipped as noted; the rest of the file is in effect."
        } else {
            "The values listed above were skipped; the rest of the file is in effect."
        }
    }
}

pub(crate) async fn ask(errors: &[SettingsFileError], managed_warnings: bool, theme: &Theme) -> Answer {
    let mut dialog = Dialog { errors, managed_warnings, focus: 0, exit_pending: None };
    let Ok(mut terminal) = super::setup_terminal() else { return Answer::Continue };
    let mut cleanup = super::TerminalCleanup(true);
    let answer = loop {
        let drawn = terminal.draw(|frame| {
            let area = frame.area();
            frame.render_widget(Paragraph::new(dialog.lines(area.width, theme)), area);
        });
        if drawn.is_err() {
            break Answer::Continue;
        }
        match event::poll(Duration::from_millis(40)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                    if let Some(answer) = dialog.key(key) {
                        break answer;
                    }
                }
                Ok(_) => {}
                Err(_) => break Answer::Continue,
            },
            Ok(false) => {}
            Err(_) => break Answer::Continue,
        }
        tokio::task::yield_now().await;
    };
    let _ = terminal.clear();
    let _ = terminal.show_cursor();
    if answer == Answer::Exit {
        super::restore_terminal_on_exit(&mut terminal);
    } else {
        let _ = super::restore_terminal();
    }
    cleanup.0 = false;
    answer
}

const CONFIG_CHOICES: [&str; 2] = ["Exit and fix manually", "Reset to default configuration"];

pub(crate) fn config_error(path: &std::path::Path, message: &str) -> ! {
    use super::apply_settings::Screen;

    // The dialog is drawn with the dark theme whatever the file said.
    let mut screen = Screen::open_themed("dark");
    let mut focus = 0usize;
    let mut pending: Option<(Instant, &'static str)> = None;
    let finish = |screen: Screen, code: i32| -> ! {
        screen.close();
        std::process::exit(code)
    };
    loop {
        let cols = crossterm::terminal::size().map(|(c, _)| c as usize).unwrap_or(80).max(1);
        let theme = screen.theme().clone();
        let error = Style::default().fg(theme.error);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut lines = vec![Line::default(), Line::from(Span::styled("\u{2500}".repeat(cols), error))];
        lines.push(Line::from(vec![Span::raw("  "), Span::styled("Configuration error", error.add_modifier(Modifier::BOLD))]));
        lines.push(Line::default());
        let runs = [(path.display().to_string(), Style::default().add_modifier(Modifier::BOLD)), (" isn't valid JSON.".to_string(), Style::default())];
        for row in wrap_runs(&runs, cols.saturating_sub(4)) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(row);
            lines.push(Line::from(spans));
        }
        lines.push(Line::default());
        for row in wrap_runs(&[(message.to_string(), Style::default())], cols.saturating_sub(4)) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(row);
            lines.push(Line::from(spans));
        }
        lines.push(Line::default());
        let first_choice = lines.len();
        for (index, label) in CONFIG_CHOICES.iter().enumerate() {
            let focused = index == focus;
            lines.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), dim),
                Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
            ]));
        }
        lines.push(Line::default());
        let footer = match pending {
            Some((at, name)) if at.elapsed() < EXIT_WINDOW => format!("Press {name} again to exit"),
            _ => "Enter to confirm \u{b7} Esc to cancel".to_string(),
        };
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(footer, dim)]));
        screen.show(&lines, Some(first_choice + focus));
        let ready = match pending {
            Some((at, _)) => event::poll(EXIT_WINDOW.saturating_sub(at.elapsed())).unwrap_or(false),
            None => true,
        };
        if !ready {
            pending = None;
            continue;
        }
        let Ok(Event::Key(key)) = event::read() else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let choice = match key.code {
            KeyCode::Char(name @ ('c' | 'd')) if ctrl => {
                let name = if name == 'c' { "Ctrl-C" } else { "Ctrl-D" };
                if pending.is_some_and(|(at, armed)| armed == name && at.elapsed() < EXIT_WINDOW) {
                    finish(screen, 1);
                }
                pending = Some((Instant::now(), name));
                continue;
            }
            KeyCode::Up | KeyCode::Char('k') if !ctrl => {
                focus = focus.saturating_sub(1);
                continue;
            }
            KeyCode::Char('p') if ctrl => {
                focus = focus.saturating_sub(1);
                continue;
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl => {
                focus = (focus + 1).min(CONFIG_CHOICES.len() - 1);
                continue;
            }
            KeyCode::Char('n') if ctrl => {
                focus = (focus + 1).min(CONFIG_CHOICES.len() - 1);
                continue;
            }
            KeyCode::Esc => 0,
            KeyCode::Enter => focus,
            KeyCode::Char(digit @ '1'..='2') if !ctrl => digit as usize - '1' as usize,
            _ => continue,
        };
        if choice == 0 {
            finish(screen, 1);
        }
        let _ = std::fs::write(path, crate::config_guard::default_config_text());
        finish(screen, 0);
    }
}
