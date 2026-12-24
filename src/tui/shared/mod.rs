//! The parts of the screen that this library uses too. The screen itself is
//! the crate `mikmik-screen`, which loads the other files of `src/tui`. What
//! this library asks of the screen goes through [`crate::programs::Screen`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use crate::api::{Message, ToolDef};
use crate::commands::CustomCommand;
use crate::permissions::Mode;
use crate::programs::screen;
use crate::tools::Runtime;
use crate::{agent, config, instruction_refresh, session};

#[path = "../agents_panel.rs"]
pub mod agents_panel;
pub mod apply_settings;
pub mod at_menu;
pub mod auto_gate;
#[path = "../boot_canary.rs"]
pub mod boot_canary;
pub mod diff_pane;
#[path = "../fold.rs"]
pub mod fold;
#[path = "../frame_clock.rs"]
pub mod frame_clock;
#[path = "../heapdump.rs"]
pub mod heapdump;
pub mod hooks_panel;
#[path = "../jediterm.rs"]
pub mod jediterm;
pub mod login_dialog;
pub mod managed_consent;
pub mod markdown;
pub mod misc_panels;
#[path = "../notifications.rs"]
pub mod notifications;
pub mod panel;
#[path = "../piped_launch.rs"]
pub mod piped_launch;
#[path = "../resume_hint.rs"]
pub mod resume_hint;
pub mod resume_picker;
pub mod scroll_speed;
#[path = "../timefmt.rs"]
pub mod timefmt;
pub mod usage_tab;

pub use crate::bash_ast::prompt::truncate_width;
pub use frame_clock::{pass_at, wake};
pub use misc_panels::{auto_mode_setup_blocked, listing_cost, skill_stats, wrap_ansi as wrap_terminal_rows, Owner};
pub use timefmt::Zone;

pub struct InteractiveOptions {
    pub rt: Arc<Runtime>,
    pub model: String,
    pub display_model: String,
    pub initial_verbose: bool,
    pub mode: Mode,
    pub auto_by_default: bool,
    pub auto_refused: bool,
    pub tools: Vec<ToolDef>,
    pub messages: Vec<Message>,
    pub resumed_records: Arc<Vec<Value>>,
    pub resume_context: Option<Arc<session::ResumeContext>>,
    pub failed_announcements: Arc<std::sync::Mutex<Option<agent::FailedAnnouncements>>>,
    pub startup_notice: Option<String>,
    pub startup_history_warning: Option<String>,
    pub startup_warning: Option<String>,
    pub resume_worktree_warning: Option<String>,
    pub startup_context_note: Option<String>,
    pub resumed_has_request: bool,
    pub requestless_replay: instruction_refresh::RequestlessReplay,
    pub session_id: String,
    pub title: Option<String>,
    pub custom_commands: Vec<CustomCommand>,
    pub claude_md: Vec<config::MemoryFile>,
    pub append_prompt: Option<String>,
    pub custom_system: Option<String>,
    pub theme: markdown::Theme,
    pub theme_name: String,
    pub initial_prompt: Option<String>,
    pub resume_go_on: Option<String>,
    pub piped_launch: Option<piped_launch::PipedLaunchPrompt>,
    pub copy_notice: bool,
    pub output_style: Option<String>,
    pub effort: Option<String>,
    pub model_choice: Option<String>,
    pub remote: Option<crate::cloud_viewer::Attach>,
    pub reply_on_resume: bool,
    pub restore_mcp_tasks: bool,
    pub background_flags: Vec<String>,
    pub fallback_models: Vec<String>,
    pub task_budget: Option<u64>,
    pub launch_picker: Option<resume_picker::LaunchPicker>,
}

static PROCESS_CLOCK: OnceLock<Instant> = OnceLock::new();

pub fn mark_process_start() {
    let _ = PROCESS_CLOCK.get_or_init(Instant::now);
}

pub fn process_started() -> Instant {
    *PROCESS_CLOCK.get_or_init(Instant::now)
}

pub fn process_elapsed() -> Duration {
    PROCESS_CLOCK
        .get()
        .map(|started| started.elapsed())
        .unwrap_or_default()
}

pub static CLI_TEAMMATE: AtomicBool = AtomicBool::new(false);

