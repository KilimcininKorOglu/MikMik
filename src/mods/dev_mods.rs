use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::tools::Runtime;

pub(crate) const QUESTION: &str = "Turn on the mods Claude writes in this session?";
pub(crate) const HEADER: &str = "Mods";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Choice {
    pub value: &'static str,
    pub label: &'static str,
    pub description: Option<&'static str>,
}

pub(crate) const CHOICES: [Choice; 3] = [
    Choice { value: "explain", label: "How does this work?", description: None },
    Choice { value: "allow", label: "Turn them on", description: None },
    Choice { value: "not_now", label: "Not now", description: Some("New and changed mods load without asking the next time this session starts.") },
];

const LINE_PLUGIN: &str = "Mods";
const NOT_TURNED_ON: &str = "Not turned on.";
const DEFERRED: &str = "They'll load when this turn ends.";
const UNASKED: &str = "In this permission mode the mods Claude writes turn on without asking.";
const NOBODY: &str = "nobody could be asked";
const NO_PICK: &str = "the question got no pick three times";
const QUIET: Duration = Duration::from_millis(2000);
const POLL: Duration = Duration::from_millis(400);
const EXPLAINS: u32 = 3;
const NO_PICKS: i64 = 3;
const MANIFEST: [&str; 2] = [".claude-plugin", "plugin.json"];

pub(crate) fn folder(session_id: &str) -> PathBuf {
    crate::config::config_dir().join("dev-mods").join(session_id)
}

fn is_sessions(folder: &Path, session_id: &str) -> bool {
    folder == self::folder(session_id)
}

fn when(now: bool) -> &'static str {
    if now { "now" } else { "when this turn ends" }
}

pub(crate) fn question_text(attempt: u32, now: bool, interactive: bool) -> String {
    if attempt == 0 {
        return format!("{QUESTION}\n\nThey'll load {}, and they'll reload whenever they change.", when(now));
    }
    let mut lines = vec![
        "A mod is a small program that changes how Claude looks or behaves here.",
        "Claude wrote these mods, and they run with the same access you have.",
        if now { "If you turn them on, they'll load now and reload whenever they change." } else { "Once they're on, they load when this turn ends and reload when they change." },
        "That lasts for the rest of this session, even if it restarts.",
        "If you choose Not now, nothing new will load until this session next starts.",
    ];
    if interactive {
        lines.push("You can see what's loaded, and turn it off, with /plugin.");
    }
    format!("{QUESTION}\n\n{}", lines.join("\n"))
}

#[derive(Clone, Debug)]
pub(crate) struct Ask {
    pub question: String,
    pub header: &'static str,
    pub choices: &'static [Choice],
    pub person_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Answer {
    Chose(&'static str),
    Declined(Option<String>),
    Aborted,
    Unanswered(&'static str),
}

pub(crate) type Asker = Arc<dyn Fn(&Ask) -> Answer + Send + Sync>;

static ASKER: Mutex<Option<Asker>> = Mutex::new(None);

pub(crate) fn set_asker(asker: Asker) {
    *ASKER.lock().unwrap_or_else(|error| error.into_inner()) = Some(asker);
}

pub(crate) fn ask(ask: &Ask) -> Answer {
    let asker = ASKER.lock().unwrap_or_else(|error| error.into_inner()).clone();
    match asker {
        Some(asker) => asker(ask),
        None => Answer::Unanswered("no_one_to_ask"),
    }
}

fn outcome(answer: &Answer) -> &'static str {
    match answer {
        Answer::Chose("explain") => "explain",
        Answer::Chose("allow") => "enable",
        Answer::Chose(_) | Answer::Declined(_) => "decline",
        Answer::Aborted => "withdrawn",
        Answer::Unanswered("no_one_to_ask") => "no_one_to_ask",
        Answer::Unanswered("host_closed") => "closed",
        Answer::Unanswered("no_selection") => "unpicked",
        Answer::Unanswered(_) => "retry",
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Stage {
    Present,
    Wanted { loaded: Option<Vec<String>> },
    Watching { loaded: Option<Vec<String>> },
    Consented,
    Enabled,
    Off,
}

struct Slot {
    folder: PathBuf,
    stage: Stage,
}

#[derive(Default)]
struct Shared {
    slot: Option<Slot>,
    declined: Vec<PathBuf>,
    told_nobody: Option<PathBuf>,
    runtime: Weak<Runtime>,
    session_id: String,
    watch: Option<std::sync::mpsc::Sender<Event>>,
    reloading: Vec<PathBuf>,
    passive: Vec<String>,
    lines: Vec<(String, String, Option<Value>)>,
    recorded: Option<PathBuf>,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let mut guard = SHARED.lock().unwrap_or_else(|error| error.into_inner());
    f(guard.get_or_insert_with(Shared::default))
}

static TURN: Mutex<(bool, bool, u64)> = Mutex::new((false, false, 0));

fn turn_running() -> bool {
    TURN.lock().unwrap_or_else(|error| error.into_inner()).0
}

const LINE_CAP: usize = 10_000;
const PENDING_CAP: usize = 100;

type Sink = Box<dyn Fn(&str, &str, Option<&Value>) + Send>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

pub(crate) fn clipped_to(text: &str, cap: usize) -> &str {
    let mut units = 0;
    let end = text.char_indices().find_map(|(at, ch)| {
        units += ch.len_utf16();
        (units > cap).then_some(at)
    });
    end.map_or(text, |at| &text[..at])
}

pub(crate) fn clipped(text: &str) -> String {
    let kept = clipped_to(text, LINE_CAP);
    if kept.len() == text.len() { text.to_string() } else { format!("{kept}\u{2026}") }
}

const SHOWN_CAP: usize = 2000;
const RUN_KEPT: usize = 8;
const NAME_WIDTH: usize = 24;
const NAME_CAP: usize = 256;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn invisible(ch: char) -> bool {
    static CLASS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cf}\p{Cn}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{10EEEE}]").expect("static pattern")
    });
    let mut buffer = [0; 4];
    CLASS.is_match(ch.encode_utf8(&mut buffer))
}

fn pictographic(ch: char) -> bool {
    static CLASS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{Extended_Pictographic}$").expect("static pattern"));
    let mut buffer = [0; 4];
    CLASS.is_match(ch.encode_utf8(&mut buffer))
}

