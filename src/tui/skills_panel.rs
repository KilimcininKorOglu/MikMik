use std::collections::BTreeMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use super::markdown::Theme;
use crate::skills::{self, SkillSource};

pub(super) const TITLE: &str = "Skills";
const NO_SKILLS: &str = "No skills yet";
pub(super) const PLUGIN_NOTE: &str = "Plugin skills are managed via /plugin";
pub(super) const OVERRIDES_SAVED: &str = "Updated";
pub(super) const NO_CHANGES: &str = "No changes";
pub(super) const DISMISSED: &str = "Skills dialog dismissed";

const SEARCH_PLACEHOLDER: &str = "Search skills\u{2026}";
const BROWSE_HINT: &str = "space to change · / to search · t to sort · esc to close";
const CLOSE_HINT: &str = "esc to close";
const TOK_FLOOR: usize = 20;

const CYCLE: [&str; 4] = ["on", "name-only", "user-invocable-only", "off"];

pub(super) struct Entry {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    pub bytes: usize,
    lock: Option<&'static str>,
}

pub(super) struct Dialog {
    entries: Vec<Entry>,
    saved: BTreeMap<String, String>,
    current: BTreeMap<String, String>,
    query: String,
    searching: bool,
    sort_by_tokens: bool,
    cursor: usize,
    scroll: super::option_list::Scroll,
    reserved: Vec<String>,
    cwd: PathBuf,
    per: usize,
}

fn state_label(state: &str) -> Option<&'static str> {
    match state {
        "name-only" => Some("name-only"),
        "user-invocable-only" => Some("user-only"),
        _ => None,
    }
}

fn source_label(source: &SkillSource) -> &'static str {
    match source {
        SkillSource::User => "user",
        SkillSource::Project => "project",
        SkillSource::Plugin => "plugin",
        SkillSource::Bundled => "built-in",
        SkillSource::Synced => "synced",
    }
}

fn source_rank(source: &SkillSource) -> u8 {
    match source {
        SkillSource::Plugin => 0,
        SkillSource::Synced => 1,
        SkillSource::Project => 2,
        SkillSource::User => 3,
        SkillSource::Bundled => 4,
    }
}

pub(super) fn bytes_per_token(model: &str) -> usize {
    let older = ["claude-3-", "claude-2", "claude-instant", "claude-sonnet-4-", "claude-opus-4-"];
    if older.iter().any(|prefix| model.starts_with(prefix)) { 4 } else { 3 }
}

fn tokens(bytes: usize, per: usize) -> usize {
    bytes.div_ceil(per.max(1)).max(1)
}

fn tokens_label(bytes: usize, per: usize) -> String {
    let count = tokens(bytes, per);
    if count < TOK_FLOOR { format!("< {TOK_FLOOR} tokens") } else { format!("~{} tokens", (count + 5) / 10 * 10) }
}

fn cycle(value: &str) -> &'static str {
    let index = CYCLE.iter().position(|state| *state == value).unwrap_or(0);
    CYCLE[(index + 1) % CYCLE.len()]
}

fn clipped(segments: Vec<(String, Style)>, limit: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for (text, style) in segments {
        if used >= limit {
            break;
        }
        let remaining = limit - used;
        let mut piece = String::new();
        for ch in text.chars() {
            piece.push(ch);
            if piece.width() > remaining {
                piece.pop();
                break;
            }
        }
        if piece.is_empty() {
            continue;
        }
        used += piece.width();
        spans.push(Span::styled(piece, style));
    }
    Line::from(spans)
}