pub static AUTO_MODE_LEFT_BY_SETTINGS: AtomicBool = AtomicBool::new(false);

pub fn note_auto_mode_left_by_settings() {
    AUTO_MODE_LEFT_BY_SETTINGS.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
#[derive(Debug, thiserror::Error)]
#[error("terminal hung up")]
pub struct TerminalHangup;

pub const LOCAL_COMMAND_CAVEAT: &str = "<local-command-caveat>The command below was run directly in Claude Code, not sent to you as a request, and its output goes straight to the user. It's recorded here as context for later messages.</local-command-caveat>\n";

pub const EXIT_MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";

pub fn heapdump_enabled() -> bool {
    heapdump::enabled()
}

pub fn run_heapdump(session_id: &str, remote: bool) -> String {
    match heapdump::write(session_id, "manual", 0) {
        Ok((paths, report)) => heapdump::result_text(&paths, &report, remote),
        Err(error) => heapdump::failure_text(&error, remote),
    }
}

pub fn initial_runtime_verbose(cli_verbose: bool, settings: &config::Settings, global: &Value) -> bool {
    if cli_verbose {
        return true;
    }
    match settings.extra.get("viewMode").and_then(Value::as_str) {
        Some("verbose") => return true,
        Some("default" | "focus") => return false,
        _ => {}
    }
    if global.get("briefTranscript").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    settings.extra.get("verbose").and_then(Value::as_bool)
        .or_else(|| global.get("verbose").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub fn resumed_context_usage(records: &[Value], messages: &[Message]) -> Option<(u64, usize)> {
    let (index, record) = records.iter().enumerate().rev().find(|(_, record)| {
        record.get("type").and_then(Value::as_str) == Some("assistant")
            && record.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true)
            && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && record.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
    })?;
    let usage = record.pointer("/message/usage")?.as_object()?;
    let fields = ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"];
    if !fields.iter().any(|field| usage.get(*field).and_then(Value::as_u64).is_some()) {
        return None;
    }
    let tokens = fields.iter().filter_map(|field| usage.get(*field).and_then(Value::as_u64)).sum();
    let synthetic_after = records[index + 1..].iter().filter(|record| {
        record.get("type").and_then(Value::as_str) == Some("assistant")
            && record.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true)
            && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && record.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
    }).count();
    let covered = messages.iter().enumerate().rev()
        .filter(|(_, message)| message.role == "assistant")
        .nth(synthetic_after)?.0 + 1;
    Some((tokens, covered))
}

pub fn local_command_messages(turn: &crate::localcmd::LocalTurn) -> Vec<Message> {
    let mut messages = Vec::with_capacity(turn.user_lines.len() + 2);
    let mut caveat = Message::user(LOCAL_COMMAND_CAVEAT);
    caveat.billing_origin = crate::api::BillingOrigin::Meta;
    messages.push(caveat);
    messages.extend(turn.user_lines.iter().map(|line| Message::user(line.clone())));
    messages.push(Message::user(crate::session::local_command_output(turn)));
    messages
}

pub fn picker_effort(model: &str, session_effort: Option<&str>, user: &Value) -> String {
    if matches!(session_effort, Some("auto" | "unset")) {
        return crate::model::default_effort(model);
    }
    let persisted = user
        .get("modelSettings")
        .and_then(|settings| settings.get(model.trim_end_matches("[1m]")))
        .and_then(|settings| settings.get("effortLevel"))
        .and_then(Value::as_str);
    session_effort
        .filter(|level| crate::model::EFFORT_LEVELS.contains(level))
        .or_else(|| persisted.filter(|level| crate::model::EFFORT_LEVELS.contains(level)))
        .map(|level| crate::model::clamp_effort(model, level))
        .unwrap_or_else(|| crate::model::default_effort(model))
}

pub fn initial_runtime_effort(model: &str, explicit: Option<&str>, user: &Value) -> Option<String> {
    if explicit.is_some() || !crate::model::supports_effort(model) {
        return None;
    }
    user.get("modelSettings")
        .and_then(|settings| settings.get(model.trim_end_matches("[1m]")))
        .and_then(|settings| settings.get("effortLevel"))
        .and_then(Value::as_str)
        .filter(|level| crate::model::EFFORT_LEVELS.contains(level))
        .map(|_| picker_effort(model, None, user))
}

pub fn effort_live(model: &str, current: &str, user: &Value) -> crate::usage_limits::contributing::Live {
    let at_max = crate::model::supports_effort(model) && crate::model::clamp_effort(model, current) == "max";
    let saved = initial_runtime_effort(model, None, user);
    let below = picker_effort(model, None, user);
    crate::usage_limits::contributing::Live {
        effort_below_max: at_max.then(|| if below != "max" { below } else { "high".into() }),
        effort_below_max_saved: saved.is_some(),
        effort_switch_free: crate::api::per_turn_control(model) && crate::effort_command::env_override().is_none(),
        ultracode_on: crate::effort_command::ultracode_on() && crate::effort_command::ultracode_available(model),
    }
}

pub fn truncate_path(path: &str, max: usize) -> String {
    use bun_width::StringWidth;
    if path.width() <= max {
        return path.to_string();
    }
    if max == 0 {
        return "…".to_string();
    }
    if max < 5 {
        return truncate_width(path, max);
    }
    let split = path.rfind('/').or_else(|| path.rfind('\\'));
    let (dir, name) = match split {
        Some(at) => (&path[..at], &path[at..]),
        None => ("", path),
    };
    if name.width() >= max - 1 {
        let graphemes: Vec<&str> = bun_width::graphemes::graphemes(path).collect();
        let mut start = graphemes.len();
        let mut width = 0;
        for grapheme in graphemes.iter().rev() {
            let cost = bun_width::width(grapheme);
            if width + cost > max - 1 {
                break;
            }
            start -= 1;
            width += cost;
        }
        return format!("…{}", graphemes[start..].concat());
    }
    let budget = max - 1 - name.width();
    let mut head = String::new();
    let mut width = 0;
    for grapheme in bun_width::graphemes::graphemes(dir) {
        let cost = bun_width::width(grapheme);
        if width + cost > budget {
            break;
        }
        head.push_str(grapheme);
        width += cost;
    }
    format!("{head}…{name}")
}

static DIFF_WORD: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[\p{L}\p{N}_&&[\x{0}-\x{D7FF}\x{E000}-\x{FFFF}]]+|[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]+|(?s:.)").unwrap()
});

