use super::api::{self, Api, ApiError, Poll};
use super::session::{self, Abort, Ended, Outcome};
use super::start::{rand_unit, Log};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const POLL_MS: f64 = 20_000.0;
const POLL_MIN_MS: f64 = 5000.0;
const POLL_MAX_MS: f64 = 30_000.0;
const NOT_FOUND_BASE_MS: f64 = 1000.0;
const NOT_FOUND_MAX_MS: f64 = 5000.0;
const HOLD_BASE_MS: f64 = 60_000.0;
const HOLD_MAX_MS: f64 = 1_800_000.0;
const TRANSPORT_BASE_MS: f64 = 2000.0;
const TRANSPORT_MAX_MS: f64 = POLL_MS;
const LEASE_MARGIN_MS: f64 = api::POLL_TIMEOUT_MS as f64 + 2000.0;
const SERVER_ERROR_FLOOR_MS: f64 = 5000.0;
const LONG_POLL_MAX_S: u64 = 17;
const LONG_POLL_FAILURES: u32 = 10;
const QUEUED_PAUSE_MS: f64 = 1000.0;
const QUEUED_JITTER_MS: f64 = 200.0;
const HEALTH_EVERY: u64 = 10;
const DRAIN_LEASE_MS: u64 = 20_000;
const DEREGISTER_LIMIT_MS: u64 = 5000;
const DRAIN_MARKER_MS: u64 = 2000;
const DEADLINE_MIN_S: f64 = 1e9;
const DEADLINE_MAX_S: f64 = 1e11;
const RELEASE_SETTLE_MS: u64 = 20_000;
const DRAIN_HOLD_IDS: usize = 64;

pub(super) mod clock;

pub(super) fn retire_at_ms(text: Option<&str>) -> f64 {
    let Some(text) = text.filter(|text| !text.is_empty()) else { return 0.0 };
    let seconds = super::options::js_number(text);
    let safe = seconds.is_finite() && seconds.fract() == 0.0 && seconds.abs() <= 9_007_199_254_740_991.0;
    if safe && (DEADLINE_MIN_S..=DEADLINE_MAX_S).contains(&seconds) {
        seconds * 1000.0
    } else {
        0.0
    }
}

fn iso_at(ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64).map(|at| at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}

pub(super) const WORK_ORDER_RESTART: &str = "A work order is single-use and short-lived, so restarting this runner with the same one cannot help. A restarted runner needs a fresh work order, which comes only with a new spawn request.";

pub(super) fn pn(ms: f64, hide_trailing_zeros: bool, most_significant_only: bool) -> String {
    if ms < 60_000.0 {
        if ms == 0.0 {
            return "0s".into();
        }
        if ms < 1.0 {
            return format!("{:.1}s", ms / 1000.0);
        }
        return format!("{}s", (ms / 1000.0).floor() as i64);
    }
    let mut days = (ms / 86_400_000.0).floor() as i64;
    let mut hours = ((ms % 86_400_000.0) / 3_600_000.0).floor() as i64;
    let mut minutes = ((ms % 3_600_000.0) / 60_000.0).floor() as i64;
    let mut seconds = ((ms % 60_000.0) / 1000.0).round() as i64;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    let hide = hide_trailing_zeros;
    if most_significant_only {
        return if days > 0 {
            format!("{days}d")
        } else if hours > 0 {
            format!("{hours}h")
        } else if minutes > 0 {
            format!("{minutes}m")
        } else {
            format!("{seconds}s")
        };
    }
    if days > 0 {
        if hide && hours == 0 && minutes == 0 {
            return format!("{days}d");
        }
        if hide && minutes == 0 {
            return format!("{days}d {hours}h");
        }
        return format!("{days}d {hours}h {minutes}m");
    }
    if hours > 0 {
        if hide && minutes == 0 && seconds == 0 {
            return format!("{hours}h");
        }
        if hide && seconds == 0 {
            return format!("{hours}h {minutes}m");
        }
        return format!("{hours}h {minutes}m {seconds}s");
    }
    if hide && seconds == 0 {
        return format!("{minutes}m");
    }
    format!("{minutes}m {seconds}s")
}

use crate::util::now_ms_f64 as now_ms;

fn lease_left_ms(lease: Option<&str>) -> Option<f64> {
    let parsed = chrono::DateTime::parse_from_rfc3339(lease?).ok()?;
    Some(parsed.timestamp_millis() as f64 - now_ms())
}

pub(super) fn poll_interval(lease: Option<&str>, from_ms: f64) -> f64 {
    let Some(parsed) = lease.and_then(|l| chrono::DateTime::parse_from_rfc3339(l).ok()) else { return POLL_MS };
    ((parsed.timestamp_millis() as f64 - from_ms) / 3.0).floor().clamp(POLL_MIN_MS, POLL_MAX_MS)
}

pub(super) fn within_lease(wait: f64, lease: Option<&str>, floor: f64) -> f64 {
    match lease_left_ms(lease) {
        Some(left) if left > 0.0 => wait.min(floor.max(left - LEASE_MARGIN_MS)),
        _ => wait,
    }
}

fn transport_backoff(failures: u32, lease: Option<&str>) -> f64 {
    let ceiling = TRANSPORT_MAX_MS.min(TRANSPORT_BASE_MS * 2f64.powi(failures.saturating_sub(1) as i32));
    let wait = (ceiling / 2.0 + rand_unit() * (ceiling / 2.0)).floor();
    within_lease(wait, lease, TRANSPORT_BASE_MS)
}

fn clamp(value: f64, low: f64, high: f64) -> f64 {
    value.min(high).max(low)
}

fn forbidden_reason(error: &ApiError) -> Option<String> {
    if error.status != Some(403) {
        return None;
    }
    let message = error.server_message.as_deref()?;
    Some(if message.ends_with(['.', '!', '?']) { message.to_string() } else { format!("{message}.") })
}

fn read_drain_marker(path: &str) -> Result<(bool, Option<f64>, Option<String>), String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound) || crate::platform::errno(&error) == Some(libc::ENOTDIR) => return Ok((false, None, None)),
        Err(error) => return Err(error.to_string()),
    };
    if !meta.is_file() {
        return Ok((true, None, Some("not a regular file".into())));
    }
    let mut first = [0u8; 64];
    let read = match std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut first)) {
        Ok(read) => read,
        Err(error) => return Ok((true, None, Some(super::start::errno_name(&error)))),
    };
    let text = String::from_utf8_lossy(&first[..read]);
    let line = text.split('\n').next().unwrap_or("").trim_end_matches('\r');
    if line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((true, None, None));
    }
    let seconds: f64 = line.parse().unwrap_or(f64::NAN);
    if !(DEADLINE_MIN_S..=DEADLINE_MAX_S).contains(&seconds) {
        return Ok((true, None, None));
    }
    Ok((true, Some(seconds * 1000.0), None))
}

