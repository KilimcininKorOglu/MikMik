use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::lists::{self, Kind};
use super::{head, kb, menu, pick, plural, wrapped, Outcome, Plugin, View};
use crate::claudeai_plugins::{DIRECTORY, DIRECTORY_TITLE};
use crate::tui::markdown::Theme;

const CONFIRM_REMOVE: [&str; 2] = ["Yes, remove", "No, cancel"];

#[derive(Default)]
pub(super) struct Marks {
    update: HashSet<String>,
    remove: HashSet<String>,
}

impl Marks {
    pub(super) fn any(&self) -> bool {
        !self.update.is_empty() || !self.remove.is_empty()
    }

    fn toggle_update(&mut self, name: &str) {
        if !self.update.remove(name) {
            self.update.insert(name.to_string());
            self.remove.remove(name);
        }
    }

    pub(super) fn mark(&mut self, name: &str, update: bool) {
        let (on, off) = if update { (&mut self.update, &mut self.remove) } else { (&mut self.remove, &mut self.update) };
        on.insert(name.to_string());
        off.remove(name);
    }

    pub(super) fn meta(&self, name: &str) -> Vec<&'static str> {
        let mut meta = Vec::new();
        if self.update.contains(name) {
            meta.push("will update");
        }
        if self.remove.contains(name) {
            meta.push("will remove");
        }
        meta
    }

    fn summary(&self) -> String {
        let (update, remove) = (self.update.len(), self.remove.len());
        let mut parts = Vec::new();
        if update > 0 {
            parts.push(format!("{update} {} to update", plural(update, "marketplace")));
        }
        if remove > 0 {
            parts.push(format!("{remove} {} to remove", plural(remove, "marketplace")));
        }
        parts.join(" \u{b7} ")
    }
}

pub(super) fn shown(name: &str) -> &str {
    if name == DIRECTORY { DIRECTORY_TITLE } else { name }
}

impl Plugin {
    pub(super) fn market_focus(&self) -> usize {
        self.market_row.min(self.markets.len())
    }

