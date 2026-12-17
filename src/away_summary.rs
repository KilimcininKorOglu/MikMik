use crate::agent::RunOptions;
use crate::api::{ContentBlock, Message};
use crate::localcmd::LocalTurn;
use crate::tools::Runtime;
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

pub type Fork = std::result::Result<String, Option<String>>;

pub const PROMPT: &str = "The user stepped away and is coming back. Recap in under 40 words, 1-2 plain sentences, no markdown. Lead with the overall goal and current task, then the one next action. Skip root-cause narrative, fix internals, secondary to-dos, and em-dash tangents.";

pub const TRIGGER_FILE: &str = "recap.trigger";

pub const NOTHING: &str = "Nothing to recap yet \u{2014} send a message first.";
pub const CANCELLED: &str = "Recap cancelled.";
const FAILED: &str = "Couldn't generate a recap. Run with --debug for details.";

const HINT: &str = " (turn off recaps in /config)";
const HINTED: u32 = 3;
const CAP: usize = 400;
const DEFAULT_DELAY_MS: f64 = 180_000.0;
const MIN_DELAY_MS: f64 = 30_000.0;
const DEFAULT_TTL_MS: u64 = 3_600_000;
const MIN_BLUR_MS: f64 = 2_000.0;
const MAX_FAILURES: u32 = 3;
const MIN_USERS: usize = 3;
const MIN_USERS_SINCE: usize = 2;
const POLL: Duration = Duration::from_millis(500);
const STRUCTURED_OUTPUT: &str = "StructuredOutput";

fn env_switch(name: &str) -> Option<bool> {
    match crate::runtime_env::var(name).ok()?.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn enabled() -> bool {
    if let Some(on) = env_switch("CLAUDE_CODE_ENABLE_AWAY_SUMMARY") {
        return on;
    }
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("awaySummaryEnabled").and_then(Value::as_bool))
        != Some(false)
}

static RELOADED: AtomicBool = AtomicBool::new(false);

pub fn settings_reloaded() {
    RELOADED.store(true, Ordering::SeqCst);
}

fn delay_ms() -> f64 {
    let delay = crate::config::growthbook_feature("tengu_sedge_lantern_config")
        .and_then(|config| config.get("delayMs").and_then(Value::as_f64))
        .filter(|delay| delay.is_finite());
    delay.map_or(DEFAULT_DELAY_MS, |delay| delay.max(MIN_DELAY_MS))
}

pub fn request_on_attach(job_dir: &Path) {
    let _ = std::fs::write(job_dir.join(TRIGGER_FILE), "");
}

static MEMORY_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</?(?:cc-memory|cc_memory|ccmemory|CC-MEMORY|CC_MEMORY|CCMEMORY)(?:>|[\s/][^>]{0,1023}>)").unwrap()
});

fn clean(text: &str) -> String {
    MEMORY_TAG.replace_all(text, "").trim_matches(crate::session_title::js_space).to_string()
}

pub fn finish(text: &str) -> String {
    cap(&clean(text))
}

pub fn command_answer(fork: Fork) -> (String, bool) {
    match fork {
        Ok(text) => match finish(&text) {
            text if text.is_empty() => (FAILED.to_string(), true),
            text => (text, false),
        },
        Err(Some(error)) => (clean(&error), true),
        Err(None) => (FAILED.to_string(), true),
    }
}

pub fn recappable(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        message.role == "assistant"
            || (message.role == "user"
                && message.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text { text, .. } if crate::compact::summary_start(text).starts_with(crate::compact::LEAD))
                }))
    })
}

