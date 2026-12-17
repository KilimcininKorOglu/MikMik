use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(2000);
const DETAIL_UNITS: usize = 800;

const KEPT_CLAUDE: &[&str] = &[
    "CLAUDE_JOB_DIR",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_MCP_SERVE_CHILD",
    "CLAUDE_BG_PTY_AUTH",
];

pub(super) fn is_exec(dispatch: &Map<String, Value>) -> bool {
    dispatch.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("exec")
}

pub(super) fn program(launch: &Map<String, Value>) -> Result<Vec<String>, String> {
    let cmd = launch
        .get("cmd")
        .and_then(Value::as_str)
        .filter(|cmd| !cmd.is_empty())
        .ok_or("bad request: launch.cmd must be a string")?;
    let args = match launch.get("args") {
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items.iter().filter_map(Value::as_str),
        _ => return Err("bad request: launch.args must be strings".into()),
    };
    Ok(std::iter::once(cmd).chain(args).map(str::to_string).collect())
}

pub(crate) fn shell_launch(command: &str) -> Value {
    let shell = crate::runtime_env::var("SHELL").ok().filter(|shell| !shell.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    json!({"mode": "exec", "cmd": shell, "args": ["-c", command]})
}

pub(super) fn scrub_env(env: &mut BTreeMap<String, String>) {
    let gateway = env.keys().any(|key| key.ends_with("_BASE_URL"));
    env.retain(|key, _| {
        !(key.starts_with("CLAUDE_") && !KEPT_CLAUDE.contains(&key.as_str()) || key.starts_with("OTEL_"))
    });
    env.remove("BROWSER");
    if gateway {
        env.remove("ANTHROPIC_AUTH_TOKEN");
    }
    env.insert("CLAUDE_PTY_HOST_EXEC".into(), "1".into());
}

pub(super) fn ending(code: Option<i64>, signal: Option<&str>, last_line: &str) -> (&'static str, &'static str, String) {
    if code == Some(0) && signal.is_none() {
        let detail = if last_line.is_empty() { "(no output)".to_string() } else { last_line.to_string() };
        return ("done", "done", detail);
    }
    let interrupted = matches!(signal, Some("SIGINT" | "SIGQUIT"));
    let how = match (code, signal) {
        (Some(code), Some(signal)) => format!("{signal} ({code})"),
        (Some(code), None) => format!("exit {code}"),
        (None, Some(signal)) => signal.to_string(),
        (None, None) => "exited".to_string(),
    };
    let detail = if last_line.is_empty() { how } else { format!("{how} \u{2014} {last_line}") };
    if interrupted {
        ("stopped", "killed", detail)
    } else {
        ("failed", "crashed", detail)
    }
}

pub(crate) fn clip(text: &str, units: usize) -> String {
    let encoded: Vec<u16> = text.encode_utf16().collect();
    if encoded.len() <= units {
        return text.to_string();
    }
    let mut cut = units - 1;
    if (0xd800..=0xdbff).contains(&encoded[cut - 1]) {
        cut -= 1;
    }
    format!("{}\u{2026}", String::from_utf16_lossy(&encoded[..cut]))
}

fn plain(text: &str) -> String {
    static ESCAPES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b[@-Z\\-_]")
            .expect("valid pattern")
    });
    ESCAPES.replace_all(text, "").chars().filter(|c| !c.is_control() || *c == '\t').collect()
}

#[derive(Default)]
struct State {
    partial: String,
    last: String,
    line_start: bool,
    last_output: Option<Instant>,
    written: String,
}

pub(super) struct Tracker {
    short: String,
    state: Mutex<State>,
    disposed: AtomicBool,
}

impl Tracker {
    pub(super) fn start(short: &str) -> Arc<Tracker> {
        let tracker = Arc::new(Tracker {
            short: short.to_string(),
            state: Mutex::new(State { line_start: true, ..State::default() }),
            disposed: AtomicBool::new(false),
        });
        let ticking = Arc::downgrade(&tracker);
        std::thread::spawn(move || loop {
            std::thread::sleep(TICK);
            let Some(tracker) = ticking.upgrade() else { return };
            if tracker.disposed.load(Ordering::SeqCst) {
                return;
            }
            tracker.tick();
        });
        tracker
    }

