use std::io::IsTerminal;
use std::time::{Duration, Instant};

use super::{coerce_version, env, osc, passthrough};

const CLEAR: &str = "0";
const SET: &str = "1";
const ERROR: &str = "2";
const INDETERMINATE: &str = "3";

pub const GHOSTTY_RESEND: Duration = Duration::from_millis(5000);

pub const CLEAR_AT_EXIT: &str = "\x1b]9;4;0;\x07";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Progress {
    Clear,
    Busy,
    Error,
    Percent(f64),
}

pub fn supported() -> bool {
    if !std::io::stdout().is_terminal() || env("WT_SESSION").is_some() {
        return false;
    }
    if ["ConEmuANSI", "ConEmuPID", "ConEmuTask"].iter().any(|name| env(name).is_some()) {
        return true;
    }
    let Some(version) = env("TERM_PROGRAM_VERSION").and_then(|text| coerce_version(&text)) else { return false };
    match env("TERM_PROGRAM").as_deref() {
        Some("ghostty") => version >= (1, 2, 0),
        Some("iTerm.app") => version >= (3, 6, 6),
        _ => false,
    }
}

pub fn sequence(progress: Progress) -> String {
    if !supported() {
        return String::new();
    }
    let percent;
    let (state, value) = match progress {
        Progress::Percent(value) => {
            percent = format!("{}", value.round() as i64);
            (SET, percent.as_str())
        }
        Progress::Error => (ERROR, "100"),
        Progress::Clear => (CLEAR, ""),
        Progress::Busy => (INDETERMINATE, ""),
    };
    passthrough(&osc(&["9", "4", state, value]))
}

pub fn plugin_available(interactive: bool) -> bool {
    interactive && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinPlugin {
    pub name: &'static str,
    pub display_name: &'static str,
    pub summary: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub hooks: &'static [&'static str],
    pub calls: &'static [&'static str],
    pub text_digest: &'static str,
}

pub const TERMINAL_PROGRESS: BuiltinPlugin = BuiltinPlugin {
    name: "cc-plugin-terminal-progress",
    display_name: "Terminal progress",
    summary: "The busy bar while Claude works",
    category: "interface",
    description: "The terminal's progress bar, busy while Claude works",
    hooks: &["ui.title"],
    calls: &[],
    text_digest: "b93d660c1fcdee54ed3a7147673310a12c14e94a2e6102ada6fddf0500843122",
};

pub const KEEP_AWAKE: BuiltinPlugin = BuiltinPlugin {
    name: "cc-plugin-keep-awake",
    display_name: "Keep awake",
    summary: "No sleep while Claude works",
    category: "background",
    description: "Keeps this computer from going to sleep while Claude works",
    hooks: &["session.state"],
    calls: &["session.awake", "ui.log"],
    text_digest: "f7b4e1a81d0a40d90d0384c9b90c929e35d359f46fa77c420154470e7f624af9",
};

pub fn builtin_available(plugin: &BuiltinPlugin, interactive: bool) -> bool {
    plugin_available(interactive) && (plugin.name != KEEP_AWAKE.name || super::platform() == "macos")
}

pub fn title_progress(busy: bool, below: Option<Progress>) -> Option<Progress> {
    if busy { Some(below.unwrap_or(Progress::Busy)) } else { below }
}

pub fn screen_holds_awake(busy: bool, keep_awake_live: bool) -> bool {
    busy && !keep_awake_live
}

pub fn session_awake(on: bool) {
    if on {
        crate::sleep_inhibitor::acquire();
    } else {
        crate::sleep_inhibitor::release();
    }
}

pub struct ProgressBar {
    shown: Option<Progress>,
    resent_at: Option<Instant>,
}

impl Default for ProgressBar {
    fn default() -> Self {
        ProgressBar::new()
    }
}

impl ProgressBar {
    pub fn new() -> ProgressBar {
        ProgressBar { shown: None, resent_at: None }
    }

    pub fn update(&mut self, enabled: bool, progress: Option<Progress>) -> String {
        let wanted = if enabled { progress } else { None };
        if wanted == self.shown {
            return String::new();
        }
        match wanted {
            Some(progress) => {
                self.shown = Some(progress);
                self.resent_at = Some(Instant::now());
                sequence(progress)
            }
            None => {
                self.shown = None;
                self.resent_at = None;
                sequence(Progress::Clear)
            }
        }
    }

    pub fn tick(&mut self) -> String {
        let (Some(progress), Some(at)) = (self.shown, self.resent_at) else { return String::new() };
        if super::terminal().as_deref() != Some("ghostty") || at.elapsed() < GHOSTTY_RESEND {
            return String::new();
        }
        self.resent_at = Some(Instant::now());
        sequence(progress)
    }

    pub fn leave(&mut self) -> &'static str {
        self.shown = None;
        self.resent_at = None;
        if supported() { CLEAR_AT_EXIT } else { "" }
    }
}
