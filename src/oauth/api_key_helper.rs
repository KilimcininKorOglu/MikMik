use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::Value;

const DEFAULT_TTL_MS: i64 = 300_000;
const EXPIRY_MARGIN_MS: f64 = 30_000.0;
const MAX_KEY_LENGTH: usize = 16_384;
const RUN_TIMEOUT: Duration = Duration::from_millis(600_000);
pub const FAILED: &str = " ";
const TTL_VAR: &str = "CLAUDE_CODE_API_KEY_HELPER_TTL_MS";

fn ttl_ms() -> i64 {
    ttl_from(crate::env_registry::env_int(TTL_VAR))
}

fn ttl_from(value: Option<i64>) -> i64 {
    match value {
        Some(ms) if ms >= 0 => ms,
        Some(ms) => {
            crate::skills::debug_log_at("ERROR", &format!("Found {TTL_VAR} env var, but it was not a valid number. Got {ms}"));
            DEFAULT_TTL_MS
        }
        None => DEFAULT_TTL_MS,
    }
}

use crate::util::now_ms_i64 as now_ms;

type Outcome = Result<Option<String>, String>;
type Runner = Arc<dyn Fn() -> Outcome + Send + Sync>;

struct Entry {
    value: String,
    at_ms: i64,
}

#[derive(Default)]
struct Run {
    answer: Mutex<Option<Option<String>>>,
    done: Condvar,
}

impl Run {
    fn wait(&self) -> Option<String> {
        let mut answer = self.answer.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(answer) = answer.as_ref() {
                return answer.clone();
            }
            answer = self.done.wait(answer).unwrap_or_else(|error| error.into_inner());
        }
    }

    fn finish(&self, answer: Option<String>) {
        *self.answer.lock().unwrap_or_else(|error| error.into_inner()) = Some(answer);
        self.done.notify_all();
    }
}

struct Inflight {
    run: Arc<Run>,
    started_at: Option<i64>,
}

#[derive(Default)]
struct State {
    cache: Option<Entry>,
    inflight: Option<Inflight>,
    epoch: u64,
    last_failure: Option<String>,
    held_for_trust: bool,
}

#[derive(Clone, Default)]
struct Cache {
    state: Arc<Mutex<State>>,
}

static CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);

pub(crate) fn jwt_exp(key: &str) -> Option<f64> {
    let token = key.strip_prefix("sk-ant-si-").unwrap_or(key);
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts[1].is_empty() {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1].trim_end_matches('=')).ok()?;
    let claims: Value = serde_json::from_str(&String::from_utf8_lossy(&payload)).ok()?;
    claims.get("exp").and_then(Value::as_f64)
}

fn usable(entry: &Entry, now: i64) -> bool {
    let Some(exp) = jwt_exp(&entry.value) else { return true };
    let until = exp * 1000.0 - EXPIRY_MARGIN_MS;
    entry.at_ms as f64 >= until || (now as f64) < until
}

fn fresh(key: &str, now: i64) -> bool {
    jwt_exp(key).is_none_or(|exp| (now as f64) < exp * 1000.0 - EXPIRY_MARGIN_MS)
}

impl Cache {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn key(&self, ttl: i64, active: bool, runner: &Runner) -> Option<String> {
        let mut state = self.lock();
        let now = now_ms();
        let cached = state.cache.as_ref().map(|entry| (entry.value.clone(), entry.at_ms, usable(entry, now)));
        let Some((value, at_ms, still_usable)) = cached else {
            let run = self.joined_or_begun(&mut state, runner);
            drop(state);
            return run.wait();
        };
        if active && !still_usable {
            let Some(inflight) = state.inflight.as_mut() else {
                let run = self.begin(&mut state, true, runner);
                drop(state);
                return run.wait();
            };
            inflight.started_at.get_or_insert(now);
            let run = inflight.run.clone();
            drop(state);
            let answer = run.wait();
            if answer.as_deref().is_none_or(|key| fresh(key, now_ms())) {
                return answer;
            }
            let mut state = self.lock();
            let run = self.joined_or_begun(&mut state, runner);
            drop(state);
            return run.wait();
        }
        if now - at_ms < ttl {
            return Some(value);
        }
        if state.inflight.is_none() {
            self.begin(&mut state, false, runner);
        }
        Some(value)
    }