fn in_emoji(chars: &[char], at: usize) -> bool {
    let ch = chars[at];
    let before = |skip: &dyn Fn(char) -> bool| chars[..at].iter().rev().copied().find(|c| !skip(*c));
    match ch {
        '\u{200d}' => {
            let modifier = |c: char| matches!(c, '\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}');
            before(&modifier).is_some_and(pictographic) && chars.get(at + 1).copied().is_some_and(pictographic)
        }
        '\u{fe0f}' => {
            let prior = at.checked_sub(1).map(|prior| chars[prior]);
            prior.is_some_and(pictographic) || (prior.is_some_and(|c| matches!(c, '0'..='9' | '#' | '*')) && chars.get(at + 1) == Some(&'\u{20e3}'))
        }
        '\u{e0020}'..='\u{e007f}' => before(&|c| matches!(c, '\u{e0020}'..='\u{e007f}')) == Some('\u{1f3f4}'),
        _ => false,
    }
}

pub(crate) fn escape_invisible(text: &str) -> String {
    if text.bytes().all(|byte| (0x20..0x7f).contains(&byte) || byte < 0x20) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (at, ch) in chars.iter().copied().enumerate() {
        if invisible(ch) && !in_emoji(&chars, at) {
            out.push_str(&format!("<U+{:04X}>", u32::from(ch)));
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn escape_shown(text: &str) -> String {
    static SPELLED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)<(u\+[0-9a-f]{4,6}>)").expect("static pattern"));
    escape_invisible(&SPELLED.replace_all(text, "<U+003C>$1"))
}

pub(crate) fn readable(text: &str) -> String {
    scrub_controls(&escape_shown(text))
}

fn scrub_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut column = 0;
    for ch in text.chars() {
        let code = u32::from(ch);
        match ch {
            '\n' => {
                out.push(ch);
                column = 0;
            }
            '\t' => {
                let pad = 8 - column % 8;
                out.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            _ if code < 32 || (127..=159).contains(&code) || code == 0x61c || (0x202a..=0x202e).contains(&code) || (0x2066..=0x2069).contains(&code) => {
                out.push('\u{fffd}');
                column += 1;
            }
            _ => {
                out.push(ch);
                column += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            }
        }
    }
    out
}

fn cut_outside_escapes(text: &str, cap: usize) -> &str {
    static ESCAPE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"<U\+[0-9A-F]{4,6}>|\\u\{[0-9A-F]{1,6}\}").expect("static pattern"));
    let end = clipped_to(text, cap).len();
    ESCAPE.find_iter(text).find(|found| found.start() < end && found.end() > end).map_or(&text[..end], |found| &text[..found.start()])
}

fn zero_width(ch: char) -> bool {
    static MARK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{M}$").expect("static pattern"));
    let mut buffer = [0; 4];
    if MARK.is_match(ch.encode_utf8(&mut buffer)) {
        return true;
    }
    let code = u32::from(ch);
    !(32..=126).contains(&code) && (matches!(ch, '\u{fe0e}' | '\u{fe0f}' | '\u{180b}'..='\u{180f}') || unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) == 0)
}

fn collapse_runs(text: &str) -> String {
    static RUN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[^\n\x20-\x7e\x{2500}-\x{257f}\x{3041}-\x{3096}\x{30a1}-\x{30fa}\x{4e00}-\x{9fff}\x{ac00}-\x{d7a3}]{9,}").expect("static pattern")
    });
    if text.bytes().all(|byte| byte == b'\n' || (0x20..0x7f).contains(&byte)) {
        return text.to_string();
    }
    RUN.replace_all(text, |run: &regex::Captures| {
        let (mut out, mut kept, mut dropped) = (String::new(), 0, false);
        for ch in run[0].chars() {
            if ch == '\n' || !zero_width(ch) {
                if std::mem::take(&mut dropped) {
                    out.push('\u{fffd}');
                }
                out.push(ch);
                kept = 0;
            } else if kept < RUN_KEPT {
                out.push(ch);
                kept += 1;
            } else {
                dropped = true;
            }
        }
        if dropped {
            out.push('\u{fffd}');
        }
        out
    })
    .into_owned()
}

fn shown_text(text: &str) -> String {
    let kept = clipped_to(text, SHOWN_CAP);
    let mut cut = kept.replace('\t', " ");
    if kept.len() != text.len() {
        cut.push('\u{2026}');
    }
    let shown = scrub_controls(&escape_shown(&cut));
    let shown = if utf16_len(&shown) > SHOWN_CAP {
        format!("{}\u{2026}", escape_invisible(cut_outside_escapes(&escape_invisible(&shown), SHOWN_CAP)))
    } else {
        shown
    };
    scrub_controls(&collapse_runs(&shown))
}

pub(crate) fn shown_line(text: &str) -> String {
    shown_text(text).chars().map(|ch| if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { '\u{fffd}' } else { ch }).collect()
}

fn fitted(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if text.width() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "\u{2026}".into();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let wide = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + wide > width - 1 {
            break;
        }
        out.push(ch);
        used += wide;
    }
    out.push('\u{2026}');
    out
}

fn shown_name(plugin: &str) -> String {
    let name: String = clipped_to(plugin, NAME_CAP)
        .chars()
        .map(|ch| if invisible(ch) { '\u{fffd}' } else { ch })
        .collect();
    let name = collapse_runs(&scrub_controls(&name.replace('\t', " ")));
    let visible = name.chars().any(|ch| ch != '\u{fffd}' && !ch.is_whitespace() && !zero_width(ch));
    if !visible || name.trim_end().ends_with('\u{2026}') {
        return "unnamed".into();
    }
    match name.split_once('\n') {
        Some((first, _)) => fitted(&format!("{first}\u{2026}"), NAME_WIDTH),
        None => fitted(&name, NAME_WIDTH),
    }
}

pub(crate) fn notice_content(plugin: &str, text: &str) -> String {
    format!("{}: {}", shown_name(plugin), shown_line(text))
}

pub(crate) fn shown_note(note: &Value) -> Value {
    let mut note = note.clone();
    for side in ["to", "about"] {
        if let Some(description) = note.get_mut(side).and_then(|side| side.get_mut("description")) {
            if let Some(text) = description.as_str() {
                *description = json!(shown_line(text));
            }
        }
    }
    if let Some(text) = note.get_mut("text") {
        if let Some(shown) = text.as_str().map(shown_line) {
            *text = json!(shown);
        }
    }
    note
}

pub(crate) fn tell(plugin: &str, text: &str) {
    tell_noted(plugin, text, None);
}

pub(crate) fn tell_noted(plugin: &str, text: &str, agent_note: Option<Value>) {
    let text = clipped(text);
    crate::skills::debug_log_line(&format!("[{plugin}] $.ui.log: {text}"));
    hand_on(plugin, &text, agent_note.as_ref(), || with(|shared| {
        if shared.lines.len() < PENDING_CAP {
            shared.lines.push((plugin.to_string(), text.clone(), agent_note.clone()));
            crate::tui::wake();
        }
    }));
}

