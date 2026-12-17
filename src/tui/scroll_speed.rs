use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::cmd_panels::{frame, hint_rows};
use super::markdown::Theme;
use crate::terminal_setup::WheelSensitivity;

pub(crate) const ENV: &str = "CLAUDE_CODE_SCROLL_SPEED";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Profile {
    pub use_decay_curve: bool,
    pub base: f64,
    pub xterm_js: bool,
    pub wheel_flood: bool,
    pub jedi_term: bool,
    pub term_program: String,
    pub term_program_version: String,
    pub xtversion: String,
    pub wt_session: bool,
    pub platform: &'static str,
}

#[derive(PartialEq)]
struct Key {
    xtversion: String,
    wheel_flood: bool,
    jedi_term: bool,
    wt_session: bool,
    xterm_js: bool,
}

static PROFILE: Mutex<Option<Profile>> = Mutex::new(None);

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn env_set(name: &str) -> bool {
    crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty())
}

fn platform() -> &'static str {
    crate::platform::node_platform()
}

fn packed_version(version: &str) -> Option<u64> {
    let mut parts = version.splitn(3, '.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let rest = parts.next()?;
    let patch: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(major) || !digits(minor) || patch.is_empty() {
        return None;
    }
    Some(major.parse::<u64>().ok()? * 1_000_000 + minor.parse::<u64>().ok()? * 1000 + patch.parse::<u64>().ok()?)
}

fn wheel_flood(xtversion: Option<&str>) -> bool {
    if crate::runtime_env::var_os("CURSOR_TRACE_ID").is_some() {
        return true;
    }
    if env("VSCODE_GIT_ASKPASS_MAIN").is_some_and(|askpass| askpass.contains("cursor")) {
        return true;
    }
    if env("TERM_PROGRAM").as_deref() == Some("vscode") {
        if let Some(version) = env("TERM_PROGRAM_VERSION").as_deref().and_then(packed_version) {
            return (1_092_000..1_105_000).contains(&version);
        }
    }
    xtversion.is_some_and(|name| name.starts_with("xterm.js"))
}

pub(super) fn auto_speed(xterm_js: bool, wheel_flood: bool, wt_session: bool) -> f64 {
    if !wheel_flood && (xterm_js || wt_session) {
        3.0
    } else {
        1.0
    }
}

fn base_speed(xterm_js: bool, wheel_flood: bool, wt_session: bool, raw: Option<&str>) -> f64 {
    let auto = auto_speed(xterm_js, wheel_flood, wt_session);
    let Some(raw) = raw.filter(|raw| !raw.is_empty()) else { return auto };
    match js_parse_float(raw) {
        Some(value) if value > 0.0 => value.min(20.0),
        _ => auto,
    }
}

fn js_parse_float(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    if text[end..].starts_with("Infinity") {
        let sign = if bytes.first() == Some(&b'-') { -1.0 } else { 1.0 };
        return Some(sign * f64::INFINITY);
    }
    let digits_start = end;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    let mut seen = end > digits_start;
    if bytes.get(end) == Some(&b'.') {
        let fraction = end + 1;
        let mut after = fraction;
        while bytes.get(after).is_some_and(u8::is_ascii_digit) {
            after += 1;
        }
        if after > fraction || seen {
            seen |= after > fraction;
            end = after;
        }
    }
    if !seen {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut exponent = end + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        let digits = exponent;
        while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            exponent += 1;
        }
        if exponent > digits {
            end = exponent;
        }
    }
    text[..end].parse().ok()
}