    pub(super) fn feed(&self, text: &str) {
        static BACKSPACE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\x1b\[\d*D").expect("valid pattern"));
        let text = if text.contains('\x1b') { plain(&BACKSPACE.replace_all(text, "\0")) } else { text.to_string() };
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = text.trim_end_matches('\0').replace('\0', "\n");
        if text.is_empty() {
            return;
        }
        let blocked = {
            let Ok(mut state) = self.state.lock() else { return };
            state.last_output = Some(Instant::now());
            let mut buffer = std::mem::take(&mut state.partial);
            buffer.push_str(&text);
            let mut lines: Vec<&str> = buffer.split('\n').collect();
            let partial = lines.pop().unwrap_or_default().to_string();
            let last = if !partial.trim().is_empty() {
                Some(partial.trim().to_string())
            } else {
                lines.iter().rev().find(|line| !line.trim().is_empty()).map(|line| line.trim().to_string())
            };
            if let Some(last) = last {
                state.last = last;
            }
            state.line_start = partial.is_empty();
            state.partial = if partial.len() > DETAIL_UNITS * 2 {
                let mut cut = partial.len() - DETAIL_UNITS;
                while !partial.is_char_boundary(cut) {
                    cut += 1;
                }
                partial[cut..].to_string()
            } else {
                partial
            };
            state.written.starts_with("blocked|")
        };
        if blocked {
            self.write("working", "active");
        }
    }

    fn tick(&self) {
        let (busy, waiting) = {
            let Ok(state) = self.state.lock() else { return };
            let busy = state.last_output.is_some_and(|at| at.elapsed() < TICK);
            (busy, !state.line_start && !state.last.is_empty())
        };
        if busy {
            self.write("working", "active");
        } else if waiting {
            self.write("blocked", "blocked");
        } else {
            self.write("working", "idle");
        }
    }

    fn write(&self, state_name: &str, tempo: &str) {
        let detail = self.last_line();
        let key = format!("{state_name}|{tempo}|{detail}");
        {
            let Ok(mut state) = self.state.lock() else { return };
            if state.written == key {
                return;
            }
            state.written = key;
        }
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let mut patch = Map::new();
        patch.insert("state".into(), json!(state_name));
        patch.insert("tempo".into(), json!(tempo));
        patch.insert("detail".into(), json!(detail));
        crate::bg::apply_state_if(&self.short, &patch, None, |record| {
            !matches!(record.get("state").and_then(Value::as_str), Some("done" | "failed" | "stopped"))
        });
    }

    pub(super) fn last_line(&self) -> String {
        let last = self.state.lock().map(|state| state.last.clone()).unwrap_or_default();
        clip(&plain(&last), DETAIL_UNITS)
    }

    pub(super) fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ending_words_each_exit_as_the_reference() {
        assert_eq!(ending(Some(0), None, "last line"), ("done", "done", "last line".into()));
        assert_eq!(ending(Some(0), None, ""), ("done", "done", "(no output)".into()));
        assert_eq!(ending(Some(3), None, "boom"), ("failed", "crashed", "exit 3 \u{2014} boom".into()));
        assert_eq!(ending(Some(3), None, ""), ("failed", "crashed", "exit 3".into()));
        assert_eq!(ending(Some(130), Some("SIGINT"), "x"), ("stopped", "killed", "SIGINT (130) \u{2014} x".into()));
    }

    #[test]
    fn scrubbed_env_keeps_only_the_job_variables() {
        let mut env: BTreeMap<String, String> = [
            ("CLAUDE_JOB_DIR", "/j"), ("CLAUDE_CODE_SESSION_KIND", "bg"), ("OTEL_X", "1"),
            ("BROWSER", "true"), ("PATH", "/bin"), ("CLAUDE_BG_PTY_AUTH", "t"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        scrub_env(&mut env);
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(keys, ["CLAUDE_BG_PTY_AUTH", "CLAUDE_JOB_DIR", "CLAUDE_PTY_HOST_EXEC", "PATH"]);
    }
}