pub fn word_changes(old: &str, new: &str) -> Option<(Vec<bool>, Vec<bool>)> {
    fn words(text: &str) -> Vec<&str> {
        DIFF_WORD.find_iter(text).map(|found| found.as_str()).collect()
    }
    let units = |words: &[&str]| words.iter().map(|word| word.encode_utf16().count()).sum::<usize>();
    let flag = |flags: &mut Vec<bool>, run: &[&str], changed: bool| {
        flags.extend(run.iter().flat_map(|word| std::iter::repeat_n(changed, word.chars().count())));
    };
    let (old_words, new_words) = (words(old), words(new));
    let (mut at_old, mut at_new) = (0, 0);
    let (mut old_flags, mut new_flags) = (Vec::new(), Vec::new());
    let mut changed = 0;
    for (op, count) in crate::jsdiff::diff_arrays(&old_words, &new_words) {
        match op {
            crate::jsdiff::Op::Removed => {
                let run = &old_words[at_old..at_old + count];
                changed += units(run);
                flag(&mut old_flags, run, true);
                at_old += count;
            }
            crate::jsdiff::Op::Added => {
                let run = &new_words[at_new..at_new + count];
                changed += units(run);
                flag(&mut new_flags, run, true);
                at_new += count;
            }
            crate::jsdiff::Op::Equal => {
                flag(&mut old_flags, &old_words[at_old..at_old + count], false);
                flag(&mut new_flags, &new_words[at_new..at_new + count], false);
                at_old += count;
                at_new += count;
            }
        }
    }
    let total = old.encode_utf16().count() + new.encode_utf16().count();
    (total == 0 || changed as f64 / total as f64 <= 0.4).then_some((old_flags, new_flags))
}