pub(super) fn profile() -> Profile {
    let xtversion = super::term_query::version_name();
    let wheel_flood = wheel_flood(xtversion.as_deref());
    let jedi_term = super::jediterm::is_jediterm();
    let wt_session = env_set("WT_SESSION");
    let xterm_js = env("TERM_PROGRAM").as_deref() == Some("vscode")
        || xtversion.as_deref().is_some_and(|name| name.starts_with("xterm.js"));
    let xtversion = xtversion.unwrap_or_else(|| "(no reply)".to_string());
    let key = Key { xtversion, wheel_flood, jedi_term, wt_session, xterm_js };
    let mut cached = PROFILE.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(profile) = cached.as_ref() {
        let held = Key {
            xtversion: profile.xtversion.clone(),
            wheel_flood: profile.wheel_flood,
            jedi_term: profile.jedi_term,
            wt_session: profile.wt_session,
            xterm_js: profile.xterm_js,
        };
        if held == key {
            return profile.clone();
        }
    }
    let platform = platform();
    let base = if jedi_term { 2.0 } else { base_speed(xterm_js, wheel_flood, wt_session, env(ENV).as_deref()) };
    let fresh = Profile {
        use_decay_curve: !wheel_flood && (xterm_js || platform == "win32" || wt_session),
        base,
        xterm_js,
        wheel_flood,
        jedi_term,
        term_program: env("TERM_PROGRAM").unwrap_or_else(|| "unset".into()),
        term_program_version: env("TERM_PROGRAM_VERSION").unwrap_or_else(|| "unset".into()),
        xtversion: key.xtversion,
        wt_session,
        platform,
    };
    *cached = Some(fresh.clone());
    fresh
}

