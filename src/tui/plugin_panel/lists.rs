use bun_width::StringWidth;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::markdown::Theme;
use crate::tui::option_list::truncate;

pub(super) fn visible_rows(height: usize, above: usize, fullscreen: bool) -> usize {
    let room = height.saturating_sub(above + 5);
    let cap = if fullscreen { usize::MAX } else { 14 };
    room.clamp(3, cap.max(3))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Move,
    Switch,
    Toggle,
    Letter,
    Enter,
    Escape,
}

pub(super) fn hint_line(mut hints: Vec<(Kind, String)>, width: usize) -> String {
    hints.retain(|(_, text)| !text.is_empty());
    hints.sort_by_key(|(kind, _)| *kind);
    let join = |hints: &[(Kind, String)]| hints.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join(" \u{b7} ");
    let mut text = join(&hints);
    for (kind, verb) in [(Kind::Move, "to navigate"), (Kind::Switch, "to switch"), (Kind::Enter, "to select")] {
        if text.width() <= width {
            break;
        }
        if let Some(at) = hints.iter().position(|(entry, text)| *entry == kind && text.ends_with(verb)) {
            hints.remove(at);
            text = join(&hints);
        }
    }
    text
}

pub(super) fn navigate(up: bool, down: bool) -> String {
    match (up, down) {
        (true, true) => "\u{2191}/\u{2193} to navigate".into(),
        (true, false) => "\u{2191} to navigate".into(),
        (false, true) => "\u{2193} to navigate".into(),
        (false, false) => String::new(),
    }
}

pub(super) fn search_line(query: &str, cursor: usize, focused: bool, placeholder: &str, theme: &Theme) -> Line<'static> {
    let dim = theme.dim_style();
    let reversed = Style::default().add_modifier(Modifier::REVERSED);
    let mut spans = vec![Span::raw("  "), Span::styled("\u{2315} ", dim)];
    let chars: Vec<char> = query.chars().collect();
    if !focused {
        if chars.is_empty() {
            spans.push(Span::styled(placeholder.to_string(), dim));
        } else {
            spans.push(Span::raw(query.to_string()));
        }
    } else if chars.is_empty() {
        let mut rest = placeholder.chars();
        let first = rest.next().map(String::from).unwrap_or_else(|| " ".into());
        spans.push(Span::styled(first, reversed.patch(dim)));
        spans.push(Span::styled(rest.collect::<String>(), dim));
    } else {
        let at = cursor.min(chars.len());
        spans.push(Span::raw(chars[..at].iter().collect::<String>()));
        spans.push(Span::styled(chars.get(at).map_or(" ".to_string(), char::to_string), reversed));
        if at + 1 < chars.len() {
            spans.push(Span::raw(chars[at + 1..].iter().collect::<String>()));
        }
    }
    Line::from(spans)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Success,
    Suggestion,
    Inactive,
    Warning,
    Error,
    Plain,
}

impl Tone {
    fn style(self, theme: &Theme) -> Style {
        match self {
            Tone::Success => Style::default().fg(theme.success),
            Tone::Suggestion => Style::default().fg(theme.suggestion),
            Tone::Inactive => theme.dim_style(),
            Tone::Warning => Style::default().fg(theme.warning),
            Tone::Error => Style::default().fg(theme.error),
            Tone::Plain => Style::default(),
        }
    }
}

pub(super) struct Item {
    pub glyph: &'static str,
    pub tone: Tone,
    pub name: String,
    pub status: Option<String>,
    pub details: Vec<String>,
    pub kind: &'static str,
    pub child: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Columns {
    pub name: usize,
    pub summary: Option<usize>,
}

const SUMMARY_MAX: usize = 35;

pub(super) fn name_width(widths: impl Iterator<Item = usize>, columns: usize) -> usize {
    let widest = widths.max().unwrap_or(0);
    widest.min(44).min(12usize.max(columns.saturating_sub(36)))
}

pub(super) fn summary_width<'a>(summaries: impl Iterator<Item = &'a str>, status: usize, room: usize) -> usize {
    let widest = summaries.map(StringWidth::width).max().unwrap_or(0);
    widest.min(SUMMARY_MAX).min(room.saturating_sub(12 + status.max("off \u{b7} on by default".width())))
}