pub async fn print_recap(rt: &Arc<Runtime>, opts: &RunOptions, messages: &[Message], turn: &mut LocalTurn) {
    if !recappable(messages) {
        return;
    }
    let fork = match rt.api.request_scope() {
        Ok(scope) => crate::agent::side_fork(rt, opts, messages, PROMPT, &scope).await,
        Err(_) => Err(None),
    };
    let (text, failed) = command_answer(fork);
    turn.record_text = text.clone();
    turn.result_text = text.clone();
    turn.text = text;
    if failed {
        turn.outcome = Some(json!({ "kind": "failed" }));
    }
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn cap(text: &str) -> String {
    if utf16_len(text) <= CAP {
        return text.to_string();
    }
    let mut units = 0;
    let end = text
        .char_indices()
        .find(|(_, ch)| {
            units += ch.len_utf16();
            units > CAP - 1
        })
        .map_or(text.len(), |(index, _)| index);
    let head = &text[..end];
    let trim = |text: &str| text.trim_end_matches(crate::session_title::js_space).to_string();
    let words = head
        .char_indices()
        .rev()
        .find(|(_, ch)| crate::session_title::js_space(*ch))
        .map_or(String::new(), |(index, _)| trim(&head[..index]));
    let kept = if utf16_len(&words) > CAP / 2 { words } else { trim(head) };
    format!("{kept}\u{2026}")
}

#[derive(Debug, Default, PartialEq)]
pub struct Transcript {
    users: usize,
    users_since_recap: Option<usize>,
    pub ends_in_recap: bool,
    pub structured_recap: bool,
}

impl Transcript {
    pub fn eligible(&self) -> bool {
        self.users >= MIN_USERS && self.users_since_recap.is_none_or(|since| since >= MIN_USERS_SINCE)
    }

    pub fn read(path: &Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let rows: Vec<Value> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        Self::of(&rows)
    }

    fn of(rows: &[Value]) -> Self {
        let messages: Vec<&Value> = rows
            .iter()
            .filter(|row| !flag(row, "isSidechain"))
            .filter(|row| matches!(field(row, "type"), Some("user" | "assistant" | "system" | "attachment")))
            .collect();
        let start = messages
            .iter()
            .rposition(|row| system(row, "compact_boundary"))
            .map_or(0, |index| index + 1);
        let messages = &messages[start..];
        let user = |row: &Value| {
            field(row, "type") == Some("user")
                && !flag(row, "isMeta")
                && !flag(row, "isCompactSummary")
                && !flag(row, "isVirtual")
        };
        let recap = |row: &Value| system(row, "away_summary");
        let mut transcript = Transcript::default();
        for &row in messages {
            if user(row) {
                transcript.users += 1;
                if let Some(since) = transcript.users_since_recap.as_mut() {
                    *since += 1;
                }
            }
            if recap(row) {
                transcript.users_since_recap = Some(0);
            }
        }
        transcript.ends_in_recap = messages.last().is_some_and(|&row| recap(row));
        let mut errored = std::collections::HashSet::new();
        for &row in messages.iter().rev() {
            let blocks = row.pointer("/message/content").and_then(Value::as_array);
            match field(row, "type") {
                Some("user") => {
                    let results = blocks
                        .and_then(|blocks| blocks.first())
                        .is_some_and(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
                        || row.get("toolUseResult").is_some_and(|result| !result.is_null());
                    if results {
                        for block in blocks.into_iter().flatten() {
                            if block.get("type").and_then(Value::as_str) == Some("tool_result")
                                && block.get("is_error").and_then(Value::as_bool) == Some(true)
                            {
                                if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                                    errored.insert(id);
                                }
                            }
                        }
                    } else if user(row) {
                        break;
                    }
                }
                Some("assistant") => {
                    transcript.structured_recap |= blocks.into_iter().flatten().any(|block| {
                        block.get("type").and_then(Value::as_str) == Some("tool_use")
                            && block.get("name").and_then(Value::as_str) == Some(STRUCTURED_OUTPUT)
                            && !block.get("id").and_then(Value::as_str).is_some_and(|id| errored.contains(id))
                            && block.pointer("/input/text").and_then(Value::as_str).is_some_and(|text| !text.is_empty())
                    });
                    if transcript.structured_recap {
                        break;
                    }
                }
                _ => {}
            }
        }
        transcript
    }
}

fn field<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

fn flag(row: &Value, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool) == Some(true)
}

fn system(row: &Value, subtype: &str) -> bool {
    field(row, "type") == Some("system") && field(row, "subtype") == Some(subtype)
}

struct Generation {
    handle: JoinHandle<Fork>,
    forced: bool,
}

