use crate::util::string_enum;
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_QUEUED: usize = 4_194_304;
const MAX_RETRY_MS: u64 = 25;
const KEEP_UP_SPENT_MS: f64 = 12.0;
const KEEP_UP_WINDOW_MS: f64 = 1000.0;
const KEEP_UP_STALL_MS: f64 = 2.0;
const AFTER_DROP: &[u8] = b"\x1b[0m\x1b[?7h";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Episode {
    pub duration_ms: u64,
    pub peak_queued_bytes: usize,
    pub dropped_bytes: usize,
    pub ended_by: &'static str,
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Skipped {
        NotATty = "not_a_tty",
        TtynameUnavailable = "ttyname_unavailable",
        UnsupportedPlatform = "unsupported_platform",
        OpenFailed = "open_failed",
        NotSameTty = "not_same_tty",
        FstatFailed = "fstat_failed",
    }
}

pub fn wanted() -> bool {
    match crate::env_registry::env_tri("CLAUDE_CODE_NONBLOCKING_STDOUT") {
        Some(value) => value,
        None => crate::config::growthbook_feature("tengu_event_loop_stall") == Some(serde_json::Value::Bool(true)),
    }
}

#[cfg(unix)]
fn tty_path(fd: i32) -> Result<std::path::PathBuf, Skipped> {
    // SAFETY: `isatty` only inspects the descriptor.
    if unsafe { libc::isatty(fd) } != 1 {
        return Err(Skipped::NotATty);
    }
    match super::platform() {
        "linux" | "wsl" => Ok(std::path::PathBuf::from(format!("/proc/self/fd/{fd}"))),
        "macos" => {
            // SAFETY: `ttyname` returns a pointer to static storage or null.
            let name = unsafe { libc::ttyname(fd) };
            if name.is_null() {
                return Err(Skipped::TtynameUnavailable);
            }
            // SAFETY: a non-null `ttyname` result is a NUL-terminated string.
            let name = unsafe { std::ffi::CStr::from_ptr(name) };
            Ok(std::path::PathBuf::from(name.to_string_lossy().into_owned()))
        }
        _ => Err(Skipped::UnsupportedPlatform),
    }
}

#[cfg(unix)]
fn open_nonblocking(fd: i32) -> Result<std::fs::File, Skipped> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = tty_path(fd)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(crate::platform::O_NONBLOCK | crate::platform::O_NOCTTY | crate::platform::O_CLOEXEC)
        .open(path)
        .map_err(|_| Skipped::OpenFailed)?;
    // SAFETY: `fd` is a live descriptor owned by the process; the borrowed
    // file is forgotten, never closed.
    let original = std::mem::ManuallyDrop::new(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) });
    match (file.metadata(), original.metadata()) {
        (Ok(ours), Ok(theirs)) if ours.rdev() == theirs.rdev() && ours.ino() == theirs.ino() => Ok(file),
        (Ok(_), Ok(_)) => Err(Skipped::NotSameTty),
        _ => Err(Skipped::FstatFailed),
    }
}

struct State {
    file: std::fs::File,
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    dropping: bool,
    retry_ms: u64,
    retry_at: Option<Instant>,
    window_started: Option<Instant>,
    spent_ms: f64,
    episode_started: Instant,
    peak: usize,
    dropped: usize,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static LOGGED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn install() -> bool {
    if state().is_some() {
        return true;
    }
    #[cfg(unix)]
    let opened = open_nonblocking(1);
    #[cfg(not(unix))]
    let opened: Result<std::fs::File, Skipped> = Err(Skipped::UnsupportedPlatform);
    match opened {
        Ok(file) => {
            *state() = Some(State {
                file,
                queue: VecDeque::new(),
                queued: 0,
                dropping: false,
                retry_ms: 0,
                retry_at: None,
                window_started: None,
                spent_ms: 0.0,
                episode_started: Instant::now(),
                peak: 0,
                dropped: 0,
            });
            crate::skills::debug_log_line("nonBlockingStdout: active");
            true
        }
        Err(reason) => {
            let mut logged = LOGGED.lock().unwrap_or_else(|poison| poison.into_inner());
            if logged.get_or_insert_with(HashSet::new).insert(reason.as_str()) {
                crate::skills::debug_log_line(&format!("nonBlockingStdout: not installed ({})", reason.as_str()));
            }
            false
        }
    }
}

pub fn is_active() -> bool {
    state().is_some()
}

pub fn queued_bytes() -> usize {
    state().as_ref().map_or(0, |state| state.queued)
}

fn try_write(file: &std::fs::File, bytes: &[u8]) -> std::io::Result<usize> {
    use std::io::Write;
    let mut file = file;
    match file.write(bytes) {
        Ok(written) => Ok(written),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(0),
        Err(error) => Err(error),
    }
}

impl State {
    fn enqueue(&mut self, bytes: Vec<u8>) {
        self.queued += bytes.len();
        self.queue.push_back(bytes);
        self.peak = self.peak.max(self.queued);
    }