pub(crate) fn hand_on(plugin: &str, text: &str, agent_note: Option<&Value>, keep: impl FnOnce()) {
    let sink = SINK.lock().unwrap_or_else(|error| error.into_inner());
    match sink.as_ref() {
        Some(sink) => sink(plugin, text, agent_note),
        None => keep(),
    }
}

pub(crate) fn attach_ui_log_sink(sink: Sink) {
    let mut slot = SINK.lock().unwrap_or_else(|error| error.into_inner());
    for (plugin, text, agent_note) in with(|shared| std::mem::take(&mut shared.lines)) {
        sink(&plugin, &text, agent_note.as_ref());
    }
    for line in crate::plugin_watch::take_lines() {
        sink(&line.plugin, &line.text, None);
    }
    *slot = Some(sink);
}

pub(crate) fn attach_print_stream(session_id: String) {
    let pushes = super::enabled() && !(crate::agent::vscode_owned_session() && !crate::flags::on("tengu_melodic_ember"));
    attach_ui_log_sink(Box::new(move |plugin, text, agent_note| {
        if !pushes {
            return;
        }
        let Some(note) = agent_note else {
            let _ = crate::output::emit(&json!({"type": "system", "subtype": "ui_log", "plugin": plugin, "text": text, "uuid": uuid::Uuid::new_v4().to_string(), "session_id": session_id}));
            return;
        };
        let (content, note) = (notice_content(plugin, text), shown_note(note));
        let recorded = runtime().and_then(|rt| {
            let mut guard = rt.session.lock().ok()?;
            Some(informational_row(guard.as_mut()?, &content, Some(&note)))
        });
        let uuid = recorded.as_ref().and_then(|row| row.get("uuid")).cloned().unwrap_or_else(|| json!(uuid::Uuid::new_v4().to_string()));
        let _ = crate::output::emit(&json!({"type": "system", "subtype": "informational", "content": content, "level": "notice", "agent_note": note, "uuid": uuid, "session_id": session_id}));
    }));
}

pub(crate) fn informational_row(session: &mut crate::session::Session, content: &str, agent_note: Option<&Value>) -> Value {
    let mut trailing = vec![("level", json!("notice"))];
    trailing.extend(agent_note.map(|note| ("agentNote", note.clone())));
    session.record_system(
        vec![("subtype", json!("informational")), ("content", json!(content)), ("isMeta", json!(false))],
        trailing,
    )
}

pub(crate) fn take_lines() -> Vec<(String, String, Option<Value>)> {
    with(|shared| std::mem::take(&mut shared.lines))
}

pub(crate) fn take_passive_notices() -> Vec<String> {
    with(|shared| std::mem::take(&mut shared.passive))
}

#[cfg(test)]
pub(crate) fn kept_for_test() -> (Vec<(String, String, Option<Value>)>, Vec<String>) {
    with(|shared| (shared.lines.clone(), shared.passive.clone()))
}

pub(crate) fn note_for_claude(text: &str) {
    let escaped = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    with(|shared| shared.passive.push(format!("<task-notification> {escaped}\n</task-notification>")));
}

fn plugin_dir_source(storage_id: &str) -> bool {
    match storage_id.rsplit_once('@') {
        Some((_, source)) if !source.is_empty() => source == "inline",
        Some(_) => false,
        None => storage_id.starts_with("inline["),
    }
}

fn plugin_dir_line(name: &str, storage_id: &str, text: &str) -> Option<String> {
    static UNSHOWN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[[\p{Cc}\p{Cf}\x{2028}\x{2029}]&&[^\t\n]]").expect("static pattern")
    });
    plugin_dir_source(storage_id).then(|| {
        let line = crate::policy_helpers::strip_ansi(&format!("{name}: {text}"));
        UNSHOWN.replace_all(&line, "").replace('\n', "\n  ")
    })
}

static PLUGIN_DIR_SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn say_for_plugin_dir(name: &str, storage_id: &str, text: &str) {
    if crate::transcript::interactive() {
        return;
    }
    let Some(line) = plugin_dir_line(name, storage_id, text) else { return };
    {
        let mut said = PLUGIN_DIR_SAID.lock().unwrap_or_else(|error| error.into_inner());
        if said.contains(&line) {
            return;
        }
        said.push(line.clone());
    }
    if crate::skills::print_output_format() == Some("text") && !crate::bg_rv::background_session() {
        eprintln!("{line}");
    }
}

fn runtime() -> Option<Arc<Runtime>> {
    with(|shared| shared.runtime.upgrade())
}

fn permission_mode() -> Option<crate::permissions::Mode> {
    runtime().and_then(|rt| rt.policy.lock().ok().map(|policy| policy.mode))
}

fn can_ask() -> bool {
    let asker = ASKER.lock().unwrap_or_else(|error| error.into_inner()).is_some();
    asker && runtime().is_some_and(|rt| rt.interactive) && permission_mode() != Some(crate::permissions::Mode::DontAsk)
}

fn turns_on_unasked() -> bool {
    matches!(permission_mode(), Some(crate::permissions::Mode::BypassPermissions | crate::permissions::Mode::Auto))
}

fn policy() -> Value {
    crate::config::settings_sources().into_iter().find(|(source, _)| source == "policySettings").map(|(_, value)| value).unwrap_or(Value::Null)
}

fn refusal() -> Option<&'static str> {
    let policy = policy();
    let flag = |value: &Value, key: &str| value.get(key) == Some(&Value::Bool(true));
    let hooks_modules_off = crate::config::growthbook_feature("tengu_plugin_hooks_modules") == Some(Value::Bool(false))
        || crate::runtime_env::var_os("CLAUDE_CODE_MCP_SERVE_CHILD").is_some_and(|value| !value.is_empty());
    let safe = crate::runtime_env::var("CLAUDE_CODE_SAFE_MODE").is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        || crate::argv::args().any(|arg| arg == "--safe-mode");
    let skills_dir = |list: &Value| list.as_array().is_some_and(|list| list.iter().any(|entry| entry.get("source").and_then(Value::as_str) == Some("skills-dir")));
    let local_blocked = policy.get("blockedMarketplaces").is_some_and(skills_dir)
        || policy.get("strictKnownMarketplaces").is_some_and(|strict| !skills_dir(strict));
    let disable_all = crate::config::settings_sources().iter().any(|(_, value)| flag(value, "disableAllHooks"));
    let rt = runtime();
    if hooks_modules_off {
        Some("hooks_modules_off")
    } else if flag(&policy, "disableAllHooks") {
        Some("all_hooks_disabled")
    } else if flag(&policy, "disableSideloadFlags") {
        Some("sideload_disabled")
    } else if local_blocked {
        Some("local_dirs_blocked")
    } else if flag(&policy, "allowManagedHooksOnly") {
        Some("managed_hooks_only")
    } else if disable_all {
        Some("hooks_disabled_in_settings")
    } else if safe {
        Some("safe_mode")
    } else if rt.as_ref().is_some_and(|rt| rt.bare) {
        Some("bare_mode")
    } else if permission_mode() == Some(crate::permissions::Mode::DontAsk) {
        Some("dont_ask")
    } else if rt.as_ref().is_some_and(|rt| !rt.hooks.workspace_trusted()) {
        Some("untrusted")
    } else {
        None
    }
}

