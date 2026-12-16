use std::cell::Cell;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Style};

use super::markdown::Theme;
use crate::compact::{HookStage, Progress};

const THOUGHT_HOLD: Duration = Duration::from_millis(2000);
const STILL_MS: u128 = 10_000;
const MORE_MS: u128 = 20_000;
const SOME_MORE_MS: u128 = 30_000;
const DEEP_MS: u128 = 45_000;
const FADE_START_MS: u128 = 3000;
const FADE_PERIOD_S: f64 = 2.0;
const SHORTEST: usize = "thinking".len();

fn eighths(value: f64) -> f64 {
    (value * 8.0).round() / 8.0
}

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let channel = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

pub(super) fn wording(ms: u128) -> &'static str {
    if ms >= DEEP_MS {
        "deep in thought"
    } else if ms >= SOME_MORE_MS {
        "thinking some more"
    } else if ms >= MORE_MS {
        "thinking more"
    } else if ms >= STILL_MS {
        "still thinking"
    } else {
        "thinking"
    }
}

pub(super) fn thought_for(ms: u128) -> String {
    format!("thought for {}s", ((ms as f64 / 1000.0).round() as u128).max(1))
}

pub(super) fn effort_suffix(session: Option<&str>, turn: Option<&str>) -> String {
    let session = session.filter(|level| !matches!(*level, "auto" | "unset"));
    turn.or(session).map(|level| format!(" with {level} effort")).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Status {
    Thinking(u128),
    ThoughtFor(u128),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Item {
    pub text: String,
    pub style: Style,
}

#[derive(Default)]
pub(super) struct Thinking {
    since: Option<Instant>,
    thought: Option<(Duration, Instant)>,
    eased: Cell<(f64, u128)>,
}

impl Thinking {
    pub(super) fn note(&mut self, thinking: bool, now: Instant) {
        match (thinking, self.since) {
            (true, None) => {
                self.since = Some(now);
                self.thought = None;
            }
            (false, Some(since)) => {
                let length = now.duration_since(since);
                self.since = None;
                self.thought = Some((length, now + THOUGHT_HOLD.saturating_sub(length)));
            }
            _ => {}
        }
    }

    pub(super) fn status(&self, now: Instant) -> Option<Status> {
        if let Some(since) = self.since {
            return Some(Status::Thinking(now.duration_since(since).as_millis()));
        }
        let (length, shown) = self.thought?;
        if now < shown {
            // The burst is over, but `thinkingStatus` still says thinking.
            Some(Status::Thinking(0))
        } else if now < shown + THOUGHT_HOLD {
            Some(Status::ThoughtFor(length.as_millis()))
        } else {
            None
        }
    }

    fn target(&self, now: Instant) -> f64 {
        self.since.map_or(0.0, |since| ((now.duration_since(since).as_millis() as f64 - 1e4) / 1e4).clamp(0.0, 1.0))
    }

    fn ease(&self, now: Instant, clock_ms: u128, still: bool) -> f64 {
        let target = self.target(now);
        let (mut value, at) = self.eased.get();
        let mut stepped = clock_ms;
        if self.since.is_none() {
            value = 0.0;
        } else if still || (target == 0.0 && value == 0.0) {
            value = target;
        } else {
            let steps = clock_ms.saturating_sub(at) / 50;
            if steps == 0 {
                stepped = at;
            }
            for _ in 0..steps {
                let gap = target - value;
                if gap.abs() < 0.01 {
                    value = target;
                    break;
                }
                value += gap * 0.1;
            }
        }
        self.eased.set((value, stepped));
        value
    }

    pub(super) fn item(&self, now: Instant, clock_ms: u128, effort_suffix: &str, room: usize, theme: &Theme, still: bool) -> Option<Item> {
        let status = self.status(now)?;
        let intensity = self.ease(now, clock_ms, still);
        let (text, base) = match status {
            Status::Thinking(ms) => (format!("{}{effort_suffix}", wording(ms)), wording(ms)),
            Status::ThoughtFor(ms) => (thought_for(ms), ""),
        };
        let text = if room > bun_width::width(text.as_str()) {
            text
        } else if matches!(status, Status::Thinking(_)) && (!effort_suffix.is_empty() || base != "thinking") && room > SHORTEST {
            "thinking".to_string()
        } else {
            return None;
        };
        let style = match status {
            Status::Thinking(_) if !still => fade(theme, clock_ms, intensity),
            _ if intensity > 0.0 => Style::default().fg(theme.warning),
            _ => theme.dim_style(),
        };
        Some(Item { text, style })
    }
}

pub(super) fn fade(theme: &Theme, clock_ms: u128, intensity: f64) -> Style {
    let [Some(inactive), Some(shimmer), Some(warning)] = theme.tokens.fade else {
        return if intensity > 0.5 { Style::default().fg(theme.warning) } else { theme.dim_style() };
    };
    let wave = if clock_ms < FADE_START_MS {
        0.0
    } else {
        let seconds = (clock_ms - FADE_START_MS) as f64 / 1000.0;
        ((seconds * std::f64::consts::PI * 2.0 / FADE_PERIOD_S).sin() + 1.0) / 2.0
    };
    let mut rgb = mix(inactive, shimmer, eighths(wave));
    if intensity > 0.0 {
        rgb = mix(rgb, warning, eighths(intensity));
    }
    Style::default().fg(theme.tokens.rgb(rgb))
}

pub(super) fn compact_override(theme: &Theme) -> Option<(&'static str, Option<(Color, Color)>)> {
    let system = Some((theme.tokens.system_spinner, theme.tokens.system_spinner_shimmer));
    Some(match crate::compact::progress()? {
        Progress::Hooks(HookStage::PreCompact) => ("Running PreCompact hooks\u{2026}", system),
        Progress::Hooks(HookStage::SessionStart) => ("Running SessionStart hooks\u{2026}", system),
        Progress::Hooks(HookStage::PostCompact) => ("Running PostCompact hooks\u{2026}", system),
        Progress::Compacting { system_colors } => ("Compacting conversation", system.filter(|_| system_colors)),
    })
}

const TIMER_AFTER_MS: u128 = 16_000;

pub(super) fn timer_shown(compacting: bool, tokens: usize, elapsed_ms: u128, thinking: bool) -> bool {
    compacting || thinking || tokens > 0 || elapsed_ms > TIMER_AFTER_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wording_follows_the_thinking_thresholds() {
        assert_eq!(wording(0), "thinking");
        assert_eq!(wording(9_999), "thinking");
        assert_eq!(wording(10_000), "still thinking");
        assert_eq!(wording(20_000), "thinking more");
        assert_eq!(wording(30_000), "thinking some more");
        assert_eq!(wording(45_000), "deep in thought");
        assert_eq!(thought_for(200), "thought for 1s");
        assert_eq!(thought_for(12_600), "thought for 13s");
        assert_eq!(effort_suffix(Some("high"), None), " with high effort");
        assert_eq!(effort_suffix(Some("high"), Some("xhigh")), " with xhigh effort");
        assert_eq!(effort_suffix(None, Some("xhigh")), " with xhigh effort");
        assert_eq!(effort_suffix(Some("auto"), None), "");
        assert_eq!(effort_suffix(None, None), "");
    }

    #[test]
    fn a_compaction_shows_its_timer_from_the_start() {
        assert!(timer_shown(true, 0, 0, false));
        assert!(!timer_shown(false, 0, 0, false));
        assert!(!timer_shown(false, 0, 16_000, false));
        assert!(timer_shown(false, 0, 16_001, false));
        assert!(timer_shown(false, 3, 0, false));
        assert!(timer_shown(false, 0, 0, true));
    }

    #[test]
    fn thought_for_shows_two_seconds_after_thinking_began_then_clears() {
        let start = Instant::now();
        let mut thinking = Thinking::default();
        assert_eq!(thinking.status(start), None);
        thinking.note(true, start);
        assert_eq!(thinking.status(start + Duration::from_millis(12_000)), Some(Status::Thinking(12_000)));
        let mut short = Thinking::default();
        short.note(true, start);
        short.note(false, start + Duration::from_millis(500));
        assert_eq!(short.status(start + Duration::from_millis(1_000)), Some(Status::Thinking(0)));
        assert_eq!(short.status(start + Duration::from_millis(2_000)), Some(Status::ThoughtFor(500)));
        assert_eq!(short.status(start + Duration::from_millis(3_999)), Some(Status::ThoughtFor(500)));
        assert_eq!(short.status(start + Duration::from_millis(4_000)), None);
        thinking.note(false, start + Duration::from_millis(12_000));
        assert_eq!(thinking.status(start + Duration::from_millis(12_000)), Some(Status::ThoughtFor(12_000)));
    }

    #[test]
    fn the_item_fits_its_room_and_fades_between_the_inactive_tokens() {
        let theme = Theme::for_name("dark");
        let start = Instant::now();
        let mut thinking = Thinking::default();
        thinking.note(true, start);
        let at = start + Duration::from_millis(31_000);
        let item = thinking.item(at, 0, " with high effort", 80, &theme, false).unwrap();
        assert_eq!(item.text, "thinking some more with high effort");
        assert_eq!(thinking.item(at, 0, "", 12, &theme, false).unwrap().text, "thinking");
        assert!(thinking.item(at, 0, "", 8, &theme, false).is_none());
        let truecolor = theme.tokens.truecolor;
        let expect = |rgb: (u8, u8, u8)| if truecolor { Color::Rgb(rgb.0, rgb.1, rgb.2) } else { super::super::markdown::color(rgb.0, rgb.1, rgb.2) };
        assert_eq!(fade(&theme, 0, 0.0).fg, Some(expect((153, 153, 153))));
        assert_eq!(fade(&theme, 3_500, 0.0).fg, Some(expect((193, 193, 193))));
        assert_eq!(fade(&theme, 0, 1.0).fg, Some(expect((255, 193, 7))));
        let ansi = Theme::for_name("dark-ansi");
        assert_eq!(fade(&ansi, 3_500, 0.2), ansi.dim_style());
        assert_eq!(fade(&ansi, 3_500, 0.6).fg, Some(ansi.warning));
        thinking.note(false, at);
        assert_eq!(thinking.item(at, 0, "", 80, &theme, false).unwrap().style, theme.dim_style());
    }
}