    fn schedule(&mut self, progressed: bool) {
        self.retry_ms = if progressed { 0 } else { (self.retry_ms * 2).clamp(1, MAX_RETRY_MS) };
        self.retry_at = Some(Instant::now() + Duration::from_millis(self.retry_ms));
    }

    fn end_episode(&mut self, ended_by: &'static str) -> Episode {
        self.dropping = false;
        self.retry_ms = 0;
        self.retry_at = None;
        let episode = Episode {
            duration_ms: self.episode_started.elapsed().as_millis() as u64,
            peak_queued_bytes: self.peak,
            dropped_bytes: self.dropped,
            ended_by,
        };
        self.peak = 0;
        self.dropped = 0;
        episode
    }
}

pub enum Wrote {
    Done,
    Fallback(Vec<u8>),
}

pub fn write(bytes: &[u8]) -> Wrote {
    let mut guard = state();
    let Some(state) = guard.as_mut() else { return Wrote::Fallback(bytes.to_vec()) };
    if bytes.is_empty() {
        return Wrote::Done;
    }
    if state.queue.is_empty() {
        let mut written = match try_write(&state.file, bytes) {
            Ok(written) => written,
            Err(error) => {
                drop(guard);
                abandon(&error);
                return Wrote::Fallback(bytes.to_vec());
            }
        };
        if written == bytes.len() {
            return Wrote::Done;
        }
        let now = Instant::now();
        if state.window_started.is_none_or(|start| now.duration_since(start).as_secs_f64() * 1000.0 >= KEEP_UP_WINDOW_MS) {
            state.window_started = Some(now);
            state.spent_ms = 0.0;
        }
        let mut last_progress = now;
        let mut at = now;
        while written > 0
            && written < bytes.len()
            && state.spent_ms < KEEP_UP_SPENT_MS
            && at.duration_since(last_progress).as_secs_f64() * 1000.0 < KEEP_UP_STALL_MS
        {
            let more = try_write(&state.file, &bytes[written..]).unwrap_or(0);
            written += more;
            let before = at;
            at = Instant::now();
            state.spent_ms += at.duration_since(before).as_secs_f64() * 1000.0;
            if more > 0 {
                last_progress = at;
            }
        }
        if written == bytes.len() {
            return Wrote::Done;
        }
        state.episode_started = now;
        state.peak = 0;
        state.dropped = 0;
        state.enqueue(bytes[written..].to_vec());
        state.schedule(written > 0);
        return Wrote::Done;
    }
    if state.dropping {
        state.dropped += bytes.len();
        return Wrote::Done;
    }
    if state.queued + bytes.len() > MAX_QUEUED {
        state.dropped += state.queued + bytes.len();
        state.queue.clear();
        state.queued = 0;
        state.dropping = true;
        crate::skills::debug_log_at(
            "WARN",
            &format!("nonBlockingStdout: terminal stopped reading; dropped {} queued bytes, will repaint when it resumes", state.dropped),
        );
        state.enqueue(AFTER_DROP.to_vec());
        return Wrote::Done;
    }
    state.enqueue(bytes.to_vec());
    Wrote::Done
}

pub fn pump() -> Option<Episode> {
    let mut guard = state();
    let state = guard.as_mut()?;
    if state.retry_at.is_none_or(|at| Instant::now() < at) {
        return None;
    }
    state.retry_at = None;
    let mut progressed = false;
    loop {
        if progressed && state.queue.len() > 1 {
            let joined: Vec<u8> = state.queue.drain(..).flatten().collect();
            state.queue.push_back(joined);
        }
        let Some(front) = state.queue.front_mut() else { break };
        match try_write(&state.file, front) {
            Ok(0) => {
                state.schedule(progressed);
                return None;
            }
            Ok(written) => {
                progressed = true;
                state.queued -= written;
                if written < front.len() {
                    front.drain(..written);
                } else {
                    state.queue.pop_front();
                }
            }
            Err(error) => {
                drop(guard);
                abandon(&error);
                return None;
            }
        }
    }
    Some(state.end_episode("drain"))
}

pub fn flush() -> Option<Episode> {
    use std::io::Write;
    let mut guard = state();
    let state = guard.as_mut()?;
    state.retry_at = None;
    if state.queue.is_empty() {
        return None;
    }
    let queue: Vec<Vec<u8>> = state.queue.drain(..).collect();
    state.queued = 0;
    let mut out = std::io::stdout().lock();
    for chunk in queue {
        if let Err(error) = out.write_all(&chunk) {
            drop(out);
            drop(guard);
            abandon(&error);
            return None;
        }
    }
    let _ = out.flush();
    Some(state.end_episode("flush"))
}

fn abandon(error: &std::io::Error) {
    crate::skills::debug_log_line(&format!("nonBlockingStdout: uninstalling ({error})"));
    restore();
}

pub fn restore() {
    let _ = flush();
    *state() = None;
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_flag_reads_the_tri_bool_override_first() {
        assert_eq!(super::Skipped::NotSameTty.as_str(), "not_same_tty");
        assert_eq!(super::AFTER_DROP, b"\x1b[0m\x1b[?7h");
    }
}
