use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{plain, wrap};
use crate::terminal_setup::{Offer, OPTION_META_COST};

pub(super) const YES_LABEL: &str = "Yes, use recommended settings";
pub(super) const NO_LABEL: &str = "No, maybe later with /terminal-setup";

pub(super) struct View<'a> {
    pub offer: &'a Offer,
    pub choice: usize,
    pub result: Option<&'a str>,
    pub notice: Option<&'a str>,
    pub width: u16,
    pub selected: Color,
    pub hint: Color,
}

impl View<'_> {
    pub(super) fn lines(&self) -> Vec<Line<'static>> {
        let text_width = (self.width as usize).saturating_sub(2);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(self.hint);
        let rows = |text: &str| -> Vec<Line<'static>> {
            wrap(text, text_width)
                .into_iter()
                .map(|row| Line::from(vec![Span::raw(" "), Span::raw(row)]))
                .collect()
        };
        let mut lines = Vec::new();
        if let Some(result) = self.result {
            lines.push(Line::from(vec![Span::raw(" "), Span::styled("Terminal setup", bold)]));
            lines.push(plain(""));
            lines.extend(ansi_rows(result, text_width));
            lines.push(plain(""));
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled("Press ", Style::default().fg(Color::Indexed(153))),
                Span::styled("Enter", Style::default().fg(Color::Indexed(153)).add_modifier(Modifier::BOLD)),
                Span::styled(" to continue", Style::default().fg(Color::Indexed(153))),
            ]));
            return lines;
        }
        lines.push(Line::from(vec![Span::raw(" "), Span::styled("Use Claude Code's terminal setup?", bold)]));
        lines.push(plain(""));
        if self.offer.apple {
            lines.extend(rows("Recommended for your terminal:"));
            lines.extend(rows(&self.offer.recommended));
        } else {
            lines.extend(rows("This changes your terminal's settings, outside Claude Code too:"));
            for bullet in &self.offer.bullets {
                lines.push(Line::from(vec![Span::raw(" "), Span::raw("\u{25CF}"), Span::raw(format!(" {bullet}"))]));
            }
        }
        if self.offer.option_meta {
            lines.push(plain(""));
            lines.extend(rows(&format!(
                "For Option+Enter, this turns on Terminal.app's \"Use Option as Meta key\" setting. {OPTION_META_COST}"
            )));
        }
        if self.offer.apple {
            lines.push(plain(""));
            lines.extend(rows("If you say yes, restart Terminal.app for the changes to take effect."));
        }
        lines.push(plain(""));
        let selected = Style::default().fg(self.selected);
        for (index, label) in [YES_LABEL, NO_LABEL].iter().enumerate() {
            let number = Span::styled(format!("{}.", index + 1), dim);
            if index == self.choice {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("\u{276F}", selected),
                    Span::raw(" "),
                    number,
                    Span::raw(" "),
                    Span::styled((*label).to_string(), selected),
                ]));
            } else {
                lines.push(Line::from(vec![Span::raw("   "), number, Span::raw(format!(" {label}"))]));
            }
        }
        lines.push(plain(""));
        let footer = match self.notice {
            Some(key) => format!("Press {key} again to exit"),
            None => "enter to confirm \u{00B7} esc to skip".to_string(),
        };
        lines.push(Line::from(vec![Span::raw(" "), Span::styled(footer, dim)]));
        lines
    }
}

fn ansi_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut style = Style::default();
    for raw in text.split('\n') {
        let mut cells: Vec<(char, Style)> = Vec::new();
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
                let mut params = String::new();
                let mut end = None;
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        end = Some(next);
                        break;
                    }
                    params.push(next);
                }
                if end == Some('m') {
                    style = apply_sgr(style, &params);
                }
                continue;
            }
            cells.push((ch, style));
        }
        let visible: String = cells.iter().map(|(ch, _)| *ch).collect();
        let mut offset = 0;
        let rows = wrap(&visible, width);
        if rows.is_empty() {
            lines.push(plain(""));
        }
        for row in rows {
            let count = row.chars().count();
            let mut spans = vec![Span::raw(" ")];
            let mut run = String::new();
            let mut run_style = Style::default();
            for &(ch, cell) in &cells[offset..(offset + count).min(cells.len())] {
                if cell != run_style && !run.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut run), run_style));
                }
                run_style = cell;
                run.push(ch);
            }
            if !run.is_empty() {
                spans.push(Span::styled(run, run_style));
            }
            offset += count;
            lines.push(Line::from(spans));
        }
    }
    lines
}

fn apply_sgr(mut style: Style, params: &str) -> Style {
    let codes: Vec<u16> = params.split(';').filter_map(|part| part.parse().ok()).collect();
    if codes.is_empty() {
        return Style::default();
    }
    let mut index = 0;
    while index < codes.len() {
        match codes[index] {
            0 => style = Style::default(),
            1 => style = style.add_modifier(Modifier::BOLD),
            2 => style = style.add_modifier(Modifier::DIM),
            22 => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            39 => style = style.fg(Color::Reset),
            30..=37 => style = style.fg(Color::Indexed((codes[index] - 30) as u8)),
            90..=97 => style = style.fg(Color::Indexed((codes[index] - 90 + 8) as u8)),
            38 if codes.get(index + 1) == Some(&5) => {
                if let Some(&n) = codes.get(index + 2) {
                    style = style.fg(Color::Indexed(n as u8));
                }
                index += 2;
            }
            38 if codes.get(index + 1) == Some(&2) => {
                if let (Some(&r), Some(&g), Some(&b)) = (codes.get(index + 2), codes.get(index + 3), codes.get(index + 4)) {
                    style = style.fg(Color::Rgb(r as u8, g as u8, b as u8));
                }
                index += 4;
            }
            _ => {}
        }
        index += 1;
    }
    style
}