impl Dialog {
    pub(super) fn new(cwd: &std::path::Path, model: &str) -> Dialog {
        let settings = crate::config::skills_settings_shared(cwd);
        let overrides = settings.get("skillOverrides");
        let sources = crate::config::setting_by_source("skillOverrides");
        let mut saved = BTreeMap::new();
        let mut reserved = Vec::new();
        let entries = skills::discover_all(cwd)
            .into_iter()
            .filter(|skill| skill.path.is_some())
            .map(|skill| {
                let name = skill.name;
                let held = sources.iter().rev().find_map(|(tier, map)| {
                    let label = match tier.as_str() {
                        "policySettings" => "locked by policy",
                        "flagSettings" => "locked by flag",
                        _ => return None,
                    };
                    Some((label, map.get(&name)?.as_str()?))
                });
                let mut state = held.map(|(_, state)| state)
                    .or_else(|| overrides?.get(&name)?.as_str())
                    .filter(|state| CYCLE.contains(state))
                    .unwrap_or("on");
                let lock = if let Some((label, _)) = held {
                    Some(label)
                } else if name == "__proto__" {
                    reserved.push(name.clone());
                    Some("reserved name")
                } else if skill.source == SkillSource::Plugin {
                    Some("locked by plugin")
                } else if skill.disable_model_invocation {
                    if state != "off" {
                        state = "user-invocable-only";
                    }
                    Some("locked by author")
                } else {
                    None
                };
                saved.insert(name.clone(), state.to_string());
                let bytes = skill.description.len() + skill.when_to_use.as_deref().map_or(0, str::len) + name.len();
                Entry { name, description: skill.description, source: skill.source, bytes, lock }
            })
            .collect();
        let mut dialog = Dialog {
            entries,
            current: saved.clone(),
            saved,
            query: String::new(),
            searching: false,
            sort_by_tokens: false,
            cursor: 0,
            scroll: super::option_list::Scroll::default(),
            reserved,
            cwd: cwd.to_path_buf(),
            per: bytes_per_token(model),
        };
        dialog.sort();
        dialog
    }

    fn sort(&mut self) {
        self.entries.sort_by(|a, b| {
            let order = if self.sort_by_tokens { b.bytes.cmp(&a.bytes) } else { source_rank(&a.source).cmp(&source_rank(&b.source)) };
            order.then_with(|| a.name.cmp(&b.name))
        });
    }

