use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::plugin_args::{parse, Args};
use super::{head, wrapped};
use crate::tui::markdown::Theme;

pub(in crate::tui) const CANCELLED: &str = "Cancelled. The command from the link didn't run.";
const INSTALL_LINKS_OFF: &str = "Plugin install links are turned off. To install, type /plugin install yourself.";
const UNSHOWABLE: &str = "The command from the link has characters that can't be shown faithfully, so it didn't run. To run it, type it yourself.";

pub(in crate::tui) enum Gate {
    Run(bool),
    Refuse(&'static str),
    Confirm(Confirm),
}

pub(in crate::tui) fn gate(submitted_link: Option<&str>, args: &str) -> Gate {
    let Some(command) = submitted_link else { return Gate::Run(false) };
    let Some(link_args) = slash_args(command) else { return Gate::Run(false) };
    let parsed = parse(args);
    if parse(link_args) != parsed {
        return Gate::Run(false);
    }
    let tollgate = crate::config::growthbook_feature("tengu_amber_tollgate") == Some(Value::Bool(true));
    if matches!(parsed, Args::InstallFromSource { .. }) && !tollgate {
        return Gate::Refuse(INSTALL_LINKS_OFF);
    }
    if parsed.changes_nothing() {
        return Gate::Run(true);
    }
    if !command.chars().all(|ch| (' '..='~').contains(&ch)) {
        return Gate::Refuse(UNSHOWABLE);
    }
    Gate::Confirm(Confirm { command: command.to_string() })
}

fn slash_args(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('/')?;
    Some(rest.split_once(char::is_whitespace).map_or("", |(_, args)| args.trim()))
}

pub(in crate::tui) struct Confirm {
    command: String,
}

impl Confirm {
    pub(in crate::tui) fn args(&self) -> &str {
        slash_args(&self.command).unwrap_or("")
    }

    pub(in crate::tui) fn key(&self, key: KeyEvent) -> Option<bool> {
        if key.code == KeyCode::Esc {
            return Some(false);
        }
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
            return None;
        }
        match key.code {
            KeyCode::Char('y' | 'Y') => Some(true),
            KeyCode::Char('n' | 'N') => Some(false),
            _ => None,
        }
    }

    pub(in crate::tui) fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let guide = dim.add_modifier(Modifier::ITALIC);
        let shown = crate::policy_helpers::strip_ansi(&self.command).split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = head(width, "Run this command?", theme.suggestion);
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::raw("This command came from a link:")]));
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::raw("  "),
            Span::styled(shown, Style::default().add_modifier(Modifier::BOLD)),
        ]));
        out.push(Line::default());
        wrapped(&mut out, "  ", "Nothing runs until you answer. Only run commands from links you trust.", width.saturating_sub(4).max(1), dim);
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("Press ", guide),
            Span::styled("y", guide.add_modifier(Modifier::BOLD)),
            Span::styled(" to run or ", guide),
            Span::styled("n", guide.add_modifier(Modifier::BOLD)),
            Span::styled(" to cancel", guide),
        ]));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_install_is_turned_off_by_default() {
        let link = "/plugin install lint --marketplace anthropics/claude-plugins-official";
        assert!(matches!(gate(Some(link), "install lint --marketplace anthropics/claude-plugins-official"), Gate::Refuse(INSTALL_LINKS_OFF)));
        assert!(matches!(gate(None, "install lint --marketplace x/y"), Gate::Run(false)));
    }

    #[test]
    fn link_commands_that_change_things_ask_first() {
        assert!(matches!(gate(Some("/plugin marketplace add acme/tools"), "marketplace add acme/tools"), Gate::Confirm(_)));
        assert!(matches!(gate(Some("/plugin list"), "list"), Gate::Run(true)));
        assert!(matches!(gate(Some("/plugin marketplace add acme/tools"), "marketplace add other/tools"), Gate::Run(false)));
    }
}
