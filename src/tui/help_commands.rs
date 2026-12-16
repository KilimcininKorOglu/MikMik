use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::option_list::{self, Item, Row};
use super::App;

#[derive(Default)]
pub(super) struct Search {
    pub(super) query: String,
    cursor: usize,
    browsing: bool,
    header: bool,
}

impl Search {
    pub(super) fn owns_esc(&self) -> bool {
        !self.browsing && !self.header && !self.query.is_empty()
    }

    pub(super) fn header_focused(&self) -> bool {
        self.header
    }

    fn set(&mut self, chars: &[char], cursor: usize) {
        self.query = chars.iter().collect();
        self.cursor = cursor.min(chars.len());
    }

    pub(super) fn insert(&mut self, text: &str) {
        let at = self.query.char_indices().nth(self.cursor).map_or(self.query.len(), |(at, _)| at);
        self.query.insert_str(at, text);
        self.cursor += text.chars().count();
    }

    pub(super) fn edit(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut chars: Vec<char> = self.query.chars().collect();
        let at = self.cursor.min(chars.len());
        let word_start = |chars: &[char]| {
            let mut start = at;
            while start > 0 && chars[start - 1].is_whitespace() {
                start -= 1;
            }
            while start > 0 && !chars[start - 1].is_whitespace() {
                start -= 1;
            }
            start
        };
        let word_end = |chars: &[char]| {
            let mut end = at;
            while end < chars.len() && chars[end].is_whitespace() {
                end += 1;
            }
            while end < chars.len() && !chars[end].is_whitespace() {
                end += 1;
            }
            end
        };
        let cut = |search: &mut Search, chars: &mut Vec<char>, start: usize, end: usize| {
            chars.drain(start..end);
            search.set(chars, start);
            start != end
        };
        match key.code {
            KeyCode::Backspace if ctrl || alt => {
                let start = word_start(&chars);
                cut(self, &mut chars, start, at)
            }
            KeyCode::Backspace | KeyCode::Char('h') if (key.code == KeyCode::Backspace || ctrl) && at > 0 => {
                cut(self, &mut chars, at - 1, at)
            }
            KeyCode::Delete | KeyCode::Char('d') if (key.code == KeyCode::Delete || ctrl) && at < chars.len() => {
                cut(self, &mut chars, at, at + 1)
            }
            KeyCode::Char('k') if ctrl => {
                let end = chars.len();
                cut(self, &mut chars, at, end)
            }
            KeyCode::Char('u') if ctrl => cut(self, &mut chars, 0, at),
            KeyCode::Char('w') if ctrl => {
                let start = word_start(&chars);
                cut(self, &mut chars, start, at)
            }
            KeyCode::Char('d') if alt => {
                let end = word_end(&chars);
                cut(self, &mut chars, at, end)
            }
            KeyCode::Left if ctrl || alt => {
                self.cursor = word_start(&chars);
                false
            }
            KeyCode::Right if ctrl || alt => {
                self.cursor = word_end(&chars);
                false
            }
            KeyCode::Char('b') if alt => {
                self.cursor = word_start(&chars);
                false
            }
            KeyCode::Char('f') if alt => {
                self.cursor = word_end(&chars);
                false
            }
            KeyCode::Left | KeyCode::Char('b') if key.code == KeyCode::Left || ctrl => {
                self.cursor = at.saturating_sub(1);
                false
            }
            KeyCode::Right | KeyCode::Char('f') if key.code == KeyCode::Right || ctrl => {
                self.cursor = (at + 1).min(chars.len());
                false
            }
            KeyCode::Home | KeyCode::Char('a') if key.code == KeyCode::Home || ctrl => {
                self.cursor = 0;
                false
            }
            KeyCode::End | KeyCode::Char('e') if key.code == KeyCode::End || ctrl => {
                self.cursor = chars.len();
                false
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                chars.insert(at, ch);
                self.set(&chars, at + 1);
                true
            }
            _ => false,
        }
    }

