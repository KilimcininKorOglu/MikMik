//! Client for `--computer-use-helper` (337 `StdioJsonRpcHelperClient` +
//! `AppCuHelperClient` @384,320,966-384,328,000; literals in 346
//! @83,326,959-83,327,190). One helper per process, spawned on first use from
//! this same binary, one request at a time.
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// 337 `uso`: every request gets this budget.
const REQUEST_TIMEOUT_MS: u64 = 8_000;
/// 337 `w`: extra budget per via point of a drag path.
const VIA_POINT_MS: u64 = 400;
/// 337 `y`: grace between closing stdin and SIGKILL on cancel.
const CANCEL_GRACE: Duration = Duration::from_millis(700);
/// 337 `g` / `v`: restart cooldowns, then a long one.
const RESTART_BACKOFF_MS: [u64; 3] = [0, 1_000, 5_000];
const LONG_BACKOFF_MS: u64 = 60_000;
/// 337 `u` (CRASH_LOOP_COOLDOWN_MS): respawns pause this long after the breaker trips.
const CRASH_LOOP_COOLDOWN: Duration = Duration::from_millis(300_000);
/// A helper that answers nothing this many times in a row is killed, and one
/// that dies this many times without ever answering trips the breaker.
/// [inference: 346 compiles these thresholds in; they are not readable.]
const KILL_AFTER_TIMEOUTS: u32 = 2;
const TRIP_AFTER_CRASHES: u32 = 3;