struct TriggerWatch {
    path: std::path::PathBuf,
    shared: Arc<TriggerShared>,
    ring: crate::fs_wake::Notifier,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct TriggerShared {
    seen: AtomicBool,
    stop: AtomicBool,
}

impl TriggerWatch {
    fn start(path: std::path::PathBuf) -> Self {
        let shared = Arc::new(TriggerShared::default());
        let mut waiter = crate::fs_wake::Waiter::new();
        let ring = waiter.notifier();
        let thread = {
            let shared = shared.clone();
            let path = path.clone();
            std::thread::Builder::new().name("recap-trigger".into()).spawn(move || {
                // The first look comes after `POLL`, as it always did.
                let mut armed = false;
                loop {
                    if armed {
                        waiter.wait_until(None);
                    } else {
                        waiter.wait(POLL);
                    }
                    if shared.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    armed = waiter.arm([path.as_path()]);
                    if !shared.seen.load(Ordering::SeqCst) && path.exists() {
                        shared.seen.store(true, Ordering::SeqCst);
                        crate::tui::wake();
                    }
                }
            })
        };
        TriggerWatch { path, shared, ring, thread: thread.ok() }
    }

    fn take(&self) -> bool {
        let taken = self.shared.seen.swap(false, Ordering::SeqCst);
        if taken {
            // A file the pass could not remove is seen again.
            self.ring.notify();
        }
        taken
    }
}

impl Drop for TriggerWatch {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            self.ring.notify();
            let _ = thread.join();
        }
    }
}

pub struct Away {
    pub setting: bool,
    enabled: bool,
    loading: bool,
    blurred: bool,
    turn_end: Option<Instant>,
    turn_messages: usize,
    ttl_ms: Option<u64>,
    noted_login: Option<String>,
    blur_at: Option<Instant>,
    deadline: Option<Instant>,
    failures: u32,
    shown: u32,
    generation: Option<Generation>,
    trigger: Option<TriggerWatch>,
    rate_limited: bool,
    command: Option<(String, JoinHandle<Fork>)>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Ask {
    Away,
    Attach,
}

impl Away {
    pub fn new() -> Self {
        Away {
            setting: enabled(),
            enabled: false,
            loading: false,
            blurred: false,
            turn_end: None,
            turn_messages: 0,
            ttl_ms: None,
            noted_login: None,
            blur_at: None,
            deadline: None,
            failures: 0,
            shown: 0,
            generation: None,
            trigger: None,
            rate_limited: false,
            command: None,
        }
    }

    pub fn note_rate_limit(&mut self, info: &Value) {
        self.rate_limited = info.get("status").and_then(Value::as_str).is_some_and(|status| status != "allowed");
    }

    pub fn update(&mut self, able: bool, loading: bool, blurred: bool, now: Instant, turn: impl FnOnce() -> (usize, u64)) {
        if RELOADED.swap(false, Ordering::SeqCst) {
            self.setting = enabled();
        }
        let enabled = able && self.setting;
        let loading_changed = loading != self.loading;
        if !self.loading && loading && !self.generation.as_ref().is_some_and(|generation| generation.forced) {
            self.abort();
        }
        if self.loading && !loading {
            let (messages, ttl_ms) = turn();
            self.turn_end = Some(now);
            self.turn_messages = messages;
            self.ttl_ms = Some(ttl_ms);
            self.noted_login = crate::oauth::noted_login();
            self.failures = 0;
        }
        self.loading = loading;
        let enabled_changed = enabled != self.enabled;
        if enabled_changed {
            self.enabled = enabled;
            if enabled {
                self.focus(blurred, now);
                let polls = crate::bg_rv::background_session().then(|| crate::runtime_env::var_os("CLAUDE_JOB_DIR")).flatten();
                self.trigger = polls.map(|dir| TriggerWatch::start(Path::new(&dir).join(TRIGGER_FILE)));
            } else {
                self.abort();
                self.failures = 0;
                self.blur_at = None;
                self.trigger = None;
            }
        } else if enabled && blurred != self.blurred {
            self.focus(blurred, now);
        }
        self.blurred = blurred;
        if loading_changed || enabled_changed {
            self.schedule(now);
        }
    }

    fn focus(&mut self, blurred: bool, now: Instant) {
        if blurred {
            self.blur_at.get_or_insert(now);
            self.schedule(now);
        } else {
            self.blur_at = None;
            self.deadline = None;
            self.abort();
        }
    }