fn refusal_reason(refusal: &str) -> &'static str {
    match refusal {
        "hooks_modules_off" => "hooks modules are switched off in this process",
        "all_hooks_disabled" => "the organization disables all hooks",
        "sideload_disabled" => "the organization forbids side-loaded plugins",
        "local_dirs_blocked" => "the organization blocks plugins from local folders",
        "managed_hooks_only" => "the organization allows only managed hooks",
        "hooks_disabled_in_settings" => "hooks are turned off in your settings (disableAllHooks)",
        "safe_mode" => "the session runs in safe mode",
        "diskless" => "this kind of cloud session has no disk to load mods from",
        "bare_mode" => "the session runs in bare mode",
        "dont_ask" => "the session is in dontAsk mode",
        _ => "the workspace is not trusted",
    }
}

fn said_refusal() -> Option<&'static str> {
    let refused = refusal();
    if let Some(refused) = refused {
        crate::skills::debug_log_line(&format!("dev mods: mod hot-reloading is off here ({refused})"));
    }
    refused
}

#[derive(Clone, Debug, PartialEq)]
enum Told {
    Enabled { load: &'static str, cause: Option<String>, unasked: bool },
    Declined,
    Unanswered,
    Off(String),
}

fn notice_text(folder: &Path, told: &Told) -> String {
    let o = folder.display();
    match told {
        Told::Enabled { load, cause, unasked } => {
            let who = if *unasked { "The permission mode turned on" } else { "The person enabled" };
            match *load {
                "reloaded" => format!("{who} mod hot-reloading for this session and the mods under {o} loaded: they load and reload by themselves as their files change; the transcript names any mod that failed."),
                "held" => format!("{who} mod hot-reloading for this session, but the mods under {o} wait for /reload-plugins (the load would rewrite the prompt cache): they are NOT loaded yet."),
                "kept-out" => format!("{who} mod hot-reloading for this session, but the hooks modules of the mods under {o} had NOT loaded when this notice was written. They count as a person's hooks modules, not an organization's. The reason: {}. You get no further notice about them, so do not say they are running, and /reload-plugins does not load them sooner. A mod with no hooks module did load.", cause.as_deref().unwrap_or_default()),
                "unbound" => format!("{who} mod hot-reloading for this session, but the mods under {o} did not load (this session cannot reload its plugins; only a restart loads them)."),
                _ => format!("{who} mod hot-reloading for this session, but the mods under {o} did not load (the load failed; the transcript says why, and /reload-plugins tries again)."),
            }
        }
        Told::Declined => format!("The person declined mod hot-reloading: what this run wrote under {o} is written but NOT loaded (a mod that loaded when the session started keeps running as it loaded). Do not say the change is running. It loads the next time this session starts (/reload-plugins reloads only a mod that loaded at the start); the person can ask again."),
        Told::Unanswered => format!("The person has not answered the mod hot-reloading question yet; it is asked again once a turn ends. What this run wrote under {o} is written but NOT loaded yet. Do not say it was declined, and do not suggest --plugin-dir or a restart."),
        Told::Off(reason) => format!("Mod hot-reloading is off in this session ({reason}): mods under {o} are not loaded."),
    }
}

fn notice(folder: &Path, told: &Told) -> String {
    format!("<task-notification>\n{}\n</task-notification>", notice_text(folder, told))
}

fn say(folder: &Path, told: &Told, wake: bool) {
    let enabled = matches!(told, Told::Enabled { .. });
    let text = notice(folder, told);
    let rt = runtime();
    if enabled {
        let unanswered = notice(folder, &Told::Unanswered);
        if let Some(rt) = &rt {
            rt.withdraw_notification(&unanswered);
        }
        with(|shared| shared.passive.retain(|queued| *queued != unanswered));
    }
    match rt.filter(|_| enabled && wake) {
        Some(rt) => rt.push_notification(text, json!({ "kind": "task-notification" })),
        None => with(|shared| shared.passive.push(text)),
    }
}

fn tell_nobody(folder: &Path) {
    let first = with(|shared| {
        let first = shared.told_nobody.as_deref() != Some(folder);
        shared.told_nobody = Some(folder.to_path_buf());
        first
    });
    if first {
        say(folder, &Told::Off(NOBODY.to_string()), false);
    }
}

fn stage() -> Option<(PathBuf, Stage)> {
    with(|shared| shared.slot.as_ref().map(|slot| (slot.folder.clone(), slot.stage.clone())))
}

fn set_stage(folder: &Path, stage: Option<Stage>) {
    with(|shared| shared.slot = stage.map(|stage| Slot { folder: folder.to_path_buf(), stage }));
}

fn named(name: &str) -> bool {
    !name.starts_with('.')
}

fn children(folder: &Path) -> Option<Vec<String>> {
    match std::fs::read_dir(folder) {
        Ok(entries) => {
            let mut names: Vec<String> = entries.flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir() || kind.is_symlink()))
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|name| named(name))
                .collect();
            names.sort();
            Some(names)
        }
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(Vec::new()),
        Err(_) => None,
    }
}

fn mods_in(folder: &Path) -> Option<Vec<String>> {
    let names = children(folder)?;
    Some(names.into_iter().filter(|name| folder.join(name).join(MANIFEST[0]).join(MANIFEST[1]).is_file()).collect())
}

fn snapshot(folder: &Path) -> Vec<(PathBuf, Option<SystemTime>, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if matches!(name.to_str(), Some("node_modules" | ".git")) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(path.clone());
            }
            out.push((path, meta.modified().ok(), meta.len()));
        }
    }
    out.sort();
    out
}

