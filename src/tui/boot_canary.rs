use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};

const STICKY_STRIKES: u64 = 2;
const HEALTHY_AFTER: Duration = Duration::from_millis(10_000);
const LIVE_RECORD_MS: f64 = 600_000.0;
const FOREIGN_RECORD_MS: f64 = 2_592_000_000.0;

const PENDING: &str = "fullscreenBootPending";
const STRIKES: &str = "fullscreenBootStrikes";
const DISABLED: &str = "fullscreenAutoDisabled";

const STRIKE_NOTE: &str = "Claude Code's fullscreen renderer didn't finish starting last time on this machine, so this launch is using the classic renderer. It will try fullscreen again next launch; /tui classic keeps the classic renderer.\n";
const TRIPPED_NOTE: &str = "Claude Code's fullscreen renderer has repeatedly failed to start on this machine, so it has been turned off here. Run /tui fullscreen to try it again (this also resets after an update).\n";
const RENDER_ERROR_TAIL: &str = " It happened while the fullscreen renderer was starting, so the next launch will use the classic renderer (CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=1 forces that any time).";

const WATCHED: [&str; 5] = ["settings_on", "upsell_trial_on", "ant_default", "fresh_install_on", "gb_on"];

static CRASH_AUTO_OFF: AtomicBool = AtomicBool::new(false);

enum State {
    Idle,
    Armed { pid: u32, first_frame: bool },
    Settled,
}

static STATE: Mutex<State> = Mutex::new(State::Idle);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Decision {
    None,
    PendingAlive,
    Strike,
    Tripped,
    Disabled,
}

impl Decision {
    fn kind(self) -> &'static str {
        match self {
            Decision::None => "none",
            Decision::PendingAlive => "pending_alive",
            Decision::Strike => "strike",
            Decision::Tripped => "tripped",
            Decision::Disabled => "disabled",
        }
    }
}

struct Probe<'a> {
    now: f64,
    version: &'a str,
    host: &'a str,
    platform: &'a str,
    own_pid: u32,
    is_gone: &'a dyn Fn(u32) -> bool,
}

#[derive(Debug, PartialEq)]
struct Next {
    pending: Option<Map<String, Value>>,
    strikes: Option<Value>,
    disabled: Option<Value>,
}

fn age(now: f64, record: &Value) -> f64 {
    match record.get("startedAt").and_then(Value::as_f64) {
        Some(started) => (now - started).max(0.0),
        None => f64::NAN,
    }
}

fn reduce(root: &Value, probe: &Probe) -> (Next, Decision) {
    let mut pending = root.get(PENDING).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut disabled = root.get(DISABLED).filter(|value| value.is_object()).cloned();
    let mut strikes = root
        .get(STRIKES)
        .filter(|value| value.get("version").and_then(Value::as_str) == Some(probe.version))
        .and_then(|value| value.get("count").and_then(Value::as_u64))
        .unwrap_or(0);
    if disabled.as_ref().is_some_and(|value| value.get("version").and_then(Value::as_str) != Some(probe.version)) {
        disabled = None;
    }
    let mut new_strikes = 0;
    let mut alive = false;
    for key in pending.keys().cloned().collect::<Vec<_>>() {
        let record = &pending[&key];
        let pid = key.parse::<u32>().ok().filter(|pid| *pid >= 1 && key == pid.to_string());
        let (Some(pid), true) = (pid, record.is_object()) else {
            pending.remove(&key);
            continue;
        };
        let age = age(probe.now, record);
        let field = |name: &str| record.get(name).and_then(Value::as_str);
        if field("host") != Some(probe.host) || field("platform") != Some(probe.platform) {
            if age > FOREIGN_RECORD_MS {
                pending.remove(&key);
            }
            continue;
        }
        if record.get("died").is_some() || pid == probe.own_pid || (probe.is_gone)(pid) {
            if field("version") == Some(probe.version) {
                new_strikes += 1;
            }
            pending.remove(&key);
        } else if age > LIVE_RECORD_MS {
            pending.remove(&key);
        } else {
            alive = true;
        }
    }
    let decision = if disabled.is_some() {
        Decision::Disabled
    } else if new_strikes > 0 {
        strikes += new_strikes;
        if strikes >= STICKY_STRIKES {
            disabled = Some(json!({"version": probe.version, "at": probe.now, "strikes": strikes}));
            strikes = 0;
            Decision::Tripped
        } else {
            Decision::Strike
        }
    } else if alive {
        Decision::PendingAlive
    } else {
        Decision::None
    };
    let next = Next {
        pending: (!pending.is_empty()).then_some(pending),
        strikes: (strikes > 0).then(|| json!({"count": strikes, "version": probe.version})),
        disabled,
    };
    (next, decision)
}