    pub(super) fn line(&self, focused: bool, theme: &super::markdown::Theme) -> Line<'static> {
        const PLACEHOLDER: &str = "type to search";
        let dim = theme.dim_style();
        let inverse = Style::default().add_modifier(Modifier::REVERSED);
        let mut spans = vec![Span::raw("  ")];
        if !focused {
            let text = if self.query.is_empty() { PLACEHOLDER } else { self.query.as_str() };
            spans.push(Span::styled(format!("\u{2315} {text}"), dim));
            return Line::from(spans);
        }
        spans.push(Span::styled("\u{2315}", Style::default().fg(theme.suggestion)));
        spans.push(Span::raw(" "));
        if self.query.is_empty() {
            spans.push(Span::styled("t", inverse));
            spans.push(Span::styled(&PLACEHOLDER[1..], dim));
            return Line::from(spans);
        }
        let chars: Vec<char> = self.query.chars().collect();
        let at = self.cursor.min(chars.len());
        spans.push(Span::raw(chars[..at].iter().collect::<String>()));
        spans.push(Span::styled(chars.get(at).map_or(" ".to_string(), char::to_string), inverse));
        if at + 1 < chars.len() {
            spans.push(Span::raw(chars[at + 1..].iter().collect::<String>()));
        }
        Line::from(spans)
    }
}