fn invalidate() {
    *PROFILE.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

fn set_env(value: Option<&str>) {
    match value {
        Some(value) => crate::runtime_env::set_var(ENV, value),
        None => crate::runtime_env::remove_var(ENV),
    }
    invalidate();
}

const FLOOD_GAP: f64 = 40.0;
const WINDOW_STEP: f64 = 0.3;
const WINDOW_CAP: f64 = 6.0;
const FLOOD_MULT: f64 = 3.0;
const FLIP_GAP: f64 = 200.0;
const WHEEL_BOOST: f64 = 15.0;
const WHEEL_CAP: f64 = 15.0;
const WHEEL_STEP_CAP: f64 = 3.0;
const IDLE_RESET: f64 = 1500.0;
const HALF_LIFE: f64 = 150.0;
const DECAY_BOOST: f64 = 7.0;
const BURST_GAP: f64 = 5.0;
const SLOW_GAP: f64 = 80.0;
const SLOW_CAP: f64 = 3.0;
const FAST_CAP: f64 = 36.0;
const DECAY_RESET: f64 = 500.0;
const TRACKPAD_RATE: f64 = 0.35;
const TRACKPAD_STEP: f64 = 0.008;
const TRACKPAD_BOOST: f64 = 0.4;
const TRACKPAD_CAP: f64 = 4.0;
const TRACKPAD_GAP: f64 = 200.0;
#[derive(Debug, Clone)]
pub(super) struct Accel {
    time: f64,
    mult: f64,
    dir: i8,
    use_decay_curve: bool,
    frac: f64,
    base: f64,
    pending_flip: bool,
    wheel_mode: bool,
    burst_count: u32,
    jb_bypass: bool,
    wheel_flood: bool,
    accel_enabled: bool,
}

impl Accel {
    pub(super) fn new(use_decay_curve: bool, base: f64, wheel_flood: bool, accel_enabled: bool) -> Accel {
        Accel {
            time: 0.0,
            mult: base,
            dir: 0,
            use_decay_curve,
            frac: 0.0,
            base,
            pending_flip: false,
            wheel_mode: false,
            burst_count: 0,
            jb_bypass: false,
            wheel_flood,
            accel_enabled,
        }
    }

    pub(super) fn rows(&mut self, dir: i8, now: f64, trackpad: Option<u32>) -> u32 {
        if let Some(boost) = trackpad {
            let gap = now - self.time;
            if !self.jb_bypass || gap > TRACKPAD_GAP {
                self.jb_bypass = true;
                self.frac = 0.0;
                self.mult = 1.0;
            } else if dir != self.dir {
                self.frac = 0.0;
            }
            self.dir = dir;
            self.time = now;
            if self.accel_enabled {
                self.mult = TRACKPAD_CAP.min(self.mult + TRACKPAD_STEP + f64::from(boost) * TRACKPAD_BOOST);
            }
            self.frac += TRACKPAD_RATE * self.mult;
            let whole = self.frac.floor();
            self.frac -= whole;
            return whole as u32;
        }
        if self.jb_bypass {
            self.jb_bypass = false;
            self.pending_flip = false;
            self.wheel_mode = false;
            self.burst_count = 0;
            self.frac = 0.0;
            self.dir = 0;
        }
        let at_least_one = |mult: f64| mult.floor().max(1.0) as u32;
        if !self.use_decay_curve {
            if self.wheel_flood {
                let gap = now - self.time;
                self.time = now;
                self.dir = dir;
                self.mult = if gap > FLOOD_GAP { self.base * FLOOD_MULT } else { self.base };
                return at_least_one(self.mult);
            }
            if now - self.time > IDLE_RESET {
                self.wheel_mode = false;
                self.burst_count = 0;
                self.mult = self.base;
                self.dir = 0;
            }
            if self.pending_flip {
                self.pending_flip = false;
                if dir != self.dir || now - self.time > FLIP_GAP {
                    self.dir = dir;
                    self.time = now;
                    self.mult = self.base;
                    return at_least_one(self.mult);
                }
                self.wheel_mode = true;
            }
            let gap = now - self.time;
            if dir != self.dir && self.dir != 0 {
                self.pending_flip = true;
                self.time = now;
                return 0;
            }
            self.dir = dir;
            self.time = now;
            if self.wheel_mode {
                if gap < BURST_GAP {
                    self.burst_count += 1;
                    if self.burst_count >= 5 {
                        self.wheel_mode = false;
                        self.burst_count = 0;
                        self.mult = self.base;
                    } else {
                        return 1;
                    }
                } else {
                    self.burst_count = 0;
                }
            }
            if self.wheel_mode && self.accel_enabled {
                let decay = 0.5f64.powf(gap / HALF_LIFE);
                let cap = (WHEEL_CAP * self.base.min(1.0)).max(self.base * 2.0);
                let next = 1.0 + (self.mult - 1.0) * decay + WHEEL_BOOST * decay;
                self.mult = cap.min(next).min(self.mult + WHEEL_STEP_CAP);
                return at_least_one(self.mult);
            }
            if gap > FLOOD_GAP || !self.accel_enabled {
                self.mult = self.base;
            } else {
                let cap = (WINDOW_CAP * self.base.min(1.0)).max(self.base * 2.0);
                self.mult = cap.min(self.mult + WINDOW_STEP);
            }
            return at_least_one(self.mult);
        }
        let gap = now - self.time;
        let same = dir == self.dir;
        self.time = now;
        self.dir = dir;
        if same && gap < BURST_GAP {
            return 1;
        }
        if !self.accel_enabled {
            return at_least_one(self.base);
        }
        if !same || gap > DECAY_RESET {
            self.mult = self.base.max(2.0);
            self.frac = 0.0;
        } else {
            let decay = 0.5f64.powf(gap / HALF_LIFE);
            let cap = if gap >= SLOW_GAP { SLOW_CAP } else { FAST_CAP };
            self.mult = cap.min(1.0 + (self.mult - 1.0) * decay + DECAY_BOOST * decay);
        }
        let total = self.mult + self.frac;
        let whole = total.floor();
        self.frac = total - whole;
        whole as u32
    }
}

#[derive(Default)]
pub(super) struct Wheel(Option<(Profile, Accel)>);
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn acceleration_enabled() -> bool {
    crate::config::merged_setting("wheelScrollAccelerationEnabled").and_then(|value| value.as_bool()).unwrap_or(true)
}

impl Wheel {
    pub(super) fn rows(&mut self, down: bool) -> u32 {
        let now = EPOCH.elapsed().as_secs_f64() * 1000.0;
        let current = profile();
        if self.0.as_ref().is_none_or(|(held, _)| *held != current) {
            let accel = Accel::new(current.use_decay_curve, current.base, current.wheel_flood, acceleration_enabled());
            self.0 = Some((current, accel));
        }
        let (_, accel) = self.0.as_mut().expect("initialized wheel profile");
        accel.rows(if down { 1 } else { -1 }, now, super::jediterm::take_trackpad_boost())
    }
}

const DECAY_MIN: f64 = 1.0;
const NATIVE_MIN: f64 = 0.25;
const FINE_STEP: f64 = 0.25;
const MAX_SPEED: f64 = 10.0;
const STOPS: [f64; 13] = [0.25, 0.5, 0.75, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
const STOP_GAP_MAX: usize = 10;
const SLIDER_MAX: usize = 64;
const SLIDER_ROWS: usize = 22;
const DEMO_MESSAGES: usize = 20;

pub(super) fn snap(speed: f64, min: f64) -> f64 {
    let value = if speed < 1.0 { (speed / FINE_STEP).round() * FINE_STEP } else { speed.round() };
    value.clamp(min, MAX_SPEED)
}

fn number(value: f64) -> String {
    format!("{value}")
}

fn lines_word(value: f64) -> &'static str {
    if value == 1.0 { "line" } else { "lines" }
}

fn terminal_label(profile: &Profile) -> String {
    if crate::runtime_env::var_os("CURSOR_TRACE_ID").is_some() {
        return "Cursor".into();
    }
    let askpass = env("VSCODE_GIT_ASKPASS_MAIN").unwrap_or_default();
    if askpass.contains("cursor") {
        return "Cursor (remote)".into();
    }
    if devin_askpass(&askpass) {
        return "Devin Desktop".into();
    }
    if askpass.contains("antigravity") {
        return "Antigravity".into();
    }
    if profile.term_program == "vscode" {
        return if profile.term_program_version != "unset" {
            format!("VS Code {}", profile.term_program_version)
        } else {
            "VS Code".into()
        };
    }
    match profile.term_program.as_str() {
        "unset" if profile.wt_session || profile.platform == "win32" => "Windows console".into(),
        "unset" => "terminal".into(),
        "iTerm.app" => "iTerm2".into(),
        "Apple_Terminal" => "Terminal.app".into(),
        "ghostty" => "Ghostty".into(),
        "WezTerm" => "WezTerm".into(),
        "WarpTerminal" => "Warp".into(),
        other => other.to_string(),
    }
}

fn devin_askpass(askpass: &str) -> bool {
    static DEVIN_PATH: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"appdata[\\/]local[\\/](programs[\\/])?devin[\\/]").expect("valid pattern"));
    let lower = askpass.to_lowercase();
    lower.contains("windsurf")
        || lower.contains("devin.app")
        || lower.contains("devin desktop")
        || lower.contains("devin-desktop")
        || DEVIN_PATH.is_match(&lower)
}