fn changed(root: &Value, next: &Next) -> bool {
    let keys = |pending: Option<&Map<String, Value>>| {
        let mut keys: Vec<&String> = pending.map(|map| map.keys().collect()).unwrap_or_default();
        keys.sort();
        keys.into_iter().cloned().collect::<Vec<_>>().join(",")
    };
    let get = |value: Option<&Value>, key: &str| value.and_then(|value| value.get(key)).cloned();
    let strikes = root.get(STRIKES);
    let disabled = root.get(DISABLED);
    keys(root.get(PENDING).and_then(Value::as_object)) != keys(next.pending.as_ref())
        || get(strikes, "count").and_then(|count| count.as_u64()).unwrap_or(0)
            != get(next.strikes.as_ref(), "count").and_then(|count| count.as_u64()).unwrap_or(0)
        || get(strikes, "version") != get(next.strikes.as_ref(), "version")
        || get(disabled, "version") != get(next.disabled.as_ref(), "version")
        || get(disabled, "at") != get(next.disabled.as_ref(), "at")
}

fn apply(root: &mut Value, next: Next) {
    let Some(object) = root.as_object_mut() else { return };
    for (key, value) in [(PENDING, next.pending.map(Value::Object)), (STRIKES, next.strikes), (DISABLED, next.disabled)] {
        match value {
            Some(value) => {
                object.insert(key.into(), value);
            }
            None => {
                object.remove(key);
            }
        }
    }
}

fn withdraw(root: &mut Value, pid: u32, healthy: bool) {
    let Some(object) = root.as_object_mut() else { return };
    let key = pid.to_string();
    let had = object.get(PENDING).and_then(|pending| pending.get(&key)).is_some();
    if !had && !(healthy && object.get(STRIKES).is_some()) {
        return;
    }
    if let Some(pending) = object.get_mut(PENDING).and_then(Value::as_object_mut) {
        pending.remove(&key);
        if pending.is_empty() {
            object.remove(PENDING);
        }
    }
    if healthy {
        object.remove(STRIKES);
    }
}

use crate::util::now_ms_f64 as now_ms;

fn host() -> String {
    crate::platform::hostname().filter(|name| !name.is_empty()).unwrap_or_else(|| "unknown".into())
}

fn gone(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    crate::platform::kill(pid as i32, 0).is_err_and(|error| crate::platform::errno(&error) == Some(libc::ESRCH))
}

fn debug(text: &str) {
    crate::skills::debug_log_line(text);
}

fn reason_is_fullscreen(reason: &str) -> bool {
    matches!(reason, "env_on" | "bg_forced_on") || WATCHED.contains(&reason)
}

pub(super) fn crash_auto_off() -> bool {
    CRASH_AUTO_OFF.load(Ordering::Relaxed)
}

pub(super) fn turned_off_here() -> bool {
    crate::config::read_global_root().get(DISABLED).and_then(|value| value.get("version")).and_then(Value::as_str)
        == Some(crate::config::VERSION)
}