    fn schedule(&mut self, now: Instant) {
        self.deadline = None;
        if !self.enabled || self.loading {
            return;
        }
        let Some(end) = self.turn_end else { return };
        let since = |at: Instant| now.saturating_duration_since(at).as_millis() as f64;
        let wait = delay_ms().min(self.ttl_ms.unwrap_or(DEFAULT_TTL_MS) as f64 * 0.8);
        let blur_wait = self.blur_at.map_or(0.0, |at| MIN_BLUR_MS - since(at));
        let ms = (wait - since(end)).max(blur_wait).max(0.0);
        self.deadline = Some(now + Duration::from_millis(ms as u64));
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn due(&mut self, now: Instant) -> Option<Ask> {
        if self.deadline.is_some_and(|at| at <= now) {
            self.deadline = None;
            if self.blurred && !self.loading {
                return Some(Ask::Away);
            }
        }
        if !self.loading && self.trigger.as_ref().is_some_and(TriggerWatch::take) {
            let path = &self.trigger.as_ref()?.path;
            if std::fs::remove_file(path).is_ok() {
                return Some(Ask::Attach);
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn watch_trigger_at(&mut self, path: std::path::PathBuf) {
        self.setting = true;
        self.enabled = true;
        self.trigger = Some(TriggerWatch::start(path));
    }

    pub fn gate(&self, ask: Ask, now: Instant) -> Result<(), Option<&'static str>> {
        if !self.enabled {
            return Err(None);
        }
        let (Some(end), Some(ttl)) = (self.turn_end, self.ttl_ms) else {
            return Err(Some("[awaySummary] skipped: cache age unknown"));
        };
        if now.saturating_duration_since(end).as_millis() as f64 > ttl as f64 * 0.9 {
            return Err(Some("[awaySummary] skipped: cache stale"));
        }
        if ask == Ask::Attach {
            return Ok(());
        }
        if self.rate_limited {
            return Err(Some("[awaySummary] skipped: at or near rate limit"));
        }
        Ok(())
    }

    pub fn gate_late(&self, ask: Ask) -> Result<(), &'static str> {
        if ask == Ask::Attach {
            return Ok(());
        }
        if self.generation.is_some() {
            return Err("[awaySummary] skipped: generation in flight");
        }
        if self.failures >= MAX_FAILURES {
            return Err("[awaySummary] skipped: failing repeatedly this turn");
        }
        Ok(())
    }

    pub fn fork_len(&self, current: usize) -> usize {
        if self.turn_end.is_some() { self.turn_messages.min(current) } else { current }
    }

    pub fn noted_login(&self) -> Option<String> {
        self.noted_login.clone()
    }

    pub fn start(&mut self, handle: JoinHandle<Fork>, ask: Ask) {
        self.abort();
        self.generation = Some(Generation { handle, forced: ask == Ask::Attach });
    }

    pub fn has_turn(&self) -> bool {
        self.turn_end.is_some()
    }

    pub fn command_running(&self) -> bool {
        self.command.is_some()
    }

    pub fn start_command(&mut self, args: String, handle: JoinHandle<Fork>) {
        self.command = Some((args, handle));
    }

    pub async fn reap_command(&mut self) -> Option<(String, Fork)> {
        if !self.command.as_ref().is_some_and(|(_, handle)| handle.is_finished()) {
            return None;
        }
        let (args, handle) = self.command.take()?;
        Some((args, handle.await.unwrap_or(Err(None))))
    }

    pub fn cancel_command(&mut self) -> Option<String> {
        let (args, handle) = self.command.take()?;
        handle.abort();
        Some(args)
    }

    fn abort(&mut self) {
        if let Some(generation) = self.generation.take() {
            generation.handle.abort();
        }
    }

    pub async fn reap(&mut self) -> Option<String> {
        if !self.generation.as_ref().is_some_and(|generation| generation.handle.is_finished()) {
            return None;
        }
        let generation = self.generation.take()?;
        let text = generation.handle.await.ok().and_then(Result::ok).map(|text| finish(&text)).filter(|text| !text.is_empty());
        let Some(text) = text else {
            self.failures += 1;
            return None;
        };
        let row = if self.shown < HINTED { format!("{text}{HINT}") } else { text };
        self.shown += 1;
        Some(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> Value {
        json!({"type": "user", "message": {"role": "user", "content": text}})
    }

    #[test]
    fn the_trigger_file_is_watched_off_the_loop_and_taken_between_turns() {
        let dir = std::env::temp_dir().join(format!("recap-trigger-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(TRIGGER_FILE);
        let mut away = Away::new();
        away.watch_trigger_at(path.clone());
        assert_eq!(away.next_due(), None, "an idle background session named a deadline for the trigger look");
        std::thread::sleep(POLL * 2);
        assert!(away.due(Instant::now()).is_none(), "no file, nothing due");

        std::fs::write(&path, "").unwrap();
        let deadline = Instant::now() + POLL * 8;
        while !away.trigger.as_ref().unwrap().shared.seen.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the watch never saw the trigger file");
            std::thread::sleep(Duration::from_millis(20));
        }
        away.loading = true;
        assert!(away.due(Instant::now()).is_none(), "a turn under way leaves the file");
        assert!(path.exists(), "a turn under way leaves the file");
        away.loading = false;
        assert!(away.due(Instant::now()) == Some(Ask::Attach), "the file is taken between turns");
        assert!(!path.exists(), "the taken file is consumed");
        assert!(away.due(Instant::now()).is_none(), "the file is taken once");

        let dropped = Instant::now();
        drop(away);
        assert!(dropped.elapsed() < POLL, "dropping the watch waited out its poll");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn short_text_is_kept_whole() {
        assert_eq!(finish("  Fixing the parser.  "), "Fixing the parser.");
    }

    #[test]
    fn long_text_is_cut_at_a_word() {
        let text = "word ".repeat(100);
        let capped = finish(&text);
        assert!(capped.ends_with("word\u{2026}"));
        assert!(utf16_len(&capped) <= CAP);
    }

    #[test]
    fn long_text_without_spaces_is_cut_hard() {
        let capped = finish(&"x".repeat(500));
        assert_eq!(capped, format!("{}\u{2026}", "x".repeat(399)));
    }

    #[test]
    fn memory_tags_are_dropped() {
        assert_eq!(finish("<cc-memory id=\"1\">Goal</cc-memory> next"), "Goal next");
    }

    #[test]
    fn three_user_messages_make_a_recap_worth_asking() {
        let rows = [user("a"), user("b")];
        assert!(!Transcript::of(&rows).eligible());
        let rows = [user("a"), user("b"), user("c")];
        assert!(Transcript::of(&rows).eligible());
    }

    #[test]
    fn a_recap_waits_for_two_more_user_messages() {
        let recap = json!({"type": "system", "subtype": "away_summary", "content": "r"});
        let rows = [user("a"), user("b"), user("c"), recap.clone()];
        let transcript = Transcript::of(&rows);
        assert!(transcript.ends_in_recap && !transcript.eligible());
        let rows = [user("a"), user("b"), user("c"), recap, user("d"), user("e")];
        assert!(Transcript::of(&rows).eligible());
    }

    #[test]
    fn meta_rows_and_compactions_reset_the_count() {
        let meta = json!({"type": "user", "isMeta": true, "message": {"content": "m"}});
        let boundary = json!({"type": "system", "subtype": "compact_boundary"});
        let rows = [user("a"), user("b"), boundary, user("c"), meta];
        assert_eq!(Transcript::of(&rows).users, 1);
    }

    #[test]
    fn structured_output_recap_counts_until_the_user_writes() {
        let call = json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "t", "name": "StructuredOutput", "input": {"text": "done"}}
        ]}});
        let ok = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t"}]}});
        let failed = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "is_error": true}]}});
        assert!(Transcript::of(&[user("a"), call.clone(), ok]).structured_recap);
        assert!(!Transcript::of(&[user("a"), call.clone(), failed]).structured_recap);
        assert!(!Transcript::of(&[call, user("b")]).structured_recap);
    }

    #[test]
    fn recap_command_answers() {
        assert_eq!(command_answer(Ok(" Goal; next step. ".into())), ("Goal; next step.".into(), false));
        assert_eq!(command_answer(Ok("  ".into())), (FAILED.into(), true));
        assert_eq!(command_answer(Err(None)), (FAILED.into(), true));
        assert_eq!(command_answer(Err(Some("API Error: 400 bad".into()))), ("API Error: 400 bad".into(), true));
    }

    #[test]
    fn only_an_answer_or_a_summary_can_be_recapped() {
        assert!(!recappable(&[Message::user("hi")]));
        assert!(recappable(&[Message::user(format!("{}\n\nsummary", crate::compact::LEAD))]));
        let mut answer = Message::user("done");
        answer.role = "assistant".into();
        assert!(recappable(&[Message::user("hi"), answer]));
    }
}