pub(super) async fn deregister(api: &Api, token: &str, reason: &str, drain_hold: Option<Value>, done_line: &str, log: &Log) -> Option<String> {
    match tokio::time::timeout(Duration::from_millis(DEREGISTER_LIMIT_MS), api.deregister(token, reason, drain_hold)).await {
        Ok(Ok(())) => {
            log.line(done_line);
            None
        }
        Ok(Err(error)) => {
            log.debug(&format!("[runner:exit] deregisterRunner failed (best-effort): {error}"));
            Some(error.message)
        }
        Err(_) => {
            log.debug("[runner:exit] deregisterRunner timed out (best-effort) \u{2014} lease expiry will requeue");
            Some(format!("no answer within {} s", DEREGISTER_LIMIT_MS / 1000))
        }
    }
}

struct Hold {
    holds: u32,
    until: Instant,
    resend: Option<Outcome>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stopping {
    Retire,
    Shutdown,
}

#[derive(Default, Clone, Copy)]
struct Live {
    in_turn: bool,
    bg_tasks: usize,
    settling: bool,
}

#[derive(Default)]
struct Shared {
    active: HashMap<String, Arc<Abort>>,
    reporting: HashSet<String>,
    deassigned_while_reporting: HashSet<String>,
    reported_after_poll: HashSet<String>,
    holds: HashMap<String, Hold>,
    locked_email: Option<String>,
    idle_released: bool,
    releasing: HashSet<String>,
    settling: HashMap<String, tokio::task::JoinHandle<()>>,
    respawn: HashSet<String>,
    release_failed: HashSet<String>,
    idle_since: HashMap<String, f64>,
    stopping: Option<Stopping>,
    ceiling_passed: bool,
    clocks: HashMap<String, Arc<clock::Clock>>,
    live: HashMap<String, Live>,
}

fn occupied(shared: &Shared) -> usize {
    shared.active.len()
        + shared.settling.keys().filter(|id| !shared.active.contains_key(*id)).count()
        + shared.respawn.iter().filter(|id| !shared.active.contains_key(*id) && !shared.settling.contains_key(*id)).count()
}

fn attached(shared: &Shared) -> (usize, usize) {
    let (mut live, mut asked) = (0, 0);
    for (id, abort) in &shared.active {
        if abort.aborted() {
            continue;
        }
        if !shared.releasing.contains(id) {
            live += 1;
        } else if !shared.settling.contains_key(id) {
            asked += 1;
        }
    }
    (live, asked)
}

pub(super) struct Serve {
    pub api: Arc<Api>,
    pub runner_id: String,
    pub token: Arc<Mutex<String>>,
    pub session: Arc<session::Config>,
    pub log: Log,
    pub capacity: i64,
    pub started_from_work_order: bool,
    pub drain_grace_ms: f64,
    pub idle_shutdown_ms: f64,
    pub drain_budget_ms: f64,
    pub drain_marker: Option<String>,
    pub budget_line: String,
    pub poll_interval_override_ms: Option<u64>,
    pub health: Option<Arc<super::health::Health>>,
    pub session_order_issued_at: Option<f64>,
    pub retire_at_ms: f64,
    pub release: clock::Settings,
    pub drain_wait_ms: f64,
    pub defer_ms: f64,
    pub defer_line: Option<String>,
    pub idle_explicit: bool,
    pub ceiling_grace_ms_override: Option<f64>,
    pub test_signals: Option<tokio::sync::mpsc::UnboundedReceiver<&'static str>>,
}

const RUNNING: u8 = 0;
const DEFERRING: u8 = 1;
const DRAINING: u8 = 2;

struct Signals {
    phase: AtomicU8,
    loop_open: AtomicBool,
    stop: CancellationToken,
    shared: Arc<Mutex<Shared>>,
    log: Log,
    budget_line: String,
    defer_ms: f64,
    defer_line: Option<String>,
    deferred: tokio::sync::watch::Sender<Option<f64>>,
    started: Instant,
}

impl Signals {
    fn counts(&self, cause: &str) -> String {
        let (active, clocks) = {
            let shared = self.shared.lock().unwrap();
            (shared.active.len(), shared.clocks.values().cloned().collect::<Vec<_>>())
        };
        let idle = clocks.iter().filter(|clock| clock.idle()).count();
        format!("({cause}; uptime {}; {active} active session(s), {idle} of them idle)", pn(self.started.elapsed().as_millis() as f64, false, false))
    }

    fn signal(&self, name: &str) {
        if self.phase.load(Ordering::SeqCst) == RUNNING && self.defer_ms > 0.0 && self.loop_open.load(Ordering::SeqCst) {
            self.phase.store(DEFERRING, Ordering::SeqCst);
            self.log.line(&format!(
                "Received shutdown signal, deferring drain: refusing new work, serving the attached sessions until they are released or {} passes; a second signal drains immediately {}",
                pn(self.defer_ms, true, false),
                self.counts(name)
            ));
            self.log.line(&self.budget_line);
            if let Some(line) = &self.defer_line {
                self.log.line(line);
            }
            let _ = self.deferred.send(Some(now_ms()));
            return;
        }
        self.drain(name, false);
    }

    fn drain(&self, cause: &str, from_loop: bool) {
        if self.phase.load(Ordering::SeqCst) == DRAINING {
            self.log.line("Forced shutdown");
            self.log.flush();
            std::process::exit(1);
        }
        self.phase.store(DRAINING, Ordering::SeqCst);
        self.log.line(&if from_loop {
            format!("[runner:shutdown] {cause} \u{2014} draining active sessions... {}", self.counts("no new signal"))
        } else {
            format!("Received shutdown signal, draining active sessions... {}", self.counts(cause))
        });
        self.log.line(&self.budget_line);
        self.stop.cancel();
    }
}

async fn read_marker(path: String, log: Log) -> Option<(bool, Option<f64>)> {
    let path_owned = path.clone();
    let read = tokio::time::timeout(Duration::from_millis(DRAIN_MARKER_MS), tokio::task::spawn_blocking(move || read_drain_marker(&path_owned))).await;
    match read {
        Ok(Ok(Ok((present, deadline, unreadable)))) => {
            if present {
                let tail = match (&unreadable, deadline) {
                    (Some(why), _) => format!(" but unreadable ({why}) \u{2014} reporting a host drain with no deadline"),
                    (None, Some(ms)) => format!(" (host deadline {})", iso_at(ms)),
                    (None, None) => " (no deadline on its first line)".into(),
                };
                log.line(&format!("[runner] drain: host-drain marker {path} present{tail}"));
            }
            Some((present, deadline))
        }
        Ok(Ok(Err(why))) => {
            log.line(&format!("[runner] drain: host-drain marker {path} could not be read ({why}) \u{2014} reporting a plain shutdown signal"));
            None
        }
        _ => None,
    }
}

pub(super) fn early_release_words(idle_explicit: bool) -> &'static str {
    if idle_explicit {
        "none is released early (--release-idle-session-min is 0 or unusable)"
    } else {
        "only a session with an idle limit from Anthropic's control plane, whose checkouts hold no uncommitted changes and are still at the commit that the runner checked out and whose own folder under --base-dir/_sessions holds only what the runner put there, is released early (--release-idle-session-min is not set)"
    }
}