fn platform_label(platform: &str) -> &str {
    match platform {
        "darwin" => "macOS",
        "win32" => "Windows",
        "linux" => "Linux",
        other => other,
    }
}

fn terminal_row(profile: &Profile) -> String {
    let mut parts = vec![terminal_label(profile), platform_label(profile.platform).to_string()];
    if profile.wheel_flood {
        parts.push("high-rate wheel events".into());
    } else if profile.xterm_js {
        parts.push("xterm.js".into());
    } else if profile.wt_session {
        parts.push("Windows Terminal".into());
    }
    parts.join(" \u{b7} ")
}

fn editor_row(editor: &WheelSensitivity) -> String {
    let name = if editor.editor == "VSCode" { "VS Code" } else { editor.editor };
    match editor.sensitivity {
        None => format!("{name} wheel sensitivity unset \u{b7} /terminal-setup sets it to {}", editor.recommended),
        Some(value) if value >= editor.recommended as f64 => format!("{name} wheel sensitivity {}", number(value)),
        Some(value) => format!(
            "{name} wheel sensitivity {} \u{b7} /terminal-setup raises it to {}",
            number(value),
            editor.recommended
        ),
    }
}

pub(crate) fn command_enabled() -> bool {
    super::fullscreen_renderer() && !super::jediterm::is_jediterm()
}