pub fn fullscreen_renderer() -> bool {
    matches!(
        fullscreen_reason(),
        "bg_forced_on" | "env_on" | "settings_on" | "upsell_trial_on" | "fresh_install_on" | "gb_on"
    )
}

pub fn diff_command_description() -> &'static str {
    diff_wording(diff_pane::available(), fullscreen_renderer())
}

pub fn diff_wording(plugin_on: bool, fullscreen: bool) -> &'static str {
    if plugin_on || fullscreen {
        "Toggle the diff panel showing uncommitted changes"
    } else {
        "View uncommitted changes and per-turn diffs"
    }
}

pub fn fullscreen_reason() -> &'static str {
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg") {
        return "bg_forced_on";
    }
    // Screen Reader Mode always runs the classic renderer.
    if crate::terminal_setup::screen_reader_on() {
        return "sr_auto_off";
    }
    let no_flicker = crate::env_registry::env_tri("CLAUDE_CODE_NO_FLICKER");
    if no_flicker == Some(false) || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN") {
        return "env_off";
    }
    if no_flicker == Some(true) {
        return "env_on";
    }
    if boot_canary::crash_auto_off() {
        return "crash_auto_off";
    }
    if crate::tmux_probe::control_mode_disables_fullscreen() {
        return "tmux_cc_auto_off";
    }
    let saved = config::read_config_root().get("tui").and_then(Value::as_str).map(str::to_string);
    let trial = crate::runtime_env::var("CLAUDE_CODE_TUI_TRIAL").as_deref() == Ok("fullscreen");
    match saved.as_deref() {
        Some("fullscreen") => return "settings_on",
        Some("default") => return "settings_off",
        None if trial => return "upsell_trial_on",
        _ => {}
    }
    if !config::feature_store_expected() {
        let root = config::read_global_root();
        let seen = root.get("fullscreenUpsellSeenCount").and_then(Value::as_u64).unwrap_or(0);
        if root.get("firstStartVersion").is_some() && seen < 3 {
            return "fresh_install_on";
        }
    }
    if config::growthbook_feature("tengu_pewter_brook") == Some(Value::Bool(true)) { "gb_on" } else { "gb_off" }
}

/// Runs the interactive session until it ends.
pub async fn run(opts: InteractiveOptions) -> Result<()> {
    (screen().run)(opts).await
}

pub async fn signal_cleanup() {
    (screen().signal_cleanup)().await
}

pub fn teardown_if_screen_up() {
    (screen().teardown)()
}

pub fn agents_view_requested() -> bool {
    (screen().agents_view_requested)()
}

pub fn owe_requestless_print(records: &[Value]) {
    (screen().owe_requestless_print)(records)
}

pub fn settle_requestless_print(rt: &Runtime, messages: &mut Vec<Message>, asks_model: bool) {
    (screen().settle_requestless_print)(rt, messages, asks_model)
}

pub fn fold_print_local_commands(messages: &mut Vec<Message>, next: &mut Message) {
    (screen().fold_print_local_commands)(messages, next)
}

pub fn print_clear_context_only(messages: &[Message]) -> bool {
    (screen().print_clear_context_only)(messages)
}

pub mod ask_queue {
    use crate::programs::screen;

    pub fn take_hints(output: String, command: &str, main_thread: bool) -> String {
        (screen().take_hints)(output, command, main_thread)
    }
}

pub mod exit_hint {
    use crate::programs::screen;

    pub fn failsafe() {
        (screen().exit_failsafe)()
    }
}

pub mod invalid_settings {
    use crate::programs::screen;

    pub fn config_error(path: &std::path::Path, message: &str) -> ! {
        (screen().config_error)(path, message)
    }
}

pub mod pr_status {
    use crate::programs::screen;

    pub fn backing_off() -> bool {
        (screen().pr_backing_off)()
    }

    pub fn back_off_until(until: u128) {
        (screen().pr_back_off_until)(until)
    }

    pub fn note_bash(tool_use_id: &str, command: &str) {
        (screen().pr_note_bash)(tool_use_id, command)
    }
}

pub mod term_query {
    use crate::programs::screen;

    pub fn handle(event: &crossterm::event::Event) {
        (screen().terminal_answer)(event)
    }

    pub fn expect_background() {
        (screen().expect_background)()
    }
}
