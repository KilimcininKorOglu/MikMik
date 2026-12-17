use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use serde_json::{json, Value};

use super::super::markdown::Theme;
use super::super::notifications::{Notification, Priority};
use super::super::App;
use super::dialogs::{indented, option_rows, wrap_spans};

const MAX_IMPRESSIONS: u64 = 3;
const SEEN_COUNT: &str = "fullscreenUpsellSeenCount";
const TITLE: &str = "Try the new fullscreen renderer?";
const OPTIONS: [&str; 2] = ["Yes, try it", "Not now"];
const DONE_KEY: &str = "fullscreen-upsell-done";
const DONE_TIMEOUT: Duration = Duration::from_millis(12_000);

static DECIDED: AtomicBool = AtomicBool::new(false);
static IMPRESSION: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default)]
pub(in super::super) struct Upsell {
    pub(super) sel: usize,
}

fn raise_seen_count(count: u64) {
    let _ = crate::config::transact_global(|root| {
        if root.get(SEEN_COUNT).and_then(Value::as_u64).unwrap_or(0) < count {
            root[SEEN_COUNT] = json!(count);
        }
        Ok(())
    });
}

fn retire() {
    raise_seen_count(MAX_IMPRESSIONS);
}

pub(super) fn impression() {
    if IMPRESSION.swap(true, Ordering::SeqCst) {
        return;
    }
    let seen = crate::config::read_global_root().get(SEEN_COUNT).and_then(Value::as_u64).unwrap_or(0);
    raise_seen_count((seen + 1).min(MAX_IMPRESSIONS));
}

fn failed_here() -> bool {
    let root = crate::config::read_global_root();
    let this_version = |key: &str| root.get(key).and_then(|value| value.get("version")).and_then(Value::as_str) == Some(crate::config::VERSION);
    this_version("fullscreenAutoDisabled")
        || (this_version("fullscreenBootStrikes")
            && root["fullscreenBootStrikes"].get("count").and_then(Value::as_u64).unwrap_or(0) > 0)
}

fn eligible(app: &App) -> bool {
    if super::super::background::background_session() || app.remote_attached() {
        return false;
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_FORCE_FULLSCREEN_UPSELL") {
        return true;
    }
    if app.fullscreen
        || crate::terminal_setup::screen_reader()
        || crate::config::read_config_root().get("tui").is_some()
        || crate::runtime_env::var("CLAUDE_CODE_TUI_TRIAL").as_deref() == Ok("fullscreen")
    {
        return false;
    }
    if matches!(super::super::fullscreen_reason(), "env_off" | "sr_auto_off" | "tmux_cc_auto_off" | "win_ssh_auto_off") {
        return false;
    }
    if rollout_unread(super::super::fullscreen_reason(), crate::config::feature_store_expected(), crate::config::growthbook_fallback("tengu_pewter_brook")) {
        return false;
    }
    if crate::onboarding::onboarding_shown() {
        return false;
    }
    crate::config::read_global_root().get(SEEN_COUNT).and_then(Value::as_u64).unwrap_or(0) < MAX_IMPRESSIONS && !failed_here()
}

fn rollout_unread(reason: &str, store_expected: bool, gate_fallback: bool) -> bool {
    matches!(reason, "gb_on" | "gb_off") && store_expected && gate_fallback
}

pub(super) fn opening(app: &App) -> Option<Upsell> {
    if DECIDED.swap(true, Ordering::SeqCst) {
        return None;
    }
    eligible(app).then(Upsell::default)
}

pub(super) fn lines(upsell: &Upsell, width: usize, theme: &Theme, dialog: impl FnOnce(Vec<(String, Style)>, Vec<Vec<Line<'static>>>) -> Vec<Line<'static>>) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD);
    let dim = theme.dim_style();
    let room = width.saturating_sub(4).max(1);
    let flicker = if super::super::term_query::synchronized_output() {
        "\u{b7} Flicker-free output"
    } else {
        "\u{b7} Flicker-free output: no more flashing during long responses"
    };
    let bullets = [flicker, "\u{b7} Mouse support: click to move your cursor or expand results", "\u{b7} Selected text auto-copies to your clipboard"]
        .into_iter()
        .flat_map(|text| indented("  ", wrap_spans(&[(text.to_string(), dim)], room)))
        .collect();
    let options = option_rows(&OPTIONS, upsell.sel, true, "  ", true, theme);
    dialog(vec![(TITLE.into(), accent)], vec![bullets, options])
}

impl App {
    pub(super) fn fullscreen_upsell_answered(&mut self, result: &str) {
        match result {
            "dismiss" => retire(),
            "accept" => self.try_fullscreen(),
            _ => {}
        }
    }

    fn try_fullscreen(&mut self) {
        if self.tasks_block_switch() {
            return;
        }
        let now = Instant::now();
        self.notifications.add(Notification::text(DONE_KEY, "restarting in fullscreen\u{2026}", None, Priority::Immediate).timeout(DONE_TIMEOUT), now);
        if let Some(refusal) = super::super::login_dialog::relaunch_refusal() {
            let saved = crate::config::transact_user_settings(|object| {
                object.insert("tui".into(), Value::String("fullscreen".into()));
                Ok(())
            });
            let text = match saved {
                Ok(()) => {
                    retire();
                    super::super::tui_switch::relaunch_failed(&refusal)
                }
                Err(_) => format!("Couldn't switch renderers \u{2014} {refusal}."),
            };
            self.notifications.add(Notification::text(DONE_KEY, text, None, Priority::Immediate).timeout(DONE_TIMEOUT), now);
            return;
        }
        super::super::login_dialog::restart_on_session(self, vec![
            ("CLAUDE_CODE_TUI_JUST_SWITCHED", Some("fullscreen".to_string())),
            ("CLAUDE_CODE_TUI_TRIAL", Some("fullscreen".to_string())),
            ("CLAUDE_CODE_NO_FLICKER", None),
            ("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", None),
            ("CLAUDE_CODE_FORCE_FULLSCREEN_UPSELL", None),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::super::{dialogs, Ask};
    use super::Upsell;

    fn answer(keys: &[KeyCode]) -> Option<&'static str> {
        let mut ask = Ask::FullscreenUpsell(Upsell::default());
        keys.iter().find_map(|&code| match dialogs::key(&mut ask, KeyEvent::new(code, KeyModifiers::NONE), Instant::now()) {
            dialogs::Outcome::Answer(result) => Some(result),
            _ => None,
        })
    }

    #[test]
    fn yes_is_focused_and_not_now_or_esc_dismisses() {
        assert_eq!(answer(&[KeyCode::Enter]), Some("accept"));
        assert_eq!(answer(&[KeyCode::Down, KeyCode::Enter]), Some("dismiss"));
        assert_eq!(answer(&[KeyCode::Char('2'), KeyCode::Enter]), Some("dismiss"));
        assert_eq!(answer(&[KeyCode::Esc]), Some("dismiss"));
    }

    #[test]
    fn only_an_unread_rollout_where_the_store_should_answer_holds_the_offer_back() {
        use super::rollout_unread;
        assert!(!rollout_unread("gb_off", false, true));
        assert!(rollout_unread("gb_off", true, true));
        assert!(!rollout_unread("gb_off", true, false));
        assert!(!rollout_unread("fresh_install_on", true, true));
        assert!(!rollout_unread("settings_off", true, true));
    }
}