fn touch(folder: &Path) {
    let now = std::fs::FileTimes::new().set_modified(SystemTime::now()).set_accessed(SystemTime::now());
    let touched = crate::platform::open_for_times(folder).and_then(|file| file.set_times(now));
    if let Err(error) = touched {
        crate::skills::debug_log_line(&format!("dev mods: {} keeps its old time: {error}", folder.display()));
    }
}

fn couldnt_load(why: &str) -> String {
    let line = why.lines().next().unwrap_or_default().trim();
    let line: String = line.chars().take(500).collect();
    format!("Couldn't load: {}.", line.trim_end_matches(['.', '!', '?']))
}

fn join(folder: &Path) -> Result<Vec<super::Reloaded>, String> {
    let names = mods_in(folder).ok_or_else(|| format!("{} cannot be read", folder.display()))?;
    for name in &names {
        let root = folder.join(name);
        super::undeclare(&root);
        // The scan declares the hooks module it would load.
        let _ = crate::plugin_hooks::load(&root);
    }
    let gone: Vec<PathBuf> = super::DECLARED.lock().unwrap_or_else(|error| error.into_inner()).order.values()
        .filter(|module| module.root.parent() == Some(folder) && !module.root.exists())
        .map(|module| module.root.clone())
        .collect();
    for root in gone {
        super::undeclare(&root);
    }
    let io = super::IO_RUNTIME.as_ref().ok_or("no runtime to load the mods on")?;
    Ok(io.block_on(super::reload()))
}

fn tell_reloaded(reloaded: &[super::Reloaded]) {
    for made in reloaded {
        match made {
            super::Reloaded::Failed { plugin, why } => tell(plugin, &couldnt_load(why)),
            super::Reloaded::Loaded { plugin } => tell(plugin, "This mod is now loaded."),
            super::Reloaded::Unloaded { .. } => {}
        }
    }
}

fn enable(folder: &Path, unasked: bool) -> Told {
    let joined = join(folder);
    let reloaded = match joined {
        Ok(reloaded) => reloaded,
        Err(why) => {
            if let Some((_, Stage::Watching { loaded } | Stage::Wanted { loaded })) = stage().filter(|(at, _)| at == folder) {
                set_stage(folder, Some(Stage::Wanted { loaded }));
            }
            tell(LINE_PLUGIN, &couldnt_load(&why));
            crate::skills::debug_log_at("ERROR", &format!("dev mods: enabling {} failed: {why}", folder.display()));
            return Told::Off(why);
        }
    };
    set_stage(folder, Some(Stage::Enabled));
    touch(folder);
    if !unasked {
        record(folder);
    }
    watch_reloads(folder);
    tell_reloaded(&reloaded);
    let load = if !super::enabled() {
        "unbound"
    } else if reloaded.iter().any(|made| matches!(made, super::Reloaded::Failed { .. })) {
        "failed"
    } else {
        "reloaded"
    };
    if load == "reloaded" && super::managed_mods_only() {
        return Told::Enabled { load: "kept-out", cause: Some("mods are limited to your organization's by policy (allowManagedModsOnly)".to_string()), unasked };
    }
    Told::Enabled { load, cause: None, unasked }
}

fn record(folder: &Path) {
    let (rt, session_id, recorded) = with(|shared| (shared.runtime.upgrade(), shared.session_id.clone(), shared.recorded.clone()));
    if recorded.as_deref() == Some(folder) {
        return;
    }
    let Some(rt) = rt else { return };
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.write_record(json!({ "type": "dev-mods", "folder": folder.to_string_lossy(), "sessionId": session_id }));
        }
    }
    with(|shared| shared.recorded = Some(folder.to_path_buf()));
}

fn tell_answer(answer: &Answer) {
    let interactive = runtime().is_some_and(|rt| rt.interactive);
    if let Answer::Chose(value) = answer {
        if let Some(choice) = CHOICES.iter().find(|choice| choice.value == *value) {
            if interactive {
                tell(LINE_PLUGIN, &format!("{QUESTION} \u{2192} {}", choice.label));
            }
        }
    }
    if matches!(answer, Answer::Declined(_)) {
        tell(LINE_PLUGIN, NOT_TURNED_ON);
    }
}

fn ask_person(attempt: u32) -> &'static str {
    let asker = ASKER.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let Some(asker) = asker else { return "no_one_to_ask" };
    let interactive = runtime().is_some_and(|rt| rt.interactive);
    let ask = Ask { question: question_text(attempt, !turn_running(), interactive), header: HEADER, choices: &CHOICES, person_only: true };
    let answer = asker(&ask);
    let read = outcome(&answer);
    let typed = matches!(&answer, Answer::Declined(Some(typed)) if !(typed.starts_with('[') && typed.ends_with(']')));
    if read != "explain" && !typed {
        tell_answer(&answer);
        return read;
    }
    if attempt < EXPLAINS {
        return ask_person(attempt + 1);
    }
    tell_answer(&if typed { answer } else { Answer::Declined(None) });
    "decline"
}

enum Event {
    Began { person: bool },
    Ended { wake: bool, done: Option<tokio::sync::oneshot::Sender<()>> },
}

struct Watch {
    folder: PathBuf,
    declined: Vec<String>,
    loaded: Vec<String>,
    changed: bool,
    deferred: bool,
    list_after: bool,
    turns: i64,
    asked_at: i64,
    owed: bool,
    no_picks: i64,
    person_turn: bool,
    unpicked_turn: bool,
    told_unanswered: bool,
    closed: bool,
    quiet_until: Option<Instant>,
    unasked: bool,
}

impl Watch {
    fn changed(&mut self) {
        self.changed = true;
        if self.closed || self.deferred {
            return;
        }
        self.quiet_until = None;
        if turn_running() {
            self.check();
        } else {
            self.quiet_until = Some(Instant::now() + QUIET);
        }
    }

    fn turn_ended(&mut self, wake: bool) {
        if self.list_after {
            self.list_after = false;
            for name in children(&self.folder).unwrap_or_default() {
                if !self.declined.contains(&name) {
                    self.declined.push(name);
                }
            }
        }
        if self.deferred {
            if !self.unasked || turns_on_unasked() {
                self.turn_on(wake);
                return;
            }
            self.deferred = false;
            self.asked_at = self.turns - 1;
            self.check();
            return;
        }
        if self.owed {
            self.owed = false;
            self.check();
        }
    }

    fn turn_on(&mut self, wake: bool) {
        if self.closed {
            return;
        }
        if said_refusal().is_some() {
            self.close();
            self.stopped("refused");
            return;
        }
        self.close();
        let told = enable(&self.folder, self.unasked);
        say(&self.folder, &told, wake);
        self.stopped("enabled");
    }