    fn visible(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                query.is_empty()
                    || entry.name.to_lowercase().contains(&query)
                    || entry.description.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn state(&self, name: &str) -> &str {
        self.current.get(name).map_or("on", String::as_str)
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<String> {
        if self.searching {
            match key.code {
                KeyCode::Esc if self.query.is_empty() => self.searching = false,
                KeyCode::Esc => {
                    self.query.clear();
                    self.cursor = 0;
                }
                KeyCode::Enter | KeyCode::Down if !self.visible().is_empty() => self.searching = false,
                KeyCode::Backspace => {
                    self.query.pop();
                    self.cursor = 0;
                }
                KeyCode::Char(ch) if !key.modifiers.intersects(crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT) => {
                    self.query.push(ch);
                    self.cursor = 0;
                }
                _ => {}
            }
            return None;
        }
        let visible = self.visible();
        match key.code {
            KeyCode::Esc => return Some(self.finish()),
            KeyCode::Up if self.cursor == 0 && !self.entries.is_empty() => self.searching = true,
            KeyCode::Char('/') if !self.entries.is_empty() => self.searching = true,
            KeyCode::Char('t') => {
                self.sort_by_tokens = !self.sort_by_tokens;
                self.sort();
                self.cursor = 0;
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(visible.len().saturating_sub(1)),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(index) = visible.get(self.cursor) {
                    let entry = &self.entries[*index];
                    if entry.lock.is_none() {
                        let next = cycle(self.state(&entry.name));
                        self.current.insert(entry.name.clone(), next.to_string());
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn finish(&mut self) -> String {
        let changed = self.current.iter().filter(|(name, state)| self.saved.get(*name) != Some(state));
        let count = changed.clone().count();
        if count == 0 {
            return NO_CHANGES.to_string();
        }
        let sources = crate::config::setting_by_source("skillOverrides");
        let result = crate::config::transact_local_settings(&self.cwd, |settings| {
            for (name, state) in changed {
                let inherited = sources.iter().rev().find_map(|(source, values)| {
                    if matches!(source.as_str(), "userSettings" | "projectSettings") {
                        values.get(name)?.as_str()
                    } else {
                        None
                    }
                }).unwrap_or("on");
                let value = (state != inherited).then(|| serde_json::Value::String(state.clone()));
                crate::config::set_path_in(settings, &["skillOverrides", name], value);
            }
            Ok(())
        });
        if let Err(error) = result {
            return format!("Couldn't save skill settings: {error}");
        }
        crate::listing_watch::invalidate();
        format!("{OVERRIDES_SAVED} {count} skill{} in this project", if count == 1 { "" } else { "s" })
    }

    pub(super) fn lines(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = theme.suggestion;
        let mut out = super::misc_panels::head(width, TITLE, Color::Reset);
        let visible = self.visible();
        let total = self.entries.len();
        let shown = visible.len();
        if total == 0 {
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled(NO_SKILLS, dim)]));
            let hint = if crate::config::safe_mode() {
                "Custom skills are disabled in safe mode \u{2014} unset CLAUDE_CODE_SAFE_MODE to load them".to_string()
            } else {
                let root = crate::config::config_dir().join("skills");
                format!("Create skills in .claude/skills/ or {}{}", super::misc_panels::export::display_path(&root.to_string_lossy()), std::path::MAIN_SEPARATOR)
            };
            out.push(Line::from(vec![Span::raw("  "), Span::styled(hint, dim)]));
            out.push(Line::default());
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(CLOSE_HINT, dim),
            ]));
            return out;
        }

        let mut subtitle = if self.query.is_empty() {
            format!("{total} skill{}", if total == 1 { "" } else { "s" })
        } else {
            format!("{shown} of {total} skills")
        };
        if self.sort_by_tokens {
            subtitle.push_str(" · sorted by tokens");
        }
        out.push(Line::from(vec![Span::raw("  "), Span::styled(subtitle, dim)]));
        out.push(Line::default());
        out.push(super::panel::search_field(&self.query, self.query.len(), self.searching, SEARCH_PLACEHOLDER, theme));
        out.push(Line::default());

        let mut footer = Vec::new();
        let mut add = |text: &str| {
            footer.push(Line::default());
            for row in super::misc_panels::wrap(text, width.saturating_sub(4)) {
                footer.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
            }
        };
        if self.entries.iter().any(|entry| entry.source == SkillSource::Plugin) {
            add(PLUGIN_NOTE);
        }
        if !self.reserved.is_empty() {
            let names = self.reserved.join(" or ");
            add(&format!("Settings can't store an entry named {names}, so a skill with that name can't be changed here. Rename its folder or command file to configure it."));
        }
        if self.searching {
            let go = if shown > 0 { "↓ to navigate · " } else { "" };
            let esc = if self.query.is_empty() { "go back" } else { "clear" };
            add(&format!("{go}esc to {esc}"));
        } else if shown > 1 {
            add(&format!("↑/↓ to navigate · {BROWSE_HINT}"));
        } else {
            add(BROWSE_HINT);
        }
        if shown == 0 {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("No skills match \"{}\"", self.query), dim)]));
            out.extend(footer);
            return out;
        }
        let room = height.saturating_sub(out.len() + footer.len()).max(1);
        let overflow = shown > room;
        let span = if overflow { room.saturating_sub(2).max(1) } else { room };
        let inside = overflow && span + 2 == room;
        let scroll = &self.scroll;
        let frame = scroll.frame(
            super::option_list::Lines::rows(shown, span, usize::from(inside)),
            (0..shown).collect(),
            self.cursor,
            inside.then_some(room),
            inside,
        );
        let bar = scroll.bar().filter(|_| super::hit::tracking());
        let full = width.saturating_sub(4);
        let limit = if bar.is_some() { full.saturating_sub(2) } else { full };

        let more = |text: String, down: bool| {
            let mark = super::hit::mark(super::hit::Target::list_button(scroll, super::option_list::Cmd::Edge(down)));
            Line::from(vec![Span::raw("   "), Span::styled(" ", mark), Span::styled(text, dim.patch(mark))])
        };
        let mut window = Vec::new();
        if frame.above > 0 {
            window.push(more(format!("\u{2191} {} more", frame.above), false));
        }
        let name_width = visible
            .iter()
            .map(|index| self.entries[*index].name.width())
            .max()
            .unwrap_or(0);
        for (row, index) in visible[frame.start..frame.end].iter().enumerate() {
            let entry = &self.entries[*index];
            let position = frame.start + row;
            let focused = position == self.cursor;
            let state = self.state(&entry.name);
            let said = match state {
                "off" => "off:",
                "name-only" => "name only:",
                "user-invocable-only" => "user only:",
                _ => "on:",
            };
            let icon_style = (if state == "off" { dim } else { Style::default().fg(Color::Indexed(114)) }).patch(crate::terminal_io::screen_reader::spoken(said));
            let mut meta: Vec<String> = Vec::new();
            if let Some(lock) = entry.lock {
                meta.push(lock.to_string());
            }
            if let Some(label) = state_label(state) {
                meta.push(label.to_string());
            }
            if entry.source != SkillSource::Plugin {
                meta.push(source_label(&entry.source).to_string());
            }
            meta.push(tokens_label(entry.bytes, self.per));
            let mut segments: Vec<(String, Style)> = vec![
                ("  ".to_string(), Style::default()),
                (
                    (if focused { "❯" } else { " " }).to_string(),
                    if !focused { Style::default() } else if self.searching { dim } else { Style::default().fg(accent) },
                ),
                (" ".into(), Style::default()),
                ((if state == "off" { "\u{25ef}" } else { "\u{2714}" }).to_string(), icon_style),
                (" ".to_string(), Style::default()),
                (
                    entry.name.clone(),
                    if focused && !self.searching { Style::default().fg(accent) } else { Style::default() },
                ),
                (" ".repeat(name_width.saturating_sub(entry.name.width()) + 3), Style::default()),
                (meta.join(" \u{b7} "), dim),
            ];
            segments.retain(|(text, _)| !text.is_empty());
            let mut line = vec![clipped(segments, limit)];
            let enter = crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Enter, crossterm::event::KeyModifiers::NONE);
            super::hit::tag_rows(&mut line, &super::hit::Target::list_option("skills", scroll, position, vec![enter]), 2, limit);
            window.extend(line);
        }
        window.extend((0..frame.spare).map(|_| Line::default()));
        if frame.below > 0 {
            window.push(more(format!("\u{2193} {} more", frame.below), true));
        }
        if let Some(bar) = bar {
            super::option_list::attach_bar(&mut window, limit, &bar, scroll, theme);
        }
        out.extend(window);
        out.extend(footer);
        out
    }

    pub(super) fn dismissed() -> &'static str {
        DISMISSED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cycle_is_on_then_narrowing_then_off() {
        assert_eq!(cycle("on"), "name-only");
        assert_eq!(cycle("name-only"), "user-invocable-only");
        assert_eq!(cycle("user-invocable-only"), "off");
        assert_eq!(cycle("off"), "on");
    }

    #[test]
    fn token_estimates_follow_the_model() {
        assert_eq!(tokens(300, bytes_per_token("claude-sonnet-4-5")), 75);
        assert_eq!(tokens(300, bytes_per_token("claude-opus-5")), 100);
        assert_eq!(tokens(1, 3), 1);
    }

    #[test]
    fn a_small_estimate_prints_as_a_floor() {
        assert_eq!(tokens_label(57, 3), "< 20 tokens");
        assert_eq!(tokens_label(58, 3), "~20 tokens");
        assert_eq!(tokens_label(72, 3), "~20 tokens");
        assert_eq!(tokens_label(73, 3), "~30 tokens");
    }

    #[test]
    fn the_source_labels_are_the_dialog_names() {
        assert_eq!(source_label(&SkillSource::Bundled), "built-in");
        assert_eq!(source_label(&SkillSource::Plugin), "plugin");
    }

    #[test]
    fn a_screen_reader_says_each_skills_state_icon() {
        use crate::terminal_io::screen_reader;
        let entry = |name: &str| Entry { name: name.into(), description: String::new(), source: SkillSource::User, bytes: 300, lock: None };
        let current: BTreeMap<String, String> =
            [("narrow", "name-only"), ("mine", "user-invocable-only"), ("quiet", "off")].into_iter().map(|(name, state)| (name.to_string(), state.to_string())).collect();
        let dialog = Dialog {
            entries: vec![entry("loud"), entry("narrow"), entry("mine"), entry("quiet")],
            saved: current.clone(),
            current,
            query: String::new(),
            searching: false,
            sort_by_tokens: false,
            cursor: 0,
            scroll: Default::default(),
            reserved: Vec::new(),
            cwd: PathBuf::from("/"),
            per: 3,
        };
        screen_reader::tag_labels(true);
        let lines = dialog.lines(80, 30, &Theme::for_name("dark"));
        screen_reader::tag_labels(false);
        let area = ratatui::layout::Rect::new(0, 0, 80, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(ratatui::widgets::Paragraph::new(lines), area, &mut buffer);
        let rows = screen_reader::window_rows(&buffer);
        let said = |name: &str| rows.iter().find(|row| row.contains(&format!(" {name} "))).unwrap_or_else(|| panic!("{name} in {rows:?}")).clone();
        assert!(said("loud").contains("on: loud"), "{rows:?}");
        assert!(said("narrow").contains("name only: narrow"), "{rows:?}");
        assert!(said("mine").contains("user only: mine"), "{rows:?}");
        assert!(said("quiet").contains("off: quiet"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains('\u{2714}') || row.contains('\u{25ef}')), "{rows:?}");
    }
}