    fn joined_or_begun(&self, state: &mut State, runner: &Runner) -> Arc<Run> {
        match &state.inflight {
            Some(inflight) => inflight.run.clone(),
            None => self.begin(state, true, runner),
        }
    }

    fn begin(&self, state: &mut State, cold: bool, runner: &Runner) -> Arc<Run> {
        let run = Arc::new(Run::default());
        state.inflight = Some(Inflight { run: run.clone(), started_at: cold.then(now_ms) });
        let epoch = state.epoch;
        let (cache, runner, done) = (self.clone(), runner.clone(), run.clone());
        std::thread::spawn(move || {
            let answer = cache.record(epoch, cold, runner());
            done.finish(answer);
        });
        run
    }

    fn record(&self, epoch: u64, cold: bool, outcome: Outcome) -> Option<String> {
        let mut state = self.lock();
        let current = state.epoch == epoch;
        let now = now_ms();
        let answer = match outcome {
            Ok(answer) => {
                if let Some(key) = answer.as_ref().filter(|_| current) {
                    state.cache = Some(Entry { value: key.clone(), at_ms: now });
                    state.last_failure = None;
                }
                answer
            }
            Err(_) if !current => Some(FAILED.into()),
            Err(message) => {
                crate::console::cli_failure(&format!("apiKeyHelper failed: {message}"));
                crate::skills::debug_log_at("ERROR", &format!("Error getting API key from apiKeyHelper: {message}"));
                match state.cache.as_mut().filter(|entry| !cold && entry.value != FAILED) {
                    Some(entry) => {
                        entry.at_ms = now;
                        Some(entry.value.clone())
                    }
                    None => {
                        state.last_failure = Some(message);
                        state.cache = Some(Entry { value: FAILED.into(), at_ms: now });
                        Some(FAILED.into())
                    }
                }
            }
        };
        if current {
            state.inflight = None;
        }
        answer
    }

    fn held_run(&self) -> Option<Arc<Run>> {
        let state = self.lock();
        let inflight = state.inflight.as_ref().filter(|_| state.held_for_trust)?;
        inflight.started_at.map(|_| inflight.run.clone())
    }

    fn clear(&self) {
        let mut state = self.lock();
        state.epoch += 1;
        state.cache = None;
        state.inflight = None;
    }
}

pub fn key(command: &str, headless: bool, active: bool) -> Option<String> {
    let command = command.to_string();
    let runner: Runner = Arc::new(move || run_helper(&command, headless));
    CACHE.key(ttl_ms(), active, &runner)
}

pub fn last_failure() -> Option<String> {
    CACHE.lock().last_failure.clone()
}

pub fn clear() {
    CACHE.clear();
}

pub fn trust_decided(command: &str, active: bool) {
    CACHE.lock().held_for_trust = true;
    let command = command.to_string();
    std::thread::spawn(move || {
        key(&command, false, active);
    });
}

pub fn wait_for_held_run() -> Option<Option<String>> {
    CACHE.held_run().map(|run| run.wait())
}