    pub(super) fn markets_key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
            return None;
        }
        let row = self.market_focus();
        let market = row.checked_sub(1).map(|index| &self.markets[index]);
        match key.code {
            KeyCode::Char('u') => {
                let market = market?;
                if market.name != DIRECTORY || self.directory_state != super::DirectoryState::Off {
                    self.marks.toggle_update(&market.name);
                }
            }
            KeyCode::Char('d') => {
                self.view = if market?.name == DIRECTORY {
                    View::Market(row - 1, if self.directory_state == super::DirectoryState::Off { 0 } else { 2 })
                } else {
                    View::ConfirmRemove { index: row - 1, choice: 1, back: None }
                };
            }
            KeyCode::Enter if row > 0 && self.marks.any() => return Some(self.apply_marks(None)),
            KeyCode::Esc if self.marks.any() => self.marks = Marks::default(),
            _ => return None,
        }
        Some(Outcome::Stay)
    }

    pub(super) fn confirm_remove_key(&mut self, key: KeyEvent) -> Outcome {
        let View::ConfirmRemove { index, choice, back } = &mut self.view else { return Outcome::Stay };
        let (index, back) = (*index, *back);
        let mut yes = *choice == 0;
        let answer = crate::tui::risky_confirm::key(&mut yes, &key);
        *choice = usize::from(!yes);
        match answer {
            crate::tui::risky_confirm::Answer::Stay => Outcome::Stay,
            crate::tui::risky_confirm::Answer::Yes => {
                let Some(name) = self.markets.get(index).map(|market| market.name.clone()) else { return Outcome::Stay };
                self.marks.update.remove(&name);
                self.marks.remove.insert(name);
                self.apply_marks(None)
            }
            crate::tui::risky_confirm::Answer::No => {
                self.view = match back {
                    Some(choice) => View::Market(index, choice),
                    None => View::List,
                };
                Outcome::Stay
            }
        }
    }

    pub(super) fn update_from_details(&mut self, index: usize, choice: usize) {
        let Some(name) = self.markets.get(index).map(|market| market.name.clone()) else { return };
        self.marks.update.insert(name);
        self.apply_marks(Some((index, choice)));
    }

    pub(super) fn apply_marks(&mut self, details: Option<(usize, usize)>) -> Outcome {
        let marks = std::mem::take(&mut self.marks);
        let mut reload = !marks.update.is_empty();
        let (mut updated, mut removed, mut failed) = (0usize, 0usize, Vec::new());
        let mut refreshed_names: Vec<String> = Vec::new();
        for market in &mut self.markets {
            let name = &market.name;
            if marks.remove.contains(name) {
                if let Err(message) = crate::plugin_market::panel_remove_marketplace(name) {
                    self.mark_changed(reload || removed > 0);
                    self.refresh();
                    self.view = View::Failed(message);
                    return Outcome::Stay;
                }
                removed += 1;
                reload = true;
                continue;
            }
            if marks.update.contains(name) {
                let refreshed = if name == DIRECTORY {
                    self.directory_load = None;
                    let result = crate::claudeai_plugins::refresh_directory();
                    market.failure = result.as_ref().err().cloned();
                    result
                } else {
                    crate::plugin_market::panel_update_marketplace(name)
                };
                match refreshed {
                    Ok(()) => {
                        updated += 1;
                        refreshed_names.push(name.to_lowercase());
                    }
                    Err(_) => failed.push(shown(name).into()),
                }
            }
        }
        let plugins = if refreshed_names.is_empty() {
            crate::plugin_market::autoupdate::PanelPass::default()
        } else {
            crate::plugin_market::autoupdate::update_for_panel(&refreshed_names)
        };
        self.mark_changed(reload || plugins.updated > 0);
        self.refresh();
        self.market_row = self.market_focus();
        let mut parts = Vec::new();
        if updated > 0 || !failed.is_empty() || plugins.failed > 0 || plugins.out_of_range > 0 {
            parts.push(update_summary(updated, &failed, &plugins));
        }
        if let Some(line) = command_skipped_line(&plugins.command_skipped) {
            parts.push(line);
        }
        if removed > 0 {
            parts.push(format!("Removed {removed} {}", plural(removed, "marketplace")));
        }
        let line = (!parts.is_empty()).then(|| {
            let glyph = if !failed.is_empty() || plugins.failed > 0 {
                "\u{2718}"
            } else if updated + removed > 0 {
                "\u{2714}"
            } else {
                "\u{26a0}"
            };
            format!("{glyph} {}", parts.join(", "))
        });
        match details {
            Some((index, choice)) => {
                self.market_note = line;
                self.view = View::Market(index, choice);
                Outcome::Stay
            }
            None => self.close(line),
        }
    }

    pub(super) fn markets_footer(&self, out: &mut Vec<Line<'static>>, inner: usize, theme: &Theme) {
        let focus = self.market_focus();
        let marked = self.marks.any();
        if marked {
            wrapped(out, "  ", &self.marks.summary(), inner, theme.dim_style());
            out.push(Line::default());
        }
        let left = kb::shortcut("tabs:previous", "Tabs", "left");
        let right = kb::shortcut("tabs:next", "Tabs", "right");
        let mut hints = vec![
            (Kind::Move, lists::navigate(true, true)),
            (Kind::Switch, kb::keys_hint(&[&left, &right], "switch")),
            (Kind::Enter, pick(if marked && focus > 0 { "apply changes" } else { "select" })),
            (Kind::Escape, kb::hint("confirm:no", "Confirmation", "Esc", if marked { "cancel" } else { "close" })),
        ];
        if focus > 0 {
            let directory = self.markets[focus - 1].name == DIRECTORY;
            let off = directory && self.directory_state == super::DirectoryState::Off;
            if !off {
                hints.push((Kind::Letter, kb::key_hint("u", "update")));
            }
            let action = if off { "turn on" } else if directory { "turn off" } else { "remove" };
            hints.push((Kind::Letter, kb::key_hint("d", action)));
        }
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, theme.dim_style());
    }

    pub(super) fn confirm_remove_lines(&self, index: usize, choice: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let Some(market) = self.markets.get(index) else { return Vec::new() };
        let mut out = head(width, &format!("Remove marketplace {}?", market.name), theme.warning);
        out.push(Line::default());
        let mut cascade: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for plugin in self.installed.iter().filter(|plugin| plugin.market == market.name) {
            if seen.insert(plugin.id.as_str()) {
                cascade.push(&plugin.name);
            }
        }
        if !cascade.is_empty() {
            let count = cascade.len();
            let text = format!(
                "This will also uninstall {count} {} and delete {} settings and saved data:",
                plural(count, "plugin"),
                if count == 1 { "its" } else { "their" }
            );
            wrapped(&mut out, "  ", &text, inner, Style::default());
            wrapped(&mut out, "  ", &cascade.join(", "), inner, theme.dim_style());
            out.push(Line::default());
        }
        menu(&mut out, CONFIRM_REMOVE.into_iter(), choice, Style::default().fg(theme.suggestion));
        out.push(Line::default());
        let guide = kb::confirm_guide();
        out.push(Line::from(Span::styled(format!("  {guide}"), theme.dim_style().add_modifier(Modifier::ITALIC))));
        out
    }
}