impl App {
    fn help_entries(&self) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = if self.help_tab == 1 {
            let model = crate::prompt::model_display_name(&self.model);
            let gates = crate::commands::ListingGates::default();
            let skill_settings = crate::config::skills_settings_shared(&self.cwd);
            let agent_view_off = super::background::agent_view_disabled();
            let attached = self.remote_attached();
            let environment = crate::command_availability::Environment::current(&self.cwd, self.rt.bare, self.rt.api.has_auth(), self.rt.api.auth_source());
            crate::commands::SLASH_COMMANDS
                .iter()
                .filter(|cmd| self.menu_lists(cmd, &gates, &skill_settings, agent_view_off))
                .chain(crate::commands::open_gated_commands().filter(|cmd| !attached || super::remote_view::menu_allows(cmd.name, false)))
                .filter(|cmd| environment.reason(cmd.name.trim_start_matches('/')).is_none())
                .map(|cmd| {
                    let name = if cmd.name == "/changelog" { "/release-notes" } else { cmd.name };
                    (name.to_string(), crate::commands::slash_description(cmd, &model))
                })
                .collect()
        } else {
            self.custom_commands.iter().map(|cmd| (cmd.name.clone(), cmd.description.clone())).collect()
        };
        entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.0.cmp(&b.0)));
        entries
    }

    fn help_matches(&self) -> Vec<(String, String)> {
        let needle = self.help_search.query.to_lowercase();
        let mut entries = self.help_entries();
        entries.retain(|(label, _)| label.to_lowercase().contains(&needle));
        entries
    }

    fn help_searchable(&self) -> bool {
        matches!(self.help_tab, 1 | 2) && !crate::terminal_setup::screen_reader() && !self.help_entries().is_empty()
    }

    pub(super) fn help_header_held(&self) -> bool {
        self.help_search.header || !self.help_searchable()
    }

    pub(super) fn help_header_navigates(&self) -> bool {
        self.help_search.header && self.help_searchable()
    }

    pub(super) fn help_content_focused(&self) -> bool {
        !self.help_search.header && self.help_searchable()
    }

    pub(super) fn reset_help_search(&mut self, header: bool) {
        self.help_search = Search { header, ..Search::default() };
        self.help_search.header = header || !self.help_searchable();
        self.help_sel = 0;
    }

    pub(super) fn help_search_key(&mut self, key: &KeyEvent) -> bool {
        if !self.help_searchable() {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let search = &mut self.help_search;
        if search.header {
            if key.code == KeyCode::Down {
                search.header = false;
                return true;
            }
            return false;
        }
        let matches = self.help_matches().len();
        let search = &mut self.help_search;
        if !search.browsing {
            let next = key.code == KeyCode::Char('n') && ctrl;
            match key.code {
                KeyCode::Up if !ctrl => {
                    search.header = true;
                    return true;
                }
                KeyCode::Enter | KeyCode::Down if matches == 0 => return true,
                _ if next && matches == 0 => return true,
                KeyCode::Enter | KeyCode::Down => {
                    search.browsing = true;
                    return true;
                }
                _ if next => {
                    search.browsing = true;
                    return true;
                }
                KeyCode::Esc if search.query.is_empty() => return false,
                KeyCode::Esc => {
                    search.set(&[], 0);
                    self.help_sel = 0;
                    return true;
                }
                // With no query the arrows still move between tabs.
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab if search.query.is_empty() => {
                    return false;
                }
                KeyCode::Tab | KeyCode::BackTab => return false,
                KeyCode::Char('c') if ctrl => return false,
                KeyCode::Char('d') if ctrl && search.query.is_empty() => {
                    search.browsing = true;
                    return true;
                }
                _ => {}
            }
            if search.edit(key) {
                self.help_sel = 0;
            }
            return true;
        }
        match key.code {
            KeyCode::Up if self.help_sel == 0 => self.help_search.browsing = false,
            KeyCode::Up => self.help_sel -= 1,
            KeyCode::Down if matches > 0 => self.help_sel = (self.help_sel + 1) % matches,
            KeyCode::Char('/') if !ctrl => self.help_search.browsing = false,
            _ => return false,
        }
        true
    }

    pub(super) fn help_command_lines(&self, lines: &mut Vec<Line<'static>>, height: usize, width: usize, chrome: usize) {
        let dim = self.theme.dim_style();
        let entries = self.help_entries();
        let custom = self.help_tab == 2;
        if entries.is_empty() && custom {
            lines.push(Line::from(vec![Span::raw("  "), Span::styled("No custom commands yet", dim)]));
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("Add a command as a SKILL.md file in .claude/skills/<name>/", dim),
            ]));
            return;
        }
        if super::panel::screen_reader_mode() {
            let title = if custom { "Browse custom commands" } else { "Browse default commands" };
            lines.push(Line::from(title));
            for (index, (label, description)) in entries.iter().enumerate() {
                let text = format!("{}. {label} \u{2014} {description}", index + 1);
                for row in super::panel::wrap_under(&text, width) {
                    lines.push(Line::from(row));
                }
            }
            return;
        }
        let search = &self.help_search;
        lines.push(search.line(!search.browsing && !search.header, &self.theme));
        lines.push(Line::default());
        let matches = self.help_matches();
        if matches.is_empty() {
            let text = format!("No commands match \"{}\"", search.query);
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
            return;
        }
        let rows: Vec<Row> = matches
            .into_iter()
            .map(|(label, description)| Row::Item(Item { label, meta: vec![description], ..Item::default() }))
            .collect();
        let visible = height.saturating_sub(lines.len() + chrome).max(1);
        let accent = Style::default().fg(self.theme.suggestion);
        for mut line in option_list::render(&rows, self.help_sel, false, visible, width.saturating_sub(4), &self.theme, accent, &self.help_scroll) {
            if !search.browsing || search.header {
                if let Some(span) = line.spans.first_mut().filter(|span| span.content == "\u{276f}") {
                    span.style = dim;
                }
                for span in &mut line.spans {
                    if span.style.fg == accent.fg {
                        span.style.fg = None;
                    }
                }
            }
            lines.push(option_list::indent("  ", line));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_field_edits_like_a_prompt_line() {
        let mut search = Search::default();
        for ch in "add dir".chars() {
            assert!(search.edit(&key(KeyCode::Char(ch))));
        }
        assert_eq!((search.query.as_str(), search.cursor), ("add dir", 7));
        search.edit(&KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(search.query, "add ");
        search.edit(&key(KeyCode::Home));
        search.edit(&key(KeyCode::Char('/')));
        assert_eq!((search.query.as_str(), search.cursor), ("/add ", 1));
        search.edit(&KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(search.query, "/");
        assert!(search.owns_esc());
        search.browsing = true;
        assert!(!search.owns_esc());
    }

    #[test]
    fn a_focused_empty_field_shows_the_placeholder_behind_an_inverse_caret() {
        let theme = super::super::markdown::Theme::for_name("dark");
        let search = Search::default();
        let line = search.line(true, &theme);
        let text: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "  \u{2315} type to search");
        assert_eq!(line.spans[3].content, "t");
        assert!(line.spans[3].style.add_modifier.contains(Modifier::REVERSED));
        let idle: String = search.line(false, &theme).spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(idle, "  \u{2315} type to search");
    }
}