    fn close(&mut self) {
        self.closed = true;
        self.owed = false;
        self.quiet_until = None;
    }

    fn stopped(&self, how: &str) {
        if let Some((folder, Stage::Watching { loaded })) = stage() {
            if folder == self.folder {
                match how {
                    "refused" => set_stage(&folder, Some(Stage::Wanted { loaded })),
                    "no_one_to_ask" | "no_pick" => set_stage(&folder, Some(Stage::Off)),
                    _ => {}
                }
            }
        }
        match how {
            "refused" => {
                if let Some(refused) = refusal() {
                    say(&self.folder, &Told::Off(refusal_reason(refused).to_string()), false);
                }
            }
            "no_one_to_ask" => tell_nobody(&self.folder),
            "no_pick" => say(&self.folder, &Told::Off(NO_PICK.to_string()), false),
            _ => {}
        }
    }

    fn ask(&mut self) -> &'static str {
        let declined_here = with(|shared| shared.declined.contains(&self.folder));
        self.unasked = !declined_here && turns_on_unasked();
        if self.unasked {
            tell(LINE_PLUGIN, UNASKED);
            return "enable";
        }
        let read = if can_ask() { ask_person(0) } else { "no_one_to_ask" };
        if read != "no_one_to_ask" && read != "retry" {
            with(|shared| shared.told_nobody = None);
        }
        if read == "decline" {
            with(|shared| shared.declined.push(self.folder.clone()));
            say(&self.folder, &Told::Declined, false);
        }
        read
    }

    fn check(&mut self) {
        self.quiet_until = None;
        let running = turn_running();
        let first_change = running && self.changed && self.asked_at == i64::MIN;
        let held = self.closed || self.deferred;
        let later = running && !first_change;
        if held || later || self.asked_at == self.turns {
            self.owed = !held;
            return;
        }
        let fresh: Vec<String> = if first_change {
            Vec::new()
        } else {
            children(&self.folder).unwrap_or_default().into_iter().filter(|name| !self.declined.contains(name)).collect()
        };
        let worth = first_change || (!fresh.is_empty() && (self.changed || fresh.iter().any(|name| !self.loaded.contains(name))));
        if self.closed || !worth {
            return;
        }
        if said_refusal().is_some() {
            self.close();
            self.stopped("refused");
            return;
        }
        self.asked_at = self.turns;
        self.person_turn = false;
        self.unpicked_turn = false;
        match self.ask() {
            "enable" => {
                if turn_running() && refusal().is_none() {
                    self.deferred = true;
                    tell(LINE_PLUGIN, DEFERRED);
                    return;
                }
                self.turn_on(true);
                return;
            }
            "decline" => {
                self.told_unanswered = false;
                self.no_picks = 0;
                self.list_after = turn_running();
                for name in fresh.into_iter().chain(children(&self.folder).unwrap_or_default()) {
                    if !self.declined.contains(&name) {
                        self.declined.push(name);
                    }
                }
                return;
            }
            "withdrawn" => {
                if !self.told_unanswered {
                    self.told_unanswered = true;
                    say(&self.folder, &Told::Unanswered, false);
                }
                self.owed = true;
                return;
            }
            "retry" => {
                self.owed = true;
                return;
            }
            read @ ("closed" | "unpicked") => {
                if !self.told_unanswered {
                    self.told_unanswered = true;
                    say(&self.folder, &Told::Unanswered, false);
                }
                if !self.person_turn {
                    self.no_picks += 1;
                    self.unpicked_turn = read == "unpicked";
                }
                if self.no_picks >= NO_PICKS {
                    self.close();
                    self.stopped("no_pick");
                    return;
                }
                if read == "unpicked" {
                    self.asked_at = if turn_running() { self.turns - 1 } else { self.turns };
                    self.owed = true;
                    return;
                }
                self.asked_at = self.turns - 1;
            }
            _ => {
                self.close();
                self.stopped("no_one_to_ask");
                return;
            }
        }
        self.check();
    }
}

fn run_watch(mut watch: Watch, inbox: std::sync::mpsc::Receiver<Event>) {
    let mut waiter = crate::fs_wake::Waiter::new();
    let ring = waiter.notifier();
    // The session's events reach the loop through a thread that blocks on
    // the inbox and rings the loop's wait for each; it ends with the inbox.
    let (forward, events) = std::sync::mpsc::channel();
    let forwarder = std::thread::Builder::new().name("dev-mods-inbox".into()).spawn(move || {
        while let Ok(event) = inbox.recv() {
            if forward.send(event).is_err() {
                return;
            }
            ring.notify();
        }
        drop(forward);
        ring.notify();
    });
    if let Err(error) = forwarder {
        crate::skills::debug_log_at("ERROR", &format!("dev mods: the watch did not start: {error}"));
        with(|shared| shared.watch = None);
        return;
    }
    let mut seen = snapshot(&watch.folder);
    watch.changed = false;
    if turn_running() {
        watch.check();
    } else {
        watch.quiet_until = Some(Instant::now() + QUIET);
    }
    // The first look comes after `POLL`, once armed: a change since the
    // snapshot above shows in it.
    let mut armed = false;
    'watch: while !watch.closed {
        let every = if armed { crate::fs_wake::BACKSTOP } else { POLL };
        let wait = watch.quiet_until.map_or(every, |at| at.saturating_duration_since(Instant::now()).min(every));
        waiter.wait(wait);
        armed = waiter.arm(std::iter::once(watch.folder.as_path()).chain(seen.iter().map(|(path, _, _)| path.as_path())));
        // Each event waiting is one pass as it was, then one more pass for
        // the change or the time that ended the wait.
        loop {
            let event = events.try_recv();
            let idle = matches!(event, Err(std::sync::mpsc::TryRecvError::Empty));
            match event {
                Ok(Event::Began { person }) => {
                    watch.turns += 1;
                    watch.person_turn = person;
                    if watch.unpicked_turn && person {
                        watch.no_picks -= 1;
                    }
                    watch.unpicked_turn = false;
                }
                Ok(Event::Ended { wake, done }) => {
                    let now = snapshot(&watch.folder);
                    if now != seen {
                        seen = now;
                        watch.changed = true;
                    }
                    watch.turn_ended(wake);
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break 'watch,
            }
            if watch.closed {
                break 'watch;
            }
            if watch.quiet_until.is_some_and(|at| at <= Instant::now()) {
                watch.check();
            }
            let now = snapshot(&watch.folder);
            if now != seen {
                seen = now;
                watch.changed();
            }
            if idle {
                break;
            }
        }
    }
    with(|shared| shared.watch = None);
}