fn js_num(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn descriptor_pressure(result: std::io::Result<std::fs::File>) -> bool {
    result.is_err_and(|error| matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)))
}

pub(super) async fn serve(s: Serve, signals: bool) {
    let Serve {
        api,
        runner_id,
        token,
        session: settings,
        log,
        capacity,
        started_from_work_order,
        drain_grace_ms,
        idle_shutdown_ms,
        drain_budget_ms,
        drain_marker,
        budget_line,
        poll_interval_override_ms,
        health,
        session_order_issued_at,
        retire_at_ms,
        release,
        drain_wait_ms,
        defer_ms,
        defer_line,
        idle_explicit,
        ceiling_grace_ms_override,
        test_signals,
    } = s;
    let release = Arc::new(release);
    let restart_note = if started_from_work_order { format!("Draining and exiting. {WORK_ORDER_RESTART}") } else { "Draining and exiting for clean restart.".into() };
    let exit_note = if started_from_work_order { WORK_ORDER_RESTART.to_string() } else { "Orchestrator will restart.".into() };
    let shared = Arc::new(Mutex::new(Shared::default()));
    let wake = Arc::new(Notify::new());
    let drain_wake = Arc::new(Notify::new());
    let stop = CancellationToken::new();
    let release_stop = CancellationToken::new();
    let (deferred_tx, mut deferred_rx) = tokio::sync::watch::channel(None::<f64>);
    let watch = Arc::new(Signals {
        phase: AtomicU8::new(RUNNING),
        loop_open: AtomicBool::new(true),
        stop: stop.clone(),
        shared: shared.clone(),
        log: log.clone(),
        budget_line: budget_line.clone(),
        defer_ms,
        defer_line,
        deferred: deferred_tx,
        started: Instant::now(),
    });
    if signals {
        spawn_signal_watch(watch.clone());
    }
    if let Some(mut feed) = test_signals {
        let watch = watch.clone();
        tokio::spawn(async move {
            while let Some(name) = feed.recv().await {
                watch.signal(name);
            }
        });
    }
    let marker: Arc<Mutex<Option<tokio::task::JoinHandle<Option<(bool, Option<f64>)>>>>> = Arc::default();
    let read_marker_once = {
        let (marker, drain_marker, log) = (marker.clone(), drain_marker.clone(), log.clone());
        move || {
            let mut held = marker.lock().unwrap();
            if held.is_some() {
                return;
            }
            if let Some(path) = drain_marker.clone() {
                *held = Some(tokio::spawn(read_marker(path, log.clone())));
            }
        }
    };
    {
        let (stop, read) = (stop.clone(), read_marker_once.clone());
        tokio::spawn(async move {
            stop.cancelled().await;
            read();
        });
    }
    let poll_cut = stop.child_token();
    if retire_at_ms > 0.0 {
        let left = retire_at_ms - now_ms();
        log.line(&if left > 0.0 {
            format!("[runner:retire] retire time set for {} (in {}) \u{2014} sessions will be released and the runner will exit then", iso_at(retire_at_ms), pn(left, false, false))
        } else {
            format!("[runner:retire] retire time {} is already in the past \u{2014} refusing work and exiting", iso_at(retire_at_ms))
        });
        let (shared, wake, poll_cut, log, stop) = (shared.clone(), wake.clone(), poll_cut.clone(), log.clone(), stop.clone());
        let retire = async move {
            loop {
                let left = retire_at_ms - now_ms();
                if left <= 0.0 {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(left.min(2_147_483_647.0) as u64)) => {}
                    _ = stop.cancelled() => return,
                }
            }
            let (count, dropped, clocks) = {
                let mut shared = shared.lock().unwrap();
                shared.stopping = Some(Stopping::Retire);
                let dropped = shared.respawn.len();
                shared.respawn.clear();
                (shared.active.len(), dropped, shared.clocks.values().cloned().collect::<Vec<_>>())
            };
            log.line(&format!("[runner:retire] retire time reached \u{2014} releasing {count} active session(s), refusing new work; exiting once the slots are empty"));
            if dropped > 0 {
                log.line(&format!("[runner:retire] {dropped} declined session(s) held for re-spawn dropped at the retire deadline \u{2014} requeued at exit instead"));
            }
            for clock in clocks {
                clock.request(clock::Why::Retire);
            }
            wake.notify_one();
            poll_cut.cancel();
        };
        if left > 0.0 {
            tokio::spawn(retire);
        } else {
            retire.await;
        }
    }
    if defer_ms > 0.0 {
        let (shared, wake, poll_cut, log, stop, watch, read) = (shared.clone(), wake.clone(), poll_cut.clone(), log.clone(), stop.clone(), watch.clone(), read_marker_once.clone());
        let idle_ms = release.idle_ms;
        let first_wait = ceiling_grace_ms_override.unwrap_or(drain_wait_ms.max(clock::DEFERRED_GRACE_MS));
        let step = ceiling_grace_ms_override.map_or(1000.0, |ms| (ms / 10.0).floor().max(10.0));
        let grace = ceiling_grace_ms_override.unwrap_or(super::start::MARGIN_MS);
        tokio::spawn(async move {
            let at = loop {
                if let Some(at) = *deferred_rx.borrow_and_update() {
                    break at;
                }
                tokio::select! {
                    changed = deferred_rx.changed() => if changed.is_err() { return },
                    _ = stop.cancelled() => return,
                }
            };
            read();
            let already = {
                let mut shared = shared.lock().unwrap();
                if shared.stopping.is_some() {
                    true
                } else {
                    shared.stopping = Some(Stopping::Shutdown);
                    false
                }
            };
            if already {
                log.line("[runner:shutdown] shutdown requested while already retiring \u{2014} sessions are already being released");
            } else {
                let count = shared.lock().unwrap().active.len();
                let early = if idle_ms > 0.0 {
                    format!("each is released once its user has been idle {} (--release-idle-session-min) or when it ends", pn(idle_ms, true, false))
                } else {
                    early_release_words(idle_explicit).to_string()
                };
                log.line(&format!(
                    "[runner:shutdown] shutdown requested \u{2014} deferring drain: {count} active session(s), refusing new work; {early}; {} after the signal every session still attached is released at once; exiting as soon as the slots are empty",
                    pn(defer_ms, true, false)
                ));
                wake.notify_one();
                poll_cut.cancel();
            }
            let left = at + defer_ms - now_ms();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(left.clamp(0.0, 2_147_483_647.0) as u64)) => {}
                _ = stop.cancelled() => return,
            }
            let (dropped, live, asked, clocks) = {
                let mut shared = shared.lock().unwrap();
                shared.ceiling_passed = true;
                let dropped = shared.respawn.len();
                shared.respawn.clear();
                let (live, asked) = attached(&shared);
                (dropped, live, asked, shared.clocks.values().cloned().collect::<Vec<_>>())
            };
            if dropped > 0 {
                wake.notify_one();
            }
            let dropped_line = || {
                if dropped > 0 {
                    log.line(&format!("[runner:shutdown] {dropped} declined session(s) held for re-spawn dropped at the ceiling \u{2014} requeued at exit instead"));
                }
            };
            if live == 0 && asked == 0 {
                dropped_line();
                return;
            }
            log.line(&format!(
                "[runner:shutdown] defer ceiling reached ({}) \u{2014} {}; any still attached after {} will be drained",
                pn(defer_ms, true, false),
                if live > 0 { format!("releasing the remaining {live} session(s) now") } else { format!("waiting on {asked} in-flight release(s)") },
                pn(first_wait + grace, true, false)
            ));
            dropped_line();
            for clock in clocks {
                clock.request(clock::Why::Shutdown);
            }
            let mut left = grace;
            let mut wait = first_wait;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(wait as u64)) => {}
                    _ = stop.cancelled() => return,
                }
                let (live, asked) = attached(&shared.lock().unwrap());
                if live == 0 && asked == 0 {
                    return;
                }
                if left > 0.0 {
                    left -= step;
                    wait = step;
                    continue;
                }
                log.line(&format!("[runner:shutdown] {} session(s) still attached after the post-ceiling grace \u{2014} falling back to a drain", live + asked));
                if watch.phase.load(Ordering::SeqCst) != DRAINING {
                    watch.drain("post-ceiling grace expired with sessions still attached", true);
                }
                return;
            }
        });
    }
    let mut refused_while_stopping: HashSet<String> = HashSet::new();
    let mut tasks: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut fatal = false;
    let mut not_found = 0u32;
    let mut transport_failures = 0u32;
    let mut lease: Option<String> = None;
    let mut last_poll = now_ms();
    let mut polls = 0u64;
    let mut handled = 0u64;
    let mut workload_seen = false;
    let mut idle_since: Option<f64> = None;
    let mut poll_wait = 0u64;
    let mut long_poll_failures = 0u32;
    let mut client_platforms: HashMap<String, String> = HashMap::new();
    let mut rejected_platforms: HashSet<String> = HashSet::new();
    let mut paused = false;
    loop {
        if stop.is_cancelled() {
            break;
        }
        tasks.retain(|_, task| !task.is_finished());
        let (stopping, taken) = {
            let shared = shared.lock().unwrap();
            (shared.stopping, occupied(&shared))
        };
        if let Some(stopping) = stopping.filter(|_| taken == 0) {
            log.line(match stopping {
                Stopping::Shutdown => "[runner:exit] shutdown requested and every attached session has been released \u{2014} exiting.",
                Stopping::Retire => "[runner:exit] retire time passed and no active sessions \u{2014} exiting before the host kills this runner.",
            });
            break;
        }
        if drain_grace_ms == 0.0 && workload_seen && taken == 0 {
            log.line(&format!("[runner:exit] account workload drained \u{2014} exiting (grace=0, no re-poll). {exit_note}"));
            break;
        }
        consume_wake(&wake);
        let stopping = shared.lock().unwrap().stopping;
        let pressure = taken < capacity as usize && descriptor_pressure(std::fs::File::open("/dev/null"));
        if pressure != paused {
            paused = pressure;
            log.line(if paused {
                "[runner:warn] Too many open files; those running here go on. Taking no new sessions until a file can be opened again."
            } else {
                "[runner] Taking new sessions again"
            });
        }
        let available = if stopping.is_some() || paused { 0 } else { (capacity - taken as i64).max(0) };
        let idle_expired = idle_shutdown_ms > 0.0 && idle_since.is_some_and(|since| now_ms() - since >= idle_shutdown_ms);
        let wait_seconds = if capacity == 1 && drain_grace_ms == 0.0 && taken == 0 && long_poll_failures < LONG_POLL_FAILURES && !idle_expired { poll_wait.min(LONG_POLL_MAX_S) } else { 0 };
        let previous_poll = last_poll;
        let poll_started = now_ms();
        poll_wait = 0;
        shared.lock().unwrap().reported_after_poll.clear();
        let current = token.lock().unwrap().clone();
        let answer: Result<Poll, ApiError> = api.poll_work(&current, &runner_id, available, poll_signal(wait_seconds, &poll_cut, &stop), wait_seconds).await;
        let poll = match answer {
            Ok(poll) => {
                poll_wait = poll.poll_wait_seconds.unwrap_or(0);
                if wait_seconds > 0 {
                    long_poll_failures = 0;
                }
                client_platforms.clear();
                for assignment in &poll.session_assignments {
                    let Some(id) = assignment.get("session_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else { continue };
                    let clock = shared.lock().unwrap().clocks.get(id).cloned();
                    if let Some(clock) = clock {
                        clock.turn_signal(clock::turn_signal(assignment.get("turn_signal")));
                    }
                    let Some(platform) = assignment.get("client_platform").and_then(Value::as_str).filter(|p| !p.is_empty()) else { continue };
                    let fits = platform.len() <= 64 && platform.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
                    if fits {
                        client_platforms.insert(id.to_string(), platform.to_string());
                    } else if !rejected_platforms.contains(id) {
                        if rejected_platforms.len() > 256 {
                            rejected_platforms.clear();
                        }
                        rejected_platforms.insert(id.to_string());
                        log.debug(&format!(
                            "[runner:session] assignment client_platform rejected by the charset gate (label falls back to \"unknown\"): \"{}\" (len={}, session={})",
                            escape_label(platform),
                            platform.encode_utf16().count(),
                            escape_label(id)
                        ));
                    }
                }
                lease = poll.lease_expires_at.clone();
                last_poll = now_ms();
                not_found = 0;
                transport_failures = 0;
                if let Some(health) = &health {
                    health.polled(shared.lock().unwrap().active.len());
                }
                poll
            }
            Err(error) => {
                if stop.is_cancelled() {
                    break;
                }
                // A retire or a deferred shutdown cut a held-open poll short: go round again.
                if wait_seconds > 0 && poll_cut.is_cancelled() {
                    continue;
                }
                if error.transport_code == Some("EMFILE") {
                    if sleep_or_stop(1000.0, &stop).await {
                        break;
                    }
                    continue;
                }
                let class = api::failure_class(&error);
                if let Some(health) = &health {
                    health.poll_failed(class);
                }
                if error.auth {
                    let line = match forbidden_reason(&error) {
                        Some(reason) => format!("[runner:fatal] poll auth failed \u{2014} the server denied access (HTTP 403): {reason} {restart_note}"),
                        None => format!("[runner:fatal] poll auth failed \u{2014} token expired or revoked. {restart_note}"),
                    };
                    log.line(&line);
                    fatal = true;
                    break;
                }
                if wait_seconds > 0 {
                    long_poll_failures += if now_ms() - poll_started < api::POLL_TIMEOUT_MS as f64 { 1 } else { 5 };
                    if long_poll_failures >= LONG_POLL_FAILURES {
                        log.line(&format!("[runner:poll] Requests for work that were to stay open until work came keep failing, so this runner makes no more of them until it restarts. Until then a session can take up to about 20s longer to start here. If they timed out or were cut off, check for a proxy that ends requests left silent for up to {LONG_POLL_MAX_S}s, then restart the runner."));
                    }
                }
                if error.not_found {
                    not_found += 1;
                    if not_found >= 3 {
                        log.line(&format!("[runner:fatal] poll returned 404 {not_found}\u{d7} \u{2014} runner record gone server-side. {restart_note}"));
                        fatal = true;
                        break;
                    }
                    let ceiling = NOT_FOUND_MAX_MS.min(NOT_FOUND_BASE_MS * 2f64.powi(not_found as i32 - 1));
                    let wait = (rand_unit() * ceiling).floor();
                    log.line(&format!("Poll failed: {} \u{2014} confirming 404 ({not_found}/3), retrying in {:.1}s", error.message, wait / 1000.0));
                    if sleep_or_stop(poll_interval_override_ms.map_or(wait, |o| o as f64), &stop).await {
                        break;
                    }
                    continue;
                }
                not_found = 0;
                let wait = if class == "timeout" || class == "transport" {
                    transport_failures += 1;
                    transport_backoff(transport_failures, lease.as_deref())
                } else if class == "5xx" || long_poll_failures > 0 {
                    let spent = if wait_seconds > 0 { now_ms() - poll_started } else { 0.0 };
                    within_lease(clamp(POLL_MS - spent, SERVER_ERROR_FLOOR_MS, POLL_MS), lease.as_deref(), SERVER_ERROR_FLOOR_MS)
                } else {
                    POLL_MS
                };
                log.line(&format!("Poll failed: {} \u{2014} retrying in {:.1}s", error.message, wait / 1000.0));
                if sleep_or_stop(poll_interval_override_ms.map_or(wait, |o| o as f64), &stop).await {
                    break;
                }
                continue;
            }
        };
        let assigned: HashSet<&String> = poll.assignment_ids.iter().collect();
        let fresh: Vec<String> = {
            let shared = shared.lock().unwrap();
            poll.assignment_ids.iter().filter(|id| !held(&shared, id)).cloned().collect()
        };
        let (taken, stopping) = {
            let shared = shared.lock().unwrap();
            (occupied(&shared), shared.stopping)
        };
        let nothing = fresh.is_empty() && taken == 0;
        if nothing {
            let since = *idle_since.get_or_insert_with(now_ms);
            let idle = now_ms() - since;
            if workload_seen {
                if idle >= drain_grace_ms {
                    log.line(&match stopping {
                        Some(Stopping::Shutdown) => "[runner:exit] shutdown requested and every attached session has been released \u{2014} exiting.".to_string(),
                        Some(Stopping::Retire) => "[runner:exit] retire time passed and no active sessions \u{2014} exiting before the host kills this runner.".to_string(),
                        None if drain_grace_ms > 0.0 => format!("[runner:exit] account workload drained {}s ago (grace {}s) \u{2014} exiting for fresh disk. {exit_note}", (idle / 1000.0).round(), (drain_grace_ms / 1000.0).round()),
                        None => format!("[runner:exit] account workload drained \u{2014} exiting for fresh disk. {exit_note}"),
                    });
                    break;
                }
            } else if idle_shutdown_ms > 0.0 && idle >= idle_shutdown_ms && wait_seconds == 0 {
                log.line(&format!("[runner:exit] idle {}min with no work \u{2014} exiting for autoscaler scale-down", (idle / 60_000.0).round()));
                break;
            }
        } else {
            idle_since = None;
        }
        if !fresh.is_empty() {
            workload_seen = true;
        }
        let due: Vec<(String, Outcome)> = {
            let mut guard = shared.lock().unwrap();
            let state = &mut *guard;
            for (id, abort) in &state.active {
                if !assigned.contains(id) {
                    log.line(&format!("[runner:session] {id} deassigned by server (deleted/archived/requeued) \u{2014} aborting child"));
                    abort.abort(Some(if state.releasing.contains(id) { "idle-release" } else { "deassign" }));
                }
            }
            state.releasing.retain(|id| assigned.contains(id));
            let gone: Vec<String> = state.reporting.iter().filter(|id| !assigned.contains(id)).cloned().collect();
            state.deassigned_while_reporting.extend(gone);
            state.holds.retain(|id, _| assigned.contains(id));
            let still_held: HashSet<String> = state.respawn.iter().filter(|id| assigned.contains(id) && !held(state, id)).cloned().collect();
            state.respawn = still_held;
            state.release_failed.retain(|id| assigned.contains(id));
            let keep: HashSet<String> = state.active.keys().chain(state.respawn.iter()).chain(state.settling.keys()).chain(state.release_failed.iter()).cloned().collect();
            state.idle_since.retain(|id, _| keep.contains(id));
            let now = Instant::now();
            let due: Vec<(String, Outcome)> = state
                .holds
                .iter()
                .filter(|(id, hold)| hold.until <= now && !state.reporting.contains(*id))
                .filter_map(|(id, hold)| hold.resend.clone().map(|outcome| (id.clone(), outcome)))
                .collect();
            for (id, _) in &due {
                state.reporting.insert(id.clone());
            }
            due
        };
        for (id, outcome) in due {
            let (api, token, shared, log) = (api.clone(), token.clone(), shared.clone(), log.clone());
            tokio::spawn(async move { report_failure(&id, outcome, &api, &token, &shared, &log).await });
        }
        let mut order = fresh.clone();
        {
            let shared = shared.lock().unwrap();
            order.sort_by_key(|id| shared.holds.contains_key(id));
        }
        for id in order {
            if paused {
                break;
            }
            let mut guard = shared.lock().unwrap();
            if guard.active.contains_key(&id) {
                log.debug(&format!("[runner:main] Ignoring duplicate assignment for {id}"));
                continue;
            }
            if guard.holds.contains_key(&id) && !guard.respawn.contains(&id) && occupied(&guard) as i64 >= capacity {
                log.debug(&format!("[runner:main] Not starting session {id} again yet \u{2014} no slot is free"));
                continue;
            }
            if guard.reporting.contains(&id) {
                log.debug(&format!("[runner:main] Ignoring session {id} \u{2014} failure report in-flight"));
                continue;
            }
            if guard.releasing.contains(&id) || guard.settling.contains_key(&id) {
                log.debug(&format!("[runner:main] Ignoring released session {id} \u{2014} awaiting server deassign (or its in-flight release to settle)"));
                continue;
            }
            let serving_while_deferring = guard.stopping == Some(Stopping::Shutdown) && !guard.ceiling_passed;
            if let Some(stopping) = guard.stopping.filter(|_| !serving_while_deferring) {
                let line = match stopping {
                    Stopping::Shutdown => format!("[runner:shutdown] not starting session {id} \u{2014} shutdown requested and the defer ceiling has passed; it will be requeued when this runner exits"),
                    Stopping::Retire => format!("[runner:retire] not starting session {id} \u{2014} retire time has passed; it will be requeued when this runner exits"),
                };
                if refused_while_stopping.insert(id.clone()) {
                    log.line(&line);
                } else {
                    log.debug(&line);
                }
                guard.respawn.remove(&id);
                continue;
            }
            if guard.reported_after_poll.contains(&id) {
                log.debug(&format!("[runner:main] Ignoring session {id} \u{2014} its failure was reported after this poll was sent"));
                continue;
            }
            if serving_while_deferring {
                log.line(&if guard.respawn.contains(&id) {
                    format!("[runner:shutdown] {id} re-spawning after its declined release to serve the pending user event; it is released again like the others (its idle clock, or the ceiling)")
                } else {
                    format!("[runner:shutdown] {id} was assigned after the shutdown signal \u{2014} serving it; it is released like the others (its idle clock, or the ceiling)")
                });
            }
            let respawned = guard.respawn.remove(&id);
            if !guard.release_failed.remove(&id) && !respawned {
                guard.idle_since.remove(&id);
            }
            if handled == 0 {
                if let (Some(health), Some(issued_at)) = (&health, session_order_issued_at) {
                    health.first_session(issued_at, poll.server_date.as_deref());
                }
            }
            handled += 1;
            log.line(&format!("Picked up session {id} ({}/{capacity} active)", guard.active.len() + 1));
            let abort = Arc::new(Abort::default());
            guard.active.insert(id.clone(), abort.clone());
            guard.live.insert(id.clone(), Live::default());
            drop(guard);
            let platform = client_platforms.get(&id).cloned().unwrap_or_else(|| super::health::UNKNOWN_PLATFORM.into());
            if let Some(health) = &health {
                health.picked_up(&id, &platform);
                if let Some(seconds) = poll.session_assignments.iter()
                    .find(|a| a.get("session_id").and_then(Value::as_str) == Some(id.as_str()))
                    .and_then(|a| a.get("queue_wait_seconds")).and_then(Value::as_f64).filter(|s| *s >= 0.0)
                {
                    health.queued(seconds);
                }
            }
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            let clock = clock::Clock::new(&id, log.clone(), release.clone(), shared.clone(), api.clone(), token.clone(), abort.clone(), wake.clone(), drain_wake.clone(), health.clone(), done_rx, release_stop.clone());
            shared.lock().unwrap().clocks.insert(id.clone(), clock.clone());
            let task = tokio::spawn(run_session(id.clone(), platform, abort, clock, done_tx, api.clone(), token.clone(), settings.clone(), log.clone(), shared.clone(), wake.clone(), drain_wake.clone(), health.clone()));
            if let Some(health) = &health {
                health.set_active_sessions(shared.lock().unwrap().active.len());
            }
            tasks.insert(id, task);
        }
        polls += 1;
        if polls % HEALTH_EVERY == 0 {
            let running = shared.lock().unwrap().active.len();
            let current = token.lock().unwrap().clone();
            let expires = super::start::jwt_exp(&current).map(|exp| {
                let left = exp * 1000.0 - now_ms();
                format!("{}{}", if left < 0.0 { "-" } else { "" }, pn(left.abs(), false, true))
            });
            let account = shared.lock().unwrap().locked_email.clone().unwrap_or_else(|| if workload_seen { "yes".into() } else { "no".into() });
            log.line(&format!(
                "[runner:health] polling ok \u{b7} {running}/{capacity} slots \u{b7} last_poll={}ms ago \u{b7} locked_account={account} \u{b7} runner_token expires in {} \u{b7} {handled} sessions handled",
                (now_ms() - previous_poll) as i64,
                expires.unwrap_or_else(|| "unknown".into())
            ));
        }
        let from = if wait_seconds > 0 { poll_started } else { now_ms() };
        let interval = poll_interval_override_ms.map_or_else(|| poll_interval(lease.as_deref(), from), |o| o as f64);
        let queued = poll.work_queued;
        let wait = if queued { poll_started + QUEUED_PAUSE_MS - now_ms() } else { from + interval - now_ms() };
        let wait = clamp(wait, if queued { rand_unit() * QUEUED_JITTER_MS } else { 0.0 }, interval);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(wait.max(0.0) as u64)) => {}
            _ = wake.notified() => {}
            _ = stop.cancelled() => {}
        }
    }
    watch.loop_open.store(false, Ordering::SeqCst);
    let signalled = stop.is_cancelled();
    let stopping = shared.lock().unwrap().stopping;
    if stopping == Some(Stopping::Shutdown) {
        read_marker_once();
    }
    let lease_stop = CancellationToken::new();
    let lease_beat = {
        let (api, token, runner_id, log, lease_stop, health, shared) = (api.clone(), token.clone(), runner_id.clone(), log.clone(), lease_stop.clone(), health.clone(), shared.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(DRAIN_LEASE_MS)) => {}
                    _ = lease_stop.cancelled() => return,
                }
                let current = token.lock().unwrap().clone();
                match api.poll_work(&current, &runner_id, 0, &lease_stop, 0).await {
                    Ok(poll) => {
                        if let Some(health) = &health {
                            health.polled_at_drain();
                        }
                        for assignment in &poll.session_assignments {
                            let Some(id) = assignment.get("session_id").and_then(Value::as_str) else { continue };
                            let clock = shared.lock().unwrap().clocks.get(id).cloned();
                            if let Some(clock) = clock {
                                clock.turn_signal(clock::turn_signal(assignment.get("turn_signal")));
                            }
                        }
                    }
                    Err(error) => {
                        if lease_stop.is_cancelled() {
                            return;
                        }
                        if let Some(health) = &health {
                            health.poll_failed(api::failure_class(&error));
                        }
                        log.debug(&format!("[runner] shutdown: lease heartbeat failed (best-effort): {error}"));
                    }
                }
            }
        })
    };
    let drain_hold = if drain_wait_ms > 0.0 && signalled { Some(drain_wait(&shared, &drain_wake, drain_wait_ms, &log).await) } else { None };
    let aborts: Vec<Arc<Abort>> = shared.lock().unwrap().active.values().cloned().collect();
    for abort in &aborts {
        abort.abort(None);
    }
    tasks.retain(|_, task| !task.is_finished());
    if !tasks.is_empty() {
        log.line(&format!("Draining {} active session(s)...", tasks.len()));
        let all = futures_util::future::join_all(tasks.drain().map(|(_, task)| task));
        if tokio::time::timeout(Duration::from_millis(drain_budget_ms as u64), all).await.is_ok() {
            log.line("Drain complete");
        } else {
            let left = shared.lock().unwrap().active.len();
            log.line(&format!(
                "[runner] shutdown exceeded {}ms (session-stop-grace + post-session-hook-timeout{} + {}s); force-exiting. The post-session hook had its full budget, less any time lost to a stalled disk before it; post-hook cleanup may have been cut short. {left} session(s) still active.",
                drain_budget_ms as u64,
                if settings.push_outcome_on_release == Some(true) { " + push-on-release window" } else { "" },
                super::start::MARGIN_MS as u64 / 1000
            ));
            log.flush();
            std::process::exit(1);
        }
    }
    let settling: Vec<tokio::task::JoinHandle<()>> = shared.lock().unwrap().settling.drain().map(|(_, task)| task).collect();
    if !settling.is_empty() {
        let count = settling.len();
        log.line(&format!("[runner] shutdown: waiting for {count} in-flight session release(s) to settle before deregistering"));
        let all = futures_util::future::join_all(settling);
        if tokio::time::timeout(Duration::from_millis(RELEASE_SETTLE_MS), all).await.is_err() {
            release_stop.cancel();
            log.line(&format!("[runner] shutdown: {count} session release(s) did not settle within {}s \u{2014} deregistering anyway (those sessions are requeued rather than parked)", RELEASE_SETTLE_MS / 1000));
        }
    }
    lease_stop.cancel();
    let _ = lease_beat.await;
    let pending = marker.lock().unwrap().take();
    let marker = match pending {
        Some(task) => task.await.ok().flatten(),
        None => None,
    };
    let idle_released = shared.lock().unwrap().idle_released;
    let reason = if signalled || stopping == Some(Stopping::Shutdown) {
        if marker.is_some_and(|(present, _)| present) {
            "host_drain"
        } else {
            "shutdown_signal"
        }
    } else if stopping.is_some() {
        "retire_at"
    } else if idle_released && !fatal {
        "idle_release"
    } else {
        ""
    };
    let drain_hold = drain_hold.map(|mut hold| {
        if let Some(deadline) = marker.and_then(|(_, deadline)| deadline) {
            hold["host_deadline_unix_s"] = serde_json::json!((deadline / 1000.0).round() as i64);
        }
        hold
    });
    let current = token.lock().unwrap().clone();
    deregister(&api, &current, reason, drain_hold, "[runner:exit] Deregistered", &log).await;
    for abort in aborts {
        let push = abort.slow_push.lock().unwrap().take();
        if let Some(task) = push {
            let _ = task.await;
        }
    }
}