fn run_helper(command: &str, headless: bool) -> Outcome {
    let sources = crate::config::settings_sources();
    if crate::helper_trust::named_by_folder(&sources, "apiKeyHelper", command) {
        if crate::helper_trust::refused("apiKeyHelper", command) {
            return Ok(None);
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        if !headless && !crate::config::project_trusted(&cwd) {
            crate::skills::debug_log_at(
                "ERROR",
                "apiKeyHelper invoked before trust check: Security: apiKeyHelper executed before workspace trust is confirmed. If you see this message, post in https://github.com/anthropics/claude-code/issues.",
            );
            return Ok(None);
        }
    }
    let (status, stdout, stderr) = run_command(command)?;
    if let Some(failure) = status {
        let stderr = truncate_utf16(crate::env_registry::js_trim(&stderr), 500);
        return Err(if stderr.is_empty() { failure } else { format!("{failure}: {stderr}") });
    }
    let key = crate::env_registry::js_trim(&stdout);
    if key.is_empty() {
        return Err("did not return a value".into());
    }
    if let Some(reason) = unusable_key(key) {
        return Err(format!("returned output that cannot be used as an API key: {reason}. The script must print only the key to stdout."));
    }
    Ok(Some(key.to_string()))
}

pub(crate) fn run_command(command: &str) -> Result<(Option<String>, String, String), String> {
    use std::io::Read;
    use std::process::Stdio;
    let spawned = crate::platform::shell::node_shell(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        return Ok((Some("exited undefined".into()), String::new(), String::new()));
    };
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = reader(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = reader(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + RUN_TIMEOUT;
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break None,
            Ok(Some(status)) => break Some(status.code().map_or("exited undefined".into(), |code| format!("exited {code}"))),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Some("timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    };
    Ok((failure, stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default()))
}

fn truncate_utf16(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > limit {
            return &text[..index];
        }
    }
    text
}

fn unusable_key(key: &str) -> Option<String> {
    let length = key.chars().count();
    let lines = 1 + key.matches('\n').count() + key.matches('\r').count() - key.matches("\r\n").count();
    let size = {
        let chars = if length == 1 { "1 character".to_string() } else { format!("{length} characters") };
        if lines > 1 { format!("{chars} on {lines} lines") } else { chars }
    };
    let at = |kind: &str, index: usize| format!("it contains {kind} at character {} ({size})", index + 1);
    if let Some(index) = key.chars().position(|c| matches!(c, '\n' | '\r')) {
        return Some(at("a line break", index));
    }
    for (index, c) in key.chars().enumerate() {
        let code = c as u32;
        let reason = match code {
            0 => "a NUL byte".to_string(),
            32 | 9 => "whitespace".to_string(),
            0..=31 | 127 => "a control character".to_string(),
            128.. => named_character(code).unwrap_or_else(|| "a non-ASCII character".into()),
            _ => continue,
        };
        return Some(at(&reason, index));
    }
    (length > MAX_KEY_LENGTH).then(|| format!("it is {length} characters long (limit {MAX_KEY_LENGTH})"))
}

fn named_character(code: u32) -> Option<String> {
    let point = format!("U+{code:04X}");
    Some(match code {
        0xFEFF => "a byte-order mark (U+FEFF)".into(),
        0x200B | 0x200C | 0x200D | 0x2060 => format!("a zero-width character ({point})"),
        0xA0 | 0x202F => format!("a no-break space ({point})"),
        0x2018 | 0x2019 | 0x201C | 0x201D => format!("a typographic quote ({point})"),
        0x2013 | 0x2014 => format!("a typographic dash ({point})"),
        0x2026 => "an ellipsis character (U+2026)".into(),
        0x2028 | 0x2029 => format!("a line or paragraph separator ({point})"),
        0xFFFD => "a replacement character (U+FFFD)".into(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn runner(answers: Vec<Outcome>) -> (Runner, Arc<AtomicUsize>) {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let answers = Mutex::new(answers.into_iter());
        let runner: Runner = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            answers.lock().unwrap().next().expect("an answer for every run")
        });
        (runner, runs)
    }

    fn settle(cache: &Cache) {
        let run = cache.lock().inflight.as_ref().map(|inflight| inflight.run.clone());
        if let Some(run) = run {
            run.wait();
        }
    }

    fn jwt(exp_ms: i64) -> String {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{}}}", exp_ms / 1000));
        format!("e30.{claims}.sig")
    }

    #[test]
    fn the_ttl_variable_counts_from_zero_and_a_negative_one_keeps_the_default() {
        assert_eq!(ttl_from(None), 300_000);
        assert_eq!(ttl_from(Some(0)), 0);
        assert_eq!(ttl_from(Some(60_000)), 60_000);
        assert_eq!(ttl_from(Some(-1)), 300_000);
    }

    #[test]
    fn an_answer_is_reused_until_the_ttl_lapses_then_refreshed_behind_the_old_one() {
        let cache = Cache::default();
        let (run, runs) = runner(vec![Ok(Some("first".into())), Ok(Some("second".into()))]);
        assert_eq!(cache.key(60_000, true, &run).as_deref(), Some("first"));
        assert_eq!(cache.key(60_000, true, &run).as_deref(), Some("first"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(cache.key(0, true, &run).as_deref(), Some("first"));
        settle(&cache);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(cache.key(60_000, true, &run).as_deref(), Some("second"));
    }

    #[test]
    fn a_failed_refresh_keeps_the_cached_key_and_a_failed_first_run_caches_the_failure() {
        let cache = Cache::default();
        let (run, _) = runner(vec![Ok(Some("kept".into())), Err("exited 1".into())]);
        cache.key(60_000, true, &run);
        assert_eq!(cache.key(0, true, &run).as_deref(), Some("kept"));
        settle(&cache);
        assert_eq!(cache.key(60_000, true, &run).as_deref(), Some("kept"));
        assert_eq!(cache.lock().last_failure, None);

        let cold = Cache::default();
        let (run, runs) = runner(vec![Err("did not return a value".into())]);
        assert_eq!(cold.key(60_000, true, &run).as_deref(), Some(FAILED));
        assert_eq!(cold.lock().last_failure.as_deref(), Some("did not return a value"));
        assert_eq!(cold.key(60_000, true, &run).as_deref(), Some(FAILED));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_run_held_back_for_trust_caches_nothing() {
        let cache = Cache::default();
        let (run, runs) = runner(vec![Ok(None), Ok(Some("after-trust".into()))]);
        assert_eq!(cache.key(60_000, true, &run), None);
        assert!(cache.lock().cache.is_none());
        assert_eq!(cache.key(60_000, true, &run).as_deref(), Some("after-trust"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_expired_jwt_waits_for_a_new_run_only_when_the_session_sends_it() {
        let now = now_ms();
        let expired = jwt(now + 10_000);
        let renewed = jwt(now + 3_600_000);
        let cache = Cache::default();
        cache.lock().cache = Some(Entry { value: expired.clone(), at_ms: now - 60_000 });
        let (run, _) = runner(vec![Ok(Some(renewed.clone()))]);
        assert_eq!(cache.key(300_000, false, &run).as_deref(), Some(expired.as_str()));
        assert_eq!(cache.key(300_000, true, &run).as_deref(), Some(renewed.as_str()));
    }

    #[test]
    fn a_cleared_cache_runs_the_helper_again_before_answering() {
        let cache = Cache::default();
        let (run, runs) = runner(vec![Ok(Some("rejected".into())), Ok(Some("rotated".into()))]);
        assert_eq!(cache.key(300_000, true, &run).as_deref(), Some("rejected"));
        cache.clear();
        assert_eq!(cache.key(300_000, true, &run).as_deref(), Some("rotated"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_reset_drops_what_an_overtaken_run_brings_back() {
        let cache = Cache::default();
        let epoch = cache.lock().epoch;
        cache.clear();
        assert_eq!(cache.record(epoch, true, Ok(Some("stale".into()))).as_deref(), Some("stale"));
        assert!(cache.lock().cache.is_none());
        assert_eq!(cache.record(epoch, true, Err("exited 1".into())).as_deref(), Some(FAILED));
        assert!(cache.lock().last_failure.is_none());
    }

    #[test]
    fn output_that_cannot_be_a_key_says_where() {
        assert_eq!(unusable_key("sk-ant-key"), None);
        assert_eq!(unusable_key("ab cd").as_deref(), Some("it contains whitespace at character 3 (5 characters)"));
        assert_eq!(unusable_key("ab\ncd").as_deref(), Some("it contains a line break at character 3 (5 characters on 2 lines)"));
        assert_eq!(unusable_key("ab\r\ncd\re").as_deref(), Some("it contains a line break at character 3 (8 characters on 3 lines)"));
        assert_eq!(unusable_key("\u{feff}key").as_deref(), Some("it contains a byte-order mark (U+FEFF) at character 1 (4 characters)"));
        assert_eq!(unusable_key("k\u{2019}y").as_deref(), Some("it contains a typographic quote (U+2019) at character 2 (3 characters)"));
        assert_eq!(unusable_key("k\u{e9}").as_deref(), Some("it contains a non-ASCII character at character 2 (2 characters)"));
        assert_eq!(unusable_key("a\u{1}").as_deref(), Some("it contains a control character at character 2 (2 characters)"));
        let long = "k".repeat(MAX_KEY_LENGTH + 1);
        assert_eq!(unusable_key(&long), Some(format!("it is {} characters long (limit 16384)", MAX_KEY_LENGTH + 1)));
    }

    #[test]
    fn stderr_is_cut_at_utf16_units_without_splitting_a_pair() {
        assert_eq!(truncate_utf16("abc", 2), "ab");
        assert_eq!(truncate_utf16("a\u{1F600}b", 2), "a");
        assert_eq!(truncate_utf16("a\u{1F600}b", 3), "a\u{1F600}");
    }
}