fn update_summary(updated: usize, failed: &[String], plugins: &crate::plugin_market::autoupdate::PanelPass) -> String {
    let mut line = if updated > 0 { format!("Updated {updated} {}", plural(updated, "marketplace")) } else { "No marketplaces updated".to_string() };
    if plugins.updated > 0 {
        line.push_str(&format!(" ({} {} bumped)", plugins.updated, plural(plugins.updated, "plugin")));
    }
    if !failed.is_empty() {
        line.push_str(&format!(" \u{b7} {} {} could not be refreshed: {}", failed.len(), plural(failed.len(), "marketplace"), failed.join(", ")));
    }
    if plugins.failed > 0 {
        line.push_str(&format!(" \u{b7} {} {} failed to update", plugins.failed, plural(plugins.failed, "plugin")));
    }
    if plugins.pinned > 0 {
        line.push_str(&format!(" \u{b7} {} {} held at the current version by another plugin's dependency pin", plugins.pinned, plural(plugins.pinned, "plugin")));
    }
    if plugins.out_of_range > 0 {
        line.push_str(&format!(
            " \u{b7} {} {} held back: the marketplace's version needs another Claude Code version",
            plugins.out_of_range,
            plural(plugins.out_of_range, "plugin")
        ));
    }
    line
}

fn command_skipped_line(ids: &[String]) -> Option<String> {
    let count = ids.len();
    if count == 0 {
        return None;
    }
    let several = count > 1;
    let plain = |id: &str| id.chars().next().is_some_and(|first| first.is_ascii_alphanumeric() || first == '_')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'));
    let advice = match ids.iter().find(|id| plain(id)) {
        Some(id) => format!("run `claude plugin update {id}` {}to review (add --scope for a project/local install)", if several { "(and the others) " } else { "" }),
        None => format!("review and update {} individually from the command line", if several { "each" } else { "it" }),
    };
    Some(format!("{count} command-sourced {} not updated here \u{b7} {advice}", plural(count, "plugin")))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::plugin_market::KnownMarket;

    fn panel() -> Plugin {
        let market = |name: &str| KnownMarket { name: name.into(), origin: format!("./{name}"), plugins: Vec::new(), updated: "2026-01-02T12:00:00Z".into(), failure: None };
        let directory = KnownMarket { origin: "Built in".into(), failure: Some("not available".into()), ..market(DIRECTORY) };
        Plugin { tab: MARKETS, directory_state: DirectoryState::On, markets: vec![directory, market("alpha"), market("beta")], installed: Vec::new(), ..Plugin::default() }
    }

    fn press(panel: &mut Plugin, code: KeyCode) -> Outcome {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), false)
    }

    fn rows(panel: &Plugin) -> Vec<String> {
        super::super::super::render_rows(panel.lines(100, false, 40, &Theme::for_name("dark")), 100)
    }

    #[test]
    fn narrow_market_list_keeps_row_actions_and_lines_up_statuses() {
        let mut panel = panel();
        let narrow = |panel: &Plugin| {
            super::super::super::render_rows(panel.lines(60, false, 32, &Theme::for_name("dark")), 60)
        };
        let add = narrow(&panel);
        assert!(add.iter().any(|row| row == "  ←/→ to switch · enter to select · esc to close"), "{add:#?}");
        press(&mut panel, KeyCode::Down);
        let directory = narrow(&panel);
        assert!(directory.iter().any(|row| row == "  u to update · d to turn off · esc to close"), "{directory:#?}");
        let at = directory.iter().position(|row| row.starts_with("  ❯ ⚠ ")).unwrap();
        let column = |row: &str, text| row.split_once(text).unwrap().0.width();
        assert_eq!(column(&directory[at], "not loaded"), column(&directory[at + 2], "0 available"));
        assert_eq!(directory[at + 1], "      Built in");
        assert_eq!(directory[at + 3], "      ./alpha");
    }

    #[test]
    fn u_marks_for_update_and_esc_drops_the_marks_before_closing() {
        let mut panel = panel();
        assert!(!rows(&panel).iter().any(|row| row.contains("u to update")), "the Add row has no row actions");
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Char('u'));
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("will update")), "{shown:#?}");
        assert!(shown.iter().any(|row| row.contains("1 marketplace to update")), "{shown:#?}");
        assert!(shown.iter().any(|row| row.contains("enter to apply changes") && row.contains("esc to cancel")), "{shown:#?}");
        press(&mut panel, KeyCode::Char('u'));
        assert!(!rows(&panel).iter().any(|row| row.contains("will update")));
        press(&mut panel, KeyCode::Char('u'));
        assert!(matches!(press(&mut panel, KeyCode::Esc), Outcome::Stay));
        assert!(!panel.marks.any());
        assert!(matches!(press(&mut panel, KeyCode::Esc), Outcome::Close { result: None, .. }));
    }

    #[test]
    fn d_asks_before_removing_and_cancel_is_focused() {
        let mut panel = panel();
        for _ in 0..3 {
            press(&mut panel, KeyCode::Down);
        }
        press(&mut panel, KeyCode::Char('d'));
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row == "  Remove marketplace beta?"), "{shown:#?}");
        assert!(shown.iter().any(|row| row == "    Yes, remove"), "{shown:#?}");
        assert!(shown.iter().any(|row| row == "  \u{276f} No, cancel"), "{shown:#?}");
        assert!(matches!(press(&mut panel, KeyCode::Enter), Outcome::Stay));
        assert!(matches!(panel.view, View::List));
        assert_eq!(panel.markets.len(), 3);
        press(&mut panel, KeyCode::Up);
        press(&mut panel, KeyCode::Up);
        press(&mut panel, KeyCode::Char('d'));
        assert!(matches!(panel.view, View::Market(0, 2)));
    }

    #[test]
    fn directory_visibility_controls_actions_not_the_first_row_number() {
        let mut panel = panel();
        panel.directory_state = DirectoryState::Off;
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Char('u'));
        assert!(!panel.marks.any());
        press(&mut panel, KeyCode::Char('d'));
        assert!(matches!(panel.view, View::Market(0, 0)));
        assert!(rows(&panel).iter().any(|row| row.contains("❯ Turn on")));
        press(&mut panel, KeyCode::Esc);
        panel.markets.remove(0);
        panel.directory_state = DirectoryState::Unavailable;
        press(&mut panel, KeyCode::Char('d'));
        assert!(matches!(panel.view, View::ConfirmRemove { index: 0, choice: 1, .. }));
        assert!(rows(&panel).iter().any(|row| row.contains("Remove marketplace alpha?")));
    }

    #[test]
    fn jump_keys_and_typed_characters_land_on_no_cancel() {
        let mut panel = panel();
        for _ in 0..3 {
            press(&mut panel, KeyCode::Down);
        }
        press(&mut panel, KeyCode::Char('d'));
        for code in [KeyCode::Home, KeyCode::End, KeyCode::PageUp, KeyCode::Char('y')] {
            press(&mut panel, KeyCode::Up);
            assert!(matches!(panel.view, View::ConfirmRemove { choice: 0, .. }));
            press(&mut panel, code);
            assert!(matches!(panel.view, View::ConfirmRemove { choice: 1, .. }), "{code:?}");
        }
        press(&mut panel, KeyCode::Esc);
        assert!(matches!(panel.view, View::List));
        assert_eq!(panel.markets.len(), 3);
    }

    #[test]
    fn the_update_line_counts_plugins_a_range_held_back() {
        use crate::plugin_market::autoupdate::PanelPass;
        assert_eq!(
            super::update_summary(2, &[], &PanelPass { updated: 1, failed: 0, out_of_range: 2, ..PanelPass::default() }),
            "Updated 2 marketplaces (1 plugin bumped) \u{b7} 2 plugins held back: the marketplace's version needs another Claude Code version"
        );
        assert_eq!(
            super::update_summary(0, &["beta".into()], &PanelPass { updated: 0, failed: 1, out_of_range: 1, ..PanelPass::default() }),
            "No marketplaces updated \u{b7} 1 marketplace could not be refreshed: beta \u{b7} 1 plugin failed to update \u{b7} 1 plugin held back: the marketplace's version needs another Claude Code version"
        );
        assert_eq!(super::update_summary(1, &[], &PanelPass::default()), "Updated 1 marketplace");
        assert_eq!(
            super::update_summary(1, &[], &PanelPass { pinned: 1, out_of_range: 1, ..PanelPass::default() }),
            "Updated 1 marketplace \u{b7} 1 plugin held at the current version by another plugin's dependency pin \u{b7} 1 plugin held back: the marketplace's version needs another Claude Code version"
        );
    }

    #[test]
    fn command_sourced_plugins_are_named_as_not_updated_here() {
        assert_eq!(super::command_skipped_line(&[]), None);
        assert_eq!(
            super::command_skipped_line(&["ide@local".into()]).as_deref(),
            Some("1 command-sourced plugin not updated here \u{b7} run `claude plugin update ide@local` to review (add --scope for a project/local install)")
        );
        assert_eq!(
            super::command_skipped_line(&["we ird@m".into(), "b@m".into()]).as_deref(),
            Some("2 command-sourced plugins not updated here \u{b7} run `claude plugin update b@m` (and the others) to review (add --scope for a project/local install)")
        );
        assert_eq!(
            super::command_skipped_line(&["we ird@m".into()]).as_deref(),
            Some("1 command-sourced plugin not updated here \u{b7} review and update it individually from the command line")
        );
    }
}