static DEMO_RULER: AtomicBool = AtomicBool::new(false);

pub(super) enum Outcome {
    Stay,
    Close(String),
}

pub(super) struct Dialog {
    profile: Profile,
    auto: f64,
    min: f64,
    speed: f64,
    overridden: bool,
    original: Option<String>,
    editor: Option<WheelSensitivity>,
    closed: bool,
}

impl Dialog {
    pub(super) fn open(messages: usize, editor: Option<WheelSensitivity>) -> Dialog {
        let profile = profile();
        let auto = auto_speed(profile.xterm_js, profile.wheel_flood, profile.wt_session);
        let min = if profile.use_decay_curve { DECAY_MIN } else { NATIVE_MIN };
        let original = env(ENV);
        DEMO_RULER.store(messages < DEMO_MESSAGES, Ordering::SeqCst);
        Dialog {
            speed: snap(profile.base, min),
            overridden: original.is_some(),
            original,
            auto,
            min,
            profile,
            editor,
            closed: false,
        }
    }

    fn stops(&self) -> Vec<f64> {
        STOPS.iter().copied().filter(|stop| *stop >= self.min).collect()
    }

    fn choose(&mut self, speed: f64) {
        set_env(Some(&number(speed)));
        self.overridden = true;
        self.speed = speed;
    }

    fn reset(&mut self) {
        set_env(None);
        self.speed = snap(self.auto, self.min);
        self.overridden = false;
    }

    fn restore(&self) {
        set_env(self.original.as_deref());
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let stops = self.stops();
        let at = stops.iter().position(|stop| *stop == self.speed);
        let last = stops.len() - 1;
        let target = match key.code {
            KeyCode::Left if plain => Some(at.map_or(-1, |at| at as isize - 1)),
            KeyCode::Right if plain => Some(at.map_or(0, |at| at as isize + 1)),
            KeyCode::Home if plain => Some(0),
            KeyCode::End if plain => Some(last as isize),
            KeyCode::Char('r') if plain => {
                self.reset();
                return Outcome::Stay;
            }
            KeyCode::Enter => return Outcome::Close(self.save()),
            KeyCode::Esc => return Outcome::Close(self.cancel()),
            _ => None,
        };
        if let Some(target) = target {
            let stop = stops[target.clamp(0, last as isize) as usize];
            if stop != self.speed {
                self.choose(stop);
            }
        }
        Outcome::Stay
    }

    fn cancel(&mut self) -> String {
        self.closed = true;
        self.restore();
        "Scroll speed unchanged".into()
    }

    fn save(&mut self) -> String {
        self.closed = true;
        let reset = !self.overridden;
        let value = (!reset).then(|| number(self.speed));
        let path = crate::config::config_dir().join("settings.json");
        let written = crate::config::update_settings_file(&path, |settings| {
            let env = settings.entry("env").or_insert_with(|| Value::Object(Default::default()));
            if !env.is_object() {
                *env = Value::Object(Default::default());
            }
            let env = env.as_object_mut().expect("object just ensured");
            match &value {
                Some(value) => {
                    env.insert(ENV.into(), Value::String(value.clone()));
                }
                None => {
                    env.shift_remove(ENV);
                }
            }
            Ok(true)
        });
        if let Err(error) = written {
            self.restore();
            return format!("Couldn't save scroll speed: {error}");
        }
        let shown = format!("`{}`", super::apply_settings::tildify(&path.display().to_string()));
        if reset {
            format!(
                "Scroll speed reset to auto ({} {} per notch) \u{b7} removed from {shown}",
                number(self.auto),
                lines_word(self.auto)
            )
        } else {
            format!(
                "Scroll speed set to {} {} per notch \u{b7} saved to {shown}",
                number(self.speed),
                lines_word(self.speed)
            )
        }
    }