pub(super) fn check(reason: &str) -> Decision {
    if matches!(reason, "env_on" | "bg_forced_on") || crate::env_registry::env_bool("CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER") {
        return Decision::None;
    }
    let host = host();
    let platform = crate::terminal_io::platform();
    let probe = Probe {
        now: now_ms(),
        version: crate::config::VERSION,
        host: &host,
        platform,
        own_pid: std::process::id(),
        is_gone: &gone,
    };
    let root = crate::config::read_global_root();
    let (next, decision) = reduce(&root, &probe);
    if changed(&root, &next) {
        let written = crate::config::transact_global(|root| {
            let (next, _) = reduce(root, &probe);
            if changed(root, &next) {
                apply(root, next);
            }
            Ok(())
        });
        if let Err(error) = written {
            debug(&format!("fullscreen boot canary: could not update the records: {error}"));
        }
    }
    match decision {
        Decision::Strike | Decision::Tripped | Decision::Disabled => {
            CRASH_AUTO_OFF.store(true, Ordering::Relaxed);
            if decision != Decision::Disabled && reason_is_fullscreen(reason) {
                use std::io::Write;
                let note = if decision == Decision::Tripped { TRIPPED_NOTE } else { STRIKE_NOTE };
                let _ = std::io::stderr().write_all(note.as_bytes());
            }
            debug(&format!(
                "fullscreen disabled: a previous fullscreen launch on this machine died before it was healthy ({}) \u{b7} /tui fullscreen or CLAUDE_CODE_NO_FLICKER=1 to override",
                decision.kind()
            ));
        }
        Decision::PendingAlive => debug(&format!("fullscreen boot canary: {}", decision.kind())),
        Decision::None => {}
    }
    decision
}

pub(super) fn arm(reason: &str, fullscreen: bool) -> bool {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    match *state {
        State::Idle => {}
        State::Armed { .. } => return true,
        State::Settled => return false,
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER") || !fullscreen || !WATCHED.contains(&reason) {
        return false;
    }
    let pid = std::process::id();
    *state = State::Armed { pid, first_frame: false };
    drop(state);
    let record = json!({
        "startedAt": now_ms(),
        "version": crate::config::VERSION,
        "host": host(),
        "platform": crate::terminal_io::platform(),
    });
    let written = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let pending = object.entry(PENDING).or_insert_with(|| json!({}));
            if !pending.is_object() {
                *pending = json!({});
            }
            pending[pid.to_string()] = record;
        }
        Ok(())
    });
    if let Err(error) = written {
        debug(&format!("fullscreen boot canary: could not arm: {error}"));
    }
    true
}

pub(super) fn first_frame() {
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    let State::Armed { first_frame, .. } = &mut *state else { return };
    if *first_frame {
        return;
    }
    *first_frame = true;
    drop(state);
    std::thread::spawn(|| {
        std::thread::sleep(HEALTHY_AFTER);
        settle(true);
    });
}

fn settle(healthy: bool) {
    let pid = {
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        let State::Armed { pid, .. } = *state else { return };
        *state = State::Settled;
        pid
    };
    if let Err(error) = crate::config::transact_global(|root| {
        withdraw(root, pid, healthy);
        Ok(())
    }) {
        debug(&format!("fullscreen boot canary: could not settle: {error}"));
    }
    debug(&format!("fullscreen boot canary: {}", if healthy { "healthy" } else { "withdrawn" }));
    if healthy {
        persist_trial();
    }
}

pub(super) fn finish(clean: bool) {
    let first_frame = matches!(*STATE.lock().unwrap_or_else(|error| error.into_inner()), State::Armed { first_frame: true, .. });
    settle(clean && first_frame);
}

pub(super) fn render_failed() -> bool {
    let pid = {
        let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
        let State::Armed { pid, .. } = *state else { return false };
        *state = State::Settled;
        pid
    };
    let mut marked = false;
    let _ = crate::config::transact_global(|root| {
        if let Some(record) = root.get_mut(PENDING).and_then(|pending| pending.get_mut(pid.to_string())) {
            if record.is_object() && record.get("died").is_none() {
                record["died"] = json!("render_error");
                marked = true;
            }
        }
        Ok(())
    });
    debug("fullscreen boot canary: failure recorded");
    marked
}

