use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::misc_panels::{head, hint, MiscPanel};
use super::{App, QueuedInput, UiItem};

pub(super) const COMMAND: &str = "pro-trial-expired";
const ENDED: &str = "Your Claude Code trial has ended.";
const TITLE: &str = "What do you want to do?";
const UPGRADE: &str = "Upgrade to Max or Ultra";
const ADD_FUNDS: &str = "Add funds to continue with usage credits";
pub(super) const CAMPAIGN: &str = "pro_trial_expired_dialog";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trial {
    Ineligible,
    NotStarted,
    Active,
    Expired,
}

fn status_at(enrolled: bool, ends_at: Option<&str>, now_ms: i64) -> Trial {
    if !enrolled {
        return Trial::Ineligible;
    }
    let Some(ends_at) = ends_at else { return Trial::NotStarted };
    let Ok(ends) = chrono::DateTime::parse_from_rfc3339(ends_at) else { return Trial::Ineligible };
    if ends.timestamp_millis() - now_ms <= 0 { Trial::Expired } else { Trial::Active }
}

fn status(root: &Value) -> Trial {
    if crate::usage_credits::plan().as_deref() != Some("pro") {
        return Trial::Ineligible;
    }
    let Some(account) = root.get("oauthAccount").filter(|account| !account.is_null()) else { return Trial::Ineligible };
    let enrolled = account.pointer("/ccOnboardingFlags/e10") == Some(&Value::Bool(true));
    let ends_at = account.get("claudeCodeTrialEndsAt").and_then(Value::as_str);
    status_at(enrolled, ends_at, crate::transcript::now_millis() as i64)
}

fn opens_at_launch(root: &Value) -> bool {
    status(root) == Trial::Expired && root.get("cachedExtraUsageDisabledReason") != Some(&Value::Null)
}

pub(super) fn banner_notice() -> Option<(String, bool)> {
    let root = crate::config::read_global_root();
    match status(&root) {
        Trial::Active => {
            let ends = root.pointer("/oauthAccount/claudeCodeTrialEndsAt").and_then(Value::as_str)
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())?;
            let left = ends.timestamp_millis() - crate::transcript::now_millis() as i64;
            let days = (left + 86_399_999) / 86_400_000;
            Some((format!("Trial: {days} {} left", if days == 1 { "day" } else { "days" }), false))
        }
        Trial::Expired => Some(("Usage credits".to_string(), true)),
        Trial::Ineligible | Trial::NotStarted => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Upgrade,
    AddFunds,
}

fn rows() -> Vec<(Choice, &'static str)> {
    let mut rows = Vec::with_capacity(2);
    if !crate::usage_credits::truthy(crate::config::growthbook_feature("tengu_idle_amber_finch").as_ref()) {
        rows.push((Choice::Upgrade, UPGRADE));
    }
    rows.push((Choice::AddFunds, ADD_FUNDS));
    rows
}

pub(super) struct Dialog {
    cursor: usize,
}

impl Dialog {
    pub(super) fn lines(&self, width: usize, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let mut out = vec![Line::from(vec![Span::raw("  "), Span::styled(ENDED, Style::default().fg(theme.error))])];
        out.extend(head(width, TITLE, theme.suggestion));
        out.push(Line::default());
        for (index, (_, label)) in rows().into_iter().enumerate() {
            let focused = index == self.cursor;
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), theme.dim_style()),
                Span::styled(label, if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        out.push(hint(&crate::keybindings::confirm_guide(), theme));
        out
    }
}

pub(super) fn open(app: &mut App) {
    app.misc_panel = Some(MiscPanel::ProTrialExpired(Dialog { cursor: 0 }));
}

pub(super) fn auto_open(app: &mut App) {
    if !opens_at_launch(&crate::config::read_global_root()) {
        return;
    }
    let id = uuid::Uuid::new_v4().to_string();
    app.context_queue.push_back(QueuedInput::Local(format!("/{COMMAND}"), id, None));
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> Option<bool> {
    let Some(MiscPanel::ProTrialExpired(dialog)) = app.misc_panel.as_mut() else { return None };
    let rows = rows();
    let count = rows.len();
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    let picked = match super::panel::select_code(key.code) {
        KeyCode::Esc => {
            app.misc_panel = None;
            if matches!(app.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
                app.items.pop();
            }
            app.repin();
            return None;
        }
        KeyCode::Up => {
            dialog.cursor = (dialog.cursor + count - 1) % count;
            None
        }
        KeyCode::Down => {
            dialog.cursor = (dialog.cursor + 1) % count;
            None
        }
        KeyCode::Enter => rows.get(dialog.cursor).map(|row| row.0),
        KeyCode::Char(digit @ '1'..='9') if plain => rows.get(digit as usize - '1' as usize).map(|row| row.0),
        _ => None,
    };
    app.repin();
    picked.map(|choice| choice == Choice::Upgrade)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn the_trial_ends_when_its_end_date_passes() {
        assert_eq!(status_at(false, Some("2020-01-01T00:00:00Z"), NOW), Trial::Ineligible);
        assert_eq!(status_at(true, None, NOW), Trial::NotStarted);
        assert_eq!(status_at(true, Some("not a date"), NOW), Trial::Ineligible);
        assert_eq!(status_at(true, Some("2020-01-01T00:00:00Z"), NOW), Trial::Expired);
        assert_eq!(status_at(true, Some("2099-01-01T00:00:00Z"), NOW), Trial::Active);
    }
}