    pub(super) fn lines(&self, width: usize, rows: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = frame(width, "Scroll speed", None, theme);
        let inner = width.saturating_sub(4);
        let reading = format!("{} {} per notch", number(self.speed), lines_word(self.speed));
        let note = if self.overridden { format!("auto is {}", number(self.auto)) } else { "auto".to_string() };
        let stops = self.stops();
        out.extend(slider(&stops, self.speed, &reading, &note, inner, rows, crate::terminal_setup::screen_reader(), theme));
        out.push(Line::default());
        let mut table = vec![("Terminal:", terminal_row(&self.profile))];
        if let Some(editor) = &self.editor {
            table.push(("Editor:", editor_row(editor)));
        }
        let label_width = table.iter().map(|(label, _)| label.width()).max().unwrap_or(0);
        let value_width = inner.saturating_sub(label_width + 2).max(1);
        for (label, value) in table {
            for (index, row) in super::misc_panels::wrap(&value, value_width).into_iter().enumerate() {
                let lead = if index == 0 { format!("{label:<label_width$}") } else { " ".repeat(label_width) };
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(lead, theme.dim_style()),
                    Span::raw("  "),
                    Span::raw(row),
                ]));
            }
        }
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::styled("Scroll to feel it", theme.dim_style())]));
        out.push(Line::default());
        out.extend(hint_rows(
            "\u{2190}/\u{2192} to adjust \u{b7} r to reset to auto \u{b7} Enter to save \u{b7} Esc to cancel",
            width,
            theme,
        ));
        out
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if !self.closed {
            self.restore();
        }
        DEMO_RULER.store(false, Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
fn slider(
    stops: &[f64],
    value: f64,
    reading: &str,
    note: &str,
    width: usize,
    rows: usize,
    screen_reader: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let labels: Vec<String> = stops.iter().map(|stop| number(*stop)).collect();
    let widths: Vec<usize> = labels.iter().map(|label| label.width()).collect();
    let selected = stops.iter().position(|stop| *stop == value);
    let last = stops.len() - 1;
    let lead_half = (widths[0].max(1) - 1) / 2;
    let tail_half = (widths[last].max(1) - 1).div_ceil(2);
    let ends = lead_half + 1 + tail_half;
    let widest = widths.iter().copied().max().unwrap_or(0);
    let roomy = ends + (widest + 2) * last <= width;
    let fitted = (width.min(SLIDER_MAX).saturating_sub(ends)) / last.max(1);
    let gap = (widest + if roomy { 2 } else { 1 }).max(STOP_GAP_MAX.min(fitted));
    let dim = theme.dim_style();
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let reading_style = bold.fg(theme.suggestion);
    let note_spans = |out: &mut Vec<Span<'static>>| {
        out.push(Span::styled(format!(" ({note})"), dim));
    };
    if screen_reader {
        let mut spans = vec![Span::raw("  Speed: "), Span::raw(reading.to_string())];
        note_spans(&mut spans);
        if let Some(index) = selected {
            spans.push(Span::raw(format!(", {} of {}", index + 1, stops.len())));
        }
        return vec![Line::from(spans)];
    }
    let full = ends + gap * last <= width && rows >= SLIDER_ROWS;
    if full {
        let mut head = vec![Span::raw("  Speed: "), Span::styled(reading.to_string(), reading_style)];
        note_spans(&mut head);
        let mut track = vec![Span::raw("  ")];
        let mut names = vec![Span::raw("  ")];
        for (index, label) in labels.iter().enumerate() {
            let before = if index == 0 { lead_half } else { (gap - 1) / 2 };
            let after = if index == last { tail_half } else { (gap - 1).div_ceil(2) };
            let chosen = Some(index) == selected;
            track.push(Span::styled("\u{2500}".repeat(before), dim));
            if chosen {
                track.push(Span::styled("\u{25b2}", bold));
            } else {
                track.push(Span::styled("\u{2500}", dim));
            }
            track.push(Span::styled("\u{2500}".repeat(after), dim));
            let pad = before.saturating_sub((widths[index].max(1) - 1) / 2);
            let column = before + 1 + after;
            let style = if chosen { reading_style } else { dim };
            names.push(Span::raw(" ".repeat(pad)));
            names.push(Span::styled(label.clone(), style));
            names.push(Span::raw(" ".repeat(column.saturating_sub(pad + widths[index]))));
        }
        while names.last().is_some_and(|span| span.content.trim().is_empty() && span.style == Style::default()) {
            names.pop();
        }
        return vec![Line::from(head), Line::from(track), Line::from(names)];
    }
    // `‹ reading ›`, with the note when it fits.
    let label = "Speed: ";
    let index = selected.unwrap_or(0);
    let left = if selected.is_some_and(|at| at > 0) { "\u{2039}" } else { " " };
    let right = if selected.is_some_and(|at| at < last) || selected.is_none() && index < last { "\u{203a}" } else { " " };
    let room = width.saturating_sub(label.width() + 4);
    let shown = super::truncate_width(reading, room);
    let mut spans = vec![
        Span::raw("  Speed: "),
        Span::styled(left, dim),
        Span::raw(" "),
        Span::styled(shown, reading_style),
        Span::raw(" "),
        Span::styled(right, dim),
    ];
    if label.width() + format!("\u{2039} {reading} \u{203a} ({note})").width() <= width {
        note_spans(&mut spans);
    }
    vec![Line::from(spans)]
}

