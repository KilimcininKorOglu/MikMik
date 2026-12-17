use crossterm::event::Event;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use parking_lot::Mutex;

const QUERY: &str = "\x1b]11;?\x07\x1b[c";

static CACHED: Mutex<Option<&'static str>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static RESPONSIVE: AtomicU8 = AtomicU8::new(0);
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub fn set(theme: &str) {
    let theme = match theme {
        "dark" => "dark",
        "light" => "light",
        _ => return,
    };
    let mut cached = CACHED.lock();
    if *cached == Some(theme) {
        return;
    }
    *cached = Some(theme);
    GENERATION.fetch_add(1, Ordering::SeqCst);
    crate::tui::wake();
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn current() -> Option<&'static str> {
    let cached = *CACHED.lock();
    cached.or_else(|| {
        let value = crate::runtime_env::var("COLORFGBG").ok()?;
        from_colorfgbg(Some(value.trim()).filter(|value| !value.is_empty()))
    })
}

pub fn resolve(setting: &str) -> &str {
    if setting == "auto" {
        current().unwrap_or("dark")
    } else if let Some(base) = crate::theme_custom::base_of_setting(setting) {
        base
    } else {
        setting
    }
}

#[derive(Default)]
pub struct Watch {
    on: bool,
}

impl Watch {
    pub fn follow(&mut self, auto: bool) -> bool {
        let started = auto && !self.on;
        self.on = auto;
        if started && !hosted() && RESPONSIVE.load(Ordering::SeqCst) != 2 {
            ask();
        }
        started
    }

    pub fn handle(&self, event: &Event) {
        crate::tui::term_query::handle(event);
        match event {
            Event::ThemeChanged(_) if self.on => ask(),
            Event::FocusGained if self.on && hosted() => ask(),
            _ => {}
        }
    }
}

fn hosted() -> bool {
    crate::runtime_env::var("CLAUDE_BG_BACKEND").as_deref() == Ok("daemon")
}

fn ask() {
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(QUERY.as_bytes());
    let _ = out.flush();
    crate::tui::term_query::expect_background();
}

pub(crate) fn answered(color: Option<String>) {
    if !IN_FLIGHT.swap(false, Ordering::SeqCst) {
        return;
    }
    match color {
        Some(color) => {
            RESPONSIVE.store(1, Ordering::SeqCst);
            if let Some(theme) = from_osc11(&color) {
                set(theme);
            }
        }
        None => RESPONSIVE.store(2, Ordering::SeqCst),
    }
}

pub fn from_osc11(color: &str) -> Option<&'static str> {
    let (r, g, b) = parse_color(color)?;
    Some(if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 { "light" } else { "dark" })
}

fn parse_color(color: &str) -> Option<(f64, f64, f64)> {
    let lower = color.to_ascii_lowercase();
    let rest = lower.strip_prefix("rgba:").or_else(|| lower.strip_prefix("rgb:"));
    if let Some(rest) = rest {
        let mut parts = rest.splitn(4, '/');
        let mut channel = || -> Option<f64> {
            let part = parts.next()?;
            let digits = part.len() - part.trim_start_matches(|c: char| c.is_ascii_hexdigit()).len();
            channel_value(&part[..digits.min(4)])
        };
        let (r, g, b) = (channel()?, channel()?, channel()?);
        return Some((r, g, b));
    }
    let digits = lower.strip_prefix('#')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) || digits.len() % 3 != 0 {
        return None;
    }
    let width = digits.len() / 3;
    Some((
        channel_value(&digits[..width])?,
        channel_value(&digits[width..2 * width])?,
        channel_value(&digits[2 * width..])?,
    ))
}

fn channel_value(digits: &str) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let max = 16f64.powi(digits.len() as i32) - 1.0;
    let value = digits.chars().try_fold(0f64, |total, c| Some(total * 16.0 + c.to_digit(16)? as f64))?;
    Some(value / max)
}

