use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{Body, DialogState, Effect, Theme};
use crate::tui::{editor_hint, home_tilde_path, markdown, panel, truncate_path};

#[derive(Debug, Clone, Default)]
pub(super) struct Review {
    pub path: Option<PathBuf>,
    pub edit_requested: bool,
    pub edited: bool,
    top: Cell<usize>,
    page: Cell<usize>,
    preview: RefCell<Preview>,
}

#[derive(Debug, Clone, Default)]
struct Preview {
    width: usize,
    spacious: bool,
    fullscreen: bool,
    lines: Vec<Line<'static>>,
}

impl Review {
    pub fn scroll(&self, key: KeyEvent) -> bool {
        let step = (self.page.get() / 2).max(1);
        let top = self.top.get();
        self.top.set(match key.code {
            KeyCode::PageDown => top.saturating_add(step),
            KeyCode::PageUp => top.saturating_sub(step),
            _ => return false,
        });
        true
    }

    fn footer(&self, width: usize) -> String {
        let editor = editor_hint().map(|hint| format!("{hint} · ")).unwrap_or_default();
        let cancel = "esc to cancel";
        let margins = if crate::tui::hit::fullscreen() { 6 } else { 2 };
        let room = width.saturating_sub(margins + 3 + bun_width::width(&editor) + cancel.len());
        if let Some(path) = self.path.as_ref().filter(|_| room > 0) {
            let path = truncate_path(&home_tilde_path(&path.to_string_lossy()), room);
            format!("{editor}{path} · {cancel}")
        } else if bun_width::width(&editor) + cancel.len() + 6 <= width {
            format!("{editor}{cancel}")
        } else {
            cancel.into()
        }
    }

    pub fn lines(&self, state: &DialogState, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let title = if panel::screen_reader_mode() {
            format!("Permission Required: {}", state.dialog.title)
        } else {
            state.dialog.title.clone()
        };
        let fullscreen = crate::tui::hit::fullscreen();
        let pad = if fullscreen { "   " } else { " " };
        let inner = width.saturating_sub(pad.len() * 2);
        let title = Line::from(vec![Span::raw(pad), Span::styled(title, accent.add_modifier(Modifier::BOLD))]);
        let edge = if fullscreen { "▔" } else { "─" };
        let mut out = vec![Line::from(Span::styled(edge.repeat(width), accent))];
        let Body::Text { text, .. } = &state.dialog.body else {
            out.push(title);
            if let Body::Lead(text) = &state.dialog.body {
                out.push(Line::default());
                super::push_wrapped(&mut out, &[(text.clone(), Style::default())], inner, pad, pad);
            }
            out.push(Line::default());
            state.push_choices(&mut out, width, pad, theme, true);
            out.push(Line::default());
            out.push(Line::from(Span::styled(format!("{pad}enter to confirm · esc to cancel"), dim)));
            return out;
        };
        let spacious = rows >= 28;
        let margin = if fullscreen { "  " } else { "" };
        let rule = |glyph: &str, style| Line::from(vec![Span::raw(margin), Span::styled(glyph.repeat(width.saturating_sub(margin.len() * 2)), style)]);
        let mut controls = vec![rule("─", accent)];
        super::push_wrapped(&mut controls, &super::segments(&state.dialog.question, Style::default(), dim), inner, pad, pad);
        if spacious {
            controls.push(Line::default());
        }
        state.push_choices(&mut controls, width, pad, theme, true);
        controls.push(Line::default());
        controls.push(Line::from(vec![Span::raw(pad), Span::styled(self.footer(width), dim)]));

        let mut preview = self.preview.borrow_mut();
        if preview.width != width || preview.spacious != spacious || preview.fullscreen != fullscreen {
            let mut lines = vec![title];
            if let Some(subtitle) = state.dialog.subtitle.as_ref().filter(|_| spacious) {
                lines.push(Line::from(vec![Span::raw(pad), Span::styled(subtitle.clone(), dim)]));
                lines.push(Line::default());
            }
            let border = rule("╌", Style::default().fg(theme.subtle));
            lines.push(border.clone());
            for (line, _) in markdown::render(text, theme, true) {
                let runs: Vec<_> = line.spans.into_iter().map(|span| (span.content.into_owned(), line.style.patch(span.style))).collect();
                super::push_wrapped(&mut lines, &runs, inner, pad, pad);
            }
            lines.push(border);
            *preview = Preview { width, spacious, fullscreen, lines };
        }
        let page = rows.saturating_sub(3 + controls.len());
        self.page.set(page);
        let top = self.top.get().min(preview.lines.len().saturating_sub(page));
        self.top.set(top);
        out.extend(preview.lines.iter().skip(top).take(page).cloned());
        if fullscreen {
            out.resize_with(page + 1, Line::default);
        } else {
            out.push(Line::default());
        }
        for (index, arrow, visible) in [(1, "↑", top > 0), (page, "↓", top + page < preview.lines.len())] {
            if visible && page > 0 {
                let line = &mut out[index];
                let padding = width.saturating_sub(line.width() + 1);
                line.spans.push(Span::raw(" ".repeat(padding)));
                line.spans.push(Span::styled(arrow, dim));
            }
        }
        out.extend(controls);
        out
    }
}

impl DialogState {
    pub(in crate::tui) fn review_plan(&mut self, path: Option<PathBuf>) {
        self.review = Some(Box::new(Review { path, ..Review::default() }));
    }

    pub(super) fn edit_plan(&mut self, edited: &str) {
        let (Some(review), Body::Text { text, .. }) = (&mut self.review, &mut self.dialog.body) else { return };
        if text == edited {
            return;
        }
        edited.clone_into(text);
        review.edited = true;
        review.preview.get_mut().width = 0;
        for choice in &mut self.dialog.choices {
            if let Effect::ClearContext { plan, .. } = &mut choice.effect {
                edited.clone_into(plan);
            }
        }
    }
}