async fn drain_wait(shared: &Mutex<Shared>, wake: &Notify, cap_ms: f64, log: &Log) -> Value {
    let measure = || {
        let shared = shared.lock().unwrap();
        let turns = shared.live.values().filter(|live| live.in_turn).count();
        let tasks: usize = shared.live.values().map(|live| live.bg_tasks).sum();
        let settling = shared.live.values().filter(|live| live.settling).count();
        let mut busy: Vec<String> = shared.live.iter().filter(|(_, live)| live.in_turn || live.bg_tasks > 0).map(|(id, _)| id.clone()).collect();
        busy.sort();
        (turns, tasks, busy, shared.active.len(), settling)
    };
    let reporting = |settling: usize| if settling > 0 { format!(", {settling} finished turn(s) still being reported to the server") } else { String::new() };
    let mut hold = serde_json::json!({"outcome": "RUNNER_DRAIN_HOLD_OUTCOME_NOT_NEEDED", "cap_ms": cap_ms.round() as i64, "held_ms": 0, "busy_session_ids_at_release": []});
    let (turns, tasks, busy, sessions, settling) = measure();
    if busy.is_empty() && settling == 0 {
        return hold;
    }
    log.line(&format!(
        "[runner] drain-wait: {turns} turn(s) in flight, {tasks} background task(s) live{} across {sessions} session(s) \u{2014} waiting up to {}s before stopping session(s)",
        reporting(settling),
        js_num(cap_ms / 1000.0)
    ));
    let began = Instant::now();
    let deadline = began + Duration::from_millis(cap_ms as u64);
    let mut capped = false;
    loop {
        let (_, _, busy, _, settling) = measure();
        if busy.is_empty() && settling == 0 {
            break;
        }
        if Instant::now() >= deadline {
            capped = true;
            break;
        }
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep_until(deadline.into()) => {}
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    }
    let (turns, tasks, busy, _, settling) = measure();
    hold["outcome"] = serde_json::json!(if capped { "RUNNER_DRAIN_HOLD_OUTCOME_CAP_EXPIRED" } else { "RUNNER_DRAIN_HOLD_OUTCOME_FINISHED" });
    hold["held_ms"] = serde_json::json!(began.elapsed().as_millis() as i64);
    hold["busy_session_ids_at_release"] = serde_json::json!(busy.into_iter().take(DRAIN_HOLD_IDS).collect::<Vec<_>>());
    log.line(&if capped {
        format!("[runner] drain-wait: timed out with {turns} turn(s) in flight, {tasks} task(s) still live{} \u{2014} stopping session(s)", reporting(settling))
    } else {
        "[runner] drain-wait: in-flight work finished \u{2014} stopping session(s)".to_string()
    });
    hold
}

