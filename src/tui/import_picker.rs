use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use crate::agent_import::{Picker, PickerRow};
use crate::tui::markdown::Theme;

const FALLBACK_LABEL: &str = "Generate /import-to-claude-code skill to finish these interactively";
const FOOTER: &str = "Space to select \u{b7} Enter to confirm";

enum Stage {
    Items,
    Unmapped { chosen: Vec<String>, fallback: bool },
}

pub(super) struct ImportPicker {
    picker: Picker,
    rows: Vec<PickerRow>,
    pub args: String,
    stage: Stage,
    selected: Vec<String>,
    focus: usize,
    from: usize,
    header_rows: std::cell::Cell<usize>,
}

pub(super) enum KeyOutcome {
    Stay,
    Done(String),
}

impl ImportPicker {
    pub fn new(picker: Picker, args: String) -> ImportPicker {
        let rows = picker.rows();
        let selected = picker.defaults();
        ImportPicker {
            picker,
            rows,
            args,
            stage: Stage::Items,
            selected,
            focus: 0,
            from: 0,
            header_rows: std::cell::Cell::new(2),
        }
    }

    pub fn auto_confirm(&self) -> Option<String> {
        self.picker
            .auto_confirm
            .then(|| self.picker.apply(&self.picker.defaults(), self.picker.has_unmapped()))
    }

    fn visible(&self, term_rows: usize, fullscreen: bool) -> usize {
        let per = if self.rows.iter().any(|row| row.description.is_some()) { 2 } else { 1 };
        let rows = if fullscreen {
            term_rows.saturating_sub(3 + self.header_rows.get() + 1)
        } else {
            term_rows
        };
        let fit = (rows.saturating_sub(8) / per).max(1);
        fit.min(self.rows.len()).max(1)
    }