pub fn interface_error_message(message: &str) -> String {
    let tail = if render_failed() { RENDER_ERROR_TAIL } else { "" };
    format!("Claude Code exited after an unrecoverable interface error ({message}).{tail}")
}

fn persist_trial() {
    if crate::runtime_env::var("CLAUDE_CODE_TUI_TRIAL").as_deref() != Ok("fullscreen") {
        return;
    }
    if crate::config::read_config_root().get("tui").is_some() {
        debug("fullscreen trial: settings.tui was set explicitly during the trial \u{2014} not persisting");
        return;
    }
    if crash_auto_off() {
        debug("fullscreen trial: renderer is not fullscreen this session (auto-off) \u{2014} not persisting");
        return;
    }
    let mut explicit = false;
    let written = crate::config::transact_user_settings(|object| {
        explicit = object.contains_key("tui");
        if !explicit {
            object.insert("tui".into(), json!("fullscreen"));
        }
        Ok(())
    });
    if written.is_err() {
        return;
    }
    if explicit {
        debug("fullscreen trial: settings.tui was set explicitly during the trial (seen inside the queued write) \u{2014} not persisting");
        return;
    }
    let _ = crate::config::transact_global(|root| {
        if root.get("fullscreenUpsellSeenCount").and_then(Value::as_u64).unwrap_or(0) < 3 {
            root["fullscreenUpsellSeenCount"] = json!(3);
        }
        Ok(())
    });
    debug("fullscreen trial: healthy \u{2014} persisted settings.tui=fullscreen");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe<'a>(now: f64, gone: &'a dyn Fn(u32) -> bool) -> Probe<'a> {
        Probe { now, version: "2.1.337", host: "box", platform: "macos", own_pid: 10, is_gone: gone }
    }

    fn record(started: f64, version: &str, host: &str) -> Value {
        json!({"startedAt": started, "version": version, "host": host, "platform": "macos"})
    }

    #[test]
    fn a_launch_that_died_starting_costs_one_classic_launch_and_two_turn_fullscreen_off() {
        let dead = |pid: u32| pid == 41;
        let root = json!({PENDING: {
            "41": record(1_000.0, "2.1.337", "box"),
            "42": record(2_000.0, "2.1.337", "box"),
            "43": record(0.0, "2.1.337", "other"),
            "x": record(0.0, "2.1.337", "box"),
        }});
        let (next, decision) = reduce(&root, &probe(5_000.0, &dead));
        assert_eq!(decision, Decision::Strike);
        assert_eq!(next.strikes, Some(json!({"count": 1, "version": "2.1.337"})));
        let mut kept: Vec<&String> = next.pending.as_ref().unwrap().keys().collect();
        kept.sort();
        assert_eq!(kept, ["42", "43"]);
        assert!(changed(&root, &next));

        let mut root = root;
        apply(&mut root, next);
        root[PENDING]["42"]["died"] = json!("render_error");
        let (next, decision) = reduce(&root, &probe(6_000.0, &dead));
        assert_eq!(decision, Decision::Tripped);
        assert_eq!(next.disabled, Some(json!({"version": "2.1.337", "at": 6_000.0, "strikes": 2})));
        assert_eq!(next.strikes, None);
        apply(&mut root, next);
        assert_eq!(reduce(&root, &probe(7_000.0, &dead)).1, Decision::Disabled);

        let other = Probe { version: "2.1.338", ..probe(7_000.0, &dead) };
        let (next, decision) = reduce(&root, &other);
        assert_eq!((decision, next.disabled), (Decision::None, None));
        let mut root = json!({PENDING: {"10": record(0.0, "2.1.337", "box")}, STRIKES: {"count": 1, "version": "2.1.337"}});
        withdraw(&mut root, 10, true);
        assert_eq!(root, json!({}));
    }
}
