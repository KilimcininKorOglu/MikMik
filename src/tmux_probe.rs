use std::process::{Child, Stdio};
use std::sync::{LazyLock, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

pub const XTVERSION_QUERY: &str = "\x1b[>0q";

const FOCUS_HINT: &str =
    "tmux focus-events off \u{b7} add 'set -g focus-events on' to ~/.tmux.conf and reattach for focus tracking";

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

fn inside() -> bool {
    env("TMUX").is_some()
}

fn spawn(args: &[&str]) -> Option<Child> {
    crate::platform::command("tmux")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn finish(mut child: Child, timeout: Duration) -> Option<String> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn tmux(args: &[&str], timeout: Duration) -> Option<String> {
    finish(spawn(args)?, timeout)
}

struct OptionProbe {
    args: [&'static str; 3],
    pending: Mutex<Option<Child>>,
    value: OnceLock<Option<String>>,
}

impl OptionProbe {
    const fn new(args: [&'static str; 3]) -> Self {
        Self { args, pending: Mutex::new(None), value: OnceLock::new() }
    }

    fn start(&self) {
        let Ok(mut pending) = self.pending.lock() else { return };
        if pending.is_none() && self.value.get().is_none() {
            *pending = spawn(&self.args);
        }
    }

    fn get(&self) -> Option<String> {
        self.value
            .get_or_init(|| {
                let pending = self.pending.lock().ok().and_then(|mut pending| pending.take());
                match pending {
                    Some(child) => finish(child, Duration::from_secs(2)),
                    None => tmux(&self.args, Duration::from_secs(2)),
                }
            })
            .clone()
    }
}

static FOCUS_EVENTS: OptionProbe = OptionProbe::new(["show", "-gv", "focus-events"]);

fn assumed_control_mode() -> bool {
    if !inside() || crate::runtime_env::var("TERM_PROGRAM").as_deref() != Ok("iTerm.app") {
        return false;
    }
    let term = crate::runtime_env::var("TERM").unwrap_or_default();
    !term.starts_with("screen") && !term.starts_with("tmux")
}

static CONTROL_MODE: LazyLock<bool> = LazyLock::new(|| {
    if assumed_control_mode() {
        return true;
    }
    if !inside() || crate::runtime_env::var_os("TERM_PROGRAM").is_some() {
        return false;
    }
    tmux(&["display-message", "-p", "#{client_control_mode}"], Duration::from_secs(2)).as_deref() == Some("1")
});

pub fn control_mode() -> bool {
    *CONTROL_MODE
}

pub fn control_mode_disables_fullscreen() -> bool {
    if !control_mode() {
        return false;
    }
    static LOGGED: Once = Once::new();
    LOGGED.call_once(|| {
        crate::skills::debug_log_line(
            "fullscreen disabled: tmux -CC (iTerm2 integration mode) detected \u{b7} set CLAUDE_CODE_NO_FLICKER=1 to override",
        );
    });
    true
}

pub fn startup() {
    if !inside() || assumed_control_mode() {
        return;
    }
    control_mode();
    FOCUS_EVENTS.start();
}

static PANE_TARGET: LazyLock<Option<String>> = LazyLock::new(|| {
    let pane = env("TMUX_PANE").filter(|_| inside())?;
    tmux(
        &["display-message", "-p", "-t", &pane, "#{session_name}:#{window_id}.#{pane_id}"],
        Duration::from_secs(1),
    )
});

pub fn pane_target() -> Option<String> {
    PANE_TARGET.clone()
}

pub fn startup_hints() -> Vec<&'static str> {
    // Under an assumed `tmux -CC` nothing was asked.
    if !inside() || assumed_control_mode() {
        return Vec::new();
    }
    // The read is collected even when unused, so the launch-time process is
    // reaped.
    let focus_events = FOCUS_EVENTS.get();
    if control_mode() || focus_events.is_none_or(|value| value == "on") {
        return Vec::new();
    }
    vec![FOCUS_HINT]
}