fn demo_rows() -> &'static [String] {
    static ROWS: LazyLock<Vec<String>> = LazyLock::new(|| {
        const COUNT: usize = 200;
        const FULL: usize = 56;
        const SHAPES: [(usize, usize); 10] = [(1, 0), (5, 0), (3, 2), (2, 0), (7, 0), (4, 2), (1, 0), (6, 0), (2, 2), (3, 0)];
        let words: Vec<&str> = DEMO_TEXT.split_whitespace().collect();
        let digits = COUNT.to_string().len();
        let mut rows: Vec<String> = Vec::new();
        let (mut word, mut shape) = (0usize, 0usize);
        let row = |number: usize, indent: &str, text: &str| {
            let number = format!("{number:>digits$}");
            if text.is_empty() { format!("  {number}") } else { format!("  {number}  {indent}{text}") }
        };
        while rows.len() < COUNT {
            let (lines, indent) = SHAPES[shape % SHAPES.len()];
            shape += 1;
            let indent = " ".repeat(indent);
            let mut line = 0;
            while line < lines && rows.len() < COUNT {
                let target = if line == lines - 1 { 12 + shape * 11 % 28 } else { FULL };
                let mut taken: Vec<&str> = Vec::new();
                let mut used = 0;
                while used < target {
                    let next = words[word % words.len()];
                    taken.push(next);
                    used += next.len() + 1;
                    word += 1;
                }
                rows.push(row(rows.len() + 1, &indent, &taken.join(" ")));
                line += 1;
            }
            if rows.len() < COUNT {
                rows.push(row(rows.len() + 1, "", ""));
            }
        }
        rows
    });
    &ROWS
}

pub(super) fn demo_ruler(theme: &Theme) -> Option<Vec<Line<'static>>> {
    if !DEMO_RULER.load(Ordering::SeqCst) {
        return None;
    }
    let dim = theme.dim_style();
    let mut out = vec![
        Line::default(),
        Line::from(Span::styled("\u{2500}\u{2500} scroll test \u{2014} disappears when you close the dialog \u{2500}\u{2500}", dim)),
    ];
    out.extend(demo_rows().iter().map(|row| Line::from(Span::styled(row.clone(), dim))));
    Some(out)
}