pub(super) fn item_line(item: &Item, summary: Option<&str>, focused: bool, columns: Columns, width: usize, theme: &Theme) -> Line<'static> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    let name_style = if focused { accent } else { Style::default() };
    let mut spans: Vec<Span<'static>> = vec![
        Span::raw("  "),
        if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
        Span::raw(" "),
        Span::styled(item.glyph, item.tone.style(theme)),
        Span::raw(" "),
    ];
    let lead = if item.child { "\u{2514} " } else { "" };
    if item.child {
        spans.push(Span::styled(lead, if focused { Style::default() } else { dim }));
    }
    let name = truncate(&item.name, columns.name.saturating_sub(lead.width()));
    let pad = columns.name.saturating_sub(name.width() + lead.width());
    spans.push(Span::styled(name, name_style));
    spans.push(Span::raw(" ".repeat(pad)));
    let mut tail: Vec<Span<'static>> = Vec::new();
    if let Some(status) = &item.status {
        tail.push(Span::raw(status.clone()));
    }
    for detail in &item.details {
        let sep = if tail.is_empty() { "" } else { " \u{b7} " };
        tail.push(Span::styled(format!("{sep}{detail}"), if focused { Style::default() } else { dim }));
    }
    match (columns.summary, summary) {
        (Some(column), Some(summary)) => {
            spans.push(Span::raw("  "));
            let field = if tail.is_empty() { SUMMARY_MAX } else { column };
            let text = truncate(summary, field);
            let pad = if tail.is_empty() { 0 } else { field.saturating_sub(text.width()) };
            spans.push(Span::styled(text, if focused { Style::default() } else { dim }));
            if !tail.is_empty() {
                spans.push(Span::raw(" ".repeat(pad + 2)));
            }
        }
        _ => {
            spans.push(Span::raw("  "));
            if tail.is_empty() {
                spans.push(Span::styled(item.kind, dim));
            } else {
                spans.push(Span::styled(format!("{:<6}", item.kind), dim));
                spans.push(Span::raw("  "));
            }
        }
    }
    spans.extend(tail);
    clip(spans, width)
}

pub(super) fn clip(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut used = 0;
    let mut out = Vec::new();
    for span in spans {
        let room = width.saturating_sub(used);
        if room == 0 {
            break;
        }
        let text = span.content.as_ref();
        let cells = text.width();
        if cells <= room {
            used += cells;
            out.push(span);
        } else {
            out.push(Span::styled(truncate(text, room), span.style));
            break;
        }
    }
    Line::from(out)
}

pub(super) fn more_line(up: bool, count: usize, scroll: &crate::tui::option_list::Scroll, theme: &Theme) -> Line<'static> {
    use crate::tui::hit;
    let arrow = if up { "\u{2191}" } else { "\u{2193}" };
    let mark = hit::mark(hit::Target::list_button(scroll, crate::tui::option_list::Cmd::Edge(!up)));
    Line::from(vec![Span::raw("   "), Span::styled(" ", mark), Span::styled(format!("{arrow} {count} more"), theme.dim_style().patch(mark))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_hint_line_drops_navigate_then_switch_then_select() {
        let hints = || {
            vec![
                (Kind::Escape, "Esc to close".to_string()),
                (Kind::Enter, "Enter to select".to_string()),
                (Kind::Letter, "f to favorite".to_string()),
                (Kind::Letter, "/ to search".to_string()),
                (Kind::Toggle, "Space to toggle".to_string()),
                (Kind::Switch, "\u{2190}/\u{2192} to switch".to_string()),
                (Kind::Move, navigate(true, true)),
            ]
        };
        assert_eq!(
            hint_line(hints(), 96),
            "\u{2190}/\u{2192} to switch \u{b7} Space to toggle \u{b7} f to favorite \u{b7} / to search \u{b7} Enter to select \u{b7} Esc to close"
        );
        assert_eq!(hint_line(hints(), 56), "Space to toggle \u{b7} f to favorite \u{b7} / to search \u{b7} Esc to close");
    }
}
