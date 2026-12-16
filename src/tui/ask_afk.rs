use std::time::Instant;

use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_COUNTDOWN_MS: u64 = 20_000;

fn setting_timeout_ms(value: Option<&str>) -> Option<u64> {
    match value? {
        "60s" => Some(60_000),
        "5m" => Some(300_000),
        "10m" => Some(600_000),
        _ => None,
    }
}

pub(super) struct AfkTimer {
    timeout_ms: u64,
    countdown_ms: u64,
    anchor: Instant,
    remaining: u64,
    fired: bool,
}

impl AfkTimer {
    pub(super) fn arm(now: Instant) -> Option<AfkTimer> {
        let setting = crate::config::merged_setting("askUserQuestionTimeout");
        let env = |name: &str| crate::env_registry::env_int(name).and_then(|value| u64::try_from(value).ok());
        let refused = crate::terminal_setup::screen_reader() || crate::bg_rv::background_session();
        Self::from_parts(now, setting.as_ref().and_then(Value::as_str), env("CLAUDE_AFK_TIMEOUT_MS"), env("CLAUDE_AFK_COUNTDOWN_MS"), refused)
    }

    pub(super) fn from_parts(now: Instant, setting: Option<&str>, env_timeout: Option<u64>, env_countdown: Option<u64>, refused: bool) -> Option<AfkTimer> {
        let configured = setting_timeout_ms(setting);
        if refused || (configured.is_none() && env_timeout.is_none()) {
            return None;
        }
        let timeout_ms = env_timeout.or(configured).unwrap_or(DEFAULT_TIMEOUT_MS);
        let countdown_ms = env_countdown.unwrap_or(DEFAULT_COUNTDOWN_MS).min(timeout_ms);
        Some(AfkTimer { timeout_ms, countdown_ms, anchor: now, remaining: timeout_ms.div_ceil(1000), fired: false })
    }

    pub(super) fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub(super) fn poll(&mut self, now: Instant, last_interaction: Instant, focused: Option<bool>) -> bool {
        if self.fired {
            return false;
        }
        if focused == Some(true) {
            self.anchor = now;
        }
        let since = now.saturating_duration_since(last_interaction.max(self.anchor)).as_millis() as u64;
        self.remaining = if since >= self.timeout_ms.saturating_sub(self.countdown_ms) {
            self.timeout_ms.saturating_sub(since).div_ceil(1000)
        } else {
            self.timeout_ms.div_ceil(1000)
        };
        self.fired = since >= self.timeout_ms;
        self.fired
    }

    pub(super) fn countdown(&self) -> Option<u64> {
        (self.remaining * 1000 <= self.countdown_ms).then_some(self.remaining)
    }

    pub(super) fn countdown_line(&self, width: usize, theme: &Theme) -> Option<Line<'static>> {
        let seconds = self.countdown()?;
        let text = format!("auto-continue in {seconds}s \u{b7} any key to stay");
        let pad = width.saturating_sub(text.chars().count());
        Some(Line::from(vec![Span::raw(" ".repeat(pad)), Span::styled(text, theme.dim_style())]))
    }
}

impl super::App {
    pub(super) fn service_ask_afk(&mut self) {
        let Some(ask) = self.permission.as_mut().and_then(|prompt| prompt.ask.as_mut()) else {
            return;
        };
        let Some(outcome) = ask.poll_afk(Instant::now(), crate::notify::last_interaction(), crate::notify::terminal_focused()) else {
            return;
        };
        self.settle_permission(super::ask_dialog::decision(outcome));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_a_timeout_arms_the_timer_and_the_variable_outranks_the_setting() {
        let now = Instant::now();
        assert!(AfkTimer::from_parts(now, None, None, None, false).is_none());
        assert!(AfkTimer::from_parts(now, Some("never"), None, Some(5000), false).is_none());
        assert!(AfkTimer::from_parts(now, Some("60s"), None, None, true).is_none(), "screen reader or background session");
        assert_eq!(AfkTimer::from_parts(now, Some("5m"), None, None, false).map(|timer| timer.timeout_ms()), Some(300_000));
        assert_eq!(AfkTimer::from_parts(now, Some("5m"), Some(9000), None, false).map(|timer| timer.timeout_ms()), Some(9000));
        assert_eq!(AfkTimer::from_parts(now, None, Some(9000), None, false).map(|timer| timer.countdown_ms), Some(9000));
    }

    #[test]
    fn the_countdown_shows_its_last_stretch_and_fires_once_unless_someone_is_there() {
        let start = Instant::now();
        let mut timer = AfkTimer::from_parts(start, Some("60s"), None, None, false).expect("armed");
        assert!(!timer.poll(start + Duration::from_secs(30), start, None));
        assert_eq!(timer.countdown(), None);
        assert!(!timer.poll(start + Duration::from_millis(45_500), start, None));
        assert_eq!(timer.countdown(), Some(15));
        let typed = start + Duration::from_secs(50);
        assert!(!timer.poll(start + Duration::from_secs(55), typed, None));
        assert_eq!(timer.countdown(), None);
        assert!(!timer.poll(start + Duration::from_secs(200), typed, Some(true)));
        assert!(!timer.poll(start + Duration::from_secs(250), typed, Some(false)));
        assert!(timer.poll(start + Duration::from_secs(260), typed, Some(false)));
        assert!(!timer.poll(start + Duration::from_secs(300), typed, Some(false)), "fires once");
    }
}
