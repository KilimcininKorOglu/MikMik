use std::collections::BTreeMap;

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::cmd_panels::{frame, hint_rows};
use super::help_commands::Search;
use super::markdown::Theme;
use super::misc_panels::wrap;
use super::option_list::{self, Item, Row, Scroll};
use super::update_summary::{classify, coerce, counts, sections, Kind};
use super::hit;

const URL: &str = "https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md";

struct Release {
    name: String,
    entries: Vec<(Kind, String)>,
}

#[derive(Default)]
struct Position {
    cursor: usize,
    scroll: Scroll,
}

pub(super) struct Changelog {
    releases: Vec<Release>,
    versions: Vec<Row>,
    incomplete: bool,
    index: Position,
    search: Search,
    editing: bool,
    detail: bool,
    hits: Vec<(usize, usize)>,
    result: Position,
}

impl Changelog {
    pub(super) fn open(previous: Option<&str>) -> Self {
        let path = crate::config::config_dir().join("cache/changelog.md");
        let cached = std::fs::read_to_string(path).unwrap_or_default();
        Self::new(&cached, crate::bundled_assets::CHANGELOG_MD.text(), previous)
    }

    fn new(cache: &str, bundled: &str, previous: Option<&str>) -> Self {
        let mut notes: BTreeMap<_, _> = sections(cache).into_iter().collect();
        let mut incomplete = false;
        for (version, changes) in sections(bundled) {
            if let std::collections::btree_map::Entry::Vacant(slot) = notes.entry(version) {
                incomplete = true;
                slot.insert(changes);
            }
        }
        let mut marker = previous.and_then(coerce);
        let mut versions = Vec::with_capacity(notes.len() + 1);
        let mut releases = Vec::with_capacity(notes.len());
        for (version, changes) in notes.into_iter().rev() {
            if let Some(last) = marker.filter(|last| version <= *last) {
                if !releases.is_empty() {
                    let (a, b, c) = last;
                    versions.push(Row::Heading(vec![Span::raw(format!("──── You updated from {a}.{b}.{c} "))]));
                }
                marker = None;
            }
            let (major, minor, patch) = version;
            let name = format!("{major}.{minor}.{patch}");
            let entries: Vec<_> = changes.into_iter().map(|mut text| {
                let kind = classify(&text);
                text.retain(|ch| ch != '`' && !ch.is_control());
                (kind, text)
            }).collect();
            let meta = counts(entries.iter().map(|(kind, _)| *kind));
            versions.push(Row::Item(Item { label: name.clone(), meta, ..Item::default() }));
            releases.push(Release { name, entries });
        }
        Self { releases, versions, incomplete, index: Position::default(), search: Search::default(), editing: false,
            detail: false, hits: Vec::new(), result: Position::default() }
    }