/// 337 `HelperUnavailableError`: `code` is the reason the session reports.
#[derive(Debug, Clone)]
pub(crate) struct HelperError {
    pub(crate) code: String,
    pub(crate) message: String,
    /// The request never reached a helper, so nothing was sent.
    pub(crate) never_reached: bool,
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HelperError {}

fn unavailable(kind: &str, message: String) -> HelperError {
    // 337 `b`: timeout and helper_exited may have reached the helper.
    let reached = matches!(kind, "timeout" | "helper_exited");
    let code = if matches!(kind, "binary_missing" | "restart_cooldown") { "spi_unavailable" } else { "internal" };
    HelperError { code: code.into(), message, never_reached: !reached }
}

/// 337 `C` (`timeoutForRequest`).
pub(crate) fn timeout_for(method: &str, params: &Value) -> Duration {
    let mut ms = REQUEST_TIMEOUT_MS;
    if method == "dispatchRaw" {
        if let Some(text) = params["text"].as_str() {
            ms += 1_000.max(text.encode_utf16().count() as u64 * 50);
        } else if let Some(via) = params["viaWinLocalPts"].as_array() {
            ms += via.len() as u64 * VIA_POINT_MS;
        }
    }
    Duration::from_millis(ms)
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    answered: bool,
}

#[derive(Default)]
struct Helper {
    running: Option<Running>,
    next_id: u64,
    restart_attempt: usize,
    cooldown_until: Option<Instant>,
    crash_loop_until: Option<Instant>,
    crashes_without_answer: u32,
    consecutive_timeouts: u32,
    binary_missing: bool,
}

static HELPER: LazyLock<Mutex<Helper>> = LazyLock::new(Mutex::default);

impl Helper {
    fn spawn(&mut self) -> Result<&mut Running, HelperError> {
        if self.running.is_none() {
            let exe = std::env::current_exe().map_err(|error| {
                self.binary_missing = true;
                unavailable("binary_missing", error.to_string())
            })?;
            let mut child = crate::runtime_env::command(exe).arg("--computer-use-helper")
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
                .spawn().map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        self.binary_missing = true;
                        return unavailable("binary_missing", error.to_string());
                    }
                    self.backoff();
                    unavailable("spawn_error", error.to_string())
                })?;
            let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
            let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(unavailable("spawn_error", "helper pipes unavailable".into()));
            };
            let (send, lines) = channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if send.send(line).is_err() { break; }
                }
            });
            std::thread::spawn(move || for _ in BufReader::new(stderr).lines().map_while(Result::ok) {});
            self.consecutive_timeouts = 0;
            self.running = Some(Running { child, stdin, lines, answered: false });
        }
        Ok(self.running.as_mut().expect("helper running"))
    }

    fn backoff(&mut self) {
        let wait = match RESTART_BACKOFF_MS.get(self.restart_attempt) {
            Some(ms) => { self.restart_attempt += 1; *ms }
            None => { self.restart_attempt = 0; LONG_BACKOFF_MS }
        };
        self.cooldown_until = Some(Instant::now() + Duration::from_millis(wait));
    }

    /// The helper died on its own: back off, and trip the crash-loop breaker
    /// when it keeps dying without ever answering.
    fn exited(&mut self) {
        let Some(mut running) = self.running.take() else { return };
        let _ = running.child.kill();
        let _ = running.child.wait();
        self.crashes_without_answer = if running.answered { 0 } else { self.crashes_without_answer + 1 };
        if self.crashes_without_answer >= TRIP_AFTER_CRASHES {
            self.crash_loop_until = Some(Instant::now() + CRASH_LOOP_COOLDOWN);
        }
        self.backoff();
    }

    fn call(&mut self, method: &str, params: Value, budget: Duration) -> Result<Value, HelperError> {
        if self.binary_missing {
            return Err(unavailable("binary_missing", "helper binary not present".into()));
        }
        let now = Instant::now();
        if self.crash_loop_until.is_some_and(|until| now < until) {
            return Err(unavailable("crash_loop", "helper paused after repeated crashes".into()));
        }
        if self.crash_loop_until.take().is_some() {
            self.crashes_without_answer = 0;
        }
        if self.cooldown_until.is_some_and(|until| now < until) {
            return Err(unavailable("restart_cooldown", "helper in restart cooldown".into()));
        }
        self.next_id += 1;
        let id = self.next_id;
        let running = self.spawn()?;
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        if writeln!(running.stdin, "{line}").and_then(|()| running.stdin.flush()).is_err() {
            self.exited();
            return Err(unavailable("helper_exited", "helper exited".into()));
        }
        let deadline = Instant::now() + budget;
        loop {
            let running = self.running.as_mut().expect("helper running");
            match running.lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => {
                    let Ok(reply) = serde_json::from_str::<Value>(line.trim()) else { continue };
                    if reply["id"] != id {
                        continue;
                    }
                    running.answered = true;
                    self.consecutive_timeouts = 0;
                    self.crashes_without_answer = 0;
                    if let Some(error) = reply.get("error") {
                        return Err(HelperError {
                            code: error["data"]["code"].as_str().unwrap_or("internal").into(),
                            message: error["message"].as_str().unwrap_or_default().into(),
                            never_reached: false,
                        });
                    }
                    self.restart_attempt = 0;
                    return Ok(reply["result"].clone());
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.consecutive_timeouts += 1;
                    if self.consecutive_timeouts >= KILL_AFTER_TIMEOUTS {
                        // A hung helper: kill it; the next call respawns one.
                        self.consecutive_timeouts = 0;
                        if let Some(mut running) = self.running.take() {
                            let _ = running.child.kill();
                            let _ = running.child.wait();
                        }
                    }
                    return Err(unavailable("timeout", format!("{method} timed out")));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.exited();
                    return Err(unavailable("helper_exited", "helper exited".into()));
                }
            }
        }
    }

    /// 337 `cancelAll` with one request at most in flight: close stdin, then
    /// SIGKILL if the helper has not exited within the grace period.
    fn cancel(&mut self) {
        let Some(Running { mut child, stdin, .. }) = self.running.take() else { return };
        drop(stdin);
        std::thread::spawn(move || {
            let until = Instant::now() + CANCEL_GRACE;
            while Instant::now() < until {
                if matches!(child.try_wait(), Ok(Some(_))) { return; }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

pub(crate) fn call(method: &str, params: Value) -> Result<Value, HelperError> {
    let budget = timeout_for(method, &params);
    HELPER.lock().unwrap_or_else(|poison| poison.into_inner()).call(method, params, budget)
}

/// 337 `zp`: `probe` within 5 s says whether raw input can be offered; the
/// helper is let go afterwards either way.
pub(crate) fn probe_skylight() -> bool {
    let mut helper = HELPER.lock().unwrap_or_else(|poison| poison.into_inner());
    let answer = helper.call("probe", json!({}), Duration::from_millis(5_000));
    helper.cancel();
    answer.is_ok_and(|result| result["skylight"] == true)
}

pub(crate) fn cancel_all() {
    HELPER.lock().unwrap_or_else(|poison| poison.into_inner()).cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computer_use_helper_budget_grows_with_text_and_path() {
        assert_eq!(timeout_for("probe", &json!({})), Duration::from_millis(8_000));
        assert_eq!(timeout_for("dispatchRaw", &json!({"text":"ab"})), Duration::from_millis(9_000));
        assert_eq!(timeout_for("dispatchRaw", &json!({"text":"x".repeat(100)})), Duration::from_millis(13_000));
        assert_eq!(timeout_for("dispatchRaw", &json!({"viaWinLocalPts":[{"x":0,"y":0},{"x":1,"y":1}]})), Duration::from_millis(8_800));
    }

    #[test]
    fn computer_use_helper_backoff_and_breaker() {
        let mut helper = Helper::default();
        for expected in [0, 1_000, 5_000, 60_000, 0] {
            let before = Instant::now();
            helper.backoff();
            let wait = helper.cooldown_until.unwrap().duration_since(before);
            assert!(wait >= Duration::from_millis(expected) && wait < Duration::from_millis(expected + 1_000));
        }
        helper.crash_loop_until = Some(Instant::now() + CRASH_LOOP_COOLDOWN);
        let error = helper.call("probe", json!({}), Duration::from_millis(1)).unwrap_err();
        assert_eq!((error.code.as_str(), error.message.as_str(), error.never_reached), ("internal", "helper paused after repeated crashes", true));
        helper.binary_missing = true;
        let error = helper.call("probe", json!({}), Duration::from_millis(1)).unwrap_err();
        assert_eq!((error.code.as_str(), error.message.as_str()), ("spi_unavailable", "helper binary not present"));
    }
}