fn escape_label(text: &str) -> String {
    text.chars().take(128).map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c.to_string() } else { format!("\\u{{{:x}}}", c as u32) }).collect()
}

fn held(shared: &Shared, id: &str) -> bool {
    shared.holds.get(id).is_some_and(|hold| hold.resend.is_some() || hold.until > Instant::now())
}

fn hold(shared: &mut Shared, id: &str, resend: Option<Outcome>) -> (u32, f64) {
    let holds = shared.holds.get(id).map_or(0, |h| h.holds) + 1;
    let ms = HOLD_MAX_MS.min(HOLD_BASE_MS * 2f64.powi(holds as i32 - 1)) * (0.5 + rand_unit() / 2.0);
    shared.holds.insert(id.to_string(), Hold { holds, until: Instant::now() + Duration::from_millis(ms as u64), resend });
    (holds, ms)
}

fn consume_wake(wake: &Notify) {
    use futures_util::FutureExt;
    let _ = wake.notified().now_or_never();
}

fn poll_signal<'a>(wait_seconds: u64, poll_cut: &'a CancellationToken, stop: &'a CancellationToken) -> &'a CancellationToken {
    if wait_seconds > 0 { poll_cut } else { stop }
}

fn session_ended(shared: &Mutex<Shared>, id: &str, report: bool, idle_released: bool, health: Option<&super::health::Health>) -> bool {
    let mut guard = shared.lock().unwrap();
    if report {
        guard.reporting.insert(id.to_string());
    } else {
        guard.holds.remove(id);
    }
    if !guard.settling.contains_key(id) {
        guard.releasing.remove(id);
    }
    if !guard.respawn.contains(id) && !guard.settling.contains_key(id) {
        guard.idle_since.remove(id);
    }
    guard.idle_released = idle_released;
    guard.active.remove(id);
    guard.clocks.remove(id);
    guard.live.remove(id);
    if let Some(health) = health {
        health.ended(id, guard.active.len());
    }
    guard.active.is_empty() && guard.stopping.is_some()
}