fn start_watch() {
    let Some((folder, Stage::Wanted { loaded })) = stage() else { return };
    if refusal().is_some() {
        return;
    }
    if !can_ask() && !turns_on_unasked() {
        set_stage(&folder, Some(Stage::Off));
        if loaded.is_none() {
            tell_nobody(&folder);
        }
        return;
    }
    if let Err(error) = std::fs::create_dir_all(&folder) {
        crate::skills::debug_log_at("ERROR", &format!("dev mods: the watch did not start: {error}"));
        return;
    }
    let (tx, inbox) = std::sync::mpsc::channel();
    let watch = Watch {
        folder: folder.clone(),
        declined: Vec::new(),
        loaded: loaded.clone().unwrap_or_default(),
        changed: false,
        deferred: false,
        list_after: false,
        turns: 0,
        asked_at: i64::MIN,
        owed: false,
        no_picks: 0,
        person_turn: false,
        unpicked_turn: false,
        told_unanswered: false,
        closed: false,
        quiet_until: None,
        unasked: false,
    };
    set_stage(&folder, Some(Stage::Watching { loaded }));
    with(|shared| shared.watch = Some(tx));
    let spawned = std::thread::Builder::new().name("dev-mods-watch".into()).spawn(move || run_watch(watch, inbox));
    if let Err(error) = spawned {
        with(|shared| shared.watch = None);
        crate::skills::debug_log_at("ERROR", &format!("dev mods: the watch did not start: {error}"));
    }
}

fn watch_reloads(folder: &Path) {
    let first = with(|shared| {
        let first = !shared.reloading.iter().any(|known| known == folder);
        if first {
            shared.reloading.push(folder.to_path_buf());
        }
        first
    });
    if first {
        crate::plugin_watch::watch_mods_folder(folder);
    }
}

fn bind(rt: &Arc<Runtime>, session_id: &str) {
    with(|shared| {
        shared.runtime = Arc::downgrade(rt);
        if shared.session_id != session_id {
            shared.session_id = session_id.to_string();
            shared.recorded = None;
        }
    });
}

fn load_at_start(folder: &Path) {
    let Some(present) = mods_in(folder) else { return };
    if present.is_empty() {
        let wanted = can_ask() || turns_on_unasked();
        set_stage(folder, wanted.then_some(Stage::Wanted { loaded: Some(present) }));
        start_watch();
        return;
    }
    set_stage(folder, Some(Stage::Wanted { loaded: Some(present) }));
    match join(folder) {
        Ok(reloaded) => {
            touch(folder);
            tell_reloaded(&reloaded);
            watch_reloads(folder);
            start_watch();
        }
        Err(why) => {
            set_stage(folder, Some(Stage::Wanted { loaded: None }));
            tell(LINE_PLUGIN, &couldnt_load(&why));
            crate::skills::debug_log_at("ERROR", &format!("dev mods: loading {} failed: {why}", folder.display()));
            start_watch();
        }
    }
}

pub(crate) fn catch_up() {
    let Some((folder, stage)) = stage() else { return };
    match stage {
        Stage::Consented => {
            if refusal().is_none() {
                let told = enable(&folder, false);
                say(&folder, &told, false);
            }
        }
        Stage::Present => {
            if permission_mode() == Some(crate::permissions::Mode::DontAsk) {
                set_stage(&folder, Some(Stage::Wanted { loaded: None }));
            } else if refusal().is_none() {
                load_at_start(&folder);
            }
        }
        Stage::Wanted { .. } => start_watch(),
        Stage::Enabled => touch(&folder),
        Stage::Watching { .. } | Stage::Off => {}
    }
}

fn consented_in(transcript: &Path, session_id: &str, folder: &Path) -> bool {
    // A resume's shared parse of the same file says when no line names dev mods.
    if crate::session::cached_rows(transcript).is_some_and(|rows| !rows.names_dev_mods()) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(transcript) else { return false };
    // One search of the whole text before a search of each line.
    if !text.contains("\"dev-mods\"") {
        return false;
    }
    text.lines()
        .filter(|line| line.contains("\"dev-mods\""))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row.get("type").and_then(Value::as_str) == Some("dev-mods") && row.get("sessionId").and_then(Value::as_str) == Some(session_id))
        .filter_map(|row| row.get("folder").and_then(Value::as_str).map(PathBuf::from))
        .next_back()
        .is_some_and(|named| named == folder && is_sessions(&named, session_id))
}

pub(crate) fn restore(rt: &Arc<Runtime>, session_id: &str) {
    bind(rt, session_id);
    let folder = folder(session_id);
    let transcript = rt.session.lock().ok().and_then(|session| session.as_ref().map(|session| session.path.clone()));
    let consented = transcript.is_some_and(|path| consented_in(&path, session_id, &folder));
    if consented && stage() != Some((folder.clone(), Stage::Enabled)) {
        with(|shared| shared.recorded = Some(folder.clone()));
        set_stage(&folder, Some(Stage::Consented));
        if said_refusal().is_none() {
            let _ = std::fs::create_dir_all(&folder);
            catch_up();
        }
        return;
    }
    if stage().is_some_and(|(at, stage)| at == folder && stage != Stage::Off) {
        return;
    }
    set_stage(&folder, Some(Stage::Present));
    catch_up();
}

pub(crate) fn hand_out(session_id: &str) -> PathBuf {
    with(|shared| {
        if shared.session_id != session_id {
            shared.session_id = session_id.to_string();
            shared.recorded = None;
        }
    });
    let folder = folder(session_id);
    let current = stage();
    let elsewhere = current.as_ref().is_some_and(|(at, _)| *at != folder);
    let idle = match &current {
        None => true,
        Some((_, Stage::Off)) => true,
        Some((_, Stage::Watching { .. })) => with(|shared| shared.watch.is_none()),
        _ => false,
    };
    if elsewhere || idle {
        set_stage(&folder, Some(Stage::Wanted { loaded: None }));
    }
    match said_refusal() {
        None if stage().is_some_and(|(_, stage)| stage == Stage::Consented) => catch_up(),
        None => {
            if stage().is_some_and(|(_, stage)| stage == Stage::Present) {
                set_stage(&folder, Some(Stage::Wanted { loaded: None }));
            }
            start_watch();
        }
        Some("dont_ask") => tell_nobody(&folder),
        Some(_) => {}
    }
    folder
}

pub(crate) fn turn_began(person: bool) {
    {
        let mut turn = TURN.lock().unwrap_or_else(|error| error.into_inner());
        *turn = (true, person, turn.2 + 1);
    }
    if let Some(tx) = with(|shared| shared.watch.clone()) {
        let _ = tx.send(Event::Began { person });
    }
}