    fn filter(&mut self) {
        self.hits.clear();
        self.result = Position::default();
        let needle = self.search.query.to_lowercase();
        if needle.is_empty() { return; }
        for (version, release) in self.releases.iter().enumerate() {
            for (index, (_, text)) in release.entries.iter().enumerate() {
                if text.to_lowercase().contains(&needle) {
                    self.hits.push((version, index));
                }
            }
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.detail { return; }
        self.editing = true;
        self.search.insert(text.lines().next().unwrap_or_default());
        self.filter();
    }

    pub(super) fn close_on_key(&mut self, key: KeyEvent) -> bool {
        let searching = !self.search.query.is_empty();
        let (position, count) = if self.detail || searching {
            (&mut self.result, self.hits.len())
        } else {
            (&mut self.index, self.releases.len())
        };
        match key.code {
            KeyCode::Esc if self.detail => {
                self.detail = false;
                self.hits.clear();
            }
            KeyCode::Esc if searching => {
                self.search = Search::default();
                self.hits.clear();
            }
            KeyCode::Esc if self.editing => self.editing = false,
            KeyCode::Esc => return true,
            KeyCode::Enter | KeyCode::Down if self.editing => self.editing = false,
            KeyCode::Up if position.cursor == 0 && !self.detail => self.editing = true,
            KeyCode::Up => position.cursor = position.cursor.saturating_sub(1),
            KeyCode::Down if count > 0 => position.cursor = (position.cursor + 1) % count,
            KeyCode::Home if !self.editing => position.cursor = 0,
            KeyCode::End if !self.editing => position.cursor = count.saturating_sub(1),
            KeyCode::PageUp | KeyCode::PageDown => {
                if let Some(bar) = position.scroll.bar() {
                    let step = bar.visible.max(1);
                    position.cursor = if key.code == KeyCode::PageUp { position.cursor.saturating_sub(step) }
                        else { (position.cursor + step).min(count.saturating_sub(1)) };
                }
            }
            KeyCode::Enter if !self.detail && !searching && count > 0 => {
                self.detail = true;
                self.result = Position::default();
                let version = self.index.cursor;
                let entries = &self.releases[version].entries;
                for group in [Kind::Feature, Kind::Other, Kind::BugFix] {
                    self.hits.extend(entries.iter().enumerate().filter_map(|(index, (kind, _))| {
                        let category = if *kind == Kind::BugFixRollup { Kind::BugFix } else { *kind };
                        (category == group).then_some((version, index))
                    }));
                }
            }
            KeyCode::Char('/') if !self.editing && !self.detail => self.editing = true,
            _ if !self.detail => {
                if self.search.edit(&key) {
                    self.editing = true;
                    self.filter();
                }
            }
            _ => {}
        }
        false
    }

    pub(super) fn lines(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = frame(width, "Changelog", None, theme);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let searching = !self.search.query.is_empty();
        if self.detail {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(self.releases[self.index.cursor].name.clone(), dim)]));
        } else {
            out.push(self.search.line(self.editing, theme));
        }
        out.push(Line::default());
        let hint = if self.detail { "↑/↓ to navigate · esc to go back" }
            else if searching && self.hits.is_empty() { "esc to clear" }
            else if searching && self.editing { "↓ to navigate · esc to clear" }
            else if searching { "↑/↓ to navigate · esc to clear" }
            else if self.editing { "↓ to navigate · esc to go back" }
            else { "↑/↓ to navigate · enter to view · esc to close" };
        let mut footer = vec![Line::default()];
        if !self.detail && self.incomplete {
            let mut notice = hint_rows("Some versions may be missing. See", width, theme);
            let style = crate::ansi::register_link(URL).map_or(dim, |id| dim.patch(crate::ansi::link_style(id)));
            if let Some(last) = notice.last_mut().filter(|line| line.width() + 1 + URL.len() <= width.saturating_sub(4)) {
                last.push_span(Span::styled(" ", dim));
                last.push_span(Span::styled(URL, style));
            } else {
                for row in wrap(URL, width.saturating_sub(6)) {
                    notice.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
                }
            }
            footer.extend(notice);
            footer.push(Line::default());
        }
        footer.extend(hint_rows(hint, width, theme));
        let available = height.saturating_sub(out.len() + footer.len()).max(1);
        if self.detail || searching {
            if self.hits.is_empty() {
                out.push(Line::from(Span::styled("  No changes match", dim)));
            } else {
                let start = out.len();
                self.changes(&mut out, width, available, theme);
                if self.detail {
                    let list_height = self.versions.len().min(available.saturating_sub(3 * usize::from(self.incomplete)));
                    out.resize_with(out.len().max(start + list_height), Line::default);
                }
            }
        } else {
            let content = width.saturating_sub(4);
            let mut rows = option_list::render(&self.versions, self.index.cursor, self.editing, available, content, theme, accent, &self.index.scroll);
            for line in &mut rows {
                if let Some(span) = line.spans.iter_mut().find(|span| span.content.starts_with("──── You updated")) {
                    span.style = span.style.patch(dim);
                    let n = content.saturating_sub(4 + span.content.width());
                    span.content.to_mut().push_str(&"─".repeat(n));
                }
            }
            out.extend(rows.into_iter().map(|row| option_list::indent("  ", row)));
        }
        out.extend(footer);
        out
    }

    fn changes(&self, out: &mut Vec<Line<'static>>, width: usize, available: usize, theme: &Theme) {
        let dim = theme.dim_style();
        let cursor = self.result.cursor;
        let scroll = &self.result.scroll;
        let mut lines = Vec::new();
        let mut starts = Vec::with_capacity(self.hits.len());
        let mut headings = std::collections::HashSet::new();
        let mut boundaries = std::collections::HashSet::new();
        let mut last = None;
        for (index, &(version, entry)) in self.hits.iter().enumerate() {
            let release = &self.releases[version];
            let (kind, text) = &release.entries[entry];
            let heading = if self.detail {
                match kind { Kind::Feature => "Features", Kind::BugFix | Kind::BugFixRollup => "Fixes", Kind::Other => "Other changes" }
            } else { &release.name };
            if last != Some(heading) {
                if last.is_some() { headings.insert(lines.len()); lines.push(Line::default()); }
                headings.insert(lines.len());
                boundaries.insert(lines.len());
                let style = Style::default().add_modifier(Modifier::BOLD);
                lines.push(Line::from(vec![Span::raw("    "), Span::styled(heading.to_string(), style)]));
                last = Some(heading);
            }
            starts.push(lines.len());
            boundaries.insert(lines.len());
            for (row, chunk) in wrap(text, width.saturating_sub(10)).into_iter().enumerate() {
                let mut line = if row > 0 { Line::from(vec![Span::raw("      "), Span::raw(chunk)]) } else {
                    let focus = if self.editing { dim } else { Style::default().fg(theme.suggestion) };
                    let marker = if index == cursor { Span::styled("❯", focus) } else { Span::raw(" ") };
                    Line::from(vec![Span::raw("  "), marker, Span::raw(" ● "), Span::raw(chunk)])
                };
                hit::tag_line(&mut line, &hit::Target::list_option("changelog", scroll, index, Vec::new()));
                lines.push(line);
            }
        }
        let layout = option_list::Lines::new(lines.len(), available.saturating_sub(2).max(1), 1, headings, boundaries);
        let page = scroll.frame(layout, starts, cursor, None, false);
        let more = |down, n| {
            let arrow = if down { '↓' } else { '↑' };
            let mark = hit::mark(hit::Target::list_button(scroll, option_list::Cmd::Edge(down)));
            Line::from(vec![Span::styled("    ", mark), Span::styled(format!("{arrow} {n} more"), dim.patch(mark))])
        };
        if page.above > 0 { out.push(more(false, page.above)); }
        out.extend(lines.into_iter().take(page.end).skip(page.start));
        out.resize_with(out.len() + page.spare, Line::default);
        if page.below > 0 { out.push(more(true, page.below)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn incomplete_changelog_keeps_the_link_inline_when_it_fits() {
        let panel = Changelog::new("", "## 2.1.345\n- Added one\n", None);
        let rows = |width| panel.lines(width, 30, &Theme::default()).into_iter()
            .map(|line| line.to_string()).find(|line| line.contains(URL)).unwrap();
        assert!(rows(120).contains("See https://"));
        assert_eq!(rows(80).trim(), URL);
    }
    #[test]
    fn details_group_entries_but_search_keeps_release_order_and_returns_to_the_list() {
        let cached = "## 2.1.346\n- Fixed first\n- Improved second\n- Added third\n- Fixed fourth\n";
        let mut panel = Changelog::new(cached, "## 2.1.345\n- Fixed fifth\n", Some("2.1.345"));
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let view = |panel: &Changelog| panel.lines(90, 30, &Theme::default()).iter().map(Line::to_string).collect::<Vec<_>>().join("\n");
        assert!(view(&panel).contains("You updated from 2.1.345"));
        panel.close_on_key(key(KeyCode::Enter));
        let details = view(&panel);
        assert!(details.contains("Features\n  ❯ ● Added third\n\n    Other changes\n    ● Improved second\n\n    Fixes\n    ● Fixed first\n    ● Fixed fourth"), "{details}");
        panel.close_on_key(key(KeyCode::Esc));
        panel.paste("fixed");
        assert!(view(&panel).contains("2.1.346\n  ❯ ● Fixed first\n    ● Fixed fourth\n\n    2.1.345\n    ● Fixed fifth"));
        panel.close_on_key(key(KeyCode::Down));
        assert!(!panel.close_on_key(key(KeyCode::Esc)));
        assert!(view(&panel).contains("enter to view"));
        assert!(panel.close_on_key(key(KeyCode::Esc)));
    }
}