pub fn from_colorfgbg(colorfgbg: Option<&str>) -> Option<&'static str> {
    let background = colorfgbg?.rsplit(';').next()?;
    if background.is_empty() {
        return None;
    }
    let index = crate::daemon_client::js_number(background);
    if index.fract() != 0.0 || !(0.0..=15.0).contains(&index) {
        return None;
    }
    Some(if index <= 6.0 || index == 8.0 { "dark" } else { "light" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorfgbg_reads_the_background_field() {
        assert_eq!(from_colorfgbg(Some("15;0")), Some("dark"));
        assert_eq!(from_colorfgbg(Some("0;15")), Some("light"));
        assert_eq!(from_colorfgbg(Some("7;8")), Some("dark"));
        assert_eq!(from_colorfgbg(Some("default;default;7")), Some("light"));
        assert_eq!(from_colorfgbg(Some("x;0x7")), Some("light"));
        assert_eq!(from_colorfgbg(None), None);
        assert_eq!(from_colorfgbg(Some("0;")), None);
        assert_eq!(from_colorfgbg(Some("0;16")), None);
        assert_eq!(from_colorfgbg(Some("0;1.5")), None);
        assert_eq!(from_colorfgbg(Some("0;-1")), None);
        assert_eq!(from_colorfgbg(Some("0;default")), None);
        assert_eq!(from_colorfgbg(Some("0; ")), Some("dark"));
        assert_eq!(from_colorfgbg(Some("0;6.0")), Some("dark"));
        assert_eq!(from_colorfgbg(Some("0;1e1")), Some("light"));
    }

    #[test]
    fn osc11_colour_reads_by_luminance() {
        assert_eq!(from_osc11("rgb:ffff/ffff/ffff"), Some("light"));
        assert_eq!(from_osc11("rgb:0000/0000/0000"), Some("dark"));
        assert_eq!(from_osc11("rgb:1e1e/1e1e/1e1e"), Some("dark"));
        assert_eq!(from_osc11("RGB:FF/FF/FF"), Some("light"));
        assert_eq!(from_osc11("rgba:ffff/ffff/ffff/0000"), Some("light"));
        assert_eq!(from_osc11("rgb:f/f/f"), Some("light"));
        assert_eq!(from_osc11("rgb:0000/ffff/0000"), Some("light"));
        assert_eq!(from_osc11("rgb:0000/0000/ffff"), Some("dark"));
        assert_eq!(from_osc11("rgb:ffff/0000/0000"), Some("dark"));
        assert_eq!(from_osc11("#7f7f7f"), Some("dark"));
        assert_eq!(from_osc11("#808080"), Some("light"));
        assert_eq!(from_osc11("#fff"), Some("light"));
        assert_eq!(from_osc11("#ffffffffffff"), Some("light"));
        assert_eq!(from_osc11("rgb:ffffff/0/0"), Some("dark"));
        assert_eq!(from_osc11("rgb:ff/ff/ffjunk"), Some("light"));
        for bad in ["", "rgb:", "rgb:ff/ff", "rgb:/ff/ff", "#ffff", "#", "#ggg", "white", "rgbi:1/1/1"] {
            assert_eq!(from_osc11(bad), None, "{bad}");
        }
    }

    #[test]
    fn resolve_keeps_named_themes() {
        assert_eq!(resolve("light-ansi"), "light-ansi");
        assert_eq!(resolve("dark"), "dark");
    }

    #[cfg(unix)]
    #[test]
    fn an_osc11_answer_counts_only_once_its_da1_arrives() {
        use crate::tui::term_query::{expect_background, handle};
        let saved = *CACHED.lock();
        let saved_responsive = RESPONSIVE.load(Ordering::SeqCst);
        *CACHED.lock() = None;
        IN_FLIGHT.store(true, Ordering::SeqCst);
        expect_background();
        handle(&Event::BackgroundColor("rgb:ffff/ffff/ffff".into()));
        assert_eq!(*CACHED.lock(), None);
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(*CACHED.lock(), Some("light"));
        assert_eq!(RESPONSIVE.load(Ordering::SeqCst), 1);
        IN_FLIGHT.store(true, Ordering::SeqCst);
        expect_background();
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(RESPONSIVE.load(Ordering::SeqCst), 2);
        assert_eq!(*CACHED.lock(), Some("light"));
        handle(&Event::BackgroundColor("rgb:0000/0000/0000".into()));
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(*CACHED.lock(), Some("light"));
        *CACHED.lock() = saved;
        RESPONSIVE.store(saved_responsive, Ordering::SeqCst);
    }
}