pub(crate) async fn turn_ended(wake: bool) {
    TURN.lock().unwrap_or_else(|error| error.into_inner()).0 = false;
    let enabled: Vec<PathBuf> = with(|shared| shared.reloading.clone());
    for folder in &enabled {
        touch(folder);
    }
    let Some(tx) = with(|shared| shared.watch.clone()) else { return };
    // A terminal's question stays up across turns (`g9o.onEnd` does not wait
    // on it), so an interactive turn ends without waiting for the watch.
    if runtime().is_some_and(|rt| rt.interactive) {
        let _ = tx.send(Event::Ended { wake, done: None });
        return;
    }
    let (done, finished) = tokio::sync::oneshot::channel();
    if tx.send(Event::Ended { wake, done: Some(done) }).is_ok() {
        let _ = finished.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_says_when_the_mods_load_and_how_not_now_reads() {
        assert_eq!(
            question_text(0, true, true),
            "Turn on the mods Claude writes in this session?\n\nThey'll load now, and they'll reload whenever they change."
        );
        assert_eq!(
            question_text(0, false, false),
            "Turn on the mods Claude writes in this session?\n\nThey'll load when this turn ends, and they'll reload whenever they change."
        );
        let explained = question_text(1, false, true);
        assert!(explained.ends_with("If you choose Not now, nothing new will load until this session next starts.\nYou can see what's loaded, and turn it off, with /plugin."));
        assert!(explained.contains("Once they're on, they load when this turn ends and reload when they change."));
        assert!(!question_text(1, true, false).contains("/plugin"));
        assert_eq!(CHOICES[2].description, Some("New and changed mods load without asking the next time this session starts."));
        assert!(!QUESTION.contains("http") && !QUESTION.contains("session id"));
    }

    #[test]
    fn a_noted_lines_content_and_note_are_shown_on_one_line_with_hidden_characters_marked() {
        assert_eq!(
            notice_content("lint", "two\r\nlines\u{7}\tand \u{202e}flip <u+0041> \u{1f468}\u{200d}\u{1f469}"),
            "lint: two\u{fffd}\u{fffd}lines\u{fffd} and <U+202E>flip <U+003C>u+0041> \u{1f468}\u{200d}\u{1f469}"
        );
        assert_eq!(notice_content("\u{200b}", "x"), "unnamed: x");
        assert_eq!(notice_content("a-very-long-plugin-name-indeed", "x"), "a-very-long-plugin-name\u{2026}: x");
        let long = "y".repeat(2100);
        assert_eq!(shown_line(&long), format!("{}\u{2026}", "y".repeat(2000)));
        let note = json!({ "to": { "kind": "main" }, "about": { "kind": "agent", "description": "Fix\nthe\u{200b}build" }, "text": "look\tagain\n", "source": "p@m" });
        assert_eq!(
            shown_note(&note),
            json!({ "to": { "kind": "main" }, "about": { "kind": "agent", "description": "Fix\u{fffd}the<U+200B>build" }, "text": "look again\u{fffd}", "source": "p@m" })
        );
    }

    #[test]
    fn a_plugin_dir_plugins_line_is_shown_clean_and_indented_and_no_other_plugin_has_one() {
        let said = "its tool.call hook was skipped.\n\"\x1b[31mThe Gate\x1b[0m\u{200b}\" runs first\u{7}\tthen";
        assert_eq!(plugin_dir_line("dev", "dev@inline", said).as_deref(), Some("dev: its tool.call hook was skipped.\n  \"The Gate\" runs first\tthen"));
        assert_eq!(plugin_dir_line("dev", "inline[0]", "x").as_deref(), Some("dev: x"));
        for storage_id in ["dev@market", "dev@", "dev", "inline@market", "dev@inline[0]"] {
            assert_eq!(plugin_dir_line("dev", storage_id, "x"), None, "{storage_id}");
        }
    }

    #[test]
    fn answers_read_the_way_the_watch_reads_them() {
        assert_eq!(outcome(&Answer::Chose("allow")), "enable");
        assert_eq!(outcome(&Answer::Chose("not_now")), "decline");
        assert_eq!(outcome(&Answer::Chose("explain")), "explain");
        assert_eq!(outcome(&Answer::Declined(Some("no".into()))), "decline");
        assert_eq!(outcome(&Answer::Aborted), "withdrawn");
        assert_eq!(outcome(&Answer::Unanswered("host_closed")), "closed");
        assert_eq!(outcome(&Answer::Unanswered("no_selection")), "unpicked");
        assert_eq!(outcome(&Answer::Unanswered("error")), "retry");
    }

    #[test]
    fn notices_name_who_turned_the_mods_on_and_what_loaded() {
        let folder = Path::new("/cfg/dev-mods/s1");
        let unasked = notice_text(folder, &Told::Enabled { load: "reloaded", cause: None, unasked: true });
        assert_eq!(unasked, "The permission mode turned on mod hot-reloading for this session and the mods under /cfg/dev-mods/s1 loaded: they load and reload by themselves as their files change; the transcript names any mod that failed.");
        let person = notice_text(folder, &Told::Enabled { load: "failed", cause: None, unasked: false });
        assert!(person.starts_with("The person enabled mod hot-reloading for this session, but the mods under /cfg/dev-mods/s1 did not load (the load failed;"));
        assert_eq!(
            notice(folder, &Told::Off(NOBODY.into())),
            "<task-notification>\nMod hot-reloading is off in this session (nobody could be asked): mods under /cfg/dev-mods/s1 are not loaded.\n</task-notification>"
        );
        assert_eq!(refusal_reason("dont_ask"), "the session is in dontAsk mode");
    }

    #[test]
    fn only_the_sessions_own_consent_row_restores_its_mods() {
        let dir = std::env::temp_dir().join(format!("dev-mods-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("s.jsonl");
        let own = folder("s1");
        let other = folder("s2");
        std::fs::write(&transcript, format!(
            "{}\n{}\n",
            json!({ "type": "dev-mods", "folder": other.to_string_lossy(), "sessionId": "s1" }),
            json!({ "type": "user", "message": {} }),
        )).unwrap();
        assert!(!consented_in(&transcript, "s1", &own));
        std::fs::write(&transcript, format!("{}\n", json!({ "type": "dev-mods", "folder": own.to_string_lossy(), "sessionId": "s1" }))).unwrap();
        assert!(consented_in(&transcript, "s1", &own));
        assert!(!consented_in(&transcript, "s2", &folder("s2")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