const DEMO_TEXT: &str = include_str!("scroll_speed_demo.txt");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_override_wins_when_positive_and_caps_at_twenty() {
        assert_eq!(base_speed(false, false, false, None), 1.0);
        assert_eq!(base_speed(true, false, false, None), 3.0);
        assert_eq!(base_speed(true, true, false, None), 1.0);
        assert_eq!(base_speed(false, false, false, Some("2.5x")), 2.5);
        assert_eq!(base_speed(false, false, false, Some("45")), 20.0);
        assert_eq!(base_speed(false, false, true, Some("-1")), 3.0);
        assert_eq!(base_speed(false, false, false, Some("fast")), 1.0);
    }

    #[test]
    fn the_native_curve_holds_a_flip_and_accelerates_quick_notches() {
        let mut accel = Accel::new(false, 1.0, false, true);
        assert_eq!(accel.rows(1, 1000.0, None), 1);
        assert_eq!(accel.rows(1, 1010.0, None), 1);
        for step in 2..6 {
            accel.rows(1, 1000.0 + 10.0 * f64::from(step), None);
        }
        assert_eq!(accel.rows(1, 1070.0, None), 2);
        assert_eq!(accel.rows(-1, 1080.0, None), 0);
        assert_eq!(accel.rows(-1, 1090.0, None), 1);
    }

    #[test]
    fn the_decay_curve_carries_fractions_between_notches() {
        let mut accel = Accel::new(true, 1.0, false, true);
        assert_eq!(accel.rows(1, 1000.0, None), 2);
        assert_eq!(accel.rows(1, 1060.0, None), 7);
        assert_eq!(accel.rows(1, 1160.0, None), 3);
        assert_eq!(accel.rows(1, 1164.0, None), 1);
    }

    #[test]
    fn with_acceleration_off_every_notch_scrolls_the_base() {
        let mut decay = Accel::new(true, 3.0, false, false);
        let rows: Vec<u32> = [1000.0, 1060.0, 1100.0, 1140.0].into_iter().map(|now| decay.rows(1, now, None)).collect();
        assert_eq!(rows, [3, 3, 3, 3]);
        let mut native = Accel::new(false, 1.0, false, false);
        let rows: Vec<u32> = (0..8).map(|step| native.rows(1, 1000.0 + 10.0 * f64::from(step), None)).collect();
        assert_eq!(rows, [1; 8]);
    }

    #[test]
    fn speeds_snap_to_the_slider_grid() {
        assert_eq!(snap(0.3, NATIVE_MIN), 0.25);
        assert_eq!(snap(0.4, NATIVE_MIN), 0.5);
        assert_eq!(snap(0.4, DECAY_MIN), 1.0);
        assert_eq!(snap(2.5, DECAY_MIN), 3.0);
        assert_eq!(snap(20.0, DECAY_MIN), 10.0);
    }

    #[test]
    fn the_full_slider_marks_the_chosen_stop_under_its_label() {
        let theme = Theme::default();
        let stops: Vec<f64> = STOPS.to_vec();
        let rows = slider(&stops, 3.0, "3 lines per notch", "auto", 76, 40, false, &theme);
        let text: Vec<String> = rows.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text[0], "  Speed: 3 lines per notch (auto)");
        let track: Vec<char> = text[1].chars().collect();
        assert_eq!(track.len(), 2 + 75);
        assert_eq!(track[2 + 1 + 6 * 5], '\u{25b2}');
        assert!(text[2].starts_with("  0.25  0.5   0.75   1"));
        let narrow = slider(&stops, 0.25, "0.25 lines per notch", "auto is 1", 50, 40, false, &theme);
        let line: String = narrow[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(line, "  Speed:   0.25 lines per notch \u{203a} (auto is 1)");
    }

    #[test]
    fn the_scroll_test_numbers_two_hundred_rows() {
        let rows = demo_rows();
        assert_eq!(rows.len(), 200);
        assert!(rows[0].starts_with("    1  Vivere omnes"));
        assert_eq!(rows[1], "    2");
        assert!(rows[199].starts_with("  200"));
    }
}