async fn sleep_or_stop(ms: f64, stop: &CancellationToken) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(ms.max(0.0) as u64)) => false,
        _ = stop.cancelled() => true,
    }
}

fn spawn_signal_watch(watch: Arc<Signals>) {
    use tokio::signal::unix::{signal, SignalKind};
    for (kind, name) in [(SignalKind::terminate(), "SIGTERM"), (SignalKind::interrupt(), "SIGINT")] {
        let Ok(mut stream) = signal(kind) else { continue };
        let watch = watch.clone();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                watch.signal(name);
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    id: String,
    platform: String,
    abort: Arc<Abort>,
    clock: Arc<clock::Clock>,
    done: tokio::sync::watch::Sender<bool>,
    api: Arc<Api>,
    token: Arc<Mutex<String>>,
    settings: Arc<session::Config>,
    log: Log,
    shared: Arc<Mutex<Shared>>,
    wake: Arc<Notify>,
    drain_wake: Arc<Notify>,
    health: Option<Arc<super::health::Health>>,
) {
    let runner_token = {
        let token = token.clone();
        move || token.lock().unwrap().clone()
    };
    let health_for_token = health.clone();
    let on_token = {
        let shared = shared.clone();
        move |session_token: &str| {
            let mut shared = shared.lock().unwrap();
            if shared.locked_email.is_none() {
                shared.locked_email = super::start::token_email(session_token);
                if let Some(health) = &health_for_token {
                    health.token_issued(shared.locked_email.clone());
                }
            }
        }
    };
    use futures_util::FutureExt;
    let handled = std::panic::AssertUnwindSafe(session::handle(session::Request {
        id: &id,
        api: &api,
        runner_token: &runner_token,
        config: &settings,
        client_platform: &platform,
        abort: &abort,
        clock: &clock,
        log: &log,
        on_token: &on_token,
    })).catch_unwind().await;
    let outcome = handled.unwrap_or_else(|_| {
        abort.abort(Some("internal-error"));
        log.line(&format!("[runner:error] internal error handling session {id}; stopping its child"));
        Outcome {
            ended: Ended::Failed,
            failure_reason: Some("internal error handling session".into()),
            setup_failure_kind: None,
            failure_kind: Some("SESSION_FAILURE_KIND_RUNNER_CRASH"),
            ended_by_server: false,
        }
    });
    match &outcome.failure_reason {
        Some(reason) => log.line(&format!("Session {id} finished: {} \u{2014} reason: {reason}", outcome.ended.word())),
        None => log.line(&format!("Session {id} finished: {}", outcome.ended.word())),
    }
    let reason = abort.reason();
    let report = !outcome.ended_by_server && ((outcome.ended == Ended::Failed && reason != Some("deassign")) || (outcome.ended == Ended::Interrupted && !abort.aborted()));
    let asked = clock.requested();
    clock.ended();
    let wake_loop = session_ended(&shared, &id, report, abort.aborted() && reason == Some("idle-release") && !asked, health.as_deref());
    let _ = done.send(true);
    if wake_loop {
        wake.notify_one();
    }
    drain_wake.notify_one();
    if report {
        report_failure(&id, outcome, &api, &token, &shared, &log).await;
    }
}

async fn report_failure(id: &str, outcome: Outcome, api: &Api, token: &Mutex<String>, shared: &Mutex<Shared>, log: &Log) {
    let reason = outcome.failure_reason.clone().unwrap_or_else(|| "failed (no reason captured)".into());
    let reason = if outcome.setup_failure_kind == Some("SETUP_FAILURE_KIND_SOURCE_REF_NOT_FOUND") { reason } else { session::plain_could_not(&reason) };
    let current = token.lock().unwrap().clone();
    let answer = api.report_session_failure(&current, id, &reason, outcome.setup_failure_kind, outcome.failure_kind).await.and_then(|data| match data.get("stuck").and_then(Value::as_bool) {
        Some(stuck) => Ok((data.clone(), stuck)),
        None => Err(ApiError { message: "the reply has no boolean \"stuck\", so it may have come from a proxy and not the server".into(), ..Default::default() }),
    });
    let mut guard = shared.lock().unwrap();
    match answer {
        Ok((data, stuck)) => {
            let excluded = data.get("excluded_count").map(|v| if v.is_null() { "null".into() } else { v.to_string().trim_matches('"').to_string() }).unwrap_or_else(|| "undefined".into());
            log.line(&format!("[runner:session] {id} failure reported \u{b7} excluded_count={excluded} stuck={stuck}"));
            if stuck {
                if !guard.deassigned_while_reporting.contains(id) {
                    hold(&mut guard, id, None);
                }
                log.line(&format!("[runner:warn] Anthropic has stopped trying to start a runner for session {id}. Once the cause is fixed, a new message can put a session back in the queue, and so can an organization owner's Retry in the environment's Activity tab."));
            } else {
                guard.holds.remove(id);
            }
        }
        Err(error) => {
            let lead = format!("[runner:session] {id} reportSessionFailure failed: {}", error.message);
            if guard.deassigned_while_reporting.contains(id) {
                log.line(&format!("{lead} \u{2014} not sent again, since a poll has stopped listing the session on this runner"));
            } else if error.not_found && error.resource_type.as_deref() == Some("self_hosted_runner_session_queue") {
                let (_, ms) = hold(&mut guard, id, None);
                log.line(&format!("{lead} \u{2014} if the server keeps the session on this runner, the runner starts it again after at least {}", pn(ms, false, false)));
            } else {
                let (holds, ms) = hold(&mut guard, id, Some(outcome.clone()));
                log.line(&format!(
                    "{lead} \u{2014} sending its failure report again in at least {} if the server keeps the session on this runner{}",
                    pn(ms, false, false),
                    if holds < 3 { "" } else { ". Until a report gets through it shows as running and nothing runs it: to free it now, restart this runner, which returns every session on it to the queue" }
                ));
            }
        }
    }
    guard.reporting.remove(id);
    guard.deassigned_while_reporting.remove(id);
    guard.reported_after_poll.insert(id.to_string());
}

#[cfg(test)]
mod tests;