    pub fn key(&mut self, key: KeyEvent, term_rows: usize, fullscreen: bool) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !ctrl && !key.modifiers.contains(KeyModifiers::SHIFT);
        if key.code == KeyCode::Esc {
            return KeyOutcome::Done("No items imported.".into());
        }
        if let Stage::Unmapped { chosen, fallback } = &mut self.stage {
            match key.code {
                KeyCode::Char(' ' | '\u{3000}') => *fallback = !*fallback,
                KeyCode::Enter => return KeyOutcome::Done(self.picker.apply(chosen, *fallback)),
                _ => {}
            }
            return KeyOutcome::Stay;
        }
        let count = self.rows.len();
        let visible = self.visible(term_rows, fullscreen);
        match key.code {
            KeyCode::Down if !ctrl => {
                if self.focus + 1 < count {
                    self.next(visible);
                }
            }
            KeyCode::Char('n') if ctrl => {
                if self.focus + 1 < count {
                    self.next(visible);
                }
            }
            KeyCode::Char('j') if plain => {
                if self.focus + 1 < count {
                    self.next(visible);
                }
            }
            KeyCode::Tab => self.next(visible),
            KeyCode::Up | KeyCode::BackTab => self.previous(visible),
            KeyCode::Char('p') if ctrl => self.previous(visible),
            KeyCode::Char('k') if plain => self.previous(visible),
            KeyCode::PageDown => {
                self.focus = (self.focus + visible).min(count - 1);
                let to = (self.focus + 1).min(count);
                self.from = to.saturating_sub(visible);
            }
            KeyCode::PageUp => {
                self.focus = self.focus.saturating_sub(visible);
                self.from = self.focus;
            }
            KeyCode::Home => {
                self.focus = 0;
                self.from = 0;
            }
            KeyCode::End => {
                self.focus = count - 1;
                self.from = count.saturating_sub(visible);
            }
            KeyCode::Char(' ' | '\u{3000}') => {
                let id = self.rows[self.focus].id.clone();
                if let Some(at) = self.selected.iter().position(|selected| *selected == id) {
                    self.selected.remove(at);
                } else {
                    self.selected.push(id);
                }
            }
            KeyCode::Enter => {
                let chosen = self.selected.clone();
                if !self.picker.has_unmapped() {
                    return KeyOutcome::Done(self.picker.apply(&chosen, false));
                }
                self.stage = Stage::Unmapped { chosen, fallback: true };
            }
            _ => {}
        }
        KeyOutcome::Stay
    }

    fn next(&mut self, visible: usize) {
        if self.focus + 1 >= self.rows.len() {
            self.focus = 0;
            self.from = 0;
        } else {
            self.focus += 1;
            if self.focus >= self.from + visible {
                self.from = self.focus + 1 - visible;
            }
        }
    }

    fn previous(&mut self, visible: usize) {
        if self.focus == 0 {
            self.focus = self.rows.len() - 1;
            self.from = self.rows.len().saturating_sub(visible);
        } else {
            self.focus -= 1;
            if self.focus <= self.from {
                self.from = self.from.saturating_sub(1);
            }
        }
    }

    pub fn lines(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let success = Style::default().fg(theme.success);
        let accent = Style::default().fg(theme.suggestion);
        let indent = if fullscreen { "   " } else { "  " };
        let inner = width.saturating_sub(indent.len() + 2).max(1);
        let mut out = vec![if fullscreen {
            Line::from(Span::styled("\u{2594}".repeat(width), accent))
        } else {
            Line::from(Span::styled("\u{2500}".repeat(width), success))
        }];
        out.push(Line::from(vec![
            Span::raw(indent),
            Span::styled("Import to Claude Code", success.add_modifier(Modifier::BOLD)),
        ]));
        let subtitle = match &self.stage {
            Stage::Items => format!(
                "Found {} importable {} from {}.",
                self.rows.len(),
                if self.rows.len() == 1 { "item" } else { "items" },
                self.picker.sources()
            ),
            Stage::Unmapped { .. } => {
                let count = self.picker.unmapped_labels().len();
                format!(
                    "{count} {} from {} could not be mapped automatically.",
                    if count == 1 { "item" } else { "items" },
                    self.picker.sources()
                )
            }
        };
        let subtitle_rows = wrap_fit(&subtitle, inner);
        if fullscreen {
            self.header_rows.set(1 + subtitle_rows.len());
        }
        for row in subtitle_rows {
            out.push(Line::from(vec![Span::raw(indent), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        let option = |out: &mut Vec<Line<'static>>, gutter: Span<'static>, checked: bool, focused: bool, label: &str, description: Option<&str>| {
            let cap = inner.saturating_sub(6).max(1);
            let pad = format!("{indent}      ");
            for (index, row) in wrap_fit(label, cap).into_iter().enumerate() {
                let text = Span::styled(row, if focused { accent } else { Style::default() });
                out.push(Line::from(if index == 0 {
                    vec![
                        Span::raw(indent),
                        gutter.clone(),
                        Span::raw(" "),
                        if checked { Span::styled("[\u{2714}]", success) } else { Span::raw("[ ]") },
                        Span::raw(" "),
                        text,
                    ]
                } else {
                    vec![Span::raw(pad.clone()), text]
                }));
            }
            for row in description.map(|text| wrap_fit(text, cap)).unwrap_or_default() {
                out.push(Line::from(vec![Span::raw(pad.clone()), Span::styled(row, dim)]));
            }
        };
        match &self.stage {
            Stage::Items => {
                out.push(Line::from(vec![Span::raw(indent), Span::raw("Select what to import:")]));
                out.push(Line::default());
                let visible = self.visible(term_rows, fullscreen);
                let from = self.from.min(self.rows.len().saturating_sub(visible));
                let to = (from + visible).min(self.rows.len());
                for index in from..to {
                    let row = &self.rows[index];
                    let focused = index == self.focus;
                    let gutter = if focused {
                        Span::styled("\u{276f}", accent)
                    } else if index + 1 == to && to < self.rows.len() {
                        Span::styled("\u{2193}", dim)
                    } else if index == from && from > 0 {
                        Span::styled("\u{2191}", dim)
                    } else {
                        Span::raw(" ")
                    };
                    let checked = self.selected.contains(&row.id);
                    option(&mut out, gutter, checked, focused, &row.label, row.description.as_deref());
                }
            }
            Stage::Unmapped { fallback, .. } => {
                for label in self.picker.unmapped_labels() {
                    let lead = format!("{indent} ");
                    for (index, row) in wrap_fit(&format!("\u{2022} {label}"), inner.saturating_sub(1).max(1)).into_iter().enumerate() {
                        let prefix = if index == 0 { lead.clone() } else { format!("{lead}  ") };
                        out.push(Line::from(vec![Span::raw(prefix), Span::styled(row, dim)]));
                    }
                }
                out.push(Line::default());
                option(&mut out, Span::styled("\u{276f}", accent), *fallback, true, FALLBACK_LABEL, None);
            }
        }
        out.push(Line::from(vec![
            Span::raw(if fullscreen { "   " } else { " " }),
            Span::styled(FOOTER, dim.add_modifier(Modifier::ITALIC)),
        ]));
        out
    }
}

fn wrap_fit(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let body = text.trim_start_matches(' ');
    let mut rows = Vec::new();
    let mut row = text[..text.len() - body.len()].to_string();
    let mut has_word = false;
    for word in body.split(' ').filter(|word| !word.is_empty()) {
        if has_word {
            let used = row.width() + 1;
            let len = word.width();
            if used + len <= width {
                row.push(' ');
                row.push_str(word);
                continue;
            }
            // wrap-ansi starts a word longer than a row on the current row
            // unless that costs an extra break.
            let this_line = 1 + (len.saturating_sub(width.saturating_sub(used)).saturating_sub(1)) / width;
            let next_line = len.saturating_sub(1) / width;
            if len > width && used < width && next_line >= this_line {
                row.push(' ');
            } else {
                rows.push(std::mem::take(&mut row));
            }
        }
        let mut rest = word;
        while row.width() + rest.width() > width {
            let room = width.saturating_sub(row.width());
            let mut split = 0;
            let mut used = 0;
            for (at, grapheme) in bun_width::graphemes::indices(rest) {
                let w = bun_width::width(grapheme);
                if used + w > room {
                    break;
                }
                used += w;
                split = at + grapheme.len();
            }
            if split == 0 && row.is_empty() {
                split = bun_width::graphemes::first(rest).len();
            }
            row.push_str(&rest[..split]);
            rows.push(std::mem::take(&mut row));
            rest = &rest[split..];
        }
        row.push_str(rest);
        has_word = !row.is_empty();
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

pub(super) fn result_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let code = Style::default().fg(theme.code);
    let cap = width.saturating_sub(5).max(1);
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_start_matches(' ');
        let list = line.len() - trimmed.len() <= 3 && trimmed.starts_with("- ");
        let body = if list { trimmed } else { line };
        // The displayed characters, each marked when inside a code span.
        let mut chars: Vec<(char, bool)> = Vec::new();
        let mut inside = false;
        for c in body.chars() {
            if c == '`' {
                inside = !inside;
            } else {
                chars.push((c, inside));
            }
        }
        let plain: String = chars.iter().map(|(c, _)| *c).collect();
        let rows = if list {
            let mut rows = wrap_fit(&plain, cap);
            if rows.len() > 1 {
                let rest = rows[1..].join(" ");
                rows.truncate(1);
                rows.extend(wrap_fit(&rest, cap.saturating_sub(2)).into_iter().map(|row| format!("  {row}")));
            }
            rows
        } else {
            wrap_fit(&plain, cap)
        };
        let mut at = 0;
        for (index, row) in rows.into_iter().enumerate() {
            // A whitespace-only line wraps to two rows in the paragraph
            // renderer, so a blank report line is drawn empty.
            if row.is_empty() && !out.is_empty() {
                out.push(Line::default());
                continue;
            }
            let mut spans = vec![if out.is_empty() {
                Span::styled("  \u{23bf}  ", theme.dim_style())
            } else {
                Span::raw("     ")
            }];
            let mut row_chars = row.chars().peekable();
            if index > 0 && list {
                spans.push(Span::raw("  "));
                row_chars.next();
                row_chars.next();
            }
            let mut current = String::new();
            let mut current_code = false;
            for c in row_chars {
                // Spaces the wrap dropped at a break have no place in a row.
                while at < chars.len() && chars[at].0 != c {
                    at += 1;
                }
                let is_code = chars.get(at).is_some_and(|(_, code)| *code);
                if is_code != current_code && !current.is_empty() {
                    let text = std::mem::take(&mut current);
                    spans.push(if current_code { Span::styled(text, code) } else { Span::raw(text) });
                }
                current_code = is_code;
                current.push(c);
                at += 1;
            }
            if !current.is_empty() {
                spans.push(if current_code { Span::styled(current, code) } else { Span::raw(current) });
            }
            out.push(Line::from(spans));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::wrap_fit;

    #[test]
    fn rows_fill_the_width_and_break_long_words() {
        assert_eq!(wrap_fit("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap_fit("  aa bb", 7), vec!["  aa bb"]);
        assert_eq!(wrap_fit("abcdefg", 3), vec!["abc", "def", "g"]);
        assert_eq!(wrap_fit("\u{2192} /a/long/path", 6), vec!["\u{2192}", "/a/lon", "g/path"]);
    }

    #[test]
    fn report_lines_keep_blank_lines_single() {
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let lines = super::result_lines("Imported 1 item:\n  \u{2713} wrote `x`\n\nRun it.", 40, &theme);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, vec!["  \u{23bf}  Imported 1 item:", "       \u{2713} wrote x", "", "     Run it."]);
    }
}
